//! `vikram voice` — local voice I/O diagnostics and push-to-talk capture.
//!
//! This is a transport, not the assistant: `listen` prints a transcript and `say` speaks a string.
//! Neither sends anything to a model, so a missing microphone or helper cannot be mistaken for a
//! working voice round-trip.
//!
//! Every tunable lives in `<vikram home>/.vikram/voice.json`. `voice config` shows, prints, and
//! edits that file; the device, language, and gate flags on `listen`/`chat` override it for one
//! run and are written back afterwards, so the next run needs no flags.

use std::path::{Path, PathBuf};

use clap::{Args, Subcommand};
use vikram_contracts::SessionId;
use vikram_runtime::config::Config;
use vikram_voice::{
    ASR_QUANT_NAMES, AsrBackend, AsrEngineChoice, CactusPull, Hub, OPENAI_PATH, Recognizer,
    SttProvider, TtsProvider, VoiceConfig, VoiceError, VoiceRecognizer, VoiceSession,
    WavoRecognizer, asr_quant_name, cactus_status_lines, cactus_whistle_ready, probe, pull_cactus,
    stt_endpoint_of, stt_model_of, tts_base_of, tts_model_of, tts_voice_of,
};

use crate::chat;
use crate::presence::Presence;

#[derive(Debug, Subcommand)]
pub enum VoiceAction {
    /// Report which local voice helpers and models are available.
    Status {
        /// Whisper model to check, in addition to VIKRAM_ASR_MODEL.
        #[arg(long = "asr-model", value_name = "PATH")]
        asr_model: Option<PathBuf>,
    },
    /// Transcribe a 16 kHz mono WAV file and print the text. No microphone involved: the same
    /// engine the voice mode uses, so two models can be compared on one clip.
    Transcribe {
        /// WAV file to transcribe.
        #[arg(value_name = "WAV")]
        file: PathBuf,
        /// Model to use. Defaults to the configured one.
        #[arg(long = "asr-model", value_name = "PATH")]
        asr_model: Option<PathBuf>,
        /// Transcribe the same clip this many times in one process, so the second run shows the
        /// decode cost without the one-time model load.
        #[arg(long, value_name = "N", default_value_t = 1)]
        repeat: u32,
        /// Transcribe with this provider for this run only: `local` (the built-in model, the
        /// default), `webspeech` (free and keyless: your browser's Chrome speech engine, which
        /// records its own audio and ignores the file), `google`, `openai` or `custom`. Never
        /// saved — use `voice config set stt_provider` to keep it.
        #[arg(long, value_name = "BACKEND")]
        backend: Option<String>,
        /// Print one JSON object instead of prose: the text, the detected language when the
        /// engine names it, the clip's duration, and token timings when the engine exposes them.
        #[arg(long)]
        json: bool,
    },
    /// Record one utterance locally and print its transcript.
    Listen {
        /// Open an audio device for this invocation. Voice I/O is opt-in.
        #[arg(long)]
        enable: bool,
        /// Path to a downloaded Whisper ggml model. Defaults to VIKRAM_ASR_MODEL.
        #[arg(long = "asr-model", value_name = "PATH")]
        asr_model: Option<PathBuf>,
        /// Recording cap in milliseconds.
        #[arg(long, value_name = "MS")]
        max_record_ms: Option<u64>,
        /// Transcribe with this provider for this run only: `local` (the built-in model, the
        /// default), `webspeech` (free and keyless: your browser's Chrome speech engine),
        /// `google`, `openai` or `custom`. Never saved — use
        /// `voice config set stt_provider` to keep it.
        #[arg(long, value_name = "BACKEND")]
        backend: Option<String>,
        #[command(flatten)]
        overrides: OverrideArgs,
    },
    /// Speak a string through the local player.
    Say {
        /// Open an audio device for this invocation. Voice I/O is opt-in.
        #[arg(long)]
        enable: bool,
        /// Text to speak.
        text: Vec<String>,
        /// Piper voice model. Defaults to VIKRAM_TTS_VOICE.
        #[arg(long, value_name = "PATH")]
        voice: Option<PathBuf>,
        /// Speak with this provider for this run only: `vikram` (the local piper voice, the
        /// default), `elevenlabs`, `openai` or `custom` (needs the key named by
        /// `tts_api_key_env`). Never saved — use `voice config set tts_provider` to keep it.
        #[arg(long, value_name = "BACKEND")]
        backend: Option<String>,
    },
    /// Record one utterance, run it as a normal turn, and speak the reply.
    Chat {
        /// Open an audio device for this invocation. Voice I/O is opt-in.
        #[arg(long)]
        enable: bool,
        /// Path to a downloaded Whisper ggml model. Defaults to VIKRAM_ASR_MODEL.
        #[arg(long = "asr-model", value_name = "PATH")]
        asr_model: Option<PathBuf>,
        /// Recording cap in milliseconds.
        #[arg(long, value_name = "MS")]
        max_record_ms: Option<u64>,
        /// Piper voice model for the spoken reply. Defaults to VIKRAM_TTS_VOICE.
        #[arg(long, value_name = "PATH")]
        voice: Option<PathBuf>,
        /// Start a new session instead of continuing the most recent one.
        #[arg(long)]
        fresh: bool,
        #[command(flatten)]
        overrides: OverrideArgs,
    },
    /// List the audio input and output devices this machine offers. Names are what
    /// `voice config set voice.input_device` / `voice.output_device` accept.
    Devices {
        /// Print `{"inputs":[...],"outputs":[...]}` instead of the text listing.
        #[arg(long)]
        json: bool,
    },
    /// Show or change the saved voice configuration.
    Config {
        #[command(subcommand)]
        action: VoiceConfigAction,
    },
    /// Download a model by name, or list the ones already downloaded.
    Model {
        #[command(subcommand)]
        action: VoiceModelAction,
    },
    /// Download and configure the local voice stack (Cactus/Whisper + Piper). With `--asr
    /// cactus` the external Cactus engine is downloaded first and verified, then Whistle's
    /// weights; the saved engine is switched only because this command was asked to set the
    /// stack up.
    Setup {
        /// `auto` (Cactus if its engine and Whistle are already downloaded, else whisper),
        /// `cactus` or `cactus-whistle` (download the engine, then Whistle, through Vikram and
        /// activate Cactus), or a wavo hub name such as `whisper-base.en`.
        #[arg(long, default_value = "auto", value_name = "ASR")]
        asr: String,
        /// Ignored, kept for compatibility: wavo now publishes only the pinned Q8_0 file.
        #[arg(long, value_name = "QUANT")]
        quant: Option<String>,
        /// Piper voice (`locale-name-quality`), or `none` to leave TTS alone.
        #[arg(long, default_value = "en_US-lessac-medium", value_name = "VOICE")]
        tts: String,
        /// Do not download the Piper runtime; use the `piper` already on PATH.
        #[arg(long)]
        no_piper_runtime: bool,
        /// Accept the downloads without prompting.
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Debug, Subcommand)]
pub enum VoiceModelAction {
    /// Download one model file into the models folder, and print where it landed. A Cactus slug
    /// (`whistle`, `mirage`, `needle3`, or `all`) downloads the external Cactus engine first,
    /// then that model's weights from the publisher; downloading never changes the saved engine.
    Pull {
        /// Hub name, such as `whisper-base.en` — a name, not a path. Or a Cactus model:
        /// `whistle`, `mirage`, `needle3`, `all`.
        name: String,
        /// Ignored, kept for compatibility: wavo now publishes only the pinned Q8_0 file.
        #[arg(long, value_name = "QUANT")]
        quant: Option<String>,
    },
    /// List the wavo models in the models folder, with the size of each file.
    List,
}

#[derive(Debug, Subcommand)]
pub enum VoiceConfigAction {
    /// Print the saved config as JSON, and the file it was read from.
    Show,
    /// Print the config file path and nothing else, so it can be scripted.
    Path,
    /// Set one field, validate the result, and save it.
    Set {
        /// Field name: the JSON name, its kebab spelling, or a dotted path such as
        /// `voice.input_device` or `asr.language`.
        key: String,
        /// New value. `none` clears an optional field.
        value: String,
    },
}

/// Flags that override the saved config for one run. An absent flag is `None`, which is what keeps
/// the precedence honest: flag, then the saved file, then the built-in default.
#[derive(Debug, Clone, Default, PartialEq, Args)]
pub struct OverrideArgs {
    /// Whisper language code; `auto` lets whisper detect it.
    #[arg(long, value_name = "CODE")]
    pub language: Option<String>,
    /// Input device name, matched case-insensitively against the device list.
    #[arg(long, value_name = "NAME")]
    pub input_device: Option<String>,
    /// Output device name, matched case-insensitively against the device list.
    #[arg(long, value_name = "NAME")]
    pub output_device: Option<String>,
    /// RMS level a frame must clear to count as voiced (0-1).
    #[arg(long, value_name = "LEVEL")]
    pub threshold: Option<f32>,
    /// A voiced run shorter than this many milliseconds is a click, not a word.
    #[arg(long = "min-speech", value_name = "MS")]
    pub min_speech_ms: Option<u64>,
    /// How far above the measured noise floor a frame must sit to count as voiced.
    #[arg(long = "floor-ratio", value_name = "RATIO")]
    pub floor_ratio: Option<f32>,
}

impl OverrideArgs {
    fn is_empty(&self) -> bool {
        self.language.is_none()
            && self.input_device.is_none()
            && self.output_device.is_none()
            && self.threshold.is_none()
            && self.min_speech_ms.is_none()
            && self.floor_ratio.is_none()
    }

    fn apply(&self, config: &mut VoiceConfig) {
        if let Some(code) = &self.language {
            let code = code.trim();
            config.asr_language = if code.eq_ignore_ascii_case("auto") {
                None
            } else {
                Some(code.to_string())
            };
        }
        if let Some(name) = &self.input_device {
            config.input_device = Some(name.trim().to_string());
        }
        if let Some(name) = &self.output_device {
            config.output_device = Some(name.trim().to_string());
        }
        if let Some(level) = self.threshold {
            config.rms_threshold = level;
        }
        if let Some(ms) = self.min_speech_ms {
            config.min_speech_ms = ms;
        }
        if let Some(ratio) = self.floor_ratio {
            config.floor_ratio = ratio;
        }
    }

    /// The flags this run used, named by their config field so the saved line matches the file.
    fn summary(&self) -> String {
        let mut parts = Vec::new();
        if let Some(code) = &self.language {
            parts.push(format!("asr_language={code}"));
        }
        if let Some(name) = &self.input_device {
            parts.push(format!("input_device={name}"));
        }
        if let Some(name) = &self.output_device {
            parts.push(format!("output_device={name}"));
        }
        if let Some(level) = self.threshold {
            parts.push(format!("rms_threshold={level}"));
        }
        if let Some(ms) = self.min_speech_ms {
            parts.push(format!("min_speech_ms={ms}"));
        }
        if let Some(ratio) = self.floor_ratio {
            parts.push(format!("floor_ratio={ratio}"));
        }
        parts.join(", ")
    }
}

