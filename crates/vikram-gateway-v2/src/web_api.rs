//! `$VIKRAM_HOME`-backed Config, Env, MCP, Skills, Plugins, Gateways, and Tuple-Space APIs
//! for `vikram web` full parity with `vikram-desktop`.

use serde_json::{Map, Value, json};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use vikram_kernel::{BlackboardTuple, KernelStore, now_ms};

pub fn vikram_home_dir() -> PathBuf {
    if let Some(v) = std::env::var_os("VIKRAM_HOME")
        && !v.is_empty()
    {
        return PathBuf::from(v);
    }
    if let Some(home) = std::env::var_os("HOME") {
        return PathBuf::from(home).join(".vikram");
    }
    PathBuf::from(".vikram")
}

fn read_json_object(path: &Path) -> Map<String, Value> {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return Map::new();
    };
    serde_json::from_str::<Value>(&raw)
        .ok()
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}

fn write_json_private(path: &Path, value: &Value) -> std::result::Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let body = serde_json::to_string_pretty(value).map_err(|e| e.to_string())?;
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, format!("{body}\n")).map_err(|e| e.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
    }
    std::fs::rename(&tmp, path).map_err(|e| e.to_string())
}

fn merge_json(dst: &mut Map<String, Value>, patch: &Map<String, Value>) {
    for (k, v) in patch {
        match (dst.get_mut(k), v) {
            (Some(Value::Object(d_obj)), Value::Object(p_obj)) => {
                merge_json(d_obj, p_obj);
            }
            _ => {
                dst.insert(k.clone(), v.clone());
            }
        }
    }
}

pub fn config_get_value() -> Value {
    let path = vikram_home_dir().join("config.json");
    Value::Object(read_json_object(&path))
}

/// Canonicalizes a `permissions` config value using the shared 7-posture parser.
pub fn canonical_permission(value: &Value) -> std::result::Result<String, String> {
    let raw = value
        .as_str()
        .ok_or_else(|| "`permissions` must be a string".to_owned())?;
    vikram_loop::PermissionPosture::parse(raw)
        .map(|posture| posture.as_str().to_owned())
        .ok_or_else(|| {
            format!(
                "unknown permission posture `{raw}`; expected one of ask|accept edit|plan|auto|unattended|bypass|allow list"
            )
        })
}

/// Config blocks whose named entries `config_update_with_unset` may remove. Mirrors
/// Hermes' `UNSETTABLE_CONFIG_BLOCKS`: everything else is a setting cleared by value.
const UNSETTABLE_CONFIG_BLOCKS: &[&[&str]] = &[&["personalities"], &["agent", "personalities"]];

/// Status advertisement for the blocks above, matching Hermes' `config_unset`.
pub fn config_unset_blocks() -> Vec<String> {
    UNSETTABLE_CONFIG_BLOCKS
        .iter()
        .map(|block| block.join("."))
        .collect()
}

fn validate_config_unset_paths(paths: &[Vec<String>]) -> std::result::Result<(), String> {
    for path in paths {
        let Some((last, parents)) = path.split_last() else {
            return Err(format!(
                "cannot unset (empty path): only an entry of {}",
                config_unset_blocks().join(", ")
            ));
        };
        let allowed = UNSETTABLE_CONFIG_BLOCKS.iter().any(|block| {
            block.len() == parents.len() && block.iter().zip(parents).all(|(a, b)| *a == b)
        });
        if !allowed || last.trim().is_empty() {
            return Err(format!(
                "cannot unset {}: only an entry of {}",
                path.join("."),
                config_unset_blocks().join(", ")
            ));
        }
    }
    Ok(())
}

/// Parses the request's `unset` field: each entry is a key path such as
/// `["personalities", "poet"]`, restricted to [`UNSETTABLE_CONFIG_BLOCKS`].
pub fn validate_config_unset(
    value: Option<&Value>,
) -> std::result::Result<Vec<Vec<String>>, String> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    let Some(items) = value.as_array() else {
        return Err("`unset` must be an array of key paths".to_owned());
    };
    let mut paths = Vec::with_capacity(items.len());
    for item in items {
        let Some(segments) = item.as_array() else {
            return Err("each `unset` entry must be an array of key segments".to_owned());
        };
        let mut path = Vec::with_capacity(segments.len());
        for segment in segments {
            let Some(segment) = segment.as_str() else {
                return Err("each `unset` segment must be a string".to_owned());
            };
            path.push(segment.to_owned());
        }
        paths.push(path);
    }
    validate_config_unset_paths(&paths)?;
    Ok(paths)
}

fn remove_config_path(doc: &mut Map<String, Value>, path: &[String]) {
    let Some((last, parents)) = path.split_last() else {
        return;
    };
    let mut node = doc;
    for segment in parents {
        match node.get_mut(segment) {
            Some(Value::Object(child)) => node = child,
            _ => return,
        }
    }
    node.remove(last);
}

pub fn config_update_patch(patch: &Value) -> std::result::Result<Value, String> {
    config_update_with_unset(patch, &[])
}

