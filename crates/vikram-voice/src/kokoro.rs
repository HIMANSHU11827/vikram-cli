//! Kokoro-82M local TTS, selected with `tts_provider = "kokoro"`.
//!
//! Kokoro runs through a bundled persistent Python helper (`scripts/kokoro_helper.py`) that uses
//! `kokoro-onnx` when available and falls back to the `kokoro` package's `KPipeline`. The helper
//! returns WAV bytes over the shared newline-delimited JSON helper protocol.
//! Missing Python/module reports a clear readiness reason, and [`crate::session::VoiceSynth`]
//! falls back to the local Vikram voice with one note so a reply is never silenced.

use base64::Engine as _;
use std::path::Path;
use std::sync::Mutex;

use crate::json_helper::{
    HelperCheck, JsonHelperProcess, KOKORO_SCRIPT, STARTUP_TIMEOUT_SECS, check_helper,
    resolve_helper_script,
};
use crate::session::Synthesizer;
use crate::{CancelToken, Result, StageStatus, VoiceConfig, VoiceError};

pub const DEFAULT_PYTHON: &str = "python3";
pub const DEFAULT_VOICE: &str = "af_heart";
pub const DEFAULT_TIMEOUT_SECS: u64 = 120;
pub const CHECK_TIMEOUT_SECS: u64 = 15;
const HELPER_FILE: &str = "kokoro_helper.py";

#[derive(Clone, Debug, PartialEq)]
pub struct KokoroSettings {
    pub python: String,
    pub helper: Option<std::path::PathBuf>,
    pub model: String,
    pub voices: String,
    pub voice: String,
    pub speed: f32,
    pub timeout_secs: u64,
}

impl KokoroSettings {
    pub fn from_config(config: &VoiceConfig) -> Self {
        let trimmed = |value: &str, default: &str| {
            let value = value.trim();
            if value.is_empty() {
                default.to_owned()
            } else {
                value.to_owned()
            }
        };
        let voice = trimmed(&config.tts_voice_id, DEFAULT_VOICE);
        let speed = (config.rate as f32 / 175.0).clamp(0.5, 2.0);
        Self {
            python: trimmed(&config.kokoro_python, DEFAULT_PYTHON),
            helper: config
                .kokoro_helper
                .clone()
                .filter(|path| !path.as_os_str().is_empty()),
            model: config.kokoro_model.trim().to_owned(),
            voices: config.kokoro_voices.trim().to_owned(),
            voice,
            speed,
            timeout_secs: if config.kokoro_timeout_secs == 0 {
                DEFAULT_TIMEOUT_SECS
            } else {
                config.kokoro_timeout_secs
            },
        }
    }

    fn helper_args(&self) -> Vec<String> {
        let mut args = Vec::new();
        if !self.model.is_empty() {
            args.push("--model".to_owned());
            args.push(self.model.clone());
        }
        if !self.voices.is_empty() {
            args.push("--voices".to_owned());
            args.push(self.voices.clone());
        }
        args
    }
}

fn program_exists(program: &str) -> bool {
    if program.contains('/') || program.contains('\\') {
        Path::new(program).is_file()
    } else {
        crate::which(program).is_some()
    }
}

/// Pure request builder for one synthesis call.
pub(crate) fn encode_request(text: &str, voice: &str, speed: f32) -> serde_json::Value {
    serde_json::json!({
        "type": "synthesize",
        "text": text,
        "voice": voice,
        "speed": speed,
    })
}

/// Pure response parser: base64 WAV bytes must be present and non-empty.
pub(crate) fn parse_wav_response(value: &serde_json::Value) -> Result<Vec<u8>> {
    let encoded = value
        .get("wav_b64")
        .and_then(|v| v.as_str())
        .ok_or_else(|| VoiceError::Helper("kokoro result has no wav_b64".into()))?;
    let wav = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .map_err(|err| VoiceError::Helper(format!("kokoro returned invalid base64: {err}")))?;
    if wav.is_empty() {
        return Err(VoiceError::Cloud("kokoro returned no audio".into()));
    }
    Ok(wav)
}