fn env_path(name: &str) -> Option<PathBuf> {
    std::env::var(name)
        .ok()
        .map(PathBuf::from)
        .filter(|path| !path.as_os_str().is_empty())
}

fn config(
    base: &VoiceConfig,
    enable: bool,
    asr_model: Option<PathBuf>,
    voice: Option<PathBuf>,
    max_record_ms: Option<u64>,
    overrides: &OverrideArgs,
) -> VoiceConfig {
    let mut config = base.clone();
    config.enabled = enable || base.enabled;
    if let Some(path) = asr_model.or_else(|| env_path("VIKRAM_ASR_MODEL")) {
        config.asr_model = path;
    }
    if let Some(path) = voice.or_else(|| env_path("VIKRAM_TTS_VOICE")) {
        config.tts_voice = Some(path);
    }
    if let Some(ms) = max_record_ms {
        config.max_record_ms = ms;
    }
    overrides.apply(&mut config);
    config
}

/// SIGINT during a voice turn cancels the session instead of killing the process; when the turn
/// ends, the previous handler is restored. The handler itself only flips an atomic flag — the
/// watcher thread does the token flip, so nothing unsafe happens under the signal.
#[cfg(unix)]
mod interrupt {
    use std::sync::atomic::{AtomicBool, Ordering};
    use vikram_voice::CancelToken;

    static TRIGGERED: AtomicBool = AtomicBool::new(false);
    static STOP: AtomicBool = AtomicBool::new(false);

    unsafe extern "C" fn on_sigint(_: libc::c_int) {
        TRIGGERED.store(true, Ordering::SeqCst);
    }

    pub struct Guard {
        previous: libc::sighandler_t,
        watcher: Option<std::thread::JoinHandle<()>>,
    }

    impl Guard {
        pub fn install(token: CancelToken) -> Self {
            let previous =
                unsafe { libc::signal(libc::SIGINT, on_sigint as *const () as libc::sighandler_t) };
            TRIGGERED.store(false, Ordering::SeqCst);
            STOP.store(false, Ordering::SeqCst);
            let watcher = std::thread::spawn(move || {
                loop {
                    if STOP.load(Ordering::SeqCst) {
                        return;
                    }
                    if TRIGGERED.swap(false, Ordering::SeqCst) {
                        token.cancel();
                        return;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
            });
            Self {
                previous,
                watcher: Some(watcher),
            }
        }
    }

    impl Drop for Guard {
        fn drop(&mut self) {
            unsafe { libc::signal(libc::SIGINT, self.previous) };
            STOP.store(true, Ordering::SeqCst);
            if let Some(watcher) = self.watcher.take() {
                let _ = watcher.join();
            }
        }
    }
}

fn report_notes(session: &mut VoiceSession) {
    for note in session.status().notes {
        eprintln!("voice: {note}");
    }
}

/// The most of a reply the local synthesizer is asked to read. A turn can produce pages; reading
/// all of them buries the answer in narration, so the voice stops at the last sentence inside the
/// budget and the rest stays on screen.
const SPOKEN_MAX_BYTES: usize = 1_200;

/// The part of `reply` worth hearing: whole and under budget, cut at a sentence end when it has to
/// be cut at all.
pub(crate) fn speakable(reply: &str) -> &str {
    if reply.len() <= SPOKEN_MAX_BYTES {
        return reply.trim();
    }
    let mut end = SPOKEN_MAX_BYTES;
    while end > 0 && !reply.is_char_boundary(end) {
        end -= 1;
    }
    let slice = &reply[..end];
    match slice.rfind(['.', '!', '?', '\n']) {
        Some(pos) => &slice[..=pos],
        None => slice.trim(),
    }
}

/// The field names the config file actually uses, read off the struct so the accepted-key list
/// cannot drift from the JSON.
fn config_keys() -> Vec<String> {
    match serde_json::to_value(VoiceConfig::default()) {
        Ok(serde_json::Value::Object(map)) => map.keys().cloned().collect(),
        _ => Vec::new(),
    }
}

fn unknown_key(key: &str) -> String {
    format!(
        "unknown voice config key {key:?}; valid keys: {}",
        config_keys().join(", ")
    )
}

/// Accept the JSON name, the kebab spelling a flag uses, and a dotted path such as
/// `voice.input_device` or `asr.language`.
fn normalize_key(key: &str) -> String {
    let key = key.trim().to_ascii_lowercase();
    let stripped = key
        .strip_prefix("voice.")
        .or_else(|| key.strip_prefix("voice_"))
        .unwrap_or(&key);
    stripped.replace(['.', '-'], "_")
}

fn parse_bool(key: &str, value: &str) -> Result<bool, String> {
    match value.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "on" => Ok(true),
        "false" | "0" | "no" | "off" => Ok(false),
        other => Err(format!("{key}: expected true or false, got {other:?}")),
    }
}

fn parse_u64(key: &str, value: &str) -> Result<u64, String> {
    value
        .trim()
        .parse::<u64>()
        .map_err(|_| format!("{key}: expected a whole number, got {value:?}"))
}

fn parse_u16(key: &str, value: &str) -> Result<u16, String> {
    value.trim().parse::<u16>().map_err(|_| {
        format!(
            "{key}: expected a whole number up to {}, got {value:?}",
            u16::MAX
        )
    })
}

fn parse_f32(key: &str, value: &str) -> Result<f32, String> {
    let parsed = value
        .trim()
        .parse::<f32>()
        .map_err(|_| format!("{key}: expected a number, got {value:?}"))?;
    if !parsed.is_finite() {
        return Err(format!("{key}: expected a finite number, got {value:?}"));
    }
    Ok(parsed)
}

fn required_text(key: &str, value: &str) -> Result<String, String> {
    let text = value.trim();
    if text.is_empty() {
        return Err(format!("{key}: expected a non-empty value"));
    }
    Ok(text.to_string())
}

/// `none`, `null`, and the empty string all clear an optional field.
fn optional_text(value: &str) -> Option<String> {
    let text = value.trim();
    if text.is_empty() || text.eq_ignore_ascii_case("none") || text.eq_ignore_ascii_case("null") {
        return None;
    }
    Some(text.to_string())
}

fn render_path(path: &Path) -> String {
    if path.as_os_str().is_empty() {
        "none".into()
    } else {
        path.display().to_string()
    }
}

fn render_optional_text(value: &Option<String>) -> String {
    value.clone().unwrap_or_else(|| "none".into())
}

fn render_optional_path(value: &Option<PathBuf>) -> String {
    value
        .as_ref()
        .map(|path| render_path(path))
        .unwrap_or_else(|| "none".into())
}

fn set_field<T>(
    slot: &mut T,
    value: T,
    render: impl FnOnce(&T) -> String,
) -> Result<String, String> {
    *slot = value;
    Ok(render(slot))
}

pub(crate) fn apply_setting(
    config: &mut VoiceConfig,
    key: &str,
    value: &str,
) -> Result<String, String> {
    match key {
        "enabled" => set_field(&mut config.enabled, parse_bool(key, value)?, |v| {
            v.to_string()
        }),
        "stt_enabled" => set_field(&mut config.stt_enabled, parse_bool(key, value)?, |v| {
            v.to_string()
        }),
        "tts_enabled" => set_field(&mut config.tts_enabled, parse_bool(key, value)?, |v| {
            v.to_string()
        }),
        // The switch that lets Whistle, Mirage and Needle 3 run at all. A value that is not a
        // bool is refused before anything is written.
        "cactus_enabled" => set_field(&mut config.cactus_enabled, parse_bool(key, value)?, |v| {
            v.to_string()
        }),
        // Energy-triggered barge-in (companion ears). Opt-in on purpose: on open speakers
        // the microphone hears the reply itself, so this is a headphones switch.
        "barge_in" => set_field(&mut config.barge_in, parse_bool(key, value)?, |v| {
            v.to_string()
        }),
        "capture_helper" => set_field(
            &mut config.capture_helper,
            required_text(key, value)?,
            |v| v.clone(),
        ),
        "capture_fallback" => set_field(
            &mut config.capture_fallback,
            required_text(key, value)?,
            |v| v.clone(),
        ),
        "asr_model" => set_field(&mut config.asr_model, PathBuf::from(value.trim()), |v| {
            render_path(v)
        }),
        "asr_engine" => {
            let engine = AsrEngineChoice::parse(value).ok_or_else(|| {
                format!(
                    "asr_engine: expected one of {}, got {value:?}",
                    AsrEngineChoice::NAMES
                )
            })?;
            set_field(&mut config.asr_engine, engine, |v| v.to_string())
        }
        "asr_quant" => {
            let quant = asr_quant_name(value).ok_or_else(|| {
                format!(
                    "asr_quant: unknown quantization {:?}; supported: {}",
                    value.trim(),
                    ASR_QUANT_NAMES
                )
            })?;
            set_field(&mut config.asr_quant, quant.to_string(), |v| v.clone())
        }
        "asr_backend" => {
            let backend = AsrBackend::parse(value).ok_or_else(|| {
                format!("asr_backend: expected one of vulkan, auto, cpu, got {value:?}")
            })?;
            set_field(&mut config.asr_backend, backend.as_str().to_string(), |v| {
                v.clone()
            })
        }
        "models_dir" => set_field(
            &mut config.models_dir,
            optional_text(value).map(PathBuf::from),
            render_optional_path,
        ),
        "asr_language" => set_field(
            &mut config.asr_language,
            optional_text(value),
            render_optional_text,
        ),
        // Not `required_text`: clearing the list is a legitimate choice, and an empty value is
        // how you clear it.
        "asr_keywords" => set_field(&mut config.asr_keywords, value.trim().to_string(), |v| {
            v.clone()
        }),
        "asr_timeout_secs" => {
            set_field(&mut config.asr_timeout_secs, parse_u64(key, value)?, |v| {
                v.to_string()
            })
        }
        "tts_helper" => set_field(&mut config.tts_helper, required_text(key, value)?, |v| {
            v.clone()
        }),
        "tts_fallback" => set_field(&mut config.tts_fallback, required_text(key, value)?, |v| {
            v.clone()
        }),
        "tts_voice" => set_field(
            &mut config.tts_voice,
            optional_text(value).map(PathBuf::from),
            render_optional_path,
        ),
        "tts_language" => set_field(
            &mut config.tts_language,
            optional_text(value),
            render_optional_text,
        ),
        "stt_provider" | "stt_backend" => {
            let provider = SttProvider::parse(value).ok_or_else(|| {
                format!(
                    "stt_provider: expected one of {}, got {value:?}",
                    SttProvider::NAMES
                )
            })?;
            set_field(
                &mut config.stt_provider,
                provider.as_str().to_string(),
                |v| v.clone(),
            )
        }
        "stt_base_url" => set_field(&mut config.stt_base_url, value.trim().to_string(), |v| {
            v.clone()
        }),
        "stt_model" => set_field(&mut config.stt_model, value.trim().to_string(), |v| {
            v.clone()
        }),
        "stt_api_key_env" => set_field(
            &mut config.stt_api_key_env,
            required_text(key, value)?,
            |v| v.clone(),
        ),
        "stt_language" => set_field(&mut config.stt_language, required_text(key, value)?, |v| {
            v.clone()
        }),
        "tts_provider" | "tts_backend" => {
            let provider = TtsProvider::parse(value).ok_or_else(|| {
                format!(
                    "tts_provider: expected one of {}, got {value:?}",
                    TtsProvider::NAMES
                )
            })?;
            set_field(
                &mut config.tts_provider,
                provider.as_str().to_string(),
                |v| v.clone(),
            )
        }
        "tts_base_url" => set_field(&mut config.tts_base_url, value.trim().to_string(), |v| {
            v.clone()
        }),
        "tts_api_key_env" => set_field(
            &mut config.tts_api_key_env,
            required_text(key, value)?,
            |v| v.clone(),
        ),
        "tts_voice_id" => set_field(&mut config.tts_voice_id, value.trim().to_string(), |v| {
            v.clone()
        }),
        "tts_model" => set_field(&mut config.tts_model, required_text(key, value)?, |v| {
            v.clone()
        }),
        "player_helper" => set_field(&mut config.player_helper, required_text(key, value)?, |v| {
            v.clone()
        }),
        "player_fallback" => set_field(
            &mut config.player_fallback,
            required_text(key, value)?,
            |v| v.clone(),
        ),
        "max_record_ms" => set_field(&mut config.max_record_ms, parse_u64(key, value)?, |v| {
            v.to_string()
        }),
        "sample_rate" => set_field(&mut config.sample_rate, parse_u16(key, value)?, |v| {
            v.to_string()
        }),
        "rms_threshold" => set_field(&mut config.rms_threshold, parse_f32(key, value)?, |v| {
            v.to_string()
        }),
        "hangover_ms" => set_field(&mut config.hangover_ms, parse_u64(key, value)?, |v| {
            v.to_string()
        }),
        "min_speech_ms" => set_field(&mut config.min_speech_ms, parse_u64(key, value)?, |v| {
            v.to_string()
        }),
        "floor_ratio" => set_field(&mut config.floor_ratio, parse_f32(key, value)?, |v| {
            v.to_string()
        }),
        "input_device" => set_field(
            &mut config.input_device,
            optional_text(value),
            render_optional_text,
        ),
        "output_device" => set_field(
            &mut config.output_device,
            optional_text(value),
            render_optional_text,
        ),
        other => set_untyped(config, other, value),
    }
}

/// Set a field this command has no typed arm for, using the JSON type the file already holds.
/// Keeps `set` working when the config grows a field: the key must exist in the file, so a typo is
/// still an unknown key, and a value the field's own type refuses leaves the config untouched.
fn set_untyped(config: &mut VoiceConfig, key: &str, value: &str) -> Result<String, String> {
    let document = serde_json::to_value(&*config).map_err(|err| format!("{key}: {err}"))?;
    let Some(slot) = document.get(key) else {
        return Err(unknown_key(key));
    };
    let replacement = match slot {
        serde_json::Value::Bool(_) => serde_json::Value::Bool(parse_bool(key, value)?),
        serde_json::Value::Number(number) if number.is_f64() => {
            serde_json::Value::from(parse_f32(key, value)?)
        }
        serde_json::Value::Number(_) => serde_json::Value::from(parse_u64(key, value)?),
        serde_json::Value::Null => match optional_text(value) {
            Some(text) => serde_json::Value::String(text),
            None => serde_json::Value::Null,
        },
        _ => serde_json::Value::String(value.trim().to_string()),
    };
    let mut document = document;
    if let Some(object) = document.as_object_mut() {
        object.insert(key.to_string(), replacement.clone());
    }
    *config = serde_json::from_value(document).map_err(|err| format!("{key}: {err}"))?;
    Ok(render_any(&replacement))
}

fn render_any(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::String(text) => text.clone(),
        serde_json::Value::Null => "none".into(),
        other => other.to_string(),
    }
}