/// Applies a deep-merge config patch, first removing any `unset` entry paths
/// from the existing document (so a removed personality is not kept by the
/// merge). Only entries of [`UNSETTABLE_CONFIG_BLOCKS`] may be unset.
pub fn config_update_with_unset(
    patch: &Value,
    unset: &[Vec<String>],
) -> std::result::Result<Value, String> {
    validate_config_unset_paths(unset)?;
    let Some(patch_obj) = patch.as_object() else {
        return Err("config patch must be a JSON object".to_owned());
    };
    let mut normalized = patch_obj.clone();
    if let Some(value) = normalized.remove("permissions") {
        match value {
            Value::String(_) => {
                let canonical = canonical_permission(&value)?;
                normalized
                    .entry("permission_posture".to_owned())
                    .or_insert_with(|| Value::String(canonical));
            }
            Value::Array(_) => {
                normalized.insert("permissions".to_owned(), value);
            }
            other => {
                return Err(format!(
                    "`permissions` must be an array of permission rules or a posture string, \
                     found {other}"
                ));
            }
        }
    }
    if let Some(value) = normalized.get("permission_posture").cloned() {
        let raw = value
            .as_str()
            .ok_or_else(|| "`permission_posture` must be a string".to_owned())?;
        let canonical = canonical_permission(&Value::String(raw.to_owned()))?;
        normalized.insert("permission_posture".to_owned(), Value::String(canonical));
    }
    vikram_runtime::config_schema::validate_known_fields(&normalized)?;
    let path = vikram_home_dir().join("config.json");
    let mut current = read_json_object(&path);
    for keys in unset {
        remove_config_path(&mut current, keys);
    }
    merge_json(&mut current, &normalized);
    if normalized.contains_key("permission_posture")
        && current.get("permissions").is_some_and(Value::is_string)
    {
        current.remove("permissions");
    }
    let out = Value::Object(current);
    write_json_private(&path, &out)?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::{
        canonical_permission, config_unset_blocks, config_update_with_unset, mcp_config_list,
        mcp_config_remove, mcp_config_save, mcp_config_set_enabled, validate_config_unset,
    };
    use serde_json::json;
    use std::ffi::OsString;
    use std::path::Path;

    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    struct HomeGuard {
        previous: Option<OsString>,
    }

    impl HomeGuard {
        fn new(home: &Path) -> Self {
            let previous = std::env::var_os("VIKRAM_HOME");
            unsafe { std::env::set_var("VIKRAM_HOME", home) };
            Self { previous }
        }
    }

    impl Drop for HomeGuard {
        fn drop(&mut self) {
            match self.previous.take() {
                Some(value) => unsafe { std::env::set_var("VIKRAM_HOME", value) },
                None => unsafe { std::env::remove_var("VIKRAM_HOME") },
            }
        }
    }

    fn read_home_mcp(home: &Path) -> serde_json::Value {
        let raw = std::fs::read_to_string(home.join("mcp.json")).unwrap();
        serde_json::from_str(&raw).unwrap()
    }

    #[test]
    fn canonical_permission_accepts_aliases_and_rejects_unknown() {
        assert_eq!(
            canonical_permission(&json!("Accept-Edit")).unwrap(),
            "accept edit"
        );
        assert_eq!(
            canonical_permission(&json!("allow_list")).unwrap(),
            "allow list"
        );
        assert_eq!(canonical_permission(&json!("yolo")).unwrap(), "bypass");
        assert!(canonical_permission(&json!("auto safe")).is_err());
        assert!(canonical_permission(&json!("bogus")).is_err());
        assert!(canonical_permission(&json!(1)).is_err());
    }

    #[test]
    fn config_update_migrates_legacy_posture_and_keeps_rule_arrays_separate() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|err| err.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let _guard = HomeGuard::new(dir.path());

        let updated = config_update_with_unset(&json!({ "permissions": "Plan" }), &[]).unwrap();
        assert_eq!(updated["permission_posture"], json!("plan"));
        assert!(updated.get("permissions").is_none());

        let rules = json!([{ "action": "bash", "resource": "rm *", "effect": "deny" }]);
        let updated =
            config_update_with_unset(&json!({ "permissions": rules.clone() }), &[]).unwrap();
        assert_eq!(updated["permissions"], rules);
        assert_eq!(updated["permission_posture"], json!("plan"));

        let bad_rules =
            json!({ "permissions": [{ "action": "bash", "resource": "*", "effect": "maybe" }] });
        let err = config_update_with_unset(&bad_rules, &[]).unwrap_err();
        assert!(err.contains("permissions[0].effect"), "{err}");

        let legacy_doc = std::fs::read_to_string(dir.path().join("config.json")).unwrap();
        assert!(legacy_doc.contains("\"permission_posture\""));
        assert!(legacy_doc.contains("\"permissions\""));
    }

    #[test]
    fn mcp_config_list_preserves_legacy_and_additive_fields() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|err| err.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let _guard = HomeGuard::new(dir.path());
        let doc = json!({
            "mcpServers": {
                "legacy": {
                    "command": "node",
                    "args": ["server.js"],
                    "env": { "TOKEN": "x" },
                    "codemode": false,
                    "pool": true,
                    "enabled": true
                },
                "arraycmd": {
                    "command": ["bun", "run", "server.ts"],
                    "args": ["--stdio"],
                    "disabled": true,
                    "timeout": { "startup": 5000 },
                    "protocol": "legacy"
                },
                "remote": {
                    "url": "https://example.test/mcp",
                    "headers": { "Authorization": "Bearer t" },
                    "enabled": false
                }
            }
        });
        std::fs::write(
            dir.path().join("mcp.json"),
            serde_json::to_string_pretty(&doc).unwrap(),
        )
        .unwrap();
        let items = mcp_config_list();
        assert_eq!(items.len(), 3);
        let legacy = items.iter().find(|item| item["name"] == "legacy").unwrap();
        assert_eq!(legacy["command"], "node");
        assert_eq!(legacy["args"], json!(["server.js"]));
        assert_eq!(legacy["env"], json!({ "TOKEN": "x" }));
        assert_eq!(legacy["codemode"], false);
        assert_eq!(legacy["pool"], true);
        assert_eq!(legacy["enabled"], true);
        let arraycmd = items
            .iter()
            .find(|item| item["name"] == "arraycmd")
            .unwrap();
        assert_eq!(arraycmd["command"], "bun");
        assert_eq!(arraycmd["args"], json!(["run", "server.ts", "--stdio"]));
        assert_eq!(arraycmd["enabled"], false);
        assert_eq!(arraycmd["timeout"], json!({ "startup": 5000 }));
        assert_eq!(arraycmd["protocol"], "legacy");
        assert!(arraycmd.get("codemode").is_none());
        assert!(arraycmd.get("pool").is_none());
        let remote = items.iter().find(|item| item["name"] == "remote").unwrap();
        assert_eq!(remote["command"], "");
        assert_eq!(remote["url"], "https://example.test/mcp");
        assert_eq!(remote["headers"], json!({ "Authorization": "Bearer t" }));
        assert_eq!(remote["enabled"], false);
    }

    #[test]
    fn mcp_config_save_handles_local_remote_and_validation() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|err| err.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let _guard = HomeGuard::new(dir.path());

        let saved_remote = mcp_config_save(&json!({
            "name": "remote",
            "url": " https://example.test/mcp ",
            "headers": { "Authorization": "Bearer t" },
            "timeout": { "startup": 1000, "execution": 2000, "ignored": 9 },
            "protocol": "auto",
            "codemode": false,
            "pool": true,
            "enabled": true
        }))
        .unwrap();
        assert_eq!(saved_remote["url"], "https://example.test/mcp");
        assert_eq!(saved_remote["codemode"], false);
        assert_eq!(saved_remote["pool"], true);
        assert_eq!(saved_remote["enabled"], true);

        let saved_local = mcp_config_save(&json!({
            "name": "local",
            "command": ["bun", "run", "server.ts"],
            "args": ["--stdio"],
            "environment": { "A": "1" },
            "env": { "B": "2" },
            "cwd": "sub",
            "timeout": 3000,
            "disabled": true
        }))
        .unwrap();
        assert_eq!(saved_local["command"], "bun");
        assert_eq!(saved_local["args"], json!(["run", "server.ts", "--stdio"]));
        assert_eq!(saved_local["env"], json!({ "A": "1", "B": "2" }));
        assert_eq!(saved_local["cwd"], "sub");
        assert_eq!(saved_local["timeout"], 3000);
        assert_eq!(saved_local["enabled"], false);

        let doc = read_home_mcp(dir.path());
        let local_entry = &doc["mcpServers"]["local"];
        assert_eq!(local_entry["command"], "bun");
        assert!(local_entry.get("disabled").is_none());
        assert!(local_entry.get("codemode").is_none());
        assert!(local_entry.get("pool").is_none());
        assert_eq!(local_entry["enabled"], false);
        let remote_entry = &doc["mcpServers"]["remote"];
        assert_eq!(
            remote_entry["timeout"],
            json!({ "startup": 1000, "execution": 2000 })
        );
        assert_eq!(remote_entry["codemode"], false);
        assert_eq!(remote_entry["pool"], true);
        assert!(remote_entry.get("command").is_none());
        assert!(remote_entry.get("env").is_none());

        mcp_config_set_enabled("local", true).unwrap();
        let doc = read_home_mcp(dir.path());
        assert_eq!(doc["mcpServers"]["local"]["enabled"], true);
        assert!(doc["mcpServers"]["local"].get("disabled").is_none());

        let invalid = [
            json!({ "name": "x" }),
            json!({ "name": "x", "command": "node", "url": "https://e.test/mcp" }),
            json!({ "name": "x", "command": "" }),
            json!({ "name": "x", "command": 1 }),
            json!({ "name": "x", "command": ["node", 1] }),
            json!({ "name": "x", "command": "node", "args": [1] }),
            json!({ "name": "x", "command": "node", "headers": { "A": "b" } }),
            json!({ "name": "x", "url": "https://e.test/mcp", "env": { "A": "b" } }),
            json!({ "name": "x", "url": "https://e.test/mcp", "args": ["a"] }),
            json!({ "name": "x", "url": "https://e.test/mcp", "cwd": "a" }),
            json!({ "name": "x", "command": "node", "timeout": 0 }),
            json!({ "name": "x", "command": "node", "timeout": { "other": 1 } }),
            json!({ "name": "x", "command": "node", "timeout": { "startup": 0 } }),
            json!({ "name": "x", "command": "node", "protocol": "future" }),
            json!({ "name": "x", "command": "node", "codemode": "no" }),
            json!({ "name": "x", "command": "node", "pool": 1 }),
            json!({ "name": "x", "command": "node", "enabled": "yes" }),
            json!({ "name": "x", "command": "node", "disabled": "no" }),
            json!({ "name": "x", "command": "node", "env": { "A": 1 } }),
        ];
        for input in invalid {
            assert!(
                mcp_config_save(&input).is_err(),
                "expected rejection for {input}"
            );
        }
        assert!(
            mcp_config_save(&json!({ "name": "empty-timeout", "command": "node", "timeout": {} }))
                .is_ok()
        );
        assert!(
            mcp_config_save(&json!({
                "name": "remote-empty-env",
                "url": "https://e.test/mcp",
                "env": {},
                "args": [],
                "disabled": true
            }))
            .is_ok()
        );
        let doc = read_home_mcp(dir.path());
        assert_eq!(doc["mcpServers"]["remote-empty-env"]["enabled"], false);
    }

    #[test]
    fn mcp_config_remove_deletes_entry() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|err| err.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let _guard = HomeGuard::new(dir.path());
        mcp_config_save(&json!({ "name": "keep", "command": "node" })).unwrap();
        mcp_config_save(&json!({ "name": "drop", "command": "node" })).unwrap();
        mcp_config_remove("drop").unwrap();
        let doc = read_home_mcp(dir.path());
        assert!(doc["mcpServers"].get("keep").is_some());
        assert!(doc["mcpServers"].get("drop").is_none());
    }

    #[test]
    fn config_update_unset_removes_personality_before_merge() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|err| err.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let _guard = HomeGuard::new(dir.path());
        let path = dir.path().join("config.json");
        std::fs::write(
            &path,
            r#"{"display":{"personality":"poet"},"personalities":{"poet":{"system_prompt":"rhyme"},"bard":"sing"},"model":"keep"}"#,
        )
        .unwrap();

        let unset = validate_config_unset(Some(&json!([["personalities", "poet"]]))).unwrap();
        let out = config_update_with_unset(
            &json!({ "display": { "personality": "" }, "personalities": { "bard": "sing" } }),
            &unset,
        )
        .unwrap();
        assert_eq!(out["display"]["personality"], "");
        assert!(out["personalities"].get("poet").is_none());
        assert_eq!(out["personalities"]["bard"], "sing");
        assert_eq!(out["model"], "keep");
        let on_disk: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert!(on_disk["personalities"].get("poet").is_none());
        assert_eq!(on_disk["model"], "keep");

        // Removal happens before merge, so the same save may recreate the entry.
        let recreated = config_update_with_unset(
            &json!({ "personalities": { "poet": { "system_prompt": "new" } } }),
            &unset,
        )
        .unwrap();
        assert_eq!(recreated["personalities"]["poet"]["system_prompt"], "new");
    }

    #[test]
    fn config_update_unset_rejects_settings_and_whole_sections() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|err| err.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let _guard = HomeGuard::new(dir.path());
        for bad in [
            json!("personalities"),
            json!([["model"]]),
            json!([["personalities"]]),
            json!([["personalities", ""]]),
            json!([["display", "personality"]]),
            json!([["personalities", 7]]),
        ] {
            assert!(
                validate_config_unset(Some(&bad)).is_err(),
                "should reject {bad}"
            );
        }
        assert_eq!(
            config_unset_blocks(),
            vec!["personalities", "agent.personalities"]
        );
        let out = config_update_with_unset(
            &json!({ "display": { "personality": "" } }),
            &[vec!["agent".into(), "personalities".into(), "poet".into()]],
        )
        .unwrap();
        assert_eq!(out["display"]["personality"], "");
    }
}

