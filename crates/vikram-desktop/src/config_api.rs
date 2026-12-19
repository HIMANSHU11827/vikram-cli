//! Config, environment-presence, and MCP configuration access for the settings views.
//!
//! Config edits are validated against the real `Config` type and merged onto
//! the operator's raw `config.json` (atomic 0600 write) so hand-written keys
//! they own are not silently dropped. Secrets are written to
//! `$VIKRAM_HOME/.env` and are never returned by any read here: only presence
//! and source are exposed. MCP server edits preserve the rest of `mcp.json`
//! (`approved_tools`, `auth_required`, `auth_token`, unknown keys).

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value};
use vikram_runtime::config::{
    Config, McpConfig, McpServerConfig, mcp_config_path, parse_dotenv, vikram_home, write_secret,
};

use crate::gateway_config;

fn allowed_config_keys() -> BTreeSet<String> {
    let mut keys: BTreeSet<String> = match serde_json::to_value(Config::default()) {
        Ok(Value::Object(map)) => map.keys().cloned().collect(),
        _ => BTreeSet::new(),
    };
    keys.insert("providers".to_string());
    keys.insert("session_cost_warn_usd".to_string());
    keys
}

fn read_json_object(path: &Path) -> Result<Map<String, Value>, String> {
    let raw = match std::fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Map::new()),
        Err(error) => return Err(format!("cannot read {}: {error}", path.display())),
    };
    let value: Value = serde_json::from_str(&raw)
        .map_err(|error| format!("cannot parse {}: {error}", path.display()))?;
    value
        .as_object()
        .cloned()
        .ok_or_else(|| format!("{} is not a JSON object", path.display()))
}

/// Raw config JSON as stored on disk; a missing file is `{}` and a corrupt file
/// is an error (never silently treated as empty).
pub fn get_config_at(path: &Path) -> Result<Value, String> {
    read_json_object(path).map(Value::Object)
}

fn config_from_raw(raw: Map<String, Value>, path: &Path) -> Result<Config, String> {
    let value = Value::Object(raw);
    if value.as_object().is_some_and(Map::is_empty) && !path.exists() {
        return Ok(Config::default());
    }
    serde_json::from_value(value)
        .map_err(|error| format!("cannot parse {}: {error}", path.display()))
}

/// The effective config with defaults filled in, for rendering settings forms.
pub fn effective_config_at(path: &Path) -> Result<Value, String> {
    let raw = read_json_object(path)?;
    let config = config_from_raw(raw, path)?;
    serde_json::to_value(&config).map_err(|error| format!("cannot encode config: {error}"))
}

fn merge_object(target: &mut Map<String, Value>, patch: &Map<String, Value>) {
    for (key, value) in patch {
        if value.is_null() {
            target.remove(key);
            continue;
        }
        if let (Some(Value::Object(existing)), Some(Value::Object(incoming))) =
            (target.get_mut(key), Some(value))
        {
            merge_object(existing, incoming);
        } else {
            target.insert(key.clone(), value.clone());
        }
    }
}

fn atomic_write(path: &Path, body: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("cannot create {}: {error}", parent.display()))?;
    }
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("config");
    let temporary = path.with_file_name(format!(".{file_name}.{}.tmp", std::process::id()));
    {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options
            .open(&temporary)
            .map_err(|error| format!("cannot write {}: {error}", temporary.display()))?;
        file.write_all(body)
            .and_then(|()| file.sync_all())
            .map_err(|error| format!("cannot write {}: {error}", temporary.display()))?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&temporary, std::fs::Permissions::from_mode(0o600));
    }
    if let Err(error) = std::fs::rename(&temporary, path) {
        let _ = std::fs::remove_file(&temporary);
        return Err(format!("cannot write {}: {error}", path.display()));
    }
    Ok(())
}