fn set(key: &str, value: &str) -> Result<(), String> {
    let field = normalize_key(key);
    let mut config = VoiceConfig::load().map_err(|err| err.to_string())?;
    let rendered = apply_setting(&mut config, &field, value)?;
    config.validate().map_err(|err| format!("{field}: {err}"))?;
    let path = config.save().map_err(|err| err.to_string())?;
    println!("{field} = {rendered}");
    println!("saved to {}", path.display());
    Ok(())
}

/// A one-run backend override: `--backend elevenlabs` for this invocation only. The saved
/// `tts_provider` is never touched, because a voice someone is trying out is not a decision.
fn apply_backend(config: &mut VoiceConfig, backend: Option<&str>) -> Result<(), String> {
    let Some(value) = backend else {
        return Ok(());
    };
    let backend = TtsProvider::parse(value)
        .ok_or_else(|| format!("--backend `{value}` is not one of: {}", TtsProvider::NAMES))?;
    config.tts_provider = backend.as_str().to_string();
    Ok(())
}

/// The same one-run override for transcription: `voice transcribe --backend google` changes
/// nothing on disk.
fn apply_stt_backend(config: &mut VoiceConfig, backend: Option<&str>) -> Result<(), String> {
    let Some(value) = backend else {
        return Ok(());
    };
    let provider = SttProvider::parse(value)
        .ok_or_else(|| format!("--backend `{value}` is not one of: {}", SttProvider::NAMES))?;
    config.stt_provider = provider.as_str().to_string();
    Ok(())
}

/// The line `voice status` prints for speech: which provider is live, every provider the build
/// offers, and — for a cloud provider — the endpoint and model in use. The key itself is never
/// printed, only the name of the variable that holds it.
fn tts_backend_line(config: &VoiceConfig) -> String {
    const AVAILABLE: &str = "available: vikram | elevenlabs | openai | custom";
    match TtsProvider::parse(&config.tts_provider) {
        Some(TtsProvider::Vikram) => format!("tts backend: vikram ({AVAILABLE})"),
        Some(provider) => {
            let base = tts_base_of(config).unwrap_or_else(|err| err.to_string());
            let endpoint = match provider {
                TtsProvider::ElevenLabs => format!("{}/<voice id>", base.trim_end_matches('/')),
                _ => format!("{}{OPENAI_PATH}", base.trim_end_matches('/')),
            };
            let voice = tts_voice_of(config);
            let voice = if voice.is_empty() {
                "<voice id not set>".to_string()
            } else {
                voice
            };
            format!(
                "tts backend: {} ({AVAILABLE}) — {endpoint}, model {}, voice {voice}, key from ${}",
                provider.as_str(),
                tts_model_of(config),
                config.tts_api_key_env.trim()
            )
        }
        None => format!(
            "tts backend: {} is not one of: {} — the vikram voice is used",
            config.tts_provider.trim(),
            TtsProvider::NAMES
        ),
    }
}

/// The same line for transcription, so both directions are discoverable in one place.
fn stt_backend_line(config: &VoiceConfig) -> String {
    const AVAILABLE: &str = "available: local | webspeech | google | openai | custom";
    match SttProvider::parse(&config.stt_provider) {
        Some(SttProvider::Local) => format!("stt backend: local ({AVAILABLE})"),
        Some(SttProvider::WebSpeech) => format!(
            "stt backend: webspeech ({AVAILABLE}) — {WEBSESPEECH_DESCRIPTION}, language {}, \
             timeout {} ms",
            config.stt_language.trim(),
            config.webspeech_timeout_ms
        ),
        Some(provider) => {
            let endpoint = stt_endpoint_of(config).unwrap_or_else(|err| err.to_string());
            let model = stt_model_of(config);
            let model = if model.is_empty() {
                "auto".to_string()
            } else {
                model
            };
            format!(
                "stt backend: {} ({AVAILABLE}) — {endpoint}, model {model}, language {}, key from ${}",
                provider.as_str(),
                config.stt_language.trim(),
                config.stt_api_key_env.trim()
            )
        }
        None => format!(
            "stt backend: {} is not one of: {} — the built-in model is used",
            config.stt_provider.trim(),
            SttProvider::NAMES
        ),
    }
}

/// The one-line description of the optional keyless path, so `voice status` names it without
/// the operator having to read the docs first.
const WEBSESPEECH_DESCRIPTION: &str = "free, keyless, uses your browser's Chrome speech engine";

/// The line that names `webspeech` in every `voice status`: what it is, and where the audio goes.
/// Selected or not, an operator who has never heard of it should be able to find it here.
fn webspeech_line(config: &VoiceConfig) -> String {
    let selected = SttProvider::parse(&config.stt_provider) == Some(SttProvider::WebSpeech);
    let state = if selected { "selected" } else { "available" };
    format!(
        "webspeech: {state} — {WEBSESPEECH_DESCRIPTION}; needs Chrome or Edge with Google speech \
         enabled, and the audio goes to Google from the browser (local never leaves the machine)"
    )
}

/// The master switch for every Cactus model, and the engine that will actually transcribe. With
/// the switch off and `cactus` selected there is no effective engine: the voice path refuses
/// rather than silently answering with wavo.
fn cactus_line(config: &VoiceConfig) -> String {
    let state = if config.cactus_enabled {
        "on (Whistle, Mirage, Needle 3)"
    } else {
        "off (vikram voice config set cactus_enabled true)"
    };
    let engine = match (config.cactus_enabled, config.asr_engine) {
        (false, AsrEngineChoice::Cactus) => "none — cactus is switched off".to_string(),
        (_, choice) => choice.to_string(),
    };
    format!("cactus models: {state}; asr engine: {engine}")
}

fn render_path_line() -> String {
    VoiceConfig::config_path().display().to_string()
}
fn render_show() -> Result<String, String> {
    let config = VoiceConfig::load().map_err(|err| err.to_string())?;
    let json = serde_json::to_string_pretty(&config).map_err(|err| err.to_string())?;
    Ok(format!("path: {}\n{json}\n", render_path_line()))
}

/// Where a download lands and a listing looks: `models_dir`, else `<vikram home>/models`, the
/// same root the engine resolves a hub name in.
fn models_root(config: &VoiceConfig) -> PathBuf {
    config
        .models_dir
        .clone()
        .unwrap_or_else(vikram_voice::models_dir)
}

/// Refuse an unknown `--quant`, and say plainly that a known one no longer selects a file:
/// wavo's hub publishes only the pinned Q8_0 file per model now, so the flag is accepted for
/// compatibility (older scripts keep running) and otherwise ignored.
fn ignored_quant(requested: Option<&str>, config_quant: &str) -> Result<(), String> {
    let value = requested.unwrap_or(config_quant);
    let name = asr_quant_name(value).ok_or_else(|| {
        format!(
            "unknown quantization {:?}; supported: {}",
            value.trim(),
            ASR_QUANT_NAMES
        )
    })?;
    if name != "q8_0" {
        eprintln!(
            "voice: quantization {name} is ignored; wavo now publishes only the pinned q8_0 file"
        );
    }
    Ok(())
}