fn push_unique_model(out: &mut Vec<String>, raw: &str) {
    let trimmed = raw.trim();
    if !trimmed.is_empty() && !out.iter().any(|x| x == trimmed) {
        out.push(trimmed.to_owned());
    }
}

pub fn models_list() -> Vec<String> {
    let cfg = config_get_value();
    let mut out = Vec::new();
    if let Some(m) = cfg.get("model").and_then(Value::as_str) {
        push_unique_model(&mut out, m);
    }
    if let Some(providers) = cfg.get("providers").and_then(Value::as_array) {
        for entry in providers {
            if let Some(m) = entry.get("model").and_then(Value::as_str) {
                push_unique_model(&mut out, m);
            }
            if let Some(arr) = entry.get("models").and_then(Value::as_array) {
                for item in arr {
                    if let Some(m) = item.as_str() {
                        push_unique_model(&mut out, m);
                    }
                }
            }
        }
    }
    if out.is_empty() {
        for default_m in [
            "default",
            "claude-sonnet-4-5",
            "claude-opus-4-5",
            "gpt-5",
            "gpt-4.1",
            "gemini-2.5-pro",
            "gemini-2.5-flash",
        ] {
            push_unique_model(&mut out, default_m);
        }
    }
    out
}

pub fn env_list_keys() -> Vec<Value> {
    let path = vikram_home_dir().join(".env");
    let Ok(raw) = std::fs::read_to_string(&path) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let cleaned = trimmed.strip_prefix("export ").unwrap_or(trimmed);
        if let Some((k, v)) = cleaned.split_once('=') {
            let name = k.trim();
            if !name.is_empty() {
                out.push(json!({
                    "name": name,
                    "present": !v.trim().is_empty(),
                    "source": ".env",
                }));
            }
        }
    }
    out
}

