//! Standalone Cactus plugin binary (`vikram-cactus-plugin`).
//!
//! Speaks line-delimited JSON-RPC over stdin/stdout so core Vikram crates
//! (`vikram-voice`, `vikram-providers`, `vikram-runtime`, `vikram-os`) have
//! zero compile-time dependency on Cactus.

#![forbid(unsafe_code)]

use base64::Engine as _;
use serde_json::{Value, json};
use std::io::{BufRead, Write};
use std::path::PathBuf;
use vikram_cactus::{
    Availability, Cactus, CactusPluginConfig, DEFAULT_DIR_ENV, LIBRARY_ENV, ModelKind, models_root,
    resolve_engine_library, resolve_model, weights_env,
};

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME").map(PathBuf::from)
}

fn vikram_home_dir() -> Option<PathBuf> {
    if let Some(v) = std::env::var_os("VIKRAM_HOME").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(v));
    }
    home_dir().map(|h| h.join(".vikram"))
}

fn model_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(d) = std::env::var_os(DEFAULT_DIR_ENV).filter(|v| !v.is_empty()) {
        dirs.push(PathBuf::from(d));
    }
    if let Some(root) = models_root(home_dir().as_deref()) {
        dirs.push(root);
    }
    dirs
}

fn parse_kind(s: &str) -> Option<ModelKind> {
    match s.trim().to_ascii_lowercase().as_str() {
        "whistle" => Some(ModelKind::Whistle),
        "mirage" => Some(ModelKind::Mirage),
        "needle3" => Some(ModelKind::Needle3),
        _ => None,
    }
}

fn status_payload() -> Value {
    let vhome = vikram_home_dir();
    let cfg = CactusPluginConfig::load_from_home(vhome.as_deref());
    let lib_override = std::env::var_os(LIBRARY_ENV).map(PathBuf::from);
    let engine = match resolve_engine_library(home_dir().as_deref(), lib_override.as_deref()) {
        Availability::Ready(p) => json!({ "ready": true, "path": p.display().to_string() }),
        Availability::Missing(r) => json!({ "ready": false, "reason": r }),
    };
    let dirs = model_dirs();
    let mut models = serde_json::Map::new();
    for kind in ModelKind::ALL {
        let ov = std::env::var_os(weights_env(kind)).map(PathBuf::from);
        let enabled = cfg.is_model_enabled(kind.slug());
        let val = match resolve_model(kind, &dirs, ov.as_deref()) {
            Availability::Ready(f) => json!({
                "enabled": enabled,
                "ready": true,
                "path": f.path.display().to_string(),
                "bytes": std::fs::metadata(&f.path).map(|m| m.len()).unwrap_or(0),
            }),
            Availability::Missing(r) => json!({
                "enabled": enabled,
                "ready": false,
                "reason": r,
            }),
        };
        models.insert(kind.slug().to_owned(), val);
    }
    json!({
        "enabled": cfg.enabled,
        "mode": cfg.mode.as_str(),
        "default_text_model": cfg.default_text_model,
        "threads": cfg.threads,
        "engine": engine,
        "models": models,
    })
}