/// The Cactus slug a pull name stands for, when it is one. The wavo hub has no model under
/// any of these names (its catalog is lookup-tested in `vikram-voice`), so a routing miss
/// here can never shadow a hub pull.
fn cactus_pull_slug(name: &str) -> Option<&'static str> {
    match name.trim().to_ascii_lowercase().as_str() {
        "whistle" => Some("whistle"),
        "mirage" => Some("mirage"),
        "needle3" => Some("needle3"),
        "all" => Some("all"),
        _ => None,
    }
}

fn file_mb(path: &Path) -> f64 {
    let size = std::fs::metadata(path).map(|meta| meta.len()).unwrap_or(0);
    size as f64 / 1_000_000.0
}

/// Pull the external Cactus plugin through Vikram: the engine is fetched
/// and verified first, then the requested weights, and the ready lines
/// print in that order. Already-present pieces are reported as present,
/// not re-downloaded.
fn pull_cactus_cli(slug: &str) -> Result<CactusPull, String> {
    let mut shown = 0u64;
    let mut last_total = 0u64;
    eprintln!("voice: cactus engine first, then the {slug} model(s)");
    let pulled = pull_cactus(slug, |done, total| {
        if total != last_total {
            shown = 0;
            last_total = total;
        }
        let total = total.max(1);
        let percent = done.saturating_mul(100) / total;
        if percent >= shown + 10 || (percent == 100 && shown < 100) {
            shown = percent;
            eprintln!("voice: {percent}% of {} MB", total / 1_000_000);
        }
    })
    .map_err(|err| err.to_string())?;
    println!(
        "cactus engine: ready {} ({:.1} MB){}",
        pulled.engine_library.display(),
        file_mb(&pulled.engine_library),
        if pulled.engine_already_present {
            " (already present)"
        } else {
            ""
        }
    );
    for model in &pulled.models {
        println!(
            "cactus {}: ready {} ({:.1} MB){}",
            model.slug,
            model.path.display(),
            file_mb(&model.path),
            if model.already_present {
                " (already present)"
            } else {
                ""
            }
        );
    }
    Ok(pulled)
}

/// What a download alone does not do: activate. The exact saved-config
/// commands that turn each downloaded piece on, printed after a pull so
/// the operator's current engine (say, GigaAM through wavo) keeps running
/// until they choose otherwise.
fn cactus_activation_lines(slug: &str) -> Vec<String> {
    let whistle = || {
        vec![
            "activate whistle for voice (optional; your saved engine is unchanged):".to_string(),
            "  vikram voice config set asr_engine cactus".to_string(),
            "  vikram voice config set cactus_enabled true".to_string(),
        ]
    };
    let mirage = || {
        vec![
            "activate mirage for computer.look (optional; your saved engine is unchanged):"
                .to_string(),
            "  vikram voice config set cactus_enabled true".to_string(),
        ]
    };
    let needle3 = || {
        vec![
            "needle3 is ready; no built-in Vikram consumer uses it yet \
             (Cactus::open_router in vikram-cactus is the entry point)"
                .to_string(),
        ]
    };
    match slug {
        "whistle" => whistle(),
        "mirage" => mirage(),
        "needle3" => needle3(),
        "all" => {
            let mut lines = whistle();
            lines.extend(mirage());
            lines.extend(needle3());
            lines
        }
        _ => Vec::new(),
    }
}

/// `vikram voice model pull|list`. The models folder is the Hub cache in its own layout, so a
/// pull here is one `hf` also sees, and the engine finds the file without downloading again.
/// A Cactus slug instead pulls the external engine and weights into the Cactus cache layout.
fn model_command(action: VoiceModelAction) -> Result<(), String> {
    let config = VoiceConfig::load().map_err(|err| err.to_string())?;
    let dir = models_root(&config);
    match action {
        VoiceModelAction::Pull { name, quant } => {
            if let Some(slug) = cactus_pull_slug(&name) {
                pull_cactus_cli(slug)?;
                for line in cactus_activation_lines(slug) {
                    println!("{line}");
                }
                return Ok(());
            }
            ignored_quant(quant.as_deref(), &config.asr_quant)?;
            eprintln!("voice: pulling {name} (q8_0) into {}", dir.display());
            let mut shown = 0;
            let path = Hub::at(&dir)
                .pull(&name, |progress| {
                    let total = progress.total.max(1);
                    let percent = progress.done.saturating_mul(100) / total;
                    if percent >= shown + 10 || (percent == 100 && shown < 100) {
                        shown = percent;
                        eprintln!("voice: {percent}% of {} MB", total / 1_000_000);
                    }
                    std::ops::ControlFlow::Continue(())
                })
                .map_err(|err| err.to_string())?;
            let size = std::fs::metadata(&path).map(|meta| meta.len()).unwrap_or(0);
            println!("{}", path.display());
            println!("{size} bytes ({:.1} MB)", size as f64 / 1_000_000.0);
            Ok(())
        }
        VoiceModelAction::List => {
            let files = Hub::at(&dir).downloaded();
            if files.is_empty() {
                println!("no wavo models under {}", dir.display());
                println!("pull one: vikram voice model pull whisper-base.en");
            } else {
                for (model, path) in files {
                    let size = std::fs::metadata(&path).map(|meta| meta.len()).unwrap_or(0);
                    let quant = if model.vad() { "f16" } else { "q8_0" };
                    println!(
                        "{:<20} {:<7} {:>7.1} MB  {}",
                        model.name,
                        quant,
                        size as f64 / 1_000_000.0,
                        path.display()
                    );
                }
            }
            for line in cactus_status_lines(&config) {
                println!("{line}");
            }
            Ok(())
        }
    }
}

/// Download and configure a working local stack. An explicit `--asr cactus` downloads the
/// external Cactus engine first, verifies it, then Whistle's weights through Vikram, and
/// activates Cactus; `auto` picks Cactus only when engine and Whistle are already downloaded,
/// otherwise a wavo Whisper model is pulled. Piper is installed beside the models when it is
/// not already on `PATH`.
fn setup_command(
    asr: &str,
    quant: Option<&str>,
    tts: &str,
    no_piper_runtime: bool,
    yes: bool,
) -> Result<(), String> {
    let mut config = VoiceConfig::load().map_err(|err| err.to_string())?;
    let requested = asr.trim().to_ascii_lowercase();
    let use_cactus = match requested.as_str() {
        "auto" => cactus_whistle_ready(&config),
        "cactus" | "cactus-whistle" => true,
        _ => false,
    };
    let whisper = if requested.is_empty()
        || requested == "auto"
        || requested == "cactus"
        || requested == "cactus-whistle"
    {
        vikram_voice::DEFAULT_MODEL
    } else {
        asr.trim()
    };
    if !yes {
        confirm_downloads(use_cactus, whisper, tts)?;
    }

    if use_cactus {
        pull_cactus_cli("whistle")?;
        config.asr_engine = AsrEngineChoice::Cactus;
        config.cactus_enabled = true;
        config.asr_model = PathBuf::new();
        println!("asr: cactus (whistle)");
    } else {
        let dir = models_root(&config);
        ignored_quant(quant, &config.asr_quant)?;
        eprintln!("voice: pulling {whisper} (q8_0) into {}", dir.display());
        let path = Hub::at(&dir)
            .pull(whisper, |_| std::ops::ControlFlow::Continue(()))
            .map_err(|err| err.to_string())?;
        config.asr_engine = AsrEngineChoice::Wavo;
        config.cactus_enabled = false;
        config.asr_quant = "q8_0".into();
        config.asr_model = path.clone();
        println!("asr: whisper {whisper} ({})", path.display());
    }

    if !tts.eq_ignore_ascii_case("none") {
        let voices = models_root(&config).join("piper");
        std::fs::create_dir_all(&voices)
            .map_err(|error| format!("cannot create {}: {error}", voices.display()))?;
        let voice = download_piper_voice(tts, &voices)?;
        let helper = if vikram_voice::which("piper").is_some() {
            // A system Piper is preferable to a second copy; don't download one.
            "piper".to_owned()
        } else if no_piper_runtime {
            return Err(
                "piper is not on PATH and --no-piper-runtime was given; install it or drop the \
                 flag"
                    .to_owned(),
            );
        } else {
            install_piper()?.display().to_string()
        };
        config.tts_voice = Some(voice.clone());
        config.tts_helper = helper;
        config.tts_provider = "vikram".to_owned();
        config.tts_enabled = true;
        println!("tts: piper {tts} ({})", voice.display());
    }

    config.enabled = true;
    let saved = config.save().map_err(|err| err.to_string())?;
    println!("saved {}", saved.display());
    let status = probe(&config);
    for line in status.lines() {
        println!("{line}");
    }
    println!("next: vikram voice say --enable \"hello\"");
    Ok(())
}

fn confirm_downloads(cactus: bool, whisper: &str, tts: &str) -> Result<(), String> {
    use std::io::{IsTerminal, Write};
    if !std::io::stdin().is_terminal() {
        return Err("pass --yes to accept the downloads when stdin is not a terminal".to_owned());
    }
    println!("voice setup will download:");
    if cactus {
        println!("  ASR  Cactus engine first, then Whistle weights (downloaded by Vikram)");
    } else {
        println!("  ASR  wavo Whisper {whisper}");
    }
    if !tts.eq_ignore_ascii_case("none") {
        println!("  TTS  Piper {tts}, and the Piper runtime if it is not on PATH");
    }
    print!("proceed? [y/N] ");
    std::io::stdout()
        .flush()
        .map_err(|error| error.to_string())?;
    let mut answer = String::new();
    std::io::stdin()
        .read_line(&mut answer)
        .map_err(|error| error.to_string())?;
    if matches!(answer.trim(), "y" | "Y" | "yes" | "YES") {
        Ok(())
    } else {
        Err("cancelled".to_owned())
    }
}

/// `https://huggingface.co/rhasspy/piper-voices/...` for a `locale-name-quality` voice. Pure so
/// the URL shape is tested without a download.
fn piper_urls(name: &str) -> Result<(String, String), String> {
    let parts: Vec<&str> = name.split('-').collect();
    if parts.len() != 3 || !parts[0].contains('_') || parts[1].is_empty() || parts[2].is_empty() {
        return Err(format!(
            "voice `{name}` is not `locale-name-quality`, e.g. en_US-lessac-medium"
        ));
    }
    let locale = parts[0];
    let language = locale.split('_').next().unwrap_or(locale);
    let base = format!(
        "https://huggingface.co/rhasspy/piper-voices/resolve/main/{language}/{locale}/{}/{}/{name}.onnx",
        parts[1], parts[2]
    );
    Ok((base.clone(), format!("{base}.json")))
}

fn download_piper_voice(name: &str, dir: &Path) -> Result<PathBuf, String> {
    let (onnx_url, json_url) = piper_urls(name)?;
    let onnx = dir.join(format!("{name}.onnx"));
    let json = dir.join(format!("{name}.onnx.json"));
    if !onnx.is_file() {
        download(&onnx_url, &onnx)?;
    }
    if !json.is_file() {
        download(&json_url, &json)?;
    }
    Ok(onnx)
}