pub fn env_set_key(name: &str, value: &str) -> std::result::Result<(), String> {
    let clean = name.trim();
    if clean.is_empty() || clean.contains('=') || clean.contains('\n') {
        return Err("invalid env variable name".to_owned());
    }
    let path = vikram_home_dir().join(".env");
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let existing = std::fs::read_to_string(&path).unwrap_or_default();
    let mut lines: Vec<String> = Vec::new();
    let mut replaced = false;
    for line in existing.lines() {
        let trimmed = line.trim();
        let cleaned = trimmed.strip_prefix("export ").unwrap_or(trimmed);
        if let Some((k, _)) = cleaned.split_once('=')
            && k.trim() == clean
        {
            if !value.is_empty() {
                lines.push(format!("{clean}={value}"));
            }
            replaced = true;
            continue;
        }
        lines.push(line.to_owned());
    }
    if !replaced && !value.is_empty() {
        lines.push(format!("{clean}={value}"));
    }
    let body = if lines.is_empty() {
        String::new()
    } else {
        format!("{}\n", lines.join("\n"))
    };
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, body).map_err(|e| e.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
    }
    std::fs::rename(&tmp, &path).map_err(|e| e.to_string())
}

fn mcp_entry_command_and_args(obj: &Map<String, Value>) -> (String, Vec<Value>) {
    let args = obj
        .get("args")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    match obj.get("command") {
        Some(Value::String(command)) => (command.clone(), args),
        Some(Value::Array(parts)) => {
            let mut parts = parts.clone();
            let command = if parts.is_empty() {
                String::new()
            } else {
                parts.remove(0).as_str().unwrap_or_default().to_owned()
            };
            parts.extend(args);
            (command, parts)
        }
        _ => (String::new(), args),
    }
}

