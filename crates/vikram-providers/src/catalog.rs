//! Built-in provider presets, custom/local provider registry (`$VIKRAM_HOME/providers.json`),
//! safe `$VIKRAM_HOME/.env` secret storage, active `$VIKRAM_HOME/config.json` updates,
//! and live `/models` endpoint discovery.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::retry::build_http_client;
use crate::{read_dot_env_file, resolve_secret};

const MODELS_FETCH_TIMEOUT: Duration = Duration::from_secs(15);

/// Built-in curated provider preset.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProviderPreset {
    pub id: &'static str,
    pub name: &'static str,
    /// Protocol kind: `"openai"` or `"anthropic"`.
    pub kind: &'static str,
    pub base_url: &'static str,
    /// Environment variable holding API key (empty for keyless local servers).
    pub api_key_env: &'static str,
    /// Suggested default model (`""` when server-chosen, e.g. Ollama / LM Studio).
    pub model: &'static str,
    pub access: &'static str,
    pub notes: &'static str,
}

pub const PROVIDER_PRESETS: &[ProviderPreset] = &[
    ProviderPreset {
        id: "cactus",
        name: "Cactus (Local Edge)",
        kind: "cactus",
        base_url: "local://cactus",
        api_key_env: "",
        model: "needle3",
        access: "local",
        notes: "on-device CPU/NPU inference via vikram-cactus (whistle, mirage, needle3)",
    },
    ProviderPreset {
        id: "openai",
        name: "OpenAI",
        kind: "openai",
        base_url: "https://api.openai.com/v1",
        api_key_env: "OPENAI_API_KEY",
        model: "gpt-4o",
        access: "paid",
        notes: "needs OPENAI_API_KEY",
    },
    ProviderPreset {
        id: "anthropic",
        name: "Anthropic (native)",
        kind: "anthropic",
        base_url: "https://api.anthropic.com",
        api_key_env: "ANTHROPIC_API_KEY",
        model: "claude-sonnet-4-5",
        access: "paid",
        notes: "native Messages API; needs ANTHROPIC_API_KEY",
    },
    ProviderPreset {
        id: "nvidia",
        name: "NVIDIA NIM",
        kind: "openai",
        base_url: "https://integrate.api.nvidia.com/v1",
        api_key_env: "NVIDIA_API_KEY",
        model: "nvidia/nemotron-3.5-super-vl-120b-a12b",
        access: "free tier",
        notes: "build.nvidia.com catalog; needs NVIDIA_API_KEY",
    },
    ProviderPreset {
        id: "openrouter",
        name: "OpenRouter",
        kind: "openai",
        base_url: "https://openrouter.ai/api/v1",
        api_key_env: "OPENROUTER_API_KEY",
        model: "openai/gpt-4o-mini",
        access: "mixed",
        notes: "one key, many vendors; needs OPENROUTER_API_KEY",
    },
    ProviderPreset {
        id: "groq",
        name: "Groq",
        kind: "openai",
        base_url: "https://api.groq.com/openai/v1",
        api_key_env: "GROQ_API_KEY",
        model: "llama-3.3-70b-versatile",
        access: "free tier",
        notes: "fast open-weight models; needs GROQ_API_KEY",
    },
    ProviderPreset {
        id: "together",
        name: "Together AI",
        kind: "openai",
        base_url: "https://api.together.xyz/v1",
        api_key_env: "TOGETHER_API_KEY",
        model: "meta-llama/Llama-3.3-70B-Instruct-Turbo",
        access: "paid",
        notes: "open-weight hosting; needs TOGETHER_API_KEY",
    },
    ProviderPreset {
        id: "fireworks",
        name: "Fireworks AI",
        kind: "openai",
        base_url: "https://api.fireworks.ai/inference/v1",
        api_key_env: "FIREWORKS_API_KEY",
        model: "accounts/fireworks/models/llama-v3p3-70b-instruct",
        access: "paid",
        notes: "open-weight hosting; needs FIREWORKS_API_KEY",
    },
    ProviderPreset {
        id: "ollama",
        name: "Ollama (local)",
        kind: "openai",
        base_url: "http://localhost:11434/v1",
        api_key_env: "",
        model: "",
        access: "local",
        notes: "local keyless endpoint; run `ollama pull <model>` and select model",
    },
    ProviderPreset {
        id: "lmstudio",
        name: "LM Studio (local)",
        kind: "openai",
        base_url: "http://localhost:1234/v1",
        api_key_env: "",
        model: "",
        access: "local",
        notes: "local keyless endpoint; start LM Studio local server",
    },
    ProviderPreset {
        id: "llamacpp",
        name: "llama.cpp server (local)",
        kind: "openai",
        base_url: "http://localhost:8080/v1",
        api_key_env: "",
        model: "",
        access: "local",
        notes: "local llama-server endpoint; no key needed",
    },
    ProviderPreset {
        id: "vllm",
        name: "vLLM (local)",
        kind: "openai",
        base_url: "http://localhost:8000/v1",
        api_key_env: "",
        model: "",
        access: "local",
        notes: "local vLLM OpenAI-compatible server",
    },
    ProviderPreset {
        id: "deepseek",
        name: "DeepSeek",
        kind: "openai",
        base_url: "https://api.deepseek.com/v1",
        api_key_env: "DEEPSEEK_API_KEY",
        model: "deepseek-chat",
        access: "paid",
        notes: "needs DEEPSEEK_API_KEY",
    },
    ProviderPreset {
        id: "mistral",
        name: "Mistral",
        kind: "openai",
        base_url: "https://api.mistral.ai/v1",
        api_key_env: "MISTRAL_API_KEY",
        model: "mistral-large-latest",
        access: "free tier",
        notes: "needs MISTRAL_API_KEY",
    },
    ProviderPreset {
        id: "gemini",
        name: "Gemini (OpenAI-compat)",
        kind: "openai",
        base_url: "https://generativelanguage.googleapis.com/v1beta/openai",
        api_key_env: "GEMINI_API_KEY",
        model: "gemini-2.5-flash",
        access: "free tier",
        notes: "Google OpenAI-compatible surface; needs GEMINI_API_KEY",
    },
    ProviderPreset {
        id: "xai",
        name: "xAI (Grok)",
        kind: "openai",
        base_url: "https://api.x.ai/v1",
        api_key_env: "XAI_API_KEY",
        model: "grok-4",
        access: "paid",
        notes: "needs XAI_API_KEY",
    },
    ProviderPreset {
        id: "cerebras",
        name: "Cerebras",
        kind: "openai",
        base_url: "https://api.cerebras.ai/v1",
        api_key_env: "CEREBRAS_API_KEY",
        model: "llama-3.3-70b",
        access: "free tier",
        notes: "fast inference; needs CEREBRAS_API_KEY",
    },
    ProviderPreset {
        id: "perplexity",
        name: "Perplexity",
        kind: "openai",
        base_url: "https://api.perplexity.ai",
        api_key_env: "PERPLEXITY_API_KEY",
        model: "sonar",
        access: "paid",
        notes: "search-grounded models; needs PERPLEXITY_API_KEY",
    },
    ProviderPreset {
        id: "cohere",
        name: "Cohere",
        kind: "openai",
        base_url: "https://api.cohere.ai/compatibility/v1",
        api_key_env: "COHERE_API_KEY",
        model: "command-r-plus",
        access: "free tier",
        notes: "OpenAI-compatible surface; needs COHERE_API_KEY",
    },
    ProviderPreset {
        id: "moonshot",
        name: "Moonshot (Kimi)",
        kind: "openai",
        base_url: "https://api.moonshot.ai/v1",
        api_key_env: "MOONSHOT_API_KEY",
        model: "",
        access: "paid",
        notes: "needs MOONSHOT_API_KEY",
    },
    ProviderPreset {
        id: "qwen",
        name: "Qwen (DashScope)",
        kind: "openai",
        base_url: "https://dashscope-intl.aliyuncs.com/compatible-mode/v1",
        api_key_env: "DASHSCOPE_API_KEY",
        model: "qwen-plus",
        access: "free tier",
        notes: "Alibaba OpenAI-compatible endpoint; needs DASHSCOPE_API_KEY",
    },
    ProviderPreset {
        id: "opencode",
        name: "OpenCode Go",
        kind: "openai",
        base_url: "https://opencode.ai/inference/go/openai/v1",
        api_key_env: "OPENCODE_API_KEY",
        model: "glm-5.3-flash",
        access: "paid",
        notes: "needs OPENCODE_API_KEY",
    },
    ProviderPreset {
        id: "opencode-console",
        name: "OpenCode Console",
        kind: "openai",
        base_url: "https://opencode.ai/inference/openai/v1",
        api_key_env: "OPENCODE_API_KEY",
        model: "kimi-k3",
        access: "paid",
        notes: "needs OPENCODE_API_KEY",
    },
];