fn download(url: &str, destination: &Path) -> Result<(), String> {
    if let Some(parent) = destination.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("cannot create {}: {error}", parent.display()))?;
    }
    eprintln!("voice: downloading {url}");
    let status = std::process::Command::new("curl")
        .args(["-fL", "--retry", "2", "-o"])
        .arg(destination)
        .arg(url)
        .status()
        .map_err(|error| format!("cannot run curl: {error}"))?;
    if !status.success() {
        return Err(format!("download failed: {url}"));
    }
    let size = std::fs::metadata(destination)
        .map(|meta| meta.len())
        .unwrap_or(0);
    if size == 0 {
        return Err(format!(
            "download wrote an empty file: {}",
            destination.display()
        ));
    }
    Ok(())
}

/// The prebuilt Piper release for this platform. Windows has a zip that this build does not
/// extract; the message says so instead of pretending.
fn piper_release() -> Option<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("linux", "x86_64") => Some(
            "https://github.com/rhasspy/piper/releases/download/2023.11.14-2/piper_linux_x86_64.tar.gz",
        ),
        ("linux", "aarch64") => Some(
            "https://github.com/rhasspy/piper/releases/download/2023.11.14-2/piper_linux_aarch64.tar.gz",
        ),
        ("macos", "aarch64") => Some(
            "https://github.com/rhasspy/piper/releases/download/2023.11.14-2/piper_macos_aarch64.tar.gz",
        ),
        ("macos", "x86_64") => Some(
            "https://github.com/rhasspy/piper/releases/download/2023.11.14-2/piper_macos_x64.tar.gz",
        ),
        _ => None,
    }
}

/// Unpack Piper under `$VIKRAM_HOME/tools/piper` and return the wrapper that sets the library and
/// data paths before exec'ing it. The wrapper is what `tts_helper` points at, so the existing
/// synth path needs no special case.
fn install_piper() -> Result<PathBuf, String> {
    let root = vikram_runtime::config::vikram_home()
        .join("tools")
        .join("piper");
    let wrapper = root.join("piper-wrapper");
    if wrapper.is_file() {
        return Ok(wrapper);
    }
    let url = piper_release().ok_or_else(|| {
        "no prebuilt Piper for this platform; install piper and rerun with --no-piper-runtime"
            .to_owned()
    })?;
    let tools = root.parent().expect("tools path has a parent");
    std::fs::create_dir_all(tools)
        .map_err(|error| format!("cannot create {}: {error}", tools.display()))?;
    let archive = tools.join("piper.tar.gz");
    download(url, &archive)?;
    let status = std::process::Command::new("tar")
        .arg("xzf")
        .arg(&archive)
        .arg("-C")
        .arg(tools)
        .status()
        .map_err(|error| format!("cannot run tar: {error}"))?;
    let _ = std::fs::remove_file(&archive);
    if !status.success() || !root.join("piper").is_file() {
        return Err("the Piper archive did not contain piper/piper".to_owned());
    }
    let script = "#!/bin/sh\n\
DIR=$(CDPATH= cd -- \"$(dirname -- \"$0\")\" && pwd)\n\
export LD_LIBRARY_PATH=\"$DIR${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}\"\n\
export DYLD_LIBRARY_PATH=\"$DIR${DYLD_LIBRARY_PATH:+:$DYLD_LIBRARY_PATH}\"\n\
export ESPEAK_DATA_PATH=\"$DIR/espeak-ng-data\"\n\
exec \"$DIR/piper\" \"$@\"\n";
    std::fs::write(&wrapper, script)
        .map_err(|error| format!("cannot write {}: {error}", wrapper.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755));
    }
    Ok(wrapper)
}

pub fn config_command(action: VoiceConfigAction) -> Result<(), String> {
    match action {
        VoiceConfigAction::Show => print!("{}", render_show()?),
        VoiceConfigAction::Path => println!("{}", render_path_line()),
        VoiceConfigAction::Set { key, value } => set(&key, &value)?,
    }
    Ok(())
}

/// Write the flags this run used back to the config file. Only flag-provided fields are persisted:
/// `enabled` stays per-invocation, and an env-derived model path is not baked into the file.
fn persist(overrides: &OverrideArgs) -> Result<Option<PathBuf>, String> {
    if overrides.is_empty() {
        return Ok(None);
    }
    let mut saved = VoiceConfig::load().map_err(|err| err.to_string())?;
    overrides.apply(&mut saved);
    saved.validate().map_err(|err| err.to_string())?;
    let path = saved.save().map_err(|err| err.to_string())?;
    Ok(Some(path))
}

fn save_run_flags(overrides: &OverrideArgs) {
    match persist(overrides) {
        Ok(Some(path)) => println!("voice: saved {} to {}", overrides.summary(), path.display()),
        Ok(None) => {}
        Err(err) => eprintln!("voice: flags not saved: {err}"),
    }
}

/// The session a spoken turn continues: the presence session while `presence.enabled` holds,
/// resolved through the same [`Presence`] interactive `vikram chat` uses — `--fresh` never
/// consults it, and every failure is `None`, which leaves `run_capture` on its usual
/// most-recent-or-fresh rule (docs/always-on.md §4.1). Voice never hard-fails on presence:
/// resolution is best-effort, and [`Presence::stored_session`] only hands over an id whose row
/// is still in the store because `run_capture` treats a named session as explicit.
fn chat_session(config: &Config, fresh: bool) -> Option<SessionId> {
    if fresh || !config.presence.enabled {
        return None;
    }
    let model = (!config.model.trim().is_empty()).then(|| config.model.clone());
    Presence::open(config.workspace_root(), model)?.stored_session()
}

/// A spoken turn: record one utterance, send its transcript through the same headless turn `vikram
/// chat` runs, then speak the reply. Each stage is honest about failing — no speech stops the turn
/// before it is sent, and a synthesizer that cannot run leaves the answer on screen instead of
/// failing the command.
pub async fn chat(runtime_config: Config, action: VoiceAction) -> Result<(), String> {
    let VoiceAction::Chat {
        enable,
        asr_model,
        max_record_ms,
        voice,
        fresh,
        overrides,
    } = action
    else {
        return Err("not a voice chat action".into());
    };
    let base = VoiceConfig::load().map_err(|err| err.to_string())?;
    let voice_config = config(&base, enable, asr_model, voice, max_record_ms, &overrides);
    voice_config.validate().map_err(|err| err.to_string())?;
    let mut session = VoiceSession::start(voice_config).map_err(|err| err.to_string())?;

    eprintln!("voice: listening — speak, then pause");
    let recording = {
        #[cfg(unix)]
        let guard = interrupt::Guard::install(session.cancel_token());
        let result = session.listen_once();
        #[cfg(unix)]
        drop(guard);
        result
    };
    let heard = match recording {
        Err(VoiceError::Cancelled) => {
            println!("voice: cancelled");
            return Ok(());
        }
        Err(err) => return Err(err.to_string()),
        Ok(None) => {
            report_notes(&mut session);
            println!("no speech detected");
            return Ok(());
        }
        Ok(Some(text)) => text,
    };
    if heard.trim().is_empty() {
        println!("no speech detected");
        return Ok(());
    }
    println!("you: {heard}");
    save_run_flags(&overrides);

    // Resolved before the config moves into the turn: a spoken turn is an interactive surface,
    // so "talk to Vikram" lands in the presence session (docs/always-on.md §4.1).
    let turn_session = chat_session(&runtime_config, fresh);
    let reply = chat::run_capture(runtime_config, heard, fresh, turn_session).await?;
    let spoken = speakable(&reply);
    if spoken.is_empty() {
        return Ok(());
    }
    if spoken.len() < reply.trim().len() {
        eprintln!(
            "voice: speaking the first {} bytes of the reply",
            spoken.len()
        );
    }
    if let Err(err) = session.speak_streaming(spoken) {
        report_notes(&mut session);
        eprintln!("voice: reply not spoken: {err}");
    }
    Ok(())
}

