//! JSON-RPC client & config contract for the external `vikram-cactus-plugin` binary.
//!
//! Core workspace crates (`vikram-voice`, `vikram-providers`, `vikram-runtime`,
//! `vikram-os`) communicate with `~/.vikram/plugins/cactus/vikram-cactus-plugin`
//! over stdin/stdout JSON-RPC without any compile-time dependency on Cactus.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::{Mutex, OnceLock};

pub const PLUGIN_ENV: &str = "VIKRAM_CACTUS_PLUGIN";
pub const DEFAULT_DIR_ENV: &str = "CACTUS_MODELS_DIR";
pub const LIBRARY_ENV: &str = "CACTUS_LIB_PATH";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum CactusMode {
    Off,
    #[default]
    OnDemand,
    All,
}

impl CactusMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::OnDemand => "on_demand",
            Self::All => "all",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "off" | "disabled" => Some(Self::Off),
            "on_demand" | "on-demand" | "ondemand" => Some(Self::OnDemand),
            "all" | "always" => Some(Self::All),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ModelKind {
    Whistle,
    Mirage,
    Needle3,
}

impl ModelKind {
    pub const ALL: [Self; 3] = [Self::Whistle, Self::Mirage, Self::Needle3];

    pub fn slug(self) -> &'static str {
        match self {
            Self::Whistle => "whistle",
            Self::Mirage => "mirage",
            Self::Needle3 => "needle3",
        }
    }

    pub fn weights_env(self) -> &'static str {
        match self {
            Self::Whistle => "CACTUS_WHISTLE_WEIGHTS",
            Self::Mirage => "CACTUS_MIRAGE_WEIGHTS",
            Self::Needle3 => "CACTUS_NEEDLE_WEIGHTS",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CactusPluginConfig {
    pub enabled: bool,
    pub mode: CactusMode,
    pub default_text_model: String,
    pub threads: usize,
    pub models: BTreeMap<String, bool>,
}

impl Default for CactusPluginConfig {
    fn default() -> Self {
        let mut models = BTreeMap::new();
        for kind in ModelKind::ALL {
            models.insert(kind.slug().to_owned(), true);
        }
        Self {
            enabled: true,
            mode: CactusMode::OnDemand,
            default_text_model: ModelKind::Needle3.slug().to_owned(),
            threads: 0,
            models,
        }
    }
}

impl CactusPluginConfig {
    pub fn file_in(vikram_home: &Path) -> PathBuf {
        vikram_home.join("cactus.json")
    }

    pub fn load_from_home(vikram_home: Option<&Path>) -> Self {
        let Some(home) = vikram_home else {
            return Self::default();
        };
        let path = Self::file_in(home);
        std::fs::read_to_string(&path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    pub fn save_to_home(&self, vikram_home: Option<&Path>) -> Result<PathBuf, String> {
        let Some(home) = vikram_home else {
            return Err("VIKRAM_HOME is not set".to_owned());
        };
        let path = Self::file_in(home);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let body = serde_json::to_string_pretty(self).map_err(|e| e.to_string())?;
        std::fs::write(&path, body).map_err(|e| e.to_string())?;
        Ok(path)
    }

    pub fn is_active(&self) -> bool {
        self.enabled && self.mode != CactusMode::Off
    }

    pub fn is_model_enabled(&self, slug: &str) -> bool {
        self.enabled && self.models.get(slug).copied().unwrap_or(true)
    }

    pub fn set_model_enabled(&mut self, slug: &str, on: bool) {
        self.models.insert(slug.to_owned(), on);
    }

    pub fn enabled_model_slugs(&self) -> Vec<String> {
        ModelKind::ALL
            .iter()
            .filter(|k| self.is_model_enabled(k.slug()))
            .map(|k| k.slug().to_owned())
            .collect()
    }

    pub fn set_all_models(&mut self, on: bool) {
        for kind in ModelKind::ALL {
            self.models.insert(kind.slug().to_owned(), on);
        }
    }
}

pub fn resolve_plugin_bin() -> Option<PathBuf> {
    if let Some(explicit) = std::env::var_os(PLUGIN_ENV).filter(|v| !v.is_empty()) {
        let p = PathBuf::from(explicit);
        if p.is_file() {
            return Some(p);
        }
    }
    if let Some(vhome) = std::env::var_os("VIKRAM_HOME").filter(|v| !v.is_empty()) {
        let p = PathBuf::from(vhome)
            .join("plugins")
            .join("cactus")
            .join("vikram-cactus-plugin");
        if p.is_file() {
            return Some(p);
        }
    }
    if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
        let p = PathBuf::from(home)
            .join(".vikram")
            .join("plugins")
            .join("cactus")
            .join("vikram-cactus-plugin");
        if p.is_file() {
            return Some(p);
        }
    }
    None
}

struct ProcHandle {
    _child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
}

static CLIENT: OnceLock<Mutex<Option<ProcHandle>>> = OnceLock::new();

pub fn call_plugin(method: &str, params: Value) -> Result<Value, String> {
    let lock = CLIENT.get_or_init(|| Mutex::new(None));
    let mut guard = lock
        .lock()
        .map_err(|_| "cactus plugin mutex poisoned".to_owned())?;
    if guard.is_none() {
        let bin = resolve_plugin_bin().ok_or_else(|| {
            "Cactus plugin binary not found (~/.vikram/plugins/cactus/vikram-cactus-plugin)"
                .to_owned()
        })?;
        let mut child = Command::new(&bin)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("failed to spawn {}: {e}", bin.display()))?;
        let stdin = child.stdin.take().ok_or("missing plugin stdin")?;
        let stdout = BufReader::new(child.stdout.take().ok_or("missing plugin stdout")?);
        *guard = Some(ProcHandle {
            _child: child,
            stdin,
            stdout,
            next_id: 1,
        });
    }
    let handle = guard.as_mut().expect("initialized");
    let id = handle.next_id;
    handle.next_id += 1;
    let line = serde_json::to_string(&json!({
        "id": id,
        "method": method,
        "params": params,
    }))
    .map_err(|e| e.to_string())?;
    if let Err(err) = writeln!(handle.stdin, "{line}").and_then(|_| handle.stdin.flush()) {
        *guard = None;
        return Err(format!("cactus plugin write failed: {err}"));
    }
    let mut resp_line = String::new();
    if let Err(err) = handle.stdout.read_line(&mut resp_line) {
        *guard = None;
        return Err(format!("cactus plugin read failed: {err}"));
    }
    let resp: Value = serde_json::from_str(resp_line.trim()).map_err(|e| {
        *guard = None;
        format!("cactus plugin invalid json: {e}")
    })?;
    if resp.get("ok").and_then(Value::as_bool) == Some(true) {
        Ok(resp.get("result").cloned().unwrap_or(Value::Null))
    } else {
        Err(resp
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("cactus plugin error")
            .to_owned())
    }
}

pub fn plugin_status() -> Result<Value, String> {
    call_plugin("status", Value::Null)
}

pub fn whistle_ready() -> bool {
    let Ok(st) = plugin_status() else {
        return false;
    };
    st.get("engine")
        .and_then(|e| e.get("ready"))
        .and_then(Value::as_bool)
        == Some(true)
        && st
            .get("models")
            .and_then(|m| m.get("whistle"))
            .and_then(|w| w.get("ready"))
            .and_then(Value::as_bool)
            == Some(true)
}

pub fn whistle_weights_path() -> Result<PathBuf, String> {
    let st = plugin_status()?;
    let w = st
        .get("models")
        .and_then(|m| m.get("whistle"))
        .ok_or_else(|| "whistle status missing from cactus plugin".to_owned())?;
    if w.get("ready").and_then(Value::as_bool) == Some(true)
        && let Some(p) = w.get("path").and_then(Value::as_str)
    {
        return Ok(PathBuf::from(p));
    }
    Err(w
        .get("reason")
        .and_then(Value::as_str)
        .unwrap_or("whistle model not ready in cactus plugin")
        .to_owned())
}

pub fn transcribe_pcm(
    samples: &[f32],
    language: Option<&str>,
    threads: usize,
) -> Result<String, String> {
    use base64::Engine as _;
    let mut bytes = Vec::with_capacity(samples.len() * 4);
    for &s in samples {
        bytes.extend_from_slice(&s.to_le_bytes());
    }
    let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
    let res = call_plugin(
        "transcribe",
        json!({
            "pcm_f32_b64": b64,
            "language": language,
            "threads": threads,
        }),
    )?;
    Ok(res
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned())
}

pub fn complete_prompt(
    model: &str,
    system: &str,
    prompt: &str,
    tools_json: Option<&str>,
    max_tokens: u32,
    threads: usize,
) -> Result<String, String> {
    let res = call_plugin(
        "complete",
        json!({
            "model": model,
            "system": system,
            "prompt": prompt,
            "tools_json": tools_json,
            "max_tokens": max_tokens,
            "threads": threads,
        }),
    )?;
    Ok(res
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned())
}

pub fn describe_rgb(rgb: &[u8], width: u32, height: u32, threads: usize) -> Result<String, String> {
    use base64::Engine as _;
    let b64 = base64::engine::general_purpose::STANDARD.encode(rgb);
    let res = call_plugin(
        "describe",
        json!({
            "rgb_b64": b64,
            "width": width,
            "height": height,
            "threads": threads,
        }),
    )?;
    Ok(res
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned())
}