/// Operator-defined provider persisted in `$VIKRAM_HOME/providers.json`.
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
    pub headers: BTreeMap<String, String>,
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

/// Unified built-in or custom provider entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderEntry {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub base_url: String,
    pub api_key_env: String,
    pub headers: BTreeMap<String, String>,
    pub model: String,
    pub access: String,
    pub notes: String,
    pub custom: bool,
}

impl ProviderEntry {
    pub fn requires_key(&self) -> bool {
        !self.api_key_env.trim().is_empty()
    }

    pub fn is_local(&self) -> bool {
        self.base_url.starts_with("http://localhost")
            || self.base_url.starts_with("http://127.0.0.1")
            || self.base_url.starts_with("http://[::1]")
            || self.base_url.starts_with("local://")
            || self.access == "local"
    }
}

pub fn builtins() -> Vec<ProviderEntry> {
    PROVIDER_PRESETS
        .iter()
        .map(|preset| ProviderEntry {
            id: preset.id.to_owned(),
            name: preset.name.to_owned(),
            kind: preset.kind.to_owned(),
            base_url: preset.base_url.to_owned(),
            api_key_env: preset.api_key_env.to_owned(),
            headers: BTreeMap::new(),
            model: preset.model.to_owned(),
            access: preset.access.to_owned(),
            notes: preset.notes.to_owned(),
            custom: false,
        })
        .collect()
}