/// Merge a partial config update into `path`, validate it as a real `Config`,
/// write it atomically (0600), and return the merged raw object.
pub fn update_config_at(path: &Path, patch: &Value) -> Result<Value, String> {
    let patch = patch
        .as_object()
        .ok_or_else(|| "config update must be a JSON object".to_string())?;
    let allowed = allowed_config_keys();
    let mut raw = read_json_object(path)?;
    let mut unknown: Vec<&str> = patch
        .keys()
        .filter(|key| !allowed.contains(*key))
        .map(String::as_str)
        .collect();
    if !unknown.is_empty() {
        unknown.sort();
        return Err(format!("unknown config key(s): {}", unknown.join(", ")));
    }
    merge_object(&mut raw, patch);
    let merged = Value::Object(raw.clone());
    serde_json::from_value::<Config>(merged)
        .map_err(|error| format!("invalid config value: {error}"))?;
    let body = serde_json::to_string_pretty(&Value::Object(raw.clone()))
        .map_err(|error| format!("cannot encode config: {error}"))?;
    atomic_write(path, body.as_bytes())?;
    Ok(Value::Object(raw))
}

pub fn update_config(patch: &Value) -> Result<Value, String> {
    update_config_at(&vikram_runtime::config::config_path(), patch)
}

pub fn get_config() -> Result<Value, String> {
    get_config_at(&vikram_runtime::config::config_path())
}

pub fn effective_config() -> Result<Value, String> {
    effective_config_at(&vikram_runtime::config::config_path())
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EnvItem {
    pub name: String,
    pub present: bool,
    pub source: String,
    pub in_dotenv: bool,
}

fn read_dotenv_file(path: &Path) -> Result<BTreeMap<String, String>, String> {
    match std::fs::read_to_string(path) {
        Ok(raw) => Ok(parse_dotenv(&raw)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(error) => Err(format!("could not read {}: {error}", path.display())),
    }
}

fn present_in_dotenv(file_vars: &BTreeMap<String, String>, name: &str) -> bool {
    file_vars
        .get(name)
        .is_some_and(|value| !value.trim().is_empty())
}

/// Presence-only listing of the environment variables Vikram uses: known
/// credential names from the config and gateway platform table, whatever is
/// already in `.env`, and `VIKRAM_LINK_TOKEN`. Values never leave this module.
pub fn list_env_at(
    config_file: &Path,
    env_file: &Path,
    env_lookup: &dyn Fn(&str) -> Option<String>,
) -> Result<Vec<EnvItem>, String> {
    let raw = read_json_object(config_file)?;
    let config = config_from_raw(raw, config_file)?;
    let file_vars = read_dotenv_file(env_file)?;

    let mut names: BTreeSet<String> = BTreeSet::new();
    let mut add = |name: &str| {
        let trimmed = name.trim();
        if !trimmed.is_empty() {
            names.insert(trimmed.to_string());
        }
    };
    add(&config.api_key_env);
    add(&config.search.api_key_env);
    add(&config.connection.token_env);
    for provider in config.configured_providers() {
        add(&provider.api_key_env);
    }
    for field in gateway_config::env_field_names() {
        add(&field);
    }
    for key in file_vars.keys() {
        add(key);
    }
    add("VIKRAM_LINK_TOKEN");

    let mut items: Vec<EnvItem> = names
        .into_iter()
        .map(|name| {
            let in_dotenv = present_in_dotenv(&file_vars, &name);
            let in_process = env_lookup(&name).is_some_and(|value| !value.trim().is_empty());
            let (present, source) = if in_process {
                (true, "environment")
            } else if in_dotenv {
                (true, "dotenv")
            } else {
                (false, "missing")
            };
            EnvItem {
                name,
                present,
                source: source.to_string(),
                in_dotenv,
            }
        })
        .collect();
    items.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(items)
}

pub fn list_env() -> Result<Vec<EnvItem>, String> {
    list_env_at(
        &vikram_runtime::config::config_path(),
        &vikram_home().join(".env"),
        &|name| std::env::var(name).ok(),
    )
}

fn validate_env_name(name: &str) -> Result<(), String> {
    let valid = name
        .chars()
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic() || first == '_')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    if !valid {
        return Err(format!("`{name}` is not an environment variable name"));
    }
    Ok(())
}

/// Set, replace, or (with an empty value) forget one variable in `env_file`.
/// Mirrors `vikram_runtime::config::write_secret` at an explicit path for
/// testability: comments and unrelated lines survive, the write is atomic
/// 0600, and a clean error is returned for an invalid name or multiline value.
pub fn write_env_at(env_file: &Path, name: &str, value: &str) -> Result<(), String> {
    let name = name.trim();
    let value = value.trim();
    validate_env_name(name).map_err(|error| format!("{error} at {}", env_file.display()))?;
    if value.contains(['\n', '\r']) {
        return Err(format!(
            "a secret cannot span lines at {}",
            env_file.display()
        ));
    }
    let existing = std::fs::read_to_string(env_file).unwrap_or_default();
    let mut replaced = false;
    let mut kept = Vec::new();
    for line in existing.lines() {
        let bare = line.trim().strip_prefix("export ").unwrap_or(line.trim());
        let is_target = bare
            .split_once('=')
            .is_some_and(|(key, _)| key.trim() == name);
        if !is_target {
            kept.push(line.to_string());
            continue;
        }
        replaced = true;
        if !value.is_empty() {
            kept.push(format!("{name}={value}"));
        }
    }
    if value.is_empty() && !replaced {
        return Ok(());
    }
    if !value.is_empty() && !replaced {
        kept.push(format!("{name}={value}"));
    }
    if kept.is_empty() {
        kept.push("# VIKRAM secrets — one KEY=VALUE per line, never commit this file.".to_string());
    }
    let body = format!("{}\n", kept.join("\n"));
    atomic_write(env_file, body.as_bytes())
}

pub fn write_env(name: &str, value: &str) -> Result<PathBuf, String> {
    let trimmed_name = name.trim();
    validate_env_name(trimmed_name)?;
    if value.trim().contains(['\n', '\r']) {
        return Err("a secret cannot span lines".to_string());
    }
    if value.trim().is_empty() {
        let path = vikram_home().join(".env");
        write_env_at(&path, trimmed_name, "")?;
        return Ok(path);
    }
    write_secret(trimmed_name, value).map_err(|error| error.to_string())
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct McpServerItem {
    pub name: String,
    pub command: String,
    pub args: Vec<String>,
    pub env_keys: Vec<String>,
    pub enabled: bool,
    pub timeout_secs: Option<u64>,
}

impl McpServerItem {
    fn from_config(server: &McpServerConfig) -> Self {
        Self {
            name: server.name.clone(),
            command: server.command.clone(),
            args: server.args.clone(),
            env_keys: server.env.keys().cloned().collect(),
            enabled: server.enabled,
            timeout_secs: server.timeout_secs,
        }
    }
}

fn deserialize_double_option<'de, D>(deserializer: D) -> Result<Option<Option<u64>>, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(Some(Option::<u64>::deserialize(deserializer)?))
}

/// One MCP server upsert. `timeoutSecs` distinguishes absent (keep), `null`
/// (clear to default), and a number (set); `args`/`env`/`enabled` keep their
/// stored values on update when absent.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpServerInput {
    pub name: String,
    #[serde(default)]
    pub command: String,
    #[serde(default)]
    pub args: Option<Vec<String>>,
    #[serde(default)]
    pub env: Option<BTreeMap<String, String>>,
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    pub timeout_secs: Option<Option<u64>>,
}