fn handle_request(
    req: &Value,
    resident_whistle: &mut Option<(PathBuf, Cactus)>,
) -> std::result::Result<Value, String> {
    let method = req
        .get("method")
        .and_then(Value::as_str)
        .ok_or_else(|| "missing method".to_owned())?;
    let params = req.get("params").cloned().unwrap_or(Value::Null);

    match method {
        "ping" => Ok(json!({ "ok": true, "plugin": "vikram-cactus-plugin" })),
        "status" => Ok(status_payload()),
        "transcribe" => {
            let b64 = params
                .get("pcm_f32_b64")
                .and_then(Value::as_str)
                .ok_or_else(|| "missing pcm_f32_b64".to_owned())?;
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(b64)
                .map_err(|e| format!("bad base64: {e}"))?;
            if bytes.len() % 4 != 0 {
                return Err("pcm_f32_b64 byte length must be a multiple of 4".to_owned());
            }
            let samples: Vec<f32> = bytes
                .chunks_exact(4)
                .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
                .collect();
            let lang = params.get("language").and_then(Value::as_str);
            let threads = params.get("threads").and_then(Value::as_u64).unwrap_or(6) as usize;
            let dirs = model_dirs();
            let ov = std::env::var_os(weights_env(ModelKind::Whistle)).map(PathBuf::from);
            let weights = match resolve_model(ModelKind::Whistle, &dirs, ov.as_deref()) {
                Availability::Ready(f) => f.path,
                Availability::Missing(r) => return Err(r),
            };
            let need_open = resident_whistle
                .as_ref()
                .is_none_or(|(p, _)| p != &weights);
            if need_open {
                *resident_whistle = None;
                let eng = Cactus::open(&weights, threads).map_err(|e| e.to_string())?;
                *resident_whistle = Some((weights, eng));
            }
            let (_, eng) = resident_whistle.as_ref().expect("opened");
            let tr = eng
                .transcribe(&samples, lang)
                .map_err(|e| e.to_string())?;
            Ok(json!({
                "text": tr.text,
                "language": tr.language,
                "ttft_ms": tr.ttft_ms,
                "decode_tps": tr.decode_tps,
            }))
        }
        "complete" => {
            let model_name = params
                .get("model")
                .and_then(Value::as_str)
                .unwrap_or("needle3");
            let kind = parse_kind(model_name).unwrap_or(ModelKind::Needle3);
            let system = params
                .get("system")
                .and_then(Value::as_str)
                .unwrap_or("");
            let prompt = params
                .get("prompt")
                .and_then(Value::as_str)
                .ok_or_else(|| "missing prompt".to_owned())?;
            let tools_json = params.get("tools_json").and_then(Value::as_str);
            let max_tokens = params.get("max_tokens").and_then(Value::as_u64).unwrap_or(512) as u32;
            let threads = params.get("threads").and_then(Value::as_u64).unwrap_or(6) as usize;
            let dirs = model_dirs();
            let ov = std::env::var_os(weights_env(kind)).map(PathBuf::from);
            let weights = match resolve_model(kind, &dirs, ov.as_deref()) {
                Availability::Ready(f) => f.path,
                Availability::Missing(r) => return Err(r),
            };
            *resident_whistle = None;
            let eng = Cactus::open(&weights, threads).map_err(|e| e.to_string())?;
            let out = eng
                .complete_prompt(system, prompt, tools_json, max_tokens)
                .map_err(|e| e.to_string())?;
            Ok(json!({ "text": out }))
        }
        "describe" => {
            let b64 = params
                .get("rgb_b64")
                .and_then(Value::as_str)
                .ok_or_else(|| "missing rgb_b64".to_owned())?;
            let rgb = base64::engine::general_purpose::STANDARD
                .decode(b64)
                .map_err(|e| format!("bad base64: {e}"))?;
            let width = params.get("width").and_then(Value::as_u64).unwrap_or(0) as u32;
            let height = params.get("height").and_then(Value::as_u64).unwrap_or(0) as u32;
            let threads = params.get("threads").and_then(Value::as_u64).unwrap_or(6) as usize;
            let dirs = model_dirs();
            let ov = std::env::var_os(weights_env(ModelKind::Mirage)).map(PathBuf::from);
            let weights = match resolve_model(ModelKind::Mirage, &dirs, ov.as_deref()) {
                Availability::Ready(f) => f.path,
                Availability::Missing(r) => return Err(r),
            };
            *resident_whistle = None;
            let eng = Cactus::open(&weights, threads).map_err(|e| e.to_string())?;
            let text = eng
                .describe(&rgb, width, height)
                .map_err(|e| e.to_string())?;
            Ok(json!({ "text": text }))
        }
        other => Err(format!("unknown method: {other}")),
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("status") {
        println!(
            "{}",
            serde_json::to_string_pretty(&status_payload()).unwrap_or_default()
        );
        return;
    }

    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout();
    let mut resident_whistle: Option<(PathBuf, Cactus)> = None;
    for line in stdin.lock().lines() {
        let Ok(line) = line else {
            break;
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(req) = serde_json::from_str::<Value>(trimmed) else {
            let _ = writeln!(stdout, "{}", json!({ "ok": false, "error": "invalid json" }));
            let _ = stdout.flush();
            continue;
        };
        let id = req.get("id").cloned().unwrap_or(Value::Null);
        let resp = match handle_request(&req, &mut resident_whistle) {
            Ok(result) => json!({ "id": id, "ok": true, "result": result }),
            Err(err) => json!({ "id": id, "ok": false, "error": err }),
        };
        let _ = writeln!(stdout, "{resp}");
        let _ = stdout.flush();
    }
}