pub fn providers_file_path(home: &Path) -> PathBuf {
    home.join("providers.json")
}

/// Loads custom provider definitions from `$VIKRAM_HOME/providers.json`.
pub fn load_custom_providers(home: &Path) -> Result<Vec<CustomProvider>, String> {
    let path = providers_file_path(home);
    match std::fs::read_to_string(&path) {
        Ok(raw) => serde_json::from_str(&raw)
            .map_err(|err| format!("failed parsing {}: {err}", path.display())),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(err) => Err(format!("failed reading {}: {err}", path.display())),
    }
}

/// Returns built-in presets followed by custom providers defined under `home`.
pub fn effective_providers(home: Option<&Path>) -> Result<Vec<ProviderEntry>, String> {
    let mut entries = builtins();
    if let Some(home_dir) = home {
        for custom in load_custom_providers(home_dir)? {
            let access = if custom.access.trim().is_empty() {
                if custom.base_url.starts_with("http://localhost")
                    || custom.base_url.starts_with("http://127.0.0.1")
                {
                    "local".to_owned()
                } else {
                    "custom".to_owned()
                }
            } else {
                custom.access
            };
            entries.push(ProviderEntry {
                id: custom.id,
                name: custom.name,
                kind: custom.kind,
                base_url: custom.base_url,
                api_key_env: custom.api_key_env,
                headers: custom.headers,
                model: custom.model,
                access,
                notes: custom.notes,
                custom: true,
            });
        }
    }
    Ok(entries)
}