fn load_mcp_at(path: &Path) -> Result<(Map<String, Value>, McpConfig), String> {
    let raw = read_json_object(path)?;
    let config: McpConfig = serde_json::from_value(Value::Object(raw.clone()))
        .map_err(|error| format!("cannot parse {}: {error}", path.display()))?;
    Ok((raw, config))
}

fn save_mcp_at(
    path: &Path,
    raw: &mut Map<String, Value>,
    servers: &[McpServerConfig],
) -> Result<(), String> {
    let servers_value = serde_json::to_value(servers)
        .map_err(|error| format!("cannot encode MCP servers: {error}"))?;
    raw.insert("servers".to_string(), servers_value);
    let body = serde_json::to_string_pretty(&Value::Object(raw.clone()))
        .map_err(|error| format!("cannot encode MCP config: {error}"))?;
    atomic_write(path, body.as_bytes())
}

pub fn mcp_list_at(path: &Path) -> Result<Vec<McpServerItem>, String> {
    let (_, config) = load_mcp_at(path)?;
    Ok(config
        .servers
        .iter()
        .map(McpServerItem::from_config)
        .collect())
}

pub fn mcp_save_at(path: &Path, input: &McpServerInput) -> Result<McpServerItem, String> {
    let name = input.name.trim().to_string();
    let command = input.command.trim().to_string();
    if name.is_empty() {
        return Err("MCP server name is required".to_string());
    }
    if command.is_empty() {
        return Err("MCP server command is required".to_string());
    }
    if let Some(Some(secs)) = input.timeout_secs
        && !(1..=3600).contains(&secs)
    {
        return Err("MCP timeout must be between 1 and 3600 seconds".to_string());
    }
    let (mut raw, config) = load_mcp_at(path)?;
    let mut servers = config.servers;
    let item = if let Some(server) = servers.iter_mut().find(|server| server.name == name) {
        server.command = command;
        if let Some(args) = &input.args {
            server.args = args.clone();
        }
        if let Some(env) = &input.env {
            server.env = env.clone();
        }
        if let Some(enabled) = input.enabled {
            server.enabled = enabled;
        }
        if let Some(timeout) = input.timeout_secs {
            server.timeout_secs = timeout;
        }
        McpServerItem::from_config(server)
    } else {
        let server = McpServerConfig {
            name,
            command,
            args: input.args.clone().unwrap_or_default(),
            env: input.env.clone().unwrap_or_default(),
            enabled: input.enabled.unwrap_or(true),
            timeout_secs: input.timeout_secs.flatten(),
        };
        let item = McpServerItem::from_config(&server);
        servers.push(server);
        item
    };
    save_mcp_at(path, &mut raw, &servers)?;
    Ok(item)
}

