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

pub fn config_update_patch(patch: &Value) -> std::result::Result<Value, String> {
    let Some(patch_obj) = patch.as_object() else {
        return Err("config patch must be a JSON object".to_owned());
    };
    let mut normalized = patch_obj.clone();
    if let Some(value) = normalized.get("permissions").cloned() {
        let canonical = canonical_permission(&value)?;
        normalized.insert("permissions".to_owned(), Value::String(canonical));
    }
    let path = vikram_home_dir().join("config.json");
    let mut current = read_json_object(&path);
    merge_json(&mut current, &normalized);
    let out = Value::Object(current);
    write_json_private(&path, &out)?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::canonical_permission;
    use serde_json::json;

    #[test]
    fn canonical_permission_accepts_aliases_and_rejects_unknown() {
        assert_eq!(canonical_permission(&json!("Accept-Edit")).unwrap(), "accept edit");
        assert_eq!(canonical_permission(&json!("allow_list")).unwrap(), "allow list");
        assert_eq!(canonical_permission(&json!("yolo")).unwrap(), "bypass");
        assert!(canonical_permission(&json!("auto safe")).is_err());
        assert!(canonical_permission(&json!("bogus")).is_err());
        assert!(canonical_permission(&json!(1)).is_err());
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

pub fn mcp_config_list() -> Vec<Value> {
    let path = vikram_home_dir().join("mcp.json");
    let raw = read_json_object(&path);
    let Some(servers) = raw.get("mcpServers").and_then(Value::as_object) else {
        return Vec::new();
    };
    servers
        .iter()
        .map(|(name, cfg)| {
            let obj = cfg.as_object();
            let command = obj
                .and_then(|o| o.get("command"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let args = obj
                .and_then(|o| o.get("args"))
                .cloned()
                .unwrap_or_else(|| json!([]));
            let enabled = obj
                .and_then(|o| o.get("enabled"))
                .and_then(Value::as_bool)
                .unwrap_or(true);
            json!({
                "name": name,
                "command": command,
                "args": args,
                "enabled": enabled,
            })
        })
        .collect()
}

pub fn mcp_config_save(input: &Value) -> std::result::Result<Value, String> {
    let name = input
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    if name.is_empty() {
        return Err("MCP server name is required".to_owned());
    }
    let path = vikram_home_dir().join("mcp.json");
    let mut raw = read_json_object(&path);
    let servers = raw
        .entry("mcpServers")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .ok_or_else(|| "invalid mcpServers object".to_owned())?;
    let entry = json!({
        "command": input.get("command").and_then(Value::as_str).unwrap_or(""),
        "args": input.get("args").cloned().unwrap_or_else(|| json!([])),
        "env": input.get("env").cloned().unwrap_or_else(|| json!({})),
        "enabled": input.get("enabled").and_then(Value::as_bool).unwrap_or(true),
    });
    servers.insert(name.clone(), entry.clone());
    write_json_private(&path, &Value::Object(raw))?;
    Ok(json!({
        "name": name,
        "command": entry["command"],
        "args": entry["args"],
        "enabled": entry["enabled"],
    }))
}

pub fn mcp_config_set_enabled(name: &str, enabled: bool) -> std::result::Result<(), String> {
    let path = vikram_home_dir().join("mcp.json");
    let mut raw = read_json_object(&path);
    if let Some(servers) = raw.get_mut("mcpServers").and_then(Value::as_object_mut)
        && let Some(entry) = servers.get_mut(name.trim()).and_then(Value::as_object_mut)
    {
        entry.insert("enabled".to_owned(), Value::Bool(enabled));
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
    if clean.is_empty()
        || clean.contains('/')
        || clean.contains('\\')
        || clean.contains("..")
    {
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
        .map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect())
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
        for entry in std::fs::read_dir(&src).map_err(|e| e.to_string())?.flatten() {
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
        .map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect())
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

pub fn toggle_disabled_list(key: &str, item: &str, enabled: bool) -> std::result::Result<(), String> {
    let path = vikram_home_dir().join("config.json");
    let mut cfg = read_json_object(&path);
    let mut list: Vec<String> = cfg
        .get(key)
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect())
        .unwrap_or_default();
    list.retain(|x| x != item);
    if !enabled {
        list.push(item.to_owned());
    }
    cfg.insert(key.to_owned(), Value::Array(list.into_iter().map(Value::String).collect()));
    write_json_private(&path, &Value::Object(cfg))
}

pub fn gateway_platforms_list() -> Vec<Value> {
    let cfg = config_get_value();
    let platforms_cfg = cfg.get("gateways").and_then(Value::as_object);
    let env_keys = env_list_keys();
    let has_env = |k: &str| {
        env_keys
            .iter()
            .any(|e| e.get("name").and_then(Value::as_str) == Some(k) && e.get("present").and_then(Value::as_bool) == Some(true))
    };
    [
        ("telegram", "Telegram", "TELEGRAM_BOT_TOKEN"),
        ("slack", "Slack", "SLACK_BOT_TOKEN"),
        ("discord", "Discord", "DISCORD_BOT_TOKEN"),
        ("whatsapp", "WhatsApp", "WHATSAPP_TOKEN"),
        ("matrix", "Matrix", "MATRIX_ACCESS_TOKEN"),
        ("signal", "Signal", "SIGNAL_TOKEN"),
        ("webhook", "Generic Webhook", "VIKRAM_WEBHOOK_SECRET"),
    ]
    .into_iter()
    .map(|(id, label, env_key)| {
        let p_obj = platforms_cfg.and_then(|m| m.get(id)).and_then(Value::as_object);
        let enabled = p_obj.and_then(|o| o.get("enabled")).and_then(Value::as_bool).unwrap_or(false);
        json!({
            "id": id,
            "name": label,
            "enabled": enabled,
            "configured": has_env(env_key),
            "envKey": env_key,
        })
    })
    .collect()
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