/// Finds a built-in or custom provider by exact id or common alias.
pub fn find_provider(
    home: Option<&Path>,
    id_or_alias: &str,
) -> Result<Option<ProviderEntry>, String> {
    let wanted = normalize_alias(id_or_alias);
    Ok(effective_providers(home)?
        .into_iter()
        .find(|entry| entry.id.eq_ignore_ascii_case(&wanted)))
}

fn normalize_alias(id: &str) -> String {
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

/// Validates and saves (or updates) a custom provider in `$VIKRAM_HOME/providers.json`.
pub fn add_custom_provider(
    home: &Path,
    mut custom: CustomProvider,
) -> Result<CustomProvider, String> {
    custom.id = custom.id.trim().to_ascii_lowercase();
    if custom.id.is_empty()
        || !custom
            .id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err("provider id must use ASCII letters, digits, `-`, or `_`".to_owned());
    }
    if PROVIDER_PRESETS
        .iter()
        .any(|p| p.id.eq_ignore_ascii_case(&custom.id))
    {
        return Err(format!(
            "`{}` is a built-in provider preset; choose another id",
            custom.id
        ));
    }

    custom.base_url = custom.base_url.trim().trim_end_matches('/').to_owned();
    if !(custom.base_url.starts_with("http://") || custom.base_url.starts_with("https://")) {
        return Err("base_url must start with http:// or https://".to_owned());
    }

    custom.kind = custom.kind.trim().to_ascii_lowercase();
    if custom.kind == "claude" {
        custom.kind = "anthropic".to_owned();
    }
    if !matches!(custom.kind.as_str(), "openai" | "anthropic") {
        return Err("kind must be `openai` or `anthropic`".to_owned());
    }

    custom.api_key_env = custom.api_key_env.trim().to_owned();
    if !custom.api_key_env.is_empty() && !is_valid_env_var_name(&custom.api_key_env) {
        return Err(
            "api_key_env must use uppercase ASCII letters, digits, or `_` (e.g. MY_API_KEY)"
                .to_owned(),
        );
    }
    if custom.api_key_env.is_empty() && custom.base_url.starts_with("https://") {
        return Err(
            "remote https:// endpoints require `api_key_env` (only local http:// endpoints may omit it)"
                .to_owned(),
        );
    }
    if custom.name.trim().is_empty() {
        custom.name = custom.id.clone();
    } else {
        custom.name = custom.name.trim().to_owned();
    }
    custom.model = custom.model.trim().to_owned();
    if custom.access.trim().is_empty() {
        custom.access = if custom.base_url.starts_with("http://") {
            "local".to_owned()
        } else {
            "custom".to_owned()
        };
    }

    let mut list = load_custom_providers(home)?;
    if let Some(existing) = list
        .iter_mut()
        .find(|p| p.id.eq_ignore_ascii_case(&custom.id))
    {
        *existing = custom.clone();
    } else {
        list.push(custom.clone());
    }
    let json = serde_json::to_string_pretty(&list)
        .map_err(|err| format!("failed encoding providers.json: {err}"))?;
    write_private_file(&providers_file_path(home), format!("{json}\n").as_bytes())?;
    Ok(custom)
}

/// Removes a custom provider from `$VIKRAM_HOME/providers.json`.
pub fn remove_custom_provider(home: &Path, id: &str) -> Result<bool, String> {
    let mut list = load_custom_providers(home)?;
    let before = list.len();
    list.retain(|entry| !entry.id.eq_ignore_ascii_case(id.trim()));
    if list.len() == before {
        return Ok(false);
    }
    let json = serde_json::to_string_pretty(&list)
        .map_err(|err| format!("failed encoding providers.json: {err}"))?;
    write_private_file(&providers_file_path(home), format!("{json}\n").as_bytes())?;
    Ok(true)
}