fn mcp_config_entry_value(name: &str, cfg: &Value) -> Value {
    let obj = cfg.as_object();
    let (command, args) = obj
        .map(mcp_entry_command_and_args)
        .unwrap_or_else(|| (String::new(), Vec::new()));
    let disabled = obj
        .and_then(|o| o.get("disabled"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let enabled_flag = obj
        .and_then(|o| o.get("enabled"))
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let enabled = !disabled && enabled_flag;
    let mut out = Map::new();
    out.insert("name".to_owned(), Value::String(name.to_owned()));
    out.insert("command".to_owned(), Value::String(command));
    out.insert("args".to_owned(), Value::Array(args));
    out.insert("enabled".to_owned(), Value::Bool(enabled));
    if let Some(obj) = obj {
        if let Some(url) = obj.get("url") {
            out.insert("url".to_owned(), url.clone());
        }
        if let Some(env) = obj.get("env").or_else(|| obj.get("environment")) {
            out.insert("env".to_owned(), env.clone());
        }
        if let Some(headers) = obj.get("headers") {
            out.insert("headers".to_owned(), headers.clone());
        }
        if let Some(cwd) = obj.get("cwd") {
            out.insert("cwd".to_owned(), cwd.clone());
        }
        if let Some(timeout) = obj.get("timeout") {
            out.insert("timeout".to_owned(), timeout.clone());
        }
        if let Some(protocol) = obj.get("protocol") {
            out.insert("protocol".to_owned(), protocol.clone());
        }
        if let Some(codemode) = obj.get("codemode") {
            out.insert("codemode".to_owned(), codemode.clone());
        }
        if let Some(pool) = obj.get("pool") {
            out.insert("pool".to_owned(), pool.clone());
        }
    }
    Value::Object(out)
}

pub fn mcp_config_list() -> Vec<Value> {
    let path = vikram_home_dir().join("mcp.json");
    let raw = read_json_object(&path);
    let Some(servers) = raw.get("mcpServers").and_then(Value::as_object) else {
        return Vec::new();
    };
    servers
        .iter()
        .map(|(name, cfg)| mcp_config_entry_value(name, cfg))
        .collect()
}

fn mcp_input_string_map(
    input: &Map<String, Value>,
    keys: &[&str],
) -> std::result::Result<Map<String, Value>, String> {
    let mut out = Map::new();
    for key in keys {
        let Some(value) = input.get(*key) else {
            continue;
        };
        let map = value
            .as_object()
            .ok_or_else(|| format!("`{key}` must be an object of string values"))?;
        for (k, v) in map {
            if !v.is_string() {
                return Err(format!("`{key}` must be an object of string values"));
            }
            out.insert(k.clone(), v.clone());
        }
    }
    Ok(out)
}

fn validate_mcp_timeout(value: &Value) -> std::result::Result<Value, String> {
    if let Some(ms) = value.as_u64() {
        if ms == 0 {
            return Err("`timeout` must be a positive number of milliseconds".to_owned());
        }
        return Ok(json!(ms));
    }
    let Some(obj) = value.as_object() else {
        return Err(
            "`timeout` must be a positive number or an object with startup/catalog/execution"
                .to_owned(),
        );
    };
    if obj.is_empty() {
        return Ok(json!({}));
    }
    let mut normalized = Map::new();
    let mut recognized = false;
    for key in ["startup", "catalog", "execution"] {
        let Some(raw) = obj.get(key) else {
            continue;
        };
        recognized = true;
        let ms = raw
            .as_u64()
            .filter(|ms| *ms > 0)
            .ok_or_else(|| format!("`timeout.{key}` must be a positive number of milliseconds"))?;
        normalized.insert(key.to_owned(), json!(ms));
    }
    if !recognized {
        return Err(
            "`timeout` object must contain at least one of startup, catalog, or execution"
                .to_owned(),
        );
    }
    Ok(Value::Object(normalized))
}

pub fn mcp_config_save(input: &Value) -> std::result::Result<Value, String> {
    let Some(input_obj) = input.as_object() else {
        return Err("MCP server config must be a JSON object".to_owned());
    };
    let name = input
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    if name.is_empty() {
        return Err("MCP server name is required".to_owned());
    }
    let mut args: Vec<Value> = match input_obj.get("args") {
        None => Vec::new(),
        Some(Value::Array(values)) => {
            for value in values {
                if !value.is_string() {
                    return Err("`args` must be an array of strings".to_owned());
                }
            }
            values.clone()
        }
        Some(_) => return Err("`args` must be an array of strings".to_owned()),
    };
    let command = match input_obj.get("command") {
        None => None,
        Some(Value::String(raw)) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_owned())
            }
        }
        Some(Value::Array(parts)) => {
            let mut strings = Vec::with_capacity(parts.len());
            for part in parts {
                let Some(s) = part.as_str() else {
                    return Err("`command` must be a string or an array of strings".to_owned());
                };
                strings.push(s.trim().to_owned());
            }
            if strings.is_empty() || strings[0].is_empty() {
                return Err("`command` must not be empty".to_owned());
            }
            let first = strings.remove(0);
            let existing = std::mem::take(&mut args);
            args = strings
                .into_iter()
                .map(Value::String)
                .chain(existing)
                .collect();
            Some(first)
        }
        Some(_) => return Err("`command` must be a string or an array of strings".to_owned()),
    };
    let url = match input_obj.get("url") {
        None => None,
        Some(Value::String(raw)) => {
            let trimmed = raw.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        }
        Some(_) => return Err("`url` must be a string".to_owned()),
    };
    if command.is_some() && url.is_some() {
        return Err("specify either `command` or `url`, not both".to_owned());
    }
    if command.is_none() && url.is_none() {
        return Err("specify either `command` or `url`".to_owned());
    }
    let env = mcp_input_string_map(input_obj, &["environment", "env"])?;
    let headers = mcp_input_string_map(input_obj, &["headers"])?;
    let cwd = match input_obj.get("cwd") {
        None => None,
        Some(Value::String(raw)) => {
            let trimmed = raw.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        }
        Some(_) => return Err("`cwd` must be a string".to_owned()),
    };
    let enabled_flag = match input_obj.get("enabled") {
        None => true,
        Some(Value::Bool(b)) => *b,
        Some(_) => return Err("`enabled` must be a boolean".to_owned()),
    };
    let disabled_flag = match input_obj.get("disabled") {
        None => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => return Err("`disabled` must be a boolean".to_owned()),
    };
    let enabled = enabled_flag && !disabled_flag;
    let timeout = match input_obj.get("timeout") {
        None => None,
        Some(value) => Some(validate_mcp_timeout(value)?),
    };
    let protocol = match input_obj.get("protocol") {
        None => None,
        Some(Value::String(raw)) => {
            let trimmed = raw.trim();
            if !matches!(trimmed, "auto" | "legacy" | "2026-07-28") {
                return Err(format!(
                    "invalid `protocol` `{trimmed}`: expected auto, legacy, or 2026-07-28"
                ));
            }
            Some(trimmed.to_owned())
        }
        Some(_) => return Err("`protocol` must be a string".to_owned()),
    };
    let codemode = match input_obj.get("codemode") {
        None => None,
        Some(Value::Bool(b)) => Some(*b),
        Some(_) => return Err("`codemode` must be a boolean".to_owned()),
    };
    let pool = match input_obj.get("pool") {
        None => None,
        Some(Value::Bool(b)) => Some(*b),
        Some(_) => return Err("`pool` must be a boolean".to_owned()),
    };

    let is_remote = url.is_some();
    if is_remote {
        if !args.is_empty() {
            return Err("`args` is not valid for a remote MCP server".to_owned());
        }
        if !env.is_empty() {
            return Err("`env` is not valid for a remote MCP server".to_owned());
        }
        if cwd.is_some() {
            return Err("`cwd` is not valid for a remote MCP server".to_owned());
        }
    } else if !headers.is_empty() {
        return Err("`headers` is not valid for a local MCP server".to_owned());
    }

    let mut entry = Map::new();
    if is_remote {
        entry.insert("url".to_owned(), Value::String(url.expect("remote url")));
        if !headers.is_empty() {
            entry.insert("headers".to_owned(), Value::Object(headers));
        }
    } else {
        entry.insert(
            "command".to_owned(),
            Value::String(command.expect("local command")),
        );
        entry.insert("args".to_owned(), Value::Array(args));
        if !env.is_empty() {
            entry.insert("env".to_owned(), Value::Object(env));
        }
        if let Some(cwd) = cwd {
            entry.insert("cwd".to_owned(), Value::String(cwd));
        }
    }
    if let Some(timeout) = timeout {
        entry.insert("timeout".to_owned(), timeout);
    }
    if let Some(protocol) = protocol {
        entry.insert("protocol".to_owned(), Value::String(protocol));
    }
    if let Some(codemode) = codemode {
        entry.insert("codemode".to_owned(), Value::Bool(codemode));
    }
    if let Some(pool) = pool {
        entry.insert("pool".to_owned(), Value::Bool(pool));
    }
    entry.insert("enabled".to_owned(), Value::Bool(enabled));

    let path = vikram_home_dir().join("mcp.json");
    let mut raw = read_json_object(&path);
    let servers = raw
        .entry("mcpServers")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .ok_or_else(|| "invalid mcpServers object".to_owned())?;
    let entry = Value::Object(entry);
    servers.insert(name.clone(), entry.clone());
    write_json_private(&path, &Value::Object(raw))?;
    Ok(mcp_config_entry_value(&name, &entry))
}