pub fn run(action: VoiceAction) -> Result<(), String> {
    match action {
        VoiceAction::Devices { json } => {
            let devices = vikram_voice::devices();
            if json {
                println!("{}", devices.to_json());
            } else {
                for line in devices.lines() {
                    println!("{line}");
                }
            }
            Ok(())
        }
        VoiceAction::Config { action } => config_command(action),
        VoiceAction::Model { action } => model_command(action),
        VoiceAction::Setup {
            asr,
            quant,
            tts,
            no_piper_runtime,
            yes,
        } => setup_command(&asr, quant.as_deref(), &tts, no_piper_runtime, yes),
        VoiceAction::Status { asr_model } => {
            let base = VoiceConfig::load().map_err(|err| err.to_string())?;
            let config = config(
                &base,
                false,
                asr_model,
                None,
                None,
                &OverrideArgs::default(),
            );
            let status = probe(&config);
            for line in status.lines() {
                println!("{line}");
            }
            println!("{}", tts_backend_line(&config));
            println!("{}", stt_backend_line(&config));
            println!("{}", webspeech_line(&config));
            println!("{}", cactus_line(&config));
            for line in cactus_status_lines(&config) {
                println!("{line}");
            }
            if !status.enabled {
                println!("voice I/O is off; pass --enable to `voice listen` or `voice say`");
            }
            if !status.is_ready() && status.enabled {
                println!("not all stages are ready; fix the lines above before using voice");
            }
            Ok(())
        }
        VoiceAction::Transcribe {
            file,
            asr_model,
            repeat,
            backend,
            json,
        } => {
            let base = VoiceConfig::load().map_err(|err| err.to_string())?;
            let mut config = config(&base, true, asr_model, None, None, &OverrideArgs::default());
            apply_stt_backend(&mut config, backend.as_deref())?;
            config.enabled = true;
            config.validate().map_err(|err| err.to_string())?;
            if SttProvider::parse(&config.stt_provider) == Some(SttProvider::WebSpeech) {
                eprintln!(
                    "voice: webspeech records in the browser; {} is read only to time the run \
                     and is not sent anywhere",
                    file.display()
                );
            }
            let bytes = std::fs::read(&file).map_err(|err| format!("{}: {err}", file.display()))?;
            let pcm = wav_pcm(&bytes)?;
            // The clip's length in milliseconds at the 16 kHz wav_pcm has already required.
            let duration_ms = pcm.len() as u64 * 1000 / 16_000;
            // wavo is the one local engine that hands back token starts. Cactus, webspeech and
            // the cloud providers return text only, so their --json has no token list rather than
            // timings this layer would have to invent.
            let wavo_timings = json
                && SttProvider::parse(&config.stt_provider) == Some(SttProvider::Local)
                && config.asr_engine == AsrEngineChoice::Wavo;
            if wavo_timings {
                if !config.stt_enabled {
                    return Err(VoiceError::SttDisabled.to_string());
                }
                let mut recognizer =
                    WavoRecognizer::from_config(&config).map_err(|err| err.to_string())?;
                for run in 1..=repeat.max(1) {
                    let started = std::time::Instant::now();
                    let shaped = recognizer
                        .transcribe_json(&pcm, duration_ms)
                        .map_err(|err| err.to_string())?;
                    let elapsed = started.elapsed();
                    println!("{shaped}");
                    eprintln!(
                        "run {run}: {} samples in {:.0} ms",
                        pcm.len(),
                        elapsed.as_secs_f64() * 1000.0
                    );
                }
                return Ok(());
            }
            if json {
                eprintln!(
                    "voice: {} exposes no token timings; --json has text and duration only",
                    if SttProvider::parse(&config.stt_provider) == Some(SttProvider::Local) {
                        config.asr_engine.as_str()
                    } else {
                        config.stt_provider.trim()
                    }
                );
            }
            let mut engine = VoiceRecognizer::new(&config);
            for run in 1..=repeat.max(1) {
                let started = std::time::Instant::now();
                let text = match engine.transcribe(&pcm) {
                    Ok(text) => text,
                    Err(err) => {
                        // A bridge that fell back and a local model that then failed are two
                        // different problems; the note explains the first before the error.
                        for note in engine.notes() {
                            eprintln!("voice: {note}");
                        }
                        return Err(err.to_string());
                    }
                };
                let elapsed = started.elapsed();
                if json {
                    let text = text.as_deref().unwrap_or("");
                    println!(
                        "{}",
                        serde_json::json!({
                            "text": text,
                            "language": serde_json::Value::Null,
                            "duration_ms": duration_ms,
                        })
                    );
                } else {
                    match text {
                        Some(text) => println!("{text}"),
                        None => println!("(no speech)"),
                    }
                }
                eprintln!(
                    "run {run}: {} samples in {:.0} ms",
                    pcm.len(),
                    elapsed.as_secs_f64() * 1000.0
                );
            }
            // A cloud failure fell back to the local model; say so once, the way the session
            // does, instead of swallowing the reason.
            for note in engine.notes() {
                eprintln!("voice: {note}");
            }
            Ok(())
        }
        VoiceAction::Listen {
            enable,
            asr_model,
            max_record_ms,
            backend,
            overrides,
        } => {
            let base = VoiceConfig::load().map_err(|err| err.to_string())?;
            let mut config = config(&base, enable, asr_model, None, max_record_ms, &overrides);
            apply_stt_backend(&mut config, backend.as_deref())?;
            config.validate().map_err(|err| err.to_string())?;
            let webspeech =
                SttProvider::parse(&config.stt_provider) == Some(SttProvider::WebSpeech);
            let mut session = VoiceSession::start(config).map_err(|err| err.to_string())?;
            // Said after the session is up, so a disabled or deviceless run does not promise a
            // browser it will never open.
            if webspeech {
                eprintln!(
                    "voice: opening your browser — speak in the page, then pause; a failure \
                     falls back to the built-in model"
                );
            }
            #[cfg(unix)]
            let guard = interrupt::Guard::install(session.cancel_token());
            let result = session.listen_once();
            #[cfg(unix)]
            drop(guard);
            match result {
                Ok(Some(text)) => {
                    report_notes(&mut session);
                    println!("{text}");
                    save_run_flags(&overrides);
                    Ok(())
                }
                Ok(None) => {
                    report_notes(&mut session);
                    println!("no speech detected");
                    Ok(())
                }
                Err(VoiceError::Cancelled) => {
                    println!("voice: cancelled");
                    Ok(())
                }
                Err(err) => {
                    // The fallback's note is the reason this failed, so it is said first.
                    report_notes(&mut session);
                    Err(err.to_string())
                }
            }
        }
        VoiceAction::Say {
            enable,
            text,
            voice,
            backend,
        } => {
            let text = text.join(" ");
            if text.trim().is_empty() {
                return Err("no text given".into());
            }
            let base = VoiceConfig::load().map_err(|err| err.to_string())?;
            let mut config = config(&base, enable, None, voice, None, &OverrideArgs::default());
            apply_backend(&mut config, backend.as_deref())?;
            config.validate().map_err(|err| err.to_string())?;
            let mut session = VoiceSession::start(config).map_err(|err| err.to_string())?;
            #[cfg(unix)]
            let guard = interrupt::Guard::install(session.cancel_token());
            let result = session.speak_streaming(&text);
            #[cfg(unix)]
            drop(guard);
            if let Err(VoiceError::Cancelled) = result {
                println!("voice: cancelled");
                return Ok(());
            }
            report_notes(&mut session);
            result.map_err(|err| err.to_string())
        }
        VoiceAction::Chat { .. } => Err("voice chat runs through the async path".into()),
    }
}

/// The samples of a 16 kHz mono 16-bit WAV. Anything else is refused by name rather than silently
/// resampled: comparing two models is only meaningful on identical audio.
fn wav_pcm(bytes: &[u8]) -> Result<Vec<i16>, String> {
    if bytes.len() < 44 || &bytes[..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return Err("not a RIFF/WAVE file".into());
    }
    let mut channels = 0u16;
    let mut rate = 0u32;
    let mut bits = 0u16;
    let mut offset = 12usize;
    while offset + 8 <= bytes.len() {
        let id = &bytes[offset..offset + 4];
        let size = u32::from_le_bytes(
            bytes[offset + 4..offset + 8]
                .try_into()
                .map_err(|_| "truncated chunk header".to_owned())?,
        ) as usize;
        let body = offset + 8;
        match id {
            b"fmt " => {
                if body + 16 > bytes.len() {
                    return Err("truncated fmt chunk".into());
                }
                channels = u16::from_le_bytes([bytes[body + 2], bytes[body + 3]]);
                rate = u32::from_le_bytes([
                    bytes[body + 4],
                    bytes[body + 5],
                    bytes[body + 6],
                    bytes[body + 7],
                ]);
                bits = u16::from_le_bytes([bytes[body + 14], bytes[body + 15]]);
            }
            b"data" => {
                if channels != 1 || rate != 16_000 || bits != 16 {
                    return Err(format!(
                        "need 16 kHz mono 16-bit audio, got {rate} Hz, {channels} channel(s), {bits}-bit"
                    ));
                }
                let end = (body + size).min(bytes.len());
                return Ok(bytes[body..end]
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|pair| i16::from_le_bytes(*pair))
                    .collect());
            }
            _ => {}
        }
        offset = body + size + (size & 1);
    }
    Err("no data chunk in the wav".into())
}

#[cfg(test)]
mod tests {
    #[test]
    fn piper_voice_urls_follow_the_hub_layout() {
        let (onnx, json) = super::piper_urls("en_US-lessac-medium").expect("valid name");
        assert!(
            onnx.ends_with("/en/en_US/lessac/medium/en_US-lessac-medium.onnx"),
            "{onnx}"
        );
        assert_eq!(json, format!("{onnx}.json"));
        assert!(super::piper_urls("bad-name").is_err());
        assert!(super::piper_urls("en_US-lessac").is_err());
    }

    #[test]
    fn cactus_pull_slugs_route_and_wavo_names_do_not() {
        assert_eq!(super::cactus_pull_slug("whistle"), Some("whistle"));
        assert_eq!(super::cactus_pull_slug(" Mirage "), Some("mirage"));
        assert_eq!(super::cactus_pull_slug("NEEDLE3"), Some("needle3"));
        assert_eq!(super::cactus_pull_slug("all"), Some("all"));
        assert_eq!(super::cactus_pull_slug("whisper-base.en"), None);
        assert_eq!(super::cactus_pull_slug("gigaam-v4"), None);
        assert_eq!(super::cactus_pull_slug("bogus"), None);
    }

    #[test]
    fn activation_lines_name_the_switches_without_switching() {
        let whistle = super::cactus_activation_lines("whistle");
        assert!(
            whistle
                .iter()
                .any(|line| line.contains("vikram voice config set asr_engine cactus")),
            "{whistle:?}"
        );
        assert!(
            whistle
                .iter()
                .any(|line| line.contains("vikram voice config set cactus_enabled true")),
            "{whistle:?}"
        );
        assert!(
            whistle.iter().any(|line| line.contains("unchanged")),
            "a pull must say it did not switch the saved engine: {whistle:?}"
        );

        let mirage = super::cactus_activation_lines("mirage");
        assert!(
            mirage
                .iter()
                .any(|line| line.contains("vikram voice config set cactus_enabled true")),
            "{mirage:?}"
        );
        assert!(
            mirage.iter().all(|line| !line.contains("asr_engine")),
            "mirage gates on the cactus switch, not the ASR engine: {mirage:?}"
        );

        let needle3 = super::cactus_activation_lines("needle3");
        assert!(
            needle3
                .iter()
                .any(|line| line.contains("no built-in Vikram consumer")),
            "{needle3:?}"
        );

        let all = super::cactus_activation_lines("all");
        assert!(
            all.iter().any(|line| line.contains("asr_engine cactus")),
            "{all:?}"
        );
        assert!(
            all.iter().any(|line| line.contains("computer.look")),
            "{all:?}"
        );
        assert!(
            all.iter()
                .any(|line| line.contains("no built-in Vikram consumer")),
            "{all:?}"
        );
    }

    #[test]
    fn a_prebuilt_piper_exists_for_the_common_unix_targets() {
        if matches!(std::env::consts::OS, "linux" | "macos") {
            assert!(super::piper_release().is_some());
        }
    }

    use super::*;
    use vikram_runtime::config::lock_security_env;

    /// A temp `VIKRAM_HOME` plus the process-wide env lock, so tests that read or write
    /// `voice.json` cannot see each other.
    fn temp_home() -> (tempfile::TempDir, std::sync::MutexGuard<'static, ()>) {
        let guard = lock_security_env();
        let dir = tempfile::tempdir().unwrap();
        unsafe { std::env::set_var("VIKRAM_HOME", dir.path()) };
        (dir, guard)
    }

    #[test]
    fn status_reports_every_stage_without_opening_devices() {
        let config = config(
            &VoiceConfig::default(),
            false,
            None,
            None,
            None,
            &OverrideArgs::default(),
        );
        let status = probe(&config);
        assert!(status.lines().len() >= 5);
        assert!(!status.is_ready());
        assert!(!config.enabled);
    }

    #[test]
    fn explicit_model_and_voice_override_defaults() {
        let config = config(
            &VoiceConfig::default(),
            true,
            Some(PathBuf::from("model.bin")),
            Some(PathBuf::from("voice.onnx")),
            Some(4_000),
            &OverrideArgs::default(),
        );
        assert!(config.enabled);
        assert_eq!(config.asr_model, PathBuf::from("model.bin"));
        assert_eq!(config.tts_voice, Some(PathBuf::from("voice.onnx")));
        assert_eq!(config.max_record_ms, 4_000);
    }