/// Atomically stores `KEY_ENV=secret` in `$VIKRAM_HOME/.env` with `0600` permissions,
/// updating any existing entry for `key_env` and preserving all other lines.
pub fn set_home_env_secret(home: &Path, key_env: &str, secret: &str) -> Result<(), String> {
    let key = key_env.trim();
    if !is_valid_env_var_name(key) {
        return Err(format!("invalid environment variable name `{key_env}`"));
    }
    let val = secret.trim();
    if val.is_empty() || val.contains('\n') || val.contains('\r') {
        return Err("secret value cannot be empty or contain newlines".to_owned());
    }

    let env_path = home.join(".env");
    let existing = match std::fs::read_to_string(&env_path) {
        Ok(s) => s,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(err) => return Err(format!("failed reading {}: {err}", env_path.display())),
    };

    let formatted = if val.chars().any(|c| c.is_whitespace() || c == '#') {
        format!("{key}=\"{}\"", val.replace('"', "\\\""))
    } else {
        format!("{key}={val}")
    };

    let mut lines: Vec<String> = Vec::new();
    let mut replaced = false;
    for raw_line in existing.lines() {
        let trimmed = raw_line.trim();
        if !trimmed.is_empty()
            && !trimmed.starts_with('#')
            && let Some((k, _)) = trimmed.split_once('=')
            && k.trim() == key
        {
            if !replaced {
                lines.push(formatted.clone());
                replaced = true;
            }
            continue;
        }
        lines.push(raw_line.to_owned());
    }
    if !replaced {
        lines.push(formatted);
    }
    let body = if lines.is_empty() {
        String::new()
    } else {
        format!("{}\n", lines.join("\n"))
    };
    write_private_file(&env_path, body.as_bytes())
}

/// Resolves a secret from process environment first, then `$VIKRAM_HOME/.env`.
pub fn resolve_secret_for_env(home: Option<&Path>, key_env: &str) -> Option<(String, String)> {
    let trimmed = key_env.trim();
    if trimmed.is_empty() {
        return None;
    }
    let dot_env = home
        .map(|dir| read_dot_env_file(&dir.join(".env")))
        .unwrap_or_default();
    resolve_secret(trimmed, &dot_env)
}

/// Persists the active provider & model into `$VIKRAM_HOME/config.json` with `0600` perms,
/// preserving any unrelated keys in `config.json`.
pub fn set_active_provider(
    home: &Path,
    entry: &ProviderEntry,
    model_override: Option<&str>,
) -> Result<String, String> {
    let chosen_model = model_override
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| (!entry.model.trim().is_empty()).then_some(entry.model.trim()))
        .ok_or_else(|| {
            format!(
                "provider `{}` has no default model; pass `--model <model>`",
                entry.id
            )
        })?
        .to_owned();

    let cfg_path = home.join("config.json");
    let mut doc: Value = match std::fs::read_to_string(&cfg_path) {
        Ok(raw) => serde_json::from_str(&raw).unwrap_or_else(|_| json!({})),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => json!({}),
        Err(err) => return Err(format!("failed reading {}: {err}", cfg_path.display())),
    };
    if !doc.is_object() {
        doc = json!({});
    }
    let obj = doc.as_object_mut().expect("json object");
    obj.insert("provider".to_owned(), json!(entry.kind));
    obj.insert("provider_id".to_owned(), json!(entry.id));
    obj.insert("base_url".to_owned(), json!(entry.base_url));
    obj.insert("api_key_env".to_owned(), json!(entry.api_key_env));
    obj.insert("model".to_owned(), json!(chosen_model));
    if entry.headers.is_empty() {
        obj.remove("headers");
    } else {
        obj.insert("headers".to_owned(), json!(entry.headers));
    }

    let json_text = serde_json::to_string_pretty(&doc)
        .map_err(|err| format!("failed serializing config.json: {err}"))?;
    write_private_file(&cfg_path, format!("{json_text}\n").as_bytes())?;
    Ok(chosen_model)
}