pub fn mcp_config_set_enabled(name: &str, enabled: bool) -> std::result::Result<(), String> {
    let path = vikram_home_dir().join("mcp.json");
    let mut raw = read_json_object(&path);
    if let Some(servers) = raw.get_mut("mcpServers").and_then(Value::as_object_mut)
        && let Some(entry) = servers.get_mut(name.trim()).and_then(Value::as_object_mut)
    {
        entry.insert("enabled".to_owned(), Value::Bool(enabled));
        entry.remove("disabled");
        write_json_private(&path, &Value::Object(raw))?;
    }
    Ok(())
}

pub fn mcp_config_remove(name: &str) -> std::result::Result<(), String> {
    let path = vikram_home_dir().join("mcp.json");
    let mut raw = read_json_object(&path);
    if let Some(servers) = raw.get_mut("mcpServers").and_then(Value::as_object_mut) {
        servers.remove(name.trim());
        write_json_private(&path, &Value::Object(raw))?;
    }
    Ok(())
}

fn skills_dir() -> PathBuf {
    vikram_home_dir().join("skills")
}

fn safe_name(name: &str) -> std::result::Result<String, String> {
    let clean = name.trim();
    if clean.is_empty() || clean.contains('/') || clean.contains('\\') || clean.contains("..") {
        return Err("invalid name".to_owned());
    }
    Ok(clean.to_owned())
}