pub fn mcp_set_enabled_at(path: &Path, name: &str, enabled: bool) -> Result<McpServerItem, String> {
    let name = name.trim();
    let (mut raw, config) = load_mcp_at(path)?;
    let mut servers = config.servers;
    let Some(server) = servers.iter_mut().find(|server| server.name == name) else {
        return Err(format!("no MCP server named `{name}`"));
    };
    server.enabled = enabled;
    let item = McpServerItem::from_config(server);
    save_mcp_at(path, &mut raw, &servers)?;
    Ok(item)
}

pub fn mcp_remove_at(path: &Path, name: &str) -> Result<(), String> {
    let name = name.trim();
    let (mut raw, config) = load_mcp_at(path)?;
    let mut servers = config.servers;
    let Some(index) = servers.iter().position(|server| server.name == name) else {
        return Err(format!("no MCP server named `{name}`"));
    };
    servers.remove(index);
    save_mcp_at(path, &mut raw, &servers)
}

pub fn mcp_list() -> Result<Vec<McpServerItem>, String> {
    mcp_list_at(&mcp_config_path())
}

pub fn mcp_save(input: &McpServerInput) -> Result<McpServerItem, String> {
    mcp_save_at(&mcp_config_path(), input)
}

pub fn mcp_set_enabled(name: &str, enabled: bool) -> Result<McpServerItem, String> {
    mcp_set_enabled_at(&mcp_config_path(), name, enabled)
}