/// Queries `<base_url>/models` (or `/v1/models` for Anthropic) and returns sorted model IDs.
pub async fn fetch_provider_models(
    entry: &ProviderEntry,
    api_key: Option<&str>,
) -> Result<Vec<String>, String> {
    let base = entry.base_url.trim_end_matches('/');
    let url = if entry.kind.eq_ignore_ascii_case("anthropic") && !base.ends_with("/v1") {
        format!("{base}/v1/models")
    } else {
        format!("{base}/models")
    };

    let client = build_http_client();
    let mut req = client
        .get(&url)
        .header("Accept", "application/json")
        .timeout(MODELS_FETCH_TIMEOUT);
    if let Some(key) = api_key.map(str::trim).filter(|k| !k.is_empty()) {
        if entry.kind.eq_ignore_ascii_case("anthropic") {
            req = req
                .header("x-api-key", key)
                .header("anthropic-version", crate::DEFAULT_ANTHROPIC_VERSION);
        } else {
            req = req.bearer_auth(key);
        }
    }
    for (k, v) in &entry.headers {
        req = req.header(k.as_str(), v.as_str());
    }

    let resp = req
        .send()
        .await
        .map_err(|err| format!("failed querying `{url}`: {err}"))?;
    let status = resp.status();
    let body = resp
        .text()
        .await
        .map_err(|err| format!("failed reading response from `{url}`: {err}"))?;
    if !status.is_success() {
        return Err(format!("HTTP {status} from `{url}`: {}", body.trim()));
    }
    parse_models_response(&body)
}

pub fn parse_models_response(body: &str) -> Result<Vec<String>, String> {
    let val: Value =
        serde_json::from_str(body).map_err(|err| format!("invalid /models JSON: {err}"))?;
    let mut ids = BTreeSet::new();
    if let Some(arr) = val.get("data").and_then(Value::as_array) {
        for item in arr {
            if let Some(id) = item
                .get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                ids.insert(id.to_owned());
            }
        }
    }
    if let Some(arr) = val.get("models").and_then(Value::as_array) {
        for item in arr {
            if let Some(id) = item
                .get("id")
                .or_else(|| item.get("name"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                ids.insert(id.to_owned());
            }
        }
    }
    Ok(ids.into_iter().collect())
}

fn is_valid_env_var_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
        && !name.as_bytes()[0].is_ascii_digit()
}

static TMP_COUNTER: AtomicU64 = AtomicU64::new(1);