pub fn disk_skills_list() -> Vec<Value> {
    let dir = skills_dir();
    let cfg = config_get_value();
    let disabled: Vec<String> = cfg
        .get("disabled_skills")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    if let Ok(rd) = std::fs::read_dir(&dir) {
        for entry in rd.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            let md_path = path.join("SKILL.md");
            let content = std::fs::read_to_string(&md_path).unwrap_or_default();
            let desc = content
                .lines()
                .find(|l| !l.trim().is_empty() && !l.trim().starts_with('#'))
                .unwrap_or("")
                .trim()
                .to_owned();
            seen.insert(name.clone());
            out.push(json!({
                "name": name,
                "desc": desc,
                "enabled": !disabled.iter().any(|d| d == &name),
                "source": "local",
                "path": md_path.to_string_lossy(),
            }));
        }
    }
    for skill in vikram_skills::builtin::catalog() {
        if seen.contains(skill.name) {
            continue;
        }
        let desc = skill_description(skill.content);
        out.push(json!({
            "name": skill.name,
            "desc": desc,
            "enabled": !disabled.iter().any(|d| d == skill.name),
            "source": "builtin",
            "path": format!("<builtin>/{}", skill.name),
        }));
    }
    out
}

fn skill_description(content: &str) -> String {
    let mut lines = content.lines().peekable();
    if lines.peek().map(|l| l.trim() == "---").unwrap_or(false) {
        lines.next();
        for line in lines.by_ref() {
            if line.trim() == "---" {
                break;
            }
        }
    }
    lines
        .map(str::trim)
        .find(|l| !l.is_empty() && !l.starts_with('#') && !l.starts_with("---"))
        .unwrap_or("")
        .chars()
        .take(160)
        .collect()
}

pub fn disk_skill_get(name: &str) -> Option<Value> {
    let clean = safe_name(name).ok()?;
    let md_path = skills_dir().join(&clean).join("SKILL.md");
    if let Ok(content) = std::fs::read_to_string(&md_path) {
        return Some(json!({
            "name": clean,
            "content": content,
            "markdown": content,
            "path": md_path.to_string_lossy(),
        }));
    }
    let builtin = vikram_skills::builtin::find(&clean)?;
    Some(json!({
        "name": builtin.name,
        "content": builtin.content,
        "markdown": builtin.content,
        "path": format!("<builtin>/{}", builtin.name),
    }))
}

pub fn disk_skill_create(name: &str, desc: &str, content: &str) -> std::result::Result<(), String> {
    let clean = safe_name(name)?;
    let dir = skills_dir().join(&clean);
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let body = if content.trim().is_empty() {
        format!("# {clean}\n\n{desc}\n")
    } else {
        content.to_owned()
    };
    std::fs::write(dir.join("SKILL.md"), body).map_err(|e| e.to_string())
}

pub fn disk_skill_rename(name: &str, new_name: &str) -> std::result::Result<(), String> {
    let old_c = safe_name(name)?;
    let new_c = safe_name(new_name)?;
    let src = skills_dir().join(old_c);
    let dst = skills_dir().join(new_c);
    std::fs::rename(src, dst).map_err(|e| e.to_string())
}

pub fn disk_skill_delete(name: &str) -> std::result::Result<(), String> {
    let clean = safe_name(name)?;
    let dir = skills_dir().join(clean);
    if dir.exists() {
        std::fs::remove_dir_all(dir).map_err(|e| e.to_string())?;
    }
    Ok(())
}

pub fn disk_skill_import(path_str: &str) -> std::result::Result<Value, String> {
    let src = PathBuf::from(path_str.trim());
    if !src.exists() {
        return Err(format!("skill source `{}` not found", src.display()));
    }
    let (name, content) = if src.is_dir() {
        let n = src
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or_else(|| "invalid skill folder name".to_owned())?;
        let md = src.join("SKILL.md");
        let text = std::fs::read_to_string(&md).map_err(|e| e.to_string())?;
        (n.to_owned(), text)
    } else {
        let n = src
            .parent()
            .and_then(|p| p.file_name())
            .and_then(|s| s.to_str())
            .filter(|s| *s != "skills")
            .or_else(|| src.file_stem().and_then(|s| s.to_str()))
            .unwrap_or("imported-skill")
            .to_owned();
        let text = std::fs::read_to_string(&src).map_err(|e| e.to_string())?;
        (n, text)
    };
    disk_skill_create(&name, "", &content)?;
    Ok(json!({ "ok": true, "name": name }))
}