pub fn mcp_remove(name: &str) -> Result<(), String> {
    mcp_remove_at(&mcp_config_path(), name)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys(items: &[EnvItem]) -> Vec<&str> {
        items.iter().map(|item| item.name.as_str()).collect()
    }

    #[test]
    fn config_whitelist_merges_nested_and_removes_null() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        assert_eq!(get_config_at(&path).unwrap(), serde_json::json!({}));

        let err = update_config_at(&path, &serde_json::json!({"not_a_key": 1})).unwrap_err();
        assert!(err.contains("unknown config key"), "{err}");
        assert!(!path.exists());

        update_config_at(
            &path,
            &serde_json::json!({"theme": {"accent": "00ff00"}, "thinking": true}),
        )
        .unwrap();
        update_config_at(
            &path,
            &serde_json::json!({"theme": {"background": "000000"}, "thinking": false}),
        )
        .unwrap();
        let raw = get_config_at(&path).unwrap();
        assert_eq!(raw["theme"]["accent"], "00ff00");
        assert_eq!(raw["theme"]["background"], "000000");
        assert_eq!(raw["thinking"], false);

        let effective = effective_config_at(&path).unwrap();
        assert_eq!(effective["theme"]["accent"], "00ff00");
        assert_eq!(effective["theme"]["preset"], "vikram");

        update_config_at(&path, &serde_json::json!({"thinking": null})).unwrap();
        let raw = get_config_at(&path).unwrap();
        assert!(raw.get("thinking").is_none());
        assert_eq!(effective_config_at(&path).unwrap()["thinking"], false);
    }

    #[test]
    fn corrupt_config_is_an_error_and_is_not_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(&path, "{not json").unwrap();
        assert!(get_config_at(&path).is_err());
        assert!(update_config_at(&path, &serde_json::json!({"thinking": true})).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{not json");
    }

    #[test]
    fn invalid_config_values_are_rejected_without_writing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let err = update_config_at(&path, &serde_json::json!({"max_steps": "many"})).unwrap_err();
        assert!(err.contains("invalid config"), "{err}");
        assert!(!path.exists());
    }

    #[cfg(unix)]
    #[test]
    fn config_and_mcp_writes_are_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config.json");
        update_config_at(&config, &serde_json::json!({"thinking": true})).unwrap();
        let mode = std::fs::metadata(&config).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        let mcp = dir.path().join("mcp.json");
        mcp_save_at(
            &mcp,
            &McpServerInput {
                name: "fs".into(),
                command: "npx".into(),
                ..Default::default()
            },
        )
        .unwrap();
        let mode = std::fs::metadata(&mcp).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[test]
    fn env_listing_is_presence_only_and_sourced() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config.json");
        let env_file = dir.path().join(".env");
        std::fs::write(
            &config,
            r#"{"api_key_env": "CUSTOM_KEY", "connection": {"token_env": "LINK_KEY"}}"#,
        )
        .unwrap();
        std::fs::write(
            &env_file,
            "CUSTOM_KEY=sk-secret-value\nTELEGRAM_BOT_TOKEN=telegram-secret\n",
        )
        .unwrap();
        let lookup = |name: &str| match name {
            "CUSTOM_KEY" => Some("process-wins-secret".to_string()),
            "VIKRAM_LINK_TOKEN" => Some("link-secret".to_string()),
            _ => None,
        };
        let items = list_env_at(&config, &env_file, &lookup).unwrap();
        let names = keys(&items);
        let mut sorted = names.clone();
        sorted.sort();
        assert_eq!(names, sorted);

        let custom = items.iter().find(|item| item.name == "CUSTOM_KEY").unwrap();
        assert!(custom.present);
        assert_eq!(custom.source, "environment");
        assert!(custom.in_dotenv);

        let telegram = items
            .iter()
            .find(|item| item.name == "TELEGRAM_BOT_TOKEN")
            .unwrap();
        assert!(telegram.present);
        assert_eq!(telegram.source, "dotenv");
        assert!(telegram.in_dotenv);

        let link = items
            .iter()
            .find(|item| item.name == "VIKRAM_LINK_TOKEN")
            .unwrap();
        assert_eq!(link.source, "environment");
        assert!(!link.in_dotenv);

        let missing = items
            .iter()
            .find(|item| item.name == "DISCORD_BOT_TOKEN")
            .unwrap();
        assert!(!missing.present);
        assert_eq!(missing.source, "missing");

        assert!(
            items
                .iter()
                .any(|item| item.name == "VIKRAM_SEARCH_API_KEY")
        );
        assert!(items.iter().any(|item| item.name == "GATEWAY_WEBHOOK_BIND"));

        let json = serde_json::to_string(&items).unwrap();
        assert!(!json.contains("sk-secret"));
        assert!(!json.contains("process-wins"));
        assert!(!json.contains("telegram-secret"));
        assert!(!json.contains("link-secret"));
    }

    #[test]
    fn write_env_sets_replaces_and_clears_one_variable() {
        let dir = tempfile::tempdir().unwrap();
        let env_file = dir.path().join(".env");
        std::fs::write(&env_file, "# keep me\nOTHER=1\nFOO=old\n").unwrap();
        write_env_at(&env_file, "FOO", "new").unwrap();
        let body = std::fs::read_to_string(&env_file).unwrap();
        assert!(body.contains("# keep me"));
        assert!(body.contains("OTHER=1"));
        assert!(body.contains("FOO=new"));
        assert!(!body.contains("FOO=old"));
        write_env_at(&env_file, "BAR", "value").unwrap();
        assert!(
            std::fs::read_to_string(&env_file)
                .unwrap()
                .contains("BAR=value")
        );
        write_env_at(&env_file, "FOO", "").unwrap();
        let body = std::fs::read_to_string(&env_file).unwrap();
        assert!(!body.contains("FOO="));
        assert!(body.contains("BAR=value"));
        assert!(write_env_at(&env_file, "bad name", "x").is_err());
        assert!(write_env_at(&env_file, "OK", "a\nb").is_err());
        assert!(validate_env_name("1BAD").is_err());
    }

    #[test]
    fn mcp_upsert_update_toggle_remove_and_preserve_other_fields() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mcp.json");
        assert!(mcp_list_at(&path).unwrap().is_empty());
        std::fs::write(
            &path,
            r#"{"servers": [], "approved_tools": ["fs.read"], "auth_required": true, "auth_token": "tok"}"#,
        )
        .unwrap();

        let created = mcp_save_at(
            &path,
            &McpServerInput {
                name: "fs".into(),
                command: "npx".into(),
                args: Some(vec!["-y".into(), "server-fs".into()]),
                env: Some(BTreeMap::from([("TOKEN".into(), "hidden".into())])),
                enabled: Some(false),
                timeout_secs: Some(Some(45)),
            },
        )
        .unwrap();
        assert_eq!(created.env_keys, vec!["TOKEN"]);
        assert!(!created.enabled);
        assert_eq!(created.timeout_secs, Some(45));

        let items = mcp_list_at(&path).unwrap();
        assert_eq!(items.len(), 1);
        let json = serde_json::to_string(&items).unwrap();
        assert!(!json.contains("hidden"));

        let updated = mcp_save_at(
            &path,
            &McpServerInput {
                name: "fs".into(),
                command: "uvx".into(),
                args: None,
                env: None,
                enabled: None,
                timeout_secs: None,
            },
        )
        .unwrap();
        assert_eq!(updated.command, "uvx");
        assert_eq!(updated.args, vec!["-y", "server-fs"]);
        assert_eq!(updated.env_keys, vec!["TOKEN"]);
        assert!(!updated.enabled);
        assert_eq!(updated.timeout_secs, Some(45));

        let cleared = mcp_save_at(
            &path,
            &McpServerInput {
                name: "fs".into(),
                command: "uvx".into(),
                timeout_secs: Some(None),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(cleared.timeout_secs, None);
        assert!(!cleared.enabled);

        let bad_timeout = mcp_save_at(
            &path,
            &McpServerInput {
                name: "fs".into(),
                command: "uvx".into(),
                timeout_secs: Some(Some(0)),
                ..Default::default()
            },
        )
        .unwrap_err();
        assert!(bad_timeout.contains("between 1 and 3600"), "{bad_timeout}");
        assert!(
            mcp_save_at(
                &path,
                &McpServerInput {
                    name: " ".into(),
                    command: "uvx".into(),
                    ..Default::default()
                }
            )
            .is_err()
        );
        assert!(
            mcp_save_at(
                &path,
                &McpServerInput {
                    name: "empty".into(),
                    command: " ".into(),
                    ..Default::default()
                }
            )
            .is_err()
        );

        assert!(mcp_set_enabled_at(&path, "fs", true).unwrap().enabled);
        assert!(mcp_set_enabled_at(&path, "missing", true).is_err());
        assert!(mcp_remove_at(&path, "missing").is_err());

        let raw: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(raw["approved_tools"], serde_json::json!(["fs.read"]));
        assert_eq!(raw["auth_required"], true);
        assert_eq!(raw["auth_token"], "tok");

        mcp_remove_at(&path, "fs").unwrap();
        assert!(mcp_list_at(&path).unwrap().is_empty());
        let raw: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(raw["approved_tools"], serde_json::json!(["fs.read"]));
    }

    #[test]
    fn mcp_corrupt_file_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mcp.json");
        std::fs::write(&path, "oops").unwrap();
        assert!(mcp_list_at(&path).is_err());
        assert!(mcp_set_enabled_at(&path, "fs", false).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "oops");
    }

    #[test]
    fn mcp_timeout_input_distinguishes_absent_null_and_number() {
        let absent: McpServerInput =
            serde_json::from_value(serde_json::json!({"name": "a", "command": "b"})).unwrap();
        assert_eq!(absent.timeout_secs, None);
        let null: McpServerInput = serde_json::from_value(
            serde_json::json!({"name": "a", "command": "b", "timeoutSecs": null}),
        )
        .unwrap();
        assert_eq!(null.timeout_secs, Some(None));
        let number: McpServerInput = serde_json::from_value(
            serde_json::json!({"name": "a", "command": "b", "timeoutSecs": 30}),
        )
        .unwrap();
        assert_eq!(number.timeout_secs, Some(Some(30)));
    }
}