fn write_private_file(path: &Path, content: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|err| format!("failed creating {}: {err}", parent.display()))?;
    }
    let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("tmp");
    let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_file_name(format!(".{file_name}.tmp-{}-{seq}", std::process::id()));
    std::fs::write(&tmp, content)
        .map_err(|err| format!("failed writing {}: {err}", tmp.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
    }
    if let Err(err) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("failed saving {}: {err}", path.display()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ProviderEnvConfig;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    struct ScopedDir(PathBuf);
    impl ScopedDir {
        fn new() -> Self {
            let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let p =
                std::env::temp_dir().join(format!("vikram-prov-test-{}-{seq}", std::process::id()));
            std::fs::create_dir_all(&p).unwrap();
            Self(p)
        }
    }
    impl Drop for ScopedDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn custom_local_and_keyed_providers_env_and_config_merge_work() {
        let dir = ScopedDir::new();
        let home = dir.0.join("vikram-home");

        // Builtin collision is refused.
        let collision = add_custom_provider(
            &home,
            CustomProvider {
                id: "openai".into(),
                name: "Dup".into(),
                kind: "openai".into(),
                base_url: "https://example.com/v1".into(),
                api_key_env: "EXAMPLE_KEY".into(),
                headers: BTreeMap::new(),
                model: "m1".into(),
                access: String::new(),
                notes: String::new(),
            },
        );
        assert!(collision.is_err());

        // Add keyless local custom server.
        let local = add_custom_provider(
            &home,
            CustomProvider {
                id: "my-local".into(),
                name: "My Local vLLM".into(),
                kind: "openai".into(),
                base_url: "http://127.0.0.1:8000/v1/".into(),
                api_key_env: String::new(),
                headers: BTreeMap::from([("X-Custom".to_owned(), "1".to_owned())]),
                model: "qwen2.5-coder".into(),
                access: String::new(),
                notes: "local test".into(),
            },
        )
        .unwrap();
        assert_eq!(local.base_url, "http://127.0.0.1:8000/v1");
        assert_eq!(local.access, "local");

        // Add keyed custom provider + write secret to .env without losing other keys.
        set_home_env_secret(&home, "OTHER_VAR", "keep-me").unwrap();
        set_home_env_secret(&home, "CUSTOM_API_KEY", "secret-1").unwrap();
        set_home_env_secret(&home, "CUSTOM_API_KEY", "secret-2").unwrap();
        let raw_env = std::fs::read_to_string(home.join(".env")).unwrap();
        assert!(raw_env.contains("OTHER_VAR=keep-me"));
        assert!(raw_env.contains("CUSTOM_API_KEY=secret-2"));
        assert!(!raw_env.contains("secret-1"));

        // Alias lookup works.
        assert_eq!(
            find_provider(Some(&home), "claude").unwrap().unwrap().id,
            "anthropic"
        );
        let found_local = find_provider(Some(&home), "my-local").unwrap().unwrap();
        assert!(found_local.custom);
        assert!(!found_local.requires_key());

        // Preserves unrelated config.json keys while switching active provider to keyless local.
        std::fs::write(home.join("config.json"), r#"{"theme":"nord"}"#).unwrap();
        let model = set_active_provider(&home, &found_local, None).unwrap();
        assert_eq!(model, "qwen2.5-coder");

        let cfg = ProviderEnvConfig::from_env_with_home(Some(&home));
        let active = cfg.active_home_provider.expect("keyless local loads");
        assert_eq!(active.provider_id.as_deref(), Some("my-local"));
        assert_eq!(active.api_key, "");
        assert_eq!(
            active.extra_headers.get("X-Custom").map(String::as_str),
            Some("1")
        );
        let raw_cfg: Value =
            serde_json::from_str(&std::fs::read_to_string(home.join("config.json")).unwrap())
                .unwrap();
        assert_eq!(raw_cfg["theme"], "nord");

        assert!(remove_custom_provider(&home, "my-local").unwrap());
        assert!(!remove_custom_provider(&home, "my-local").unwrap());
    }

    #[tokio::test]
    async fn fetch_provider_models_queries_openai_and_ollama_formats() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let srv = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 2048];
            let n = sock.read(&mut buf).await.unwrap();
            let req = String::from_utf8_lossy(&buf[..n]);
            assert!(req.contains("GET /v1/models"));
            assert!(req.contains("x-test-hdr: yes"));
            let body = r#"{"data":[{"id":"z-model"},{"id":"a-model"}],"models":[{"name":"ollama-local"}]}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
        });

        let entry = ProviderEntry {
            id: "mock".to_owned(),
            name: "Mock".to_owned(),
            kind: "openai".to_owned(),
            base_url: format!("http://{addr}/v1"),
            api_key_env: "MOCK_KEY".to_owned(),
            headers: BTreeMap::from([("x-test-hdr".to_owned(), "yes".to_owned())]),
            model: "a-model".to_owned(),
            access: "local".to_owned(),
            notes: String::new(),
            custom: true,
        };
        let models = fetch_provider_models(&entry, Some("tok")).await.unwrap();
        assert_eq!(models, vec!["a-model", "ollama-local", "z-model"]);
        srv.await.unwrap();
    }
}