    #[test]
    fn saved_values_apply_and_flags_win_over_them() {
        let saved = VoiceConfig {
            asr_language: Some("de".into()),
            input_device: Some("saved mic".into()),
            output_device: Some("saved out".into()),
            rms_threshold: 0.02,
            min_speech_ms: 300,
            floor_ratio: 3.0,
            ..Default::default()
        };

        let kept = config(&saved, true, None, None, None, &OverrideArgs::default());
        assert_eq!(kept.asr_language.as_deref(), Some("de"));
        assert_eq!(kept.input_device.as_deref(), Some("saved mic"));
        assert_eq!(kept.rms_threshold, 0.02);

        let overrides = OverrideArgs {
            language: Some("en".into()),
            input_device: Some("usb mic".into()),
            output_device: Some("headphones".into()),
            threshold: Some(0.05),
            min_speech_ms: Some(120),
            floor_ratio: Some(4.5),
        };
        let run = config(&saved, true, None, None, None, &overrides);
        assert_eq!(run.asr_language.as_deref(), Some("en"));
        assert_eq!(run.input_device.as_deref(), Some("usb mic"));
        assert_eq!(run.output_device.as_deref(), Some("headphones"));
        assert_eq!(run.rms_threshold, 0.05);
        assert_eq!(run.min_speech_ms, 120);
        assert_eq!(run.floor_ratio, 4.5);
        assert_eq!(run.hangover_ms, saved.hangover_ms);
    }

    #[test]
    fn a_flag_clears_the_language_when_it_says_auto() {
        let saved = VoiceConfig {
            asr_language: Some("de".into()),
            ..Default::default()
        };
        let overrides = OverrideArgs {
            language: Some("auto".into()),
            ..Default::default()
        };
        let run = config(&saved, true, None, None, None, &overrides);
        assert_eq!(run.asr_language, None);
    }

    #[test]
    fn set_show_and_path_round_trip_through_a_temp_home() {
        let (home, _guard) = temp_home();
        let path = VoiceConfig::config_path();
        assert_eq!(render_path_line(), path.display().to_string());
        assert!(!path.exists(), "a fresh home has no config yet");

        set("input_device", "USB Mic").expect("a device name is a valid value");
        set("floor-ratio", "4.5").expect("the kebab spelling is accepted");
        set("voice.asr_language", "en").expect("the dotted spelling is accepted");

        let loaded = VoiceConfig::load().expect("the saved file loads");
        assert_eq!(loaded.input_device.as_deref(), Some("USB Mic"));
        assert_eq!(loaded.floor_ratio, 4.5);
        assert_eq!(loaded.asr_language.as_deref(), Some("en"));
        assert_eq!(
            path,
            home.path().join("voice.json"),
            "the config lands at the root of VIKRAM_HOME"
        );
        assert!(path.is_file());

        let shown = render_show().expect("show renders");
        assert!(shown.contains(&path.display().to_string()), "{shown}");
        assert!(shown.contains("\"input_device\": \"USB Mic\""), "{shown}");
        assert!(shown.contains("\"floor_ratio\": 4.5"), "{shown}");
    }

    #[test]
    fn unknown_key_lists_the_valid_keys() {
        let (_home, _guard) = temp_home();
        let err = set("louder", "1").expect_err("an unknown key must fail");
        assert!(err.contains("louder"), "{err}");
        assert!(err.contains("valid keys"), "{err}");
        assert!(err.contains("input_device"), "{err}");
        assert!(err.contains("floor_ratio"), "{err}");
        assert!(!VoiceConfig::config_path().exists(), "nothing was written");
    }

    #[test]
    fn a_bad_value_errors_and_leaves_the_file_untouched() {
        let (_home, _guard) = temp_home();
        set("rms_threshold", "0.02").expect("a valid threshold saves");
        let path = VoiceConfig::config_path();
        let before = std::fs::read_to_string(&path).unwrap();

        let err = set("floor_ratio", "99").expect_err("validate rejects a ratio above 20");
        assert!(err.contains("floor_ratio"), "{err}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), before);

        let err = set("rms_threshold", "loud").expect_err("a word is not a number");
        assert!(err.contains("rms_threshold"), "{err}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), before);

        let err = set("tts_helper", "   ").expect_err("a required helper cannot be blank");
        assert!(err.contains("tts_helper"), "{err}");
        assert!(err.contains("non-empty"), "{err}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
    }

    #[test]
    fn an_optional_field_is_cleared_with_none() {
        let (_home, _guard) = temp_home();
        set("input_device", "USB Mic").expect("set a device");
        set("input_device", "none").expect("clear a device");
        let loaded = VoiceConfig::load().unwrap();
        assert_eq!(loaded.input_device, None);
    }

    #[test]
    fn every_config_key_can_be_set() {
        // A free-form string is fine for most keys; the two the engine checks against a fixed
        // list take one of their values instead.
        let sample = |key: &str, value: &serde_json::Value| match value {
            serde_json::Value::Bool(_) => "true".to_string(),
            serde_json::Value::Number(number) if number.is_f64() => "2.0".to_string(),
            serde_json::Value::Number(_) => "1".to_string(),
            serde_json::Value::Null => "x".to_string(),
            _ => match key {
                "asr_quant" => "q4_k_m".to_string(),
                "asr_backend" => "cpu".to_string(),
                "asr_engine" => "wavo".to_string(),
                "stt_provider" => "google".to_string(),
                "tts_provider" => "elevenlabs".to_string(),
                "stt_base_url" | "tts_base_url" => "https://example.test/v1".to_string(),
                "stt_language" => "en-US".to_string(),
                _ => "/tmp/x".to_string(),
            },
        };
        let defaults = serde_json::to_value(VoiceConfig::default()).unwrap();
        let map = defaults.as_object().unwrap();
        for (key, value) in map {
            let mut config = VoiceConfig::default();
            apply_setting(&mut config, key, &sample(key, value))
                .unwrap_or_else(|err| panic!("{key} is listed but not settable: {err}"));
        }
    }

    #[test]
    fn a_quant_and_a_backend_are_set_and_normalized() {
        let (_home, _guard) = temp_home();
        set("asr_quant", "Q4_K_M").expect("a known quant saves");
        set("asr-backend", "cpu").expect("the kebab spelling is accepted");
        let loaded = VoiceConfig::load().unwrap();
        assert_eq!(
            loaded.asr_quant, "q4_k_m",
            "stored as the file name spells it"
        );
        assert_eq!(loaded.asr_backend, "cpu");
        assert!(loaded.validate().is_ok());

        let err = set("asr_quant", "q3_k").expect_err("an unknown quant is refused");
        assert!(err.contains("q3_k") && err.contains("q4_k_m"), "{err}");
        let err = set("asr_backend", "vulcan").expect_err("an unknown backend is refused");
        assert!(err.contains("vulkan, auto, cpu"), "{err}");
        assert_eq!(
            VoiceConfig::load().unwrap().asr_quant,
            "q4_k_m",
            "a refused value writes nothing"
        );
    }

    #[test]
    fn the_asr_engine_is_set_and_an_unknown_one_is_refused() {
        let (_home, _guard) = temp_home();
        set("asr_engine", " WAVO ").expect("a known engine saves");
        assert_eq!(
            VoiceConfig::load().unwrap().asr_engine,
            AsrEngineChoice::Wavo
        );
        set("asr-engine", "Cactus").expect("case and the kebab spelling are accepted");
        assert_eq!(
            VoiceConfig::load().unwrap().asr_engine,
            AsrEngineChoice::Cactus
        );

        let path = VoiceConfig::config_path();
        let before = std::fs::read_to_string(&path).unwrap();
        let err = set("asr_engine", "whistle").expect_err("an unknown engine is refused");
        assert!(err.contains("whistle"), "{err}");
        assert!(err.contains("cactus, wavo"), "{err}");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            before,
            "a refused value writes nothing"
        );
    }

    #[test]
    fn the_cactus_switch_is_set_and_a_bad_value_writes_nothing() {
        let (_home, _guard) = temp_home();
        set("cactus_enabled", "true").expect("a bool saves");
        assert!(VoiceConfig::load().unwrap().cactus_enabled);
        set("cactus-enabled", "off").expect("the kebab spelling and the word are accepted");
        assert!(!VoiceConfig::load().unwrap().cactus_enabled);

        let path = VoiceConfig::config_path();
        let before = std::fs::read_to_string(&path).unwrap();
        let err = set("cactus_enabled", "maybe").expect_err("a word is not a bool");
        assert!(err.contains("cactus_enabled"), "{err}");
        assert!(err.contains("true or false"), "{err}");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            before,
            "a refused value writes nothing"
        );
    }

    #[test]
    fn status_shows_the_cactus_switch_and_the_effective_engine() {
        let off = VoiceConfig {
            cactus_enabled: false,
            asr_engine: AsrEngineChoice::Wavo,
            ..Default::default()
        };
        let line = cactus_line(&off);
        assert!(
            line.starts_with("cactus models: off (vikram voice config set cactus_enabled true)"),
            "{line}"
        );
        assert!(line.contains("asr engine: wavo"), "{line}");

        let on = VoiceConfig {
            cactus_enabled: true,
            asr_engine: AsrEngineChoice::Cactus,
            ..Default::default()
        };
        let line = cactus_line(&on);
        assert!(line.contains("cactus models: on"), "{line}");
        assert!(line.contains("asr engine: cactus"), "{line}");

        let blocked = VoiceConfig {
            cactus_enabled: false,
            asr_engine: AsrEngineChoice::Cactus,
            ..Default::default()
        };
        assert!(
            cactus_line(&blocked).contains("asr engine: none — cactus is switched off"),
            "{blocked:?}"
        );
    }

    #[test]
    fn flags_are_written_back_so_the_next_run_needs_none() {
        let (_home, _guard) = temp_home();
        let overrides = OverrideArgs {
            language: Some("en".into()),
            input_device: Some("USB Mic".into()),
            threshold: Some(0.03),
            ..Default::default()
        };
        save_run_flags(&overrides);

        let path = VoiceConfig::config_path();
        assert!(path.is_file(), "a flag-provided value is persisted");
        let loaded = VoiceConfig::load().unwrap();
        assert_eq!(loaded.asr_language.as_deref(), Some("en"));
        assert_eq!(loaded.input_device.as_deref(), Some("USB Mic"));
        assert_eq!(loaded.rms_threshold, 0.03);
        assert!(!loaded.enabled, "the run flag is not baked into the file");
        assert_eq!(
            loaded.output_device, None,
            "untouched fields stay untouched"
        );

        save_run_flags(&OverrideArgs::default());
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            text.contains("\"input_device\": \"USB Mic\""),
            "an empty flag set writes nothing: {text}"
        );
    }