pub struct KokoroSynth {
    settings: KokoroSettings,
    process: Mutex<JsonHelperProcess>,
    notes: Mutex<Vec<String>>,
}

impl KokoroSynth {
    pub fn from_config(config: &VoiceConfig) -> Result<Self> {
        let settings = KokoroSettings::from_config(config);
        let script = resolve_helper_script(settings.helper.as_deref(), KOKORO_SCRIPT, HELPER_FILE)?;
        let process = JsonHelperProcess::new(
            settings.python.clone(),
            script,
            settings.helper_args(),
            STARTUP_TIMEOUT_SECS,
        );
        Ok(Self {
            settings,
            process: Mutex::new(process),
            notes: Mutex::new(Vec::new()),
        })
    }

    pub fn settings(&self) -> &KokoroSettings {
        &self.settings
    }

    /// Record a fallback note once, keyed by its prefix.
    pub(crate) fn note_once(&self, prefix: &str, text: String) {
        let mut notes = self.notes.lock().unwrap_or_else(|err| err.into_inner());
        if !notes.iter().any(|note| note.starts_with(prefix)) {
            notes.push(text);
        }
    }
}

impl Synthesizer for KokoroSynth {
    fn warm(&self) {
        let ping = serde_json::json!({ "type": "ping" });
        if let Ok(mut process) = self.process.lock() {
            let _ = process.request(&ping, STARTUP_TIMEOUT_SECS, &CancelToken::new());
        }
    }

    fn synthesize(&self, text: &str) -> Result<Vec<u8>> {
        self.synthesize_cancellable(text, &CancelToken::new())
    }

    fn synthesize_cancellable(&self, text: &str, cancel: &CancelToken) -> Result<Vec<u8>> {
        cancel.check()?;
        let request = encode_request(text, &self.settings.voice, self.settings.speed);
        let reply = {
            let mut process = self
                .process
                .lock()
                .map_err(|_| VoiceError::Helper("kokoro helper lock poisoned".into()))?;
            process.request(&request, self.settings.timeout_secs, cancel)?
        };
        parse_wav_response(&reply)
    }

    fn notes(&mut self) -> Vec<String> {
        self.notes
            .lock()
            .map(|notes| notes.clone())
            .unwrap_or_else(|err| err.into_inner().clone())
    }
}