pub fn disk_plugin_install(path_str: &str) -> std::result::Result<String, String> {
    let src = PathBuf::from(path_str.trim());
    if !src.exists() {
        return Err(format!("plugin path `{}` not found", src.display()));
    }
    let id = src
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| "invalid plugin name".to_owned())?
        .to_owned();
    let dst = vikram_home_dir().join("plugins").join(&id);
    std::fs::create_dir_all(&dst).map_err(|e| e.to_string())?;
    if src.is_file() {
        let file_name = src.file_name().unwrap_or_default();
        std::fs::copy(&src, dst.join(file_name)).map_err(|e| e.to_string())?;
    } else if src.is_dir() {
        for entry in std::fs::read_dir(&src)
            .map_err(|e| e.to_string())?
            .flatten()
        {
            if entry.path().is_file() {
                let _ = std::fs::copy(entry.path(), dst.join(entry.file_name()));
            }
        }
    }
    Ok(id)
}

pub fn disk_plugin_uninstall(id: &str) -> std::result::Result<(), String> {
    let clean = safe_name(id)?;
    let dir = vikram_home_dir().join("plugins").join(clean);
    if dir.exists() {
        std::fs::remove_dir_all(dir).map_err(|e| e.to_string())?;
    }
    Ok(())
}

pub fn discover_local_imports() -> Vec<Value> {
    let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let claude_dir = home.join(".claude").join("projects");
    if let Ok(projects) = std::fs::read_dir(&claude_dir) {
        for proj in projects.flatten() {
            if !proj.path().is_dir() {
                continue;
            }
            if let Ok(files) = std::fs::read_dir(proj.path()) {
                for f in files.flatten() {
                    if out.len() >= 50 {
                        break;
                    }
                    let p = f.path();
                    if p.extension().and_then(|e| e.to_str()) == Some("jsonl") {
                        let name = p.file_stem().and_then(|s| s.to_str()).unwrap_or("session");
                        out.push(json!({
                            "source": p.to_string_lossy(),
                            "provider": "claude-code",
                            "title": name,
                        }));
                    }
                }
            }
        }
    }
    out
}

pub fn disk_plugins_list() -> Vec<Value> {
    let dir = vikram_home_dir().join("plugins");
    let Ok(rd) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let cfg = config_get_value();
    let disabled: Vec<String> = cfg
        .get("disabled_plugins")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let mut out = Vec::new();
    for entry in rd.flatten() {
        if !entry.path().is_dir() {
            continue;
        }
        let id = entry.file_name().to_string_lossy().into_owned();
        out.push(json!({
            "id": id,
            "name": id,
            "enabled": !disabled.iter().any(|d| d == &id),
            "path": entry.path().to_string_lossy(),
        }));
    }
    out
}

pub fn toggle_disabled_list(
    key: &str,
    item: &str,
    enabled: bool,
) -> std::result::Result<(), String> {
    let path = vikram_home_dir().join("config.json");
    let mut cfg = read_json_object(&path);
    let mut list: Vec<String> = cfg
        .get(key)
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    list.retain(|x| x != item);
    if !enabled {
        list.push(item.to_owned());
    }
    cfg.insert(
        key.to_owned(),
        Value::Array(list.into_iter().map(Value::String).collect()),
    );
    write_json_private(&path, &Value::Object(cfg))
}

pub fn gateway_platforms_list() -> Vec<Value> {
    let cfg = config_get_value();
    let gateways_cfg = cfg.get("gateways").and_then(Value::as_object);
    let present_env: std::collections::HashSet<String> = env_list_keys()
        .into_iter()
        .filter(|e| e.get("present").and_then(Value::as_bool) == Some(true))
        .filter_map(|e| e.get("name").and_then(Value::as_str).map(str::to_owned))
        .chain(
            crate::platforms::CATALOG
                .iter()
                .flat_map(|p| p.env.iter())
                .filter(|e| {
                    std::env::var(e.name)
                        .ok()
                        .is_some_and(|v| !v.trim().is_empty())
                })
                .map(|e| e.name.to_owned()),
        )
        .collect();
    crate::platforms::catalog_rows(gateways_cfg, &present_env)
}

/// Updates `gateways.<platform>.enabled` in the user's config.json.
pub fn gateway_platform_set_enabled(
    platform_id: &str,
    enabled: bool,
) -> std::result::Result<Value, String> {
    let mut gateways = Map::new();
    let mut entry = Map::new();
    entry.insert("enabled".to_owned(), Value::Bool(enabled));
    gateways.insert(platform_id.to_owned(), Value::Object(entry));
    let mut patch = Map::new();
    patch.insert("gateways".to_owned(), Value::Object(gateways));
    config_update_patch(&Value::Object(patch))
}

pub async fn upsert_tuple(
    store: &KernelStore,
    space: &str,
    kind: &str,
    id: String,
    payload: Value,
) -> std::result::Result<(), String> {
    let now = now_ms();
    store
        .put_tuple(BlackboardTuple {
            id,
            space: space.to_owned(),
            kind: kind.to_owned(),
            payload,
            owner: "web".to_owned(),
            expires_ms: now.saturating_add(365 * 24 * 3600 * 1000),
            created_ms: now,
        })
        .await
        .map_err(|e| e.to_string())
}