    #[test]
    fn a_provider_can_be_set_and_an_unknown_one_is_refused() {
        let (_home, _guard) = temp_home();
        set("tts_provider", "elevenlabs").expect("a known provider saves");
        assert_eq!(VoiceConfig::load().unwrap().tts_provider, "elevenlabs");
        set("tts-backend", "local").expect("the old name and kebab spelling are accepted");
        assert_eq!(
            VoiceConfig::load().unwrap().tts_provider,
            "vikram",
            "the alias normalises to the name the status line prints"
        );

        let err = set("tts_provider", "azure").expect_err("an unknown provider is refused");
        assert!(err.contains("vikram, elevenlabs, openai, custom"), "{err}");
        assert_eq!(
            VoiceConfig::load().unwrap().tts_provider,
            "vikram",
            "a refused value writes nothing"
        );

        set("stt_backend", "google").expect("the old stt name is accepted");
        assert_eq!(VoiceConfig::load().unwrap().stt_provider, "google");
        let err = set("stt_provider", "azure").expect_err("an unknown provider is refused");
        assert!(
            err.contains("local, webspeech, google, openai, custom"),
            "{err}"
        );
        assert_eq!(VoiceConfig::load().unwrap().stt_provider, "google");
    }

    #[test]
    fn the_cloud_voice_is_configured_without_storing_a_key() {
        let (_home, _guard) = temp_home();
        set("tts_provider", "elevenlabs").expect("select it");
        set("tts_voice_id", "JBFqnCBsd6RMkjVDRZzb").expect("name a voice");
        set("tts_api_key_env", "MY_ELEVEN_KEY").expect("name the variable");
        let loaded = VoiceConfig::load().unwrap();
        assert_eq!(loaded.tts_voice_id, "JBFqnCBsd6RMkjVDRZzb");
        assert_eq!(loaded.tts_api_key_env, "MY_ELEVEN_KEY");
        let text = std::fs::read_to_string(VoiceConfig::config_path()).unwrap();
        assert!(text.contains("MY_ELEVEN_KEY"), "{text}");
        assert!(!text.contains("xi-api-key"), "{text}");
    }

    #[test]
    fn a_backend_flag_overrides_for_one_run_only() {
        let saved = VoiceConfig::default();
        let mut run = saved.clone();
        apply_backend(&mut run, Some("ElevenLabs")).expect("case does not matter");
        assert_eq!(run.tts_provider, "elevenlabs");
        assert_eq!(
            saved.tts_provider, "vikram",
            "the saved config is untouched"
        );

        apply_backend(&mut run, None).expect("no flag is not an error");
        assert_eq!(
            run.tts_provider, "elevenlabs",
            "no flag leaves the run alone"
        );

        let err = apply_backend(&mut run, Some("azure")).unwrap_err();
        assert!(err.contains("vikram, elevenlabs, openai, custom"), "{err}");

        let mut stt = VoiceConfig::default();
        apply_stt_backend(&mut stt, Some("Google")).expect("case does not matter");
        assert_eq!(stt.stt_provider, "google");
        apply_stt_backend(&mut stt, Some("local")).expect("local is a provider name here");
        assert_eq!(stt.stt_provider, "local");
        let err = apply_stt_backend(&mut stt, Some("whisper")).unwrap_err();
        assert!(
            err.contains("local, webspeech, google, openai, custom"),
            "{err}"
        );
    }

    #[test]
    fn status_names_both_directions_and_what_is_available() {
        let config = VoiceConfig::default();
        let line = tts_backend_line(&config);
        assert_eq!(
            line,
            "tts backend: vikram (available: vikram | elevenlabs | openai | custom)"
        );
        let line = stt_backend_line(&config);
        assert_eq!(
            line,
            "stt backend: local (available: local | webspeech | google | openai | custom)"
        );

        let cloud = VoiceConfig {
            tts_provider: "elevenlabs".into(),
            tts_voice_id: "abc".into(),
            ..Default::default()
        };
        let line = tts_backend_line(&cloud);
        assert!(line.contains("tts backend: elevenlabs"), "{line}");
        assert!(
            line.contains("https://api.elevenlabs.io/v1/text-to-speech/<voice id>"),
            "{line}"
        );
        assert!(line.contains("model eleven_turbo_v2_5"), "{line}");
        assert!(line.contains("ELEVENLABS_API_KEY"), "{line}");

        let google = VoiceConfig {
            stt_provider: "google".into(),
            ..Default::default()
        };
        let line = stt_backend_line(&google);
        assert!(line.contains("stt backend: google"), "{line}");
        assert!(
            line.contains("https://speech.googleapis.com/v1/speech:recognize"),
            "{line}"
        );
        assert!(line.contains("language en-US"), "{line}");
        assert!(line.contains("GOOGLE_API_KEY"), "{line}");

        let bad = VoiceConfig {
            tts_provider: "azure".into(),
            stt_provider: "azure".into(),
            ..Default::default()
        };
        assert!(
            tts_backend_line(&bad).contains("vikram, elevenlabs, openai, custom"),
            "{bad:?}"
        );
        assert!(
            stt_backend_line(&bad).contains("local, webspeech, google, openai, custom"),
            "{bad:?}"
        );
    }

    #[test]
    fn a_selected_provider_prints_its_endpoint_and_model_but_never_a_key() {
        let config = VoiceConfig {
            stt_provider: "openai".into(),
            stt_api_key_env: "MY_ASR_KEY".into(),
            tts_provider: "custom".into(),
            tts_base_url: "https://tts.example.test/v1".into(),
            tts_model: "my-voice-model".into(),
            tts_api_key_env: "MY_TTS_KEY".into(),
            ..Default::default()
        };
        let stt = stt_backend_line(&config);
        assert!(
            stt.contains("https://api.openai.com/v1/audio/transcriptions"),
            "{stt}"
        );
        assert!(stt.contains("model whisper-1"), "{stt}");
        assert!(stt.contains("$MY_ASR_KEY"), "the variable is named: {stt}");
        let tts = tts_backend_line(&config);
        assert!(
            tts.contains("https://tts.example.test/v1/audio/speech"),
            "{tts}"
        );
        assert!(tts.contains("model my-voice-model"), "{tts}");
        assert!(tts.contains("$MY_TTS_KEY"), "{tts}");
    }

    #[test]
    fn a_cloud_backend_without_a_key_is_reported_as_degraded() {
        let config = VoiceConfig {
            tts_provider: "elevenlabs".into(),
            tts_voice_id: "abc".into(),
            tts_api_key_env: "VIKRAM_TEST_UNSET_KEY_NAME".into(),
            ..Default::default()
        };
        let label = probe(&config).tts.label();
        assert!(label.starts_with("degraded:"), "{label}");
        assert!(label.contains("VIKRAM_TEST_UNSET_KEY_NAME"), "{label}");
        assert!(label.contains("local voice"), "{label}");
    }

    #[test]
    fn a_google_stt_without_a_key_is_degraded_and_names_the_variable() {
        let config = VoiceConfig {
            stt_provider: "google".into(),
            stt_api_key_env: "VIKRAM_TEST_UNSET_KEY_NAME".into(),
            ..Default::default()
        };
        let label = probe(&config).asr.label();
        assert!(label.starts_with("degraded:"), "{label}");
        assert!(label.contains("VIKRAM_TEST_UNSET_KEY_NAME"), "{label}");
        assert!(label.contains("built-in wavo"), "{label}");
    }

    #[test]
    fn a_google_stt_with_a_key_reports_the_language_and_the_endpoint() {
        // `PATH` stands in for "a variable exists"; nothing is sent anywhere.
        let config = VoiceConfig {
            stt_provider: "google".into(),
            stt_api_key_env: "PATH".into(),
            ..Default::default()
        };
        assert_eq!(probe(&config).asr.label(), "ready: google (en-US)");
        let default = probe(&VoiceConfig::default()).asr.label();
        assert!(
            !default.contains("google"),
            "the default line names the built-in engine, not a cloud one: {default}"
        );
    }

    #[test]
    fn webspeech_is_named_in_status_with_a_one_line_description() {
        let local = VoiceConfig::default();
        let line = stt_backend_line(&local);
        assert!(
            line.contains("available: local | webspeech | google | openai | custom"),
            "{line}"
        );
        let described = webspeech_line(&local);
        assert!(described.contains("webspeech: available"), "{described}");
        assert!(
            described.contains("free, keyless, uses your browser's Chrome speech engine"),
            "{described}"
        );
        assert!(
            described.contains("Chrome or Edge"),
            "the browser requirement is stated: {described}"
        );
        assert!(
            described.contains("audio goes to Google"),
            "where the audio goes is stated: {described}"
        );
        assert!(
            described.contains("local never leaves the machine"),
            "{described}"
        );

        let selected = VoiceConfig {
            stt_provider: "webspeech".into(),
            webspeech_timeout_ms: 45_000,
            ..Default::default()
        };
        let line = stt_backend_line(&selected);
        assert!(line.contains("stt backend: webspeech"), "{line}");
        assert!(
            line.contains("free, keyless, uses your browser's Chrome speech engine"),
            "{line}"
        );
        assert!(line.contains("language en-US"), "{line}");
        assert!(line.contains("timeout 45000 ms"), "{line}");
        assert!(
            !line.contains("key from $"),
            "webspeech has no key to name: {line}"
        );
        assert!(webspeech_line(&selected).contains("webspeech: selected"));
    }

    #[test]
    fn the_backend_override_accepts_webspeech_for_a_single_run() {
        let mut config = VoiceConfig::default();
        apply_stt_backend(&mut config, Some("webspeech")).expect("webspeech is a provider name");
        assert_eq!(config.stt_provider, "webspeech");
        config
            .validate()
            .expect("a one-run override needs no key and no base url");

        let err = apply_stt_backend(&mut config, Some("whisper")).unwrap_err();
        assert!(
            err.contains("webspeech"),
            "the error lists the choices: {err}"
        );
    }

    #[test]
    fn short_replies_are_spoken_whole() {
        let reply = "  The build passed.  ";
        assert_eq!(speakable(reply), "The build passed.");
    }

    #[test]
    fn long_replies_stop_at_the_last_sentence_inside_the_budget() {
        let sentence = "This sentence fills a fair share of the spoken budget. ";
        let reply = sentence.repeat(40);
        let spoken = speakable(&reply);
        assert!(spoken.len() <= SPOKEN_MAX_BYTES);
        assert!(spoken.ends_with('.'));
        assert!(reply.starts_with(spoken));
    }

    #[test]
    fn a_budget_cut_that_lands_mid_character_still_yields_valid_text() {
        let reply = "é".repeat(SPOKEN_MAX_BYTES);
        let spoken = speakable(&reply);
        assert!(spoken.len() <= SPOKEN_MAX_BYTES);
        assert!(spoken.chars().all(|c| c == 'é'));
    }

    #[test]
    fn voice_chat_resolves_the_presence_session_unless_fresh_or_disabled() {
        let (_dir, _guard) = temp_home();
        let config = Config::default();
        assert!(config.presence.enabled, "presence routing defaults on");

        let first = chat_session(&config, false).expect("presence session resolves");
        assert_eq!(
            chat_session(&config, false),
            Some(first),
            "one presence conversation per identity scope"
        );
        assert!(
            chat_session(&config, true).is_none(),
            "--fresh starts a new session instead of continuing presence"
        );

        let mut disabled = config.clone();
        disabled.presence.enabled = false;
        assert!(
            chat_session(&disabled, false).is_none(),
            "presence.enabled = false restores most-recent-or-fresh"
        );
    }
}