/// Readiness of Kokoro: Python present, helper script locatable, and the helper's `--check`
/// reporting `kokoro_onnx` or `kokoro` importable. Missing pieces degrade to the local voice.
pub fn probe_kokoro_tts(config: &VoiceConfig) -> StageStatus {
    let settings = KokoroSettings::from_config(config);
    if !program_exists(&settings.python) {
        return StageStatus::Degraded(format!(
            "tts_provider is kokoro but Python ({} not found); install python3 and \
             `pip install kokoro-onnx`; the vikram voice speaks instead",
            settings.python
        ));
    }
    if !settings.model.is_empty() && !Path::new(&settings.model).is_file() {
        return StageStatus::Degraded(format!(
            "tts_provider is kokoro but kokoro_model {} does not exist; the vikram voice speaks instead",
            settings.model
        ));
    }
    if !settings.voices.is_empty() && !Path::new(&settings.voices).is_file() {
        return StageStatus::Degraded(format!(
            "tts_provider is kokoro but kokoro_voices {} does not exist; the vikram voice speaks instead",
            settings.voices
        ));
    }
    let script = match resolve_helper_script(settings.helper.as_deref(), KOKORO_SCRIPT, HELPER_FILE)
    {
        Ok(script) => script,
        Err(err) => {
            return StageStatus::Degraded(format!(
                "tts_provider is kokoro but helper is unavailable ({err}); the vikram voice speaks instead"
            ));
        }
    };
    match check_helper(&settings.python, &script, CHECK_TIMEOUT_SECS) {
        Ok(HelperCheck {
            ready: true,
            module,
            version,
            ..
        }) => StageStatus::Ready(format!(
            "kokoro ({} {}, model {}, voice {}, python {})",
            module.as_deref().unwrap_or("kokoro"),
            version.as_deref().unwrap_or("unknown"),
            if settings.model.is_empty() {
                "kokoro-v1.0 (auto-cached)"
            } else {
                settings.model.as_str()
            },
            settings.voice,
            settings.python
        )),
        Ok(HelperCheck {
            ready: false,
            error,
            ..
        }) => StageStatus::Degraded(format!(
            "tts_provider is kokoro but {}; the vikram voice speaks instead",
            error.unwrap_or_else(|| "Kokoro is not ready".into())
        )),
        Err(VoiceError::Timeout(secs)) => StageStatus::Degraded(format!(
            "tts_provider is kokoro but the readiness check timed out after {secs}s; \
             the vikram voice speaks instead"
        )),
        Err(err) => StageStatus::Degraded(format!(
            "tts_provider is kokoro but {err}; the vikram voice speaks instead"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FAKE_HELPER: &str = r#"
import base64, json, sys
if "--check" in sys.argv:
    print(json.dumps({"ok": True, "module": "fake_kokoro", "version": "1.2"}))
    sys.exit(0)
print(json.dumps({"type": "ready", "module": "fake_kokoro"}))
sys.stdout.flush()
wav = b"RIFF" + b"\x00" * 8 + b"WAVEfake"
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    req = json.loads(line)
    if req.get("type") == "ping":
        print(json.dumps({"type": "pong", "ok": True}))
    elif req.get("type") == "shutdown":
        print(json.dumps({"type": "result", "ok": True}))
        break
    elif req.get("text") == "explode":
        print(json.dumps({"type": "result", "ok": False, "error": "kokoro exploded"}))
    else:
        print(json.dumps({
            "type": "result",
            "ok": True,
            "wav_b64": base64.b64encode(wav).decode("ascii"),
            "sample_rate": 24000,
            "voice": req.get("voice"),
        }))
    sys.stdout.flush()
"#;

    const MISSING_HELPER: &str = r#"
import json, sys
if "--check" in sys.argv:
    print(json.dumps({"ok": False, "error": "Kokoro is not installed (need pip install kokoro-onnx)"}))
    sys.exit(1)
"#;

    fn write_script(dir: &tempfile::TempDir, body: &str) -> std::path::PathBuf {
        let path = dir.path().join("fake_kokoro.py");
        std::fs::write(&path, body).unwrap();
        path
    }

    #[test]
    fn request_shape_and_response_parsing_are_pure() {
        let request = encode_request("hello", "af_heart", 1.0);
        assert_eq!(request["type"], "synthesize");
        assert_eq!(request["text"], "hello");
        assert_eq!(request["voice"], "af_heart");
        assert_eq!(request["speed"], 1.0);

        let wav = b"RIFFxxxxWAVE".to_vec();
        let value = serde_json::json!({
            "type": "result",
            "ok": true,
            "wav_b64": base64::engine::general_purpose::STANDARD.encode(&wav),
        });
        assert_eq!(parse_wav_response(&value).unwrap(), wav);
        assert!(parse_wav_response(&serde_json::json!({"ok": true})).is_err());
        assert!(parse_wav_response(&serde_json::json!({"wav_b64": ""})).is_err());
        assert!(parse_wav_response(&serde_json::json!({"wav_b64": "!!!"})).is_err());
    }

    #[test]
    fn settings_default_to_american_heart_and_configurable_speed() {
        let config = VoiceConfig::default();
        let settings = KokoroSettings::from_config(&config);
        assert_eq!(settings.voice, "af_heart");
        assert!((settings.speed - 1.0).abs() < 1e-6);
        assert_eq!(settings.model, "");

        let configured = VoiceConfig {
            tts_voice_id: "bf_emma".into(),
            rate: 350,
            kokoro_model: "/models/kokoro.onnx".into(),
            ..Default::default()
        };
        let settings = KokoroSettings::from_config(&configured);
        assert_eq!(settings.voice, "bf_emma");
        assert!((settings.speed - 2.0).abs() < 1e-6);
        assert_eq!(settings.model, "/models/kokoro.onnx");
    }

    #[test]
    fn probe_reports_ready_with_fake_helper_and_degraded_with_reason() {
        if crate::which("python3").is_none() {
            return;
        }
        let dir = tempfile::TempDir::new().unwrap();
        let script = write_script(&dir, FAKE_HELPER);
        let config = VoiceConfig {
            tts_provider: "kokoro".into(),
            kokoro_helper: Some(script),
            ..Default::default()
        };
        let status = probe_kokoro_tts(&config);
        assert!(matches!(status, StageStatus::Ready(_)), "{status:?}");
        let label = status.label();
        assert!(label.contains("fake_kokoro"), "{label}");
        assert!(label.contains("af_heart"), "{label}");

        let missing = write_script(&dir, MISSING_HELPER);
        let config = VoiceConfig {
            tts_provider: "kokoro".into(),
            kokoro_helper: Some(missing),
            ..Default::default()
        };
        let status = probe_kokoro_tts(&config);
        assert!(matches!(status, StageStatus::Degraded(_)), "{status:?}");
        let label = status.label();
        assert!(label.contains("not installed"), "{label}");
        assert!(label.contains("vikram voice"), "{label}");
    }

    #[test]
    fn probe_reports_missing_python_and_missing_model_paths() {
        let no_python = VoiceConfig {
            tts_provider: "kokoro".into(),
            kokoro_python: "vikram-no-such-python".into(),
            ..Default::default()
        };
        let status = probe_kokoro_tts(&no_python);
        assert!(matches!(status, StageStatus::Degraded(_)));
        assert!(status.label().contains("Python"), "{}", status.label());

        let no_model = VoiceConfig {
            tts_provider: "kokoro".into(),
            kokoro_model: "/nonexistent/kokoro.onnx".into(),
            ..Default::default()
        };
        let status = probe_kokoro_tts(&no_model);
        assert!(matches!(status, StageStatus::Degraded(_)));
        assert!(
            status.label().contains("does not exist"),
            "{}",
            status.label()
        );
    }

    #[test]
    fn synth_uses_persistent_helper_and_surfaces_protocol_errors() {
        if crate::which("python3").is_none() {
            return;
        }
        let dir = tempfile::TempDir::new().unwrap();
        let script = write_script(&dir, FAKE_HELPER);
        let config = VoiceConfig {
            tts_provider: "kokoro".into(),
            kokoro_helper: Some(script),
            ..Default::default()
        };
        let synth = KokoroSynth::from_config(&config).unwrap();
        synth.warm();
        let wav = synth.synthesize("hello").unwrap();
        assert_eq!(&wav[..4], b"RIFF");
        let second = synth.synthesize("again").unwrap();
        assert_eq!(wav, second);
        let err = synth.synthesize("explode").unwrap_err().to_string();
        assert!(err.contains("kokoro exploded"), "{err}");
        // Still alive after a protocol error.
        assert!(synth.synthesize("hello").is_ok());
    }

    #[test]
    fn cancellation_before_synthesis_sends_nothing() {
        let dir = tempfile::TempDir::new().unwrap();
        let script = write_script(&dir, "print('should not run')\n");
        let config = VoiceConfig {
            tts_provider: "kokoro".into(),
            kokoro_helper: Some(script),
            ..Default::default()
        };
        let synth = KokoroSynth::from_config(&config).unwrap();
        let cancel = CancelToken::new();
        cancel.cancel();
        assert!(matches!(
            synth.synthesize_cancellable("hello", &cancel),
            Err(VoiceError::Cancelled)
        ));
    }
}
