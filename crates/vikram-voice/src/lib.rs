//! Voice I/O for VIKRAM: built-in engines first, helper shell-outs only as detected fallbacks.
//!
//! Phase 1 is push-to-talk: an operator invokes it explicitly, audio is captured with the
//! linked cpal engine (helper binaries are the fallback where cpal has no device), silence is
//! trimmed locally, a local ASR engine transcribes it, and a local TTS helper speaks the
//! model's real reply. Every stage is optional and reports why it is unavailable; nothing here
//! pretends a missing microphone or model is a working voice.
//!
//! Helpers are spawned with an argv vector, never a shell, and every invocation is bounded.
//! Model weights are operator-downloaded files, never bundled.

pub mod aec;
mod asr;
mod audio;
pub mod barge_monitor;
mod cancel;
mod capture;
mod cloud_stt;
mod cloud_tts;
mod dsp;
mod duplex;
mod echo;
mod engines;
mod eot;
mod helpers;
mod json_helper;
mod kokoro;
mod piper;
mod piper_default;
mod player;
pub mod providers;
pub mod realtime;
pub mod realtime_session;
pub mod recovery;
pub mod reply;
mod session;
pub mod sfx;
pub mod speech;
mod tinyasr;
mod vad;
pub mod voice_id;
pub mod wake;
mod webspeech;

pub use aec::{AecConfig, AecProcessor, DEFAULT_RENDER_REFERENCE_SECS, RenderReference};
pub use asr::{
    AsrBackend, AsrEngine, DEFAULT_MODEL, WavoRecognizer, effective_asr_engine,
    effective_cactus_enabled, models_dir, probe_asr, pull_voice_model, resolve_model,
    resolve_model_in,
};
pub use audio::{AudioStreamDiagnostics, InputTranscript, Transcript, Vad, VadState};
pub use barge_monitor::{BargeMonitor, BargeMonitorState};
pub use cancel::{CancelToken, TurnFirewall};
pub use capture::{CpalSource, DeviceSource, input_devices, probe_capture};
pub use cloud_stt::{
    CloudRecognizer, CloudSttRequest, HttpSttTransport, SttTransport, probe_cloud_stt,
    stt_endpoint_of, stt_model_of,
};
pub use cloud_tts::{
    CARTESIA_ENDPOINT, CARTESIA_MODEL, CARTESIA_VERSION, CartesiaSynth, CloudAuth, CloudRequest,
    CloudSynth, CloudTransport, HttpTransport, OPENAI_PATH, OpenAiSynth, probe_cartesia_tts,
    probe_cloud_tts, probe_openai_tts, tts_base_of, tts_model_of, tts_voice_of,
};
pub use dsp::condition_for_stt;
pub use duplex::{DuplexController, DuplexPhase, TtsChunker};
pub use echo::{
    DEFAULT_MIN_AVG_LOGPROB, DEFAULT_TTS_ECHO_SIMILARITY_THRESHOLD, MIN_FRAGMENT_LENGTH_FOR_ECHO,
    is_low_confidence_transcript, is_stt_silence_hallucination, is_tts_echo, is_tts_echo_default,
    sequence_matcher_ratio,
};
pub use engines::{
    CactusModelFile, CactusPull, EngineSet, SpeechEngine, WavoSpeechEngine, cactus_status_lines,
    cactus_whistle_ready, pull_cactus,
};
pub use eot::{EotConfig, EotEagerness, EotPredictor, EotVerdict};
pub use helpers::{first_available, missing_tool_message, probe, which};
pub use kokoro::{KokoroSettings, KokoroSynth, probe_kokoro_tts};
pub use piper_default::{
    DEFAULT_PIPER_VOICE_CONFIG_FILE, DEFAULT_PIPER_VOICE_CONFIG_URL, DEFAULT_PIPER_VOICE_FILE,
    DEFAULT_PIPER_VOICE_URL, DefaultVoiceDownload, default_piper_voice_path,
    ensure_default_piper_voice,
};
pub use player::{CpalPlayer, DevicePlayer, output_devices, probe_playback};
pub use providers::{RealtimeProviderConfig, RealtimeProviderKind, RealtimeProviderRegistry};
pub use realtime_session::{ConnectionState, RealtimeProviderSession, SessionConfig};
pub use recovery::{RecoveryContext, RestoreRecentConversation, SessionJournal};
pub use reply::{ReplyChunk, ReplyStream};
pub use session::{
    AudioSource, Captioner, HelperPlayer, HelperSource, HelperSynth, Player, Recognizer,
    Synthesizer, VoiceRecognizer, VoiceSession, VoiceSynth, pick_voice, piper_voices, spoken_text,
};
pub use sfx::{SfxKind, play_chime, synthesize_chime};
pub use speech::{SpeechSplitter, clean_for_speech};
pub use tinyasr::{
    TINYASR_FILES, TINYASR_HF_BASE, TINYASR_HF_REV, TINYASR_PULL_SLUGS, TinyAsrFileInfo,
    TinyAsrSpeechEngine, ensure_tinyasr_models, probe_tinyasr, pull_tinyasr_models, tinyasr_dir,
    tinyasr_installed, tinyasr_missing,
};
pub use vad::{
    BargeGate, NoiseEscapeConfig, NoiseEscapeEvent, NoiseEscapeVad, chunk_rms, detect_speech,
    is_silent, noise_floor, rms_to_db, speech_gate, speech_present, trim_silence,
};
/// The download type the CLI needs to pull a model by name.
pub use wavo::hub::Hub;
pub use webspeech::{
    LocalBrowserTransport, WebSpeechRecognizer, WebSpeechRequest, WebSpeechServer,
    WebSpeechTransport, probe_webspeech,
};

use cpal::traits::HostTrait;
use std::ffi::OsStr;
use std::path::PathBuf;
use thiserror::Error;

pub type Result<T> = std::result::Result<T, VoiceError>;

#[derive(Debug, Error)]
pub enum VoiceError {
    #[error("voice is disabled; set enabled = true for this session before opening audio devices")]
    Disabled,
    /// The listening half the operator turned off. Like [`VoiceError::Disabled`] this is a
    /// chosen state, not a fault: the message names the switch that turns it back on.
    #[error("stt is disabled; `vikram voice config set stt_enabled on` re-enables it")]
    SttDisabled,
    /// The speaking half, same as [`VoiceError::SttDisabled`].
    #[error("tts is disabled; `vikram voice config set tts_enabled on` re-enables it")]
    TtsDisabled,
    #[error("cancelled")]
    Cancelled,
    #[error("input is suspended while the assistant is speaking")]
    InputSuspended,
    #[error("no audio device: {0}")]
    NoDevice(String),
    #[error("{0}")]
    MissingHelper(String),
    #[error("no usable ASR model: {0}")]
    ModelMissing(String),
    /// The operator selected a local engine this build cannot run. Reported as itself rather than
    /// answered by the other engine, which would be a transcript from an engine nobody chose.
    #[error("selected ASR engine is unavailable: {0}")]
    EngineUnavailable(String),
    #[error("voice helper failed: {0}")]
    Helper(String),
    #[error("voice helper timed out after {0}s")]
    Timeout(u64),
    #[error("invalid audio: {0}")]
    InvalidAudio(String),
    #[error("invalid voice configuration: {0}")]
    Config(String),
    /// A cloud engine is selected but cannot run: no key, or no voice id. The session falls back
    /// to the local engine and says so; this is never the end of a turn. Shared by both
    /// directions, so the message names neither: the caller's note says which provider failed.
    #[error("cloud engine is not configured: {0}")]
    CloudUnconfigured(String),
    /// A cloud engine ran and failed (network, HTTP, malformed audio). The session falls back to
    /// the local engine and says so; this is never the end of a turn.
    #[error("cloud engine failed: {0}")]
    Cloud(String),
    /// The optional browser bridge could not deliver a transcript: no `xdg-open`, no browser, a
    /// browser-side speech error, or no words. The session falls back to the local engine and
    /// says so; this is never the end of a turn.
    #[error("browser speech bridge failed: {0}")]
    WebSpeech(String),
}

/// Which synthesizer speaks a reply. `vikram` is the default and the only one that needs no key,
/// no network and no billing: it is the piper voice installed on this machine. `elevenlabs` and the
/// OpenAI-compatible `openai`/`custom` shapes are opt-in per operator. `local` is still accepted
/// as an alias for `vikram`, so a `voice.json` written before the rename keeps loading.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TtsProvider {
    Vikram,
    ElevenLabs,
    OpenAi,
    Custom,
    Cartesia,
    Kokoro,
}

impl TtsProvider {
    /// `vikram` (or its older name `local`), `elevenlabs`, `openai`, `custom`, `cartesia` or
    /// `kokoro`; case and surrounding spaces don't matter.
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "vikram" | "local" => Some(Self::Vikram),
            "elevenlabs" => Some(Self::ElevenLabs),
            "openai" => Some(Self::OpenAi),
            "custom" => Some(Self::Custom),
            "cartesia" => Some(Self::Cartesia),
            "kokoro" => Some(Self::Kokoro),
            _ => None,
        }
    }

    /// The name `parse` takes and `tts_provider` holds. `local` parses to `vikram` but is never
    /// written back.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Vikram => "vikram",
            Self::ElevenLabs => "elevenlabs",
            Self::OpenAi => "openai",
            Self::Custom => "custom",
            Self::Cartesia => "cartesia",
            Self::Kokoro => "kokoro",
        }
    }

    /// Every name `parse` accepts, for an error that tells the operator what to type.
    pub const NAMES: &'static str = "vikram, elevenlabs, openai, custom, cartesia, kokoro";

    /// `openai` and `custom` speak the same wire shape; `custom` only supplies its own base URL.
    pub fn is_compatible(self) -> bool {
        matches!(self, Self::OpenAi | Self::Custom)
    }
}

/// Which engine turns speech into text. `local` is the default: the built-in TinyASR engine, no
/// key, no network. `webspeech` is the optional free, keyless bridge to the browser's own
/// Chrome speech engine (the audio goes to Google from the page, never from this process).
/// `custom` is the opt-in OpenAI-compatible shape against a `stt_base_url` the operator
/// supplies.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SttProvider {
    Local,
    WebSpeech,
    Custom,
}

impl SttProvider {
    /// `local`, `webspeech` or `custom`; case and surrounding spaces don't matter.
    /// `web-speech` is accepted as a spelling of `webspeech`.
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "local" => Some(Self::Local),
            "webspeech" | "web-speech" => Some(Self::WebSpeech),
            "custom" => Some(Self::Custom),
            _ => None,
        }
    }

    /// The name `parse` takes and `stt_provider` holds.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::WebSpeech => "webspeech",
            Self::Custom => "custom",
        }
    }

    /// Every name `parse` accepts, for an error that tells the operator what to type.
    pub const NAMES: &'static str = "local, webspeech, custom";

    /// True for every provider whose audio is transcribed by a server this process talks to.
    /// `webspeech` is not one of them: its audio leaves from the browser, so it needs the
    /// bridge in [`crate::webspeech`], not the HTTP client in [`crate::cloud_stt`].
    pub fn is_cloud(self) -> bool {
        matches!(self, Self::Custom)
    }

    /// True for the optional keyless browser bridge.
    pub fn is_webspeech(self) -> bool {
        matches!(self, Self::WebSpeech)
    }

    /// `custom` speaks the OpenAI-compatible transcription shape against its own base URL.
    pub fn is_compatible(self) -> bool {
        matches!(self, Self::Custom)
    }
}

/// Which local ASR engine transcribes. `tinyasr` is the default for a fresh install: a built-in
/// pure-Rust engine whose models auto-download on first use (or pre-download with
/// `vikram voice model pull tinyasr`). `cactus`
/// (Whistle) and `wavo` (the pure-Rust GGUF engine) are optional engines the operator selects
/// explicitly; `cactus` also needs [`VoiceConfig::cactus_enabled`]. Only one engine is ever
/// resident: selecting another releases the first.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AsrEngineChoice {
    Cactus,
    Wavo,
    #[default]
    #[serde(rename = "tinyasr", alias = "tiny_asr", alias = "tiny-asr")]
    TinyAsr,
}

impl AsrEngineChoice {
    /// `cactus`, `wavo` or `tinyasr` (also `tiny_asr`, `tiny-asr`); case and surrounding spaces
    /// don't matter.
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "cactus" => Some(Self::Cactus),
            "wavo" => Some(Self::Wavo),
            "tinyasr" | "tiny_asr" | "tiny-asr" => Some(Self::TinyAsr),
            _ => None,
        }
    }

    /// The name `parse` takes and `asr_engine` holds.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Cactus => "cactus",
            Self::Wavo => "wavo",
            Self::TinyAsr => "tinyasr",
        }
    }

    /// Every name `parse` accepts, for an error that tells the operator what to type.
    pub const NAMES: &'static str = "cactus, wavo, tinyasr";

    /// Why this engine cannot run on this build, or `None` when it is implemented. Each engine
    /// can still stop on a missing weight archive or model file, which probing and the first
    /// utterance report with the reason the engine itself gives.
    pub fn unavailable(self) -> Option<&'static str> {
        match self {
            Self::Cactus | Self::Wavo | Self::TinyAsr => None,
        }
    }
}

impl std::fmt::Display for AsrEngineChoice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Microphone tuning preset for VAD thresholds and hangover.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MicProfile {
    #[default]
    Auto,
    Laptop,
    Headset,
    Studio,
}

impl MicProfile {
    /// Parse `auto`, `laptop`, `headset`, or `studio`; case and surrounding spaces don't matter.
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "auto" => Some(Self::Auto),
            "laptop" => Some(Self::Laptop),
            "headset" => Some(Self::Headset),
            "studio" => Some(Self::Studio),
            _ => None,
        }
    }

    /// Canonical lowercase name for config serialization and status output.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Laptop => "laptop",
            Self::Headset => "headset",
            Self::Studio => "studio",
        }
    }

    pub const NAMES: &'static str = "auto, laptop, headset, studio";
}

impl std::fmt::Display for MicProfile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Every quantization name an older `voice.json` may hold, for errors that tell the operator
/// what to type. wavo's hub now publishes only the pinned Q8_0 file per model (F16 for its
/// voice activity detector), so a hub download ignores this name; the field stays so an older
/// config keeps loading and validating.
pub const ASR_QUANT_NAMES: &str = "q8_0, q4_k_m, q5_k_m, q6_k, f16";

/// A quantization name as [`VoiceConfig::asr_quant`] spells it, or `None` for an unknown one;
/// case, `-` and `_` don't matter.
pub fn asr_quant_name(value: &str) -> Option<&'static str> {
    match value.trim().to_ascii_lowercase().replace('-', "_").as_str() {
        "q8_0" => Some("q8_0"),
        "q4_k_m" => Some("q4_k_m"),
        "q5_k_m" => Some("q5_k_m"),
        "q6_k" => Some("q6_k"),
        "f16" => Some("f16"),
        _ => None,
    }
}

/// The knob set an operator can set without recompiling. Defaults describe what is probed, not
/// what is claimed to work: `enabled` is false until the operator opts in.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct VoiceConfig {
    pub enabled: bool,
    /// Whether the session listens at all. Independent of `tts_enabled`, so one direction can
    /// be muted without silencing the other: `false` refuses every transcription before any
    /// engine runs, with a note naming the fix — never an invented empty transcript. Set it
    /// with `vikram voice config set stt_enabled on|off`.
    pub stt_enabled: bool,
    /// Whether the session speaks at all. Independent of `stt_enabled`: `false` synthesizes
    /// nothing, calls no cloud provider, and hands the refusal back instead of audio. Set it
    /// with `vikram voice config set tts_enabled on|off`.
    pub tts_enabled: bool,
    /// The single switch that lets any Cactus model run at all: Whistle (speech), Mirage (vision)
    /// and Needle 3 (routing). On by default; `vikram voice config set cactus_enabled false`
    /// turns every Cactus model off.
    pub cactus_enabled: bool,
    pub capture_helper: String,
    pub capture_fallback: String,
    pub asr_model: PathBuf,
    /// Which local engine transcribes: `tinyasr` (the default — the built-in pure-Rust engine,
    /// with its models auto-downloading on first use or pre-downloaded with
    /// `vikram voice model pull tinyasr`), or one of the optional
    /// engines the operator selects explicitly: `cactus` (Whistle, usable once `cactus_enabled`
    /// is on) or `wavo` (the pure-Rust GGUF engine). Exactly one engine is resident at a time:
    /// selecting another releases the first, and nothing loads until the first utterance or
    /// warm-up. Set it with `vikram voice config set asr_engine tinyasr|cactus|wavo`.
    pub asr_engine: AsrEngineChoice,
    /// Kept for config compatibility: `q8_0` (the default), `q4_k_m`, `q5_k_m`, `q6_k` or
    /// `f16` all still validate, but a hub download always takes the pinned Q8_0 file wavo
    /// publishes now. An explicit `asr_model` file is used as it is, whatever was downloaded
    /// as it.
    pub asr_quant: String,
    /// Where the model runs: `vulkan` (the default: the GPU, with a CPU fallback that says so),
    /// `auto` (wavo's own pick for the machine) or `cpu`.
    pub asr_backend: String,
    /// None resolves under `models_dir` (or `<vikram home>/models` when unset).
    pub models_dir: Option<PathBuf>,
    /// Spoken language for local ASR. For TinyASR: `None`, empty, `auto` or `detect` lets
    /// tinylid choose `en` or `hi` per utterance; an explicit `en` or `hi` selects that pack's
    /// language (`en`, `hi`, `ru`, `uk`, `mr`, `ur`) and skips language detection. Wavo uses
    /// its own auto-detection when unset and its model's language code when set.
    pub asr_language: Option<String>,
    /// Words and phrases the beam search should lean towards, separated by newlines (a comma
    /// also works). This is what rescues proper nouns: measured here, Whistle hears the name
    /// "Vikram" as "Thecrem" until it is listed, and hears it correctly once it is. TinyASR and
    /// Cactus consume this; wavo ignores it.
    pub asr_keywords: String,
    pub asr_timeout_secs: u64,
    /// Which engine transcribes: `local` (the default — the built-in TinyASR model, no key, no
    /// network), `webspeech` (free and keyless: the browser's Chrome speech engine, with the
    /// audio going to Google from the page), or `custom` (an OpenAI-compatible endpoint the
    /// operator points `stt_base_url` at).
    /// Any failure falls back to the local model with one note, never a dead turn.
    #[serde(alias = "stt_backend")]
    pub stt_provider: String,
    /// The endpoint the `custom` cloud provider talks to. It has no preset, so it must be set:
    /// the API base (`…/v1`), with `/audio/transcriptions` appended.
    pub stt_base_url: String,
    /// The model the `custom` cloud provider names; required for that provider. Any name the
    /// endpoint accepts works.
    pub stt_model: String,
    /// The environment variable the cloud key is read from. The key itself is never written to
    /// `voice.json` and never printed; only this name is stored.
    pub stt_api_key_env: String,
    /// The language a cloud provider is told to expect: a BCP-47 tag reduced to its ISO-639-1
    /// subtag (`en`) for the OpenAI-compatible shape. `webspeech` passes it to the page as
    /// `SpeechRecognition.lang`. Separate from `asr_language`, which is the local engine's.
    pub stt_language: String,
    /// How long `webspeech` waits for the browser to post a transcript, in milliseconds. The
    /// listener is closed at the deadline and the local engine transcribes instead.
    pub webspeech_timeout_ms: u64,
    pub tts_helper: String,
    pub tts_fallback: String,
    pub tts_voice: Option<PathBuf>,
    /// Spoken language for synthesis (`en`, `en-gb`, `de`). None leaves the helper's own default,
    /// which on a fresh machine is whatever espeak-ng was built for.
    pub tts_language: Option<String>,
    /// Which synthesizer speaks: `vikram` (the default — the JARVIS Piper voice
    /// `en_GB-jarvis-high.onnx` in `models/piper`, auto-downloaded on first companion/voice
    /// run, falling back to an existing voice or espeak-ng), `elevenlabs`, or the OpenAI-compatible
    /// `openai`/`custom`. `local` is still accepted as an alias for `vikram`, so an older
    /// `voice.json` keeps loading. Vikram stays the default because it needs no key, no network
    /// and no billing.
    #[serde(alias = "tts_backend")]
    pub tts_provider: String,
    /// The endpoint a cloud synthesizer talks to. Empty means the preset's own endpoint;
    /// `custom` must set it. `elevenlabs` takes the base before the voice id, `openai`/`custom`
    /// take the API base (`…/v1`), and `/audio/speech` is appended.
    pub tts_base_url: String,
    /// The environment variable the cloud key is read from. The key itself is never written to
    /// `voice.json` and never printed; only this name is stored.
    pub tts_api_key_env: String,
    /// The ElevenLabs voice to speak with, for example `JBFqnCBsd6RMkjVDRZzb` (their published
    /// sample voice). Empty by default on purpose: a built-in voice id would bill an operator who
    /// never chose one. Set it with `vikram voice config set tts_voice_id <id>`.
    pub tts_voice_id: String,
    /// The cloud model id. Empty means the provider's default: `eleven_turbo_v2_5` for
    /// ElevenLabs, `tts-1` for the OpenAI shape. Any id the endpoint accepts works, so
    /// `eleven_flash_v2_5`, `gpt-4o-mini-tts` and the like are `config set tts_model`.
    pub tts_model: String,
    /// Kokoro runs through a bundled Python helper (`kokoro-onnx` or `kokoro`); this names the
    /// interpreter (`python3` by default).
    pub kokoro_python: String,
    /// Optional path to a custom Kokoro helper script; empty uses the bundled
    /// `kokoro_helper.py` materialized under `<vikram home>/helpers/`.
    pub kokoro_helper: Option<PathBuf>,
    /// Optional local Kokoro ONNX model path; empty lets the helper cache `kokoro-v1.0.onnx`
    /// under `<vikram home>/kokoro/`.
    pub kokoro_model: String,
    /// Optional local `voices-v1.0.bin` path for `kokoro-onnx`.
    pub kokoro_voices: String,
    /// How long one Kokoro synthesis may take before the helper is restarted.
    pub kokoro_timeout_secs: u64,
    /// Speaking rate in words per minute (80..=450). 175 is espeak-ng's own default; piper gets
    /// the reciprocal as `--length_scale`.
    pub rate: u32,
    /// Output amplitude, 0.0 silent ..= 1.0 unattenuated.
    pub volume: f32,
    pub player_helper: String,
    pub player_fallback: String,
    pub max_record_ms: u64,
    /// How long a take waits for speech to start before it ends quietly instead of sitting out
    /// `max_record_ms`. A continuous listener (`vikram companion`) reopens the mic at once, so a
    /// short wait here keeps the loop responsive. `0` disables the early stop.
    pub no_speech_timeout_ms: u64,
    pub sample_rate: u16,
    /// Microphone tuning preset (`auto`, `laptop`, `headset`, `studio`).
    pub mic_profile: MicProfile,
    pub rms_threshold: f32,
    pub hangover_ms: u64,
    /// A run shorter than this is a click, not a word.
    pub min_speech_ms: u64,
    /// How far above the measured noise floor a frame must sit to count as voiced.
    pub floor_ratio: f32,
    /// Energy-triggered barge-in (companion only): sustained microphone energy over a
    /// playing reply stops the playback and the take becomes the next turn. The concurrent
    /// microphone half is [`barge_monitor::BargeMonitor`], which feeds mic RMS plus the
    /// assistant's output level into `DuplexController::on_mic_rms_with_output` while TTS
    /// plays. Opt-in because on open speakers the microphone hears the reply itself, which
    /// no energy gate can tell from the operator — headphones are the honest use. Default
    /// off, and an older `voice.json` without the key keeps it off.
    pub barge_in: bool,
    /// Wake-word gating (companion ears only): when on, an utterance is submitted only
    /// if it starts with [`Self::wake_word`] (after an optional hey/hi/ok/okay), or it
    /// follows a bare wake phrase in the next take. Default off, so the companion keeps
    /// its always-on behaviour until the operator opts in.
    pub wake_enabled: bool,
    /// The wake phrase, matched case-insensitively as whole words at the start of an
    /// utterance. `"vikram"` by default; may be a longer phrase such as
    /// `"assistant vikram"`. Must be non-blank while [`Self::wake_enabled`] is on.
    pub wake_word: String,
    /// Acoustic wake-word detection: an energy-gated speech burst is decoded by a small
    /// Whisper model and matched fuzzily against [`Self::wake_word`]. Off by default; enabling
    /// it also engages the wake gate (the transcript gate remains the fallback either way).
    pub wake_acoustic: bool,
    /// Model used for the acoustic wake burst: a wavo hub name (`whisper-tiny.en` by default)
    /// or a path to a local `.gguf` file.
    pub wake_model: String,
    /// Speaker identity (companion ears only): answer only the enrolled owner's voice.
    /// Fail-open whenever the model or voiceprint is missing, and clips with under 0.8 s of
    /// actual speech are not judged. Off by default.
    pub voice_id_enabled: bool,
    /// Cosine-similarity threshold for the owner voiceprint (0.0..=1.0, default 0.30).
    /// `VIKRAM_VOICE_ID_THRESHOLD` overrides it at runtime.
    pub voice_id_threshold: f32,
    /// Optional explicit WeSpeaker ResNet34 ONNX model path; empty uses
    /// `VIKRAM_VOICE_ID_MODEL` or `<vikram home>/voiceid/voxceleb_resnet34_LM.onnx`.
    pub voice_id_model: Option<PathBuf>,
    /// Optional explicit voiceprint path; empty uses `<vikram home>/voiceid/owner.json`.
    pub voice_id_enrollment: Option<PathBuf>,
    /// Turn-taking eagerness: `patient`, `balanced` (default), or `responsive`. Controls how
    /// long the companion waits through pauses and hesitation before replying.
    pub eot_eagerness: String,
    /// Input device name, matched case-insensitively against cpal's list. None = default.
    pub input_device: Option<String>,
    /// Output device name. None = default.
    pub output_device: Option<String>,
}

impl Default for VoiceConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            stt_enabled: true,
            tts_enabled: true,
            cactus_enabled: true,
            capture_helper: "parecord".into(),
            capture_fallback: "arecord".into(),
            asr_model: PathBuf::new(),
            // TinyASR is the built-in default. Missing models are reported honestly at
            // probe/first-utterance time; `cactus` and `wavo` remain explicit choices.
            asr_engine: AsrEngineChoice::TinyAsr,
            asr_quant: "q8_0".into(),
            asr_backend: "vulkan".into(),
            models_dir: None,
            asr_language: None,
            // The assistant's own name is the one proper noun it is guaranteed to hear and the
            // one an acoustic model is least likely to know.
            asr_keywords: "Vikram".into(),
            asr_timeout_secs: 120,
            stt_provider: "local".into(),
            stt_base_url: String::new(),
            stt_model: String::new(),
            stt_api_key_env: "GOOGLE_API_KEY".into(),
            stt_language: "en-US".into(),
            webspeech_timeout_ms: webspeech::DEFAULT_TIMEOUT_MS,
            tts_helper: "piper".into(),
            // No silent espeak-ng substitution: speech fails loudly with an install hint
            // instead of degrading to a robotic voice. A non-empty value is an explicit opt-in.
            tts_fallback: String::new(),
            tts_voice: None,
            tts_language: None,
            tts_provider: "vikram".into(),
            tts_base_url: String::new(),
            tts_api_key_env: "ELEVENLABS_API_KEY".into(),
            tts_voice_id: String::new(),
            tts_model: String::new(),
            kokoro_python: "python3".into(),
            kokoro_helper: None,
            kokoro_model: String::new(),
            kokoro_voices: String::new(),
            kokoro_timeout_secs: 120,
            rate: 175,
            volume: 1.0,
            player_helper: "paplay".into(),
            player_fallback: "aplay".into(),
            max_record_ms: 8_000,
            no_speech_timeout_ms: 2_000,
            sample_rate: 16_000,
            mic_profile: MicProfile::Auto,
            rms_threshold: 0.01,
            hangover_ms: 200,
            min_speech_ms: 250,
            floor_ratio: 2.5,
            barge_in: false,
            wake_enabled: false,
            wake_word: "vikram".into(),
            wake_acoustic: false,
            wake_model: wake::DEFAULT_WAKE_MODEL.into(),
            voice_id_enabled: false,
            voice_id_threshold: voice_id::DEFAULT_THRESHOLD,
            voice_id_model: None,
            voice_id_enrollment: None,
            eot_eagerness: "balanced".into(),
            input_device: None,
            output_device: None,
        }
    }
}

impl VoiceConfig {
    /// Apply tuned VAD thresholds for the given [`MicProfile`].
    pub fn apply_mic_profile(&mut self, profile: MicProfile) {
        self.mic_profile = profile;
        match profile {
            MicProfile::Auto => {}
            MicProfile::Laptop => {
                self.rms_threshold = 0.004;
                self.floor_ratio = 2.2;
                self.hangover_ms = 300;
                self.min_speech_ms = 180;
            }
            MicProfile::Headset => {
                self.rms_threshold = 0.008;
                self.floor_ratio = 2.5;
                self.hangover_ms = 220;
                self.min_speech_ms = 200;
            }
            MicProfile::Studio => {
                self.rms_threshold = 0.01;
                self.floor_ratio = 2.5;
                self.hangover_ms = 200;
                self.min_speech_ms = 250;
            }
        }
    }

    /// Apply companion defaults: enables voice, resolves [`MicProfile::Auto`] to
    /// [`MicProfile::Laptop`] with tuned thresholds, and sets `asr_language` to `"en"` for
    /// legacy engines when unset. TinyASR keeps `None` so tinylid auto-detects `en`/`hi`.
    pub fn apply_companion_defaults(&mut self) {
        self.enabled = true;
        self.stt_enabled = true;
        self.tts_enabled = true;
        // The companion is full-duplex: keep the mic monitor armed during reply playback so
        // user speech can interrupt (see barge_monitor::BargeMonitor).
        self.barge_in = true;
        if self.asr_engine != AsrEngineChoice::TinyAsr && self.asr_language.is_none() {
            self.asr_language = Some("en".to_owned());
        }
        if self.mic_profile == MicProfile::Auto
            || (self.mic_profile == MicProfile::Laptop && self.rms_threshold == 0.01)
        {
            self.apply_mic_profile(MicProfile::Laptop);
        }
    }

    pub fn validate(&self) -> Result<()> {
        if self.max_record_ms == 0 {
            return Err(VoiceError::Config("max_record_ms must be positive".into()));
        }
        if self.asr_timeout_secs == 0 {
            return Err(VoiceError::Config(
                "asr_timeout_secs must be positive".into(),
            ));
        }
        if self.webspeech_timeout_ms == 0 {
            return Err(VoiceError::Config(
                "webspeech_timeout_ms must be positive; the browser gets this long to answer"
                    .into(),
            ));
        }
        if self.webspeech_timeout_ms > 600_000 {
            return Err(VoiceError::Config(
                "webspeech_timeout_ms must be at most 600000 (ten minutes); a longer wait is a \
                 stuck turn, not a slow one"
                    .into(),
            ));
        }
        if !(0.0..=1.0).contains(&self.rms_threshold) {
            return Err(VoiceError::Config(
                "rms_threshold must be between 0 and 1".into(),
            ));
        }
        if self.sample_rate == 0 {
            return Err(VoiceError::Config("sample_rate must be positive".into()));
        }
        if !(1.0..=20.0).contains(&self.floor_ratio) {
            return Err(VoiceError::Config(
                "floor_ratio must be between 1 and 20".into(),
            ));
        }
        if self.min_speech_ms == 0 {
            return Err(VoiceError::Config("min_speech_ms must be positive".into()));
        }
        if !(80..=450).contains(&self.rate) {
            return Err(VoiceError::Config(
                "rate must be between 80 and 450 words per minute".into(),
            ));
        }
        if !(0.0..=1.0).contains(&self.volume) {
            return Err(VoiceError::Config("volume must be between 0 and 1".into()));
        }
        if asr_quant_name(&self.asr_quant).is_none() {
            return Err(VoiceError::Config(format!(
                "asr_quant: unknown quantization {:?}; supported: {}",
                self.asr_quant.trim(),
                ASR_QUANT_NAMES
            )));
        }
        let tts_provider = TtsProvider::parse(&self.tts_provider).ok_or_else(|| {
            VoiceError::Config(format!(
                "tts_provider `{}` is not one of: {} (local is an alias for vikram)",
                self.tts_provider.trim(),
                TtsProvider::NAMES
            ))
        })?;
        let stt_provider = SttProvider::parse(&self.stt_provider).ok_or_else(|| {
            VoiceError::Config(format!(
                "stt_provider `{}` is not one of: {}",
                self.stt_provider.trim(),
                SttProvider::NAMES
            ))
        })?;
        if self.tts_api_key_env.trim().is_empty() {
            return Err(VoiceError::Config(
                "tts_api_key_env is empty; name the environment variable that holds the key".into(),
            ));
        }
        if self.stt_api_key_env.trim().is_empty() {
            return Err(VoiceError::Config(
                "stt_api_key_env is empty; name the environment variable that holds the key".into(),
            ));
        }
        let language = self.stt_language.trim();
        if language.is_empty() {
            return Err(VoiceError::Config(
                "stt_language is empty; set a BCP-47 tag like en-US, or local".into(),
            ));
        }
        if language.chars().any(char::is_whitespace) {
            return Err(VoiceError::Config(format!(
                "stt_language `{language}` contains whitespace; use a BCP-47 tag like en-US"
            )));
        }
        for (name, url) in [
            ("stt_base_url", &self.stt_base_url),
            ("tts_base_url", &self.tts_base_url),
        ] {
            let url = url.trim();
            if !url.is_empty() && !(url.starts_with("http://") || url.starts_with("https://")) {
                return Err(VoiceError::Config(format!(
                    "{name} `{url}` is not an http(s) URL; leave it empty for the preset's own \
                     endpoint, or set one that starts with https://"
                )));
            }
        }
        if stt_provider == SttProvider::Custom && self.stt_base_url.trim().is_empty() {
            return Err(VoiceError::Config(
                "stt_provider is custom but stt_base_url is empty; custom has no preset endpoint, \
                 so set one with `vikram voice config set stt_base_url https://host/v1`"
                    .into(),
            ));
        }
        if stt_provider == SttProvider::Custom && self.stt_model.trim().is_empty() {
            return Err(VoiceError::Config(
                "stt_provider is custom but stt_model is empty; name the model the endpoint \
                 expects"
                    .into(),
            ));
        }
        if tts_provider == TtsProvider::Custom && self.tts_base_url.trim().is_empty() {
            return Err(VoiceError::Config(
                "tts_provider is custom but tts_base_url is empty; custom has no preset endpoint, \
                 so set one with `vikram voice config set tts_base_url https://host/v1`"
                    .into(),
            ));
        }
        if AsrBackend::parse(&self.asr_backend).is_none() {
            return Err(VoiceError::Config(format!(
                "asr_backend `{}` is not one of: vulkan, auto, cpu",
                self.asr_backend.trim()
            )));
        }
        if self.asr_engine == AsrEngineChoice::TinyAsr {
            crate::tinyasr::validate_language(self.asr_language.as_deref())?;
        }
        if let Some(language) = self.tts_language.as_deref() {
            let language = language.trim();
            if language.is_empty() {
                return Err(VoiceError::Config(
                    "tts_language is set but empty; set a tag like en or en-gb, or remove it"
                        .into(),
                ));
            }
            if language.chars().any(char::is_whitespace) {
                return Err(VoiceError::Config(format!(
                    "tts_language `{language}` contains whitespace; use an espeak voice tag like en-gb"
                )));
            }
        }
        if EotEagerness::parse(&self.eot_eagerness).is_none() {
            return Err(VoiceError::Config(format!(
                "eot_eagerness `{}` is not one of: patient, balanced, responsive",
                self.eot_eagerness.trim()
            )));
        }
        if self.wake_enabled && self.wake_word.trim().is_empty() {
            return Err(VoiceError::Config(
                "wake_word is empty while wake_enabled is on; name the phrase that wakes \
                 the companion ears, or turn wake_enabled off"
                    .into(),
            ));
        }
        if self.wake_acoustic && self.wake_word.trim().is_empty() {
            return Err(VoiceError::Config(
                "wake_word is empty while wake_acoustic is on; name the phrase the acoustic \
                 detector listens for, or turn wake_acoustic off"
                    .into(),
            ));
        }
        if !self.voice_id_threshold.is_finite() || !(0.0..=1.0).contains(&self.voice_id_threshold) {
            return Err(VoiceError::Config(
                "voice_id_threshold must be between 0 and 1".into(),
            ));
        }
        Ok(())
    }
}

impl VoiceConfig {
    /// `$VIKRAM_HOME/voice.json` when the variable is set, else `~/.vikram/voice.json`. The
    /// variable *is* the home, exactly as `vikram_runtime::config::vikram_home` treats it.
    pub fn config_path() -> PathBuf {
        voice_config_path(
            std::env::var_os("VIKRAM_HOME").as_deref(),
            std::env::var_os("HOME")
                .or_else(|| std::env::var_os("USERPROFILE"))
                .as_deref(),
        )
    }

    /// Defaults overlaid with the operator's file. A malformed file is an error, not a silent
    /// reset: an operator who edited the wrong key should hear about it.
    pub fn load() -> Result<Self> {
        let path = Self::config_path();
        if !path.is_file() {
            return Ok(Self::default());
        }
        let text = std::fs::read_to_string(&path)
            .map_err(|err| VoiceError::Config(format!("read {}: {err}", path.display())))?;
        serde_json::from_str(&text)
            .map_err(|err| VoiceError::Config(format!("parse {}: {err}", path.display())))
    }

    pub fn save(&self) -> Result<PathBuf> {
        let path = Self::config_path();
        self.save_to(&path)?;
        Ok(path)
    }

    /// Write to an explicit path. `save` is this against `config_path`, and the split exists so the
    /// writing can be tested without touching the operator's real file.
    pub fn save_to(&self, path: &std::path::Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|err| VoiceError::Config(format!("create {}: {err}", parent.display())))?;
        }
        let text = serde_json::to_string_pretty(self)
            .map_err(|err| VoiceError::Config(format!("serialize voice config: {err}")))?;
        std::fs::write(path, text)
            .map_err(|err| VoiceError::Config(format!("write {}: {err}", path.display())))
    }
}

/// The one place the `$VIKRAM_HOME` convention is applied to the voice config: a set variable
/// is already the home, so the file sits directly under it; without it the file sits under
/// `~/.vikram`.
fn voice_config_path(home: Option<&OsStr>, user_home: Option<&OsStr>) -> PathBuf {
    match home.filter(|home| !home.is_empty()) {
        Some(home) => PathBuf::from(home).join("voice.json"),
        None => user_home
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."))
            .join(".vikram")
            .join("voice.json"),
    }
}

/// `$VIKRAM_HOME` when set (the variable *is* the home), else `~/.vikram`. Mirrors the runtime's
/// convention; helpers and the speaker-ID cache live under it.
pub fn vikram_home() -> PathBuf {
    vikram_home_in(
        std::env::var_os("VIKRAM_HOME").as_deref(),
        std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .as_deref(),
    )
}

fn vikram_home_in(home: Option<&OsStr>, user_home: Option<&OsStr>) -> PathBuf {
    match home.filter(|home| !home.is_empty()) {
        Some(home) => PathBuf::from(home),
        None => user_home
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."))
            .join(".vikram"),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StageStatus {
    /// Usable on the built-in engine this stage prefers. The string names that engine.
    Ready(String),
    /// Usable, but only on a fallback path (helper binary, detected engine). The string says
    /// what is missing and what is being used instead.
    Degraded(String),
    Missing(String),
    Disabled(String),
}

impl StageStatus {
    pub fn is_ready(&self) -> bool {
        matches!(self, Self::Ready(_) | Self::Degraded(_))
    }

    pub fn is_degraded(&self) -> bool {
        !matches!(self, Self::Ready(_))
    }

    pub fn label(&self) -> String {
        match self {
            Self::Ready(engine) => format!("ready: {engine}"),
            Self::Degraded(reason) => format!("degraded: {reason}"),
            Self::Missing(reason) => format!("missing: {reason}"),
            Self::Disabled(reason) => format!("disabled: {reason}"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VoiceStatus {
    pub enabled: bool,
    pub mic_profile: MicProfile,
    pub capture: StageStatus,
    pub asr: StageStatus,
    pub tts: StageStatus,
    pub playback: StageStatus,
    /// Optional acoustic wake-word path; reported when enabled, omitted from the default
    /// status lines while disabled.
    pub wake: StageStatus,
    /// Optional speaker-ID path; reported when enabled, omitted from the default status lines
    /// while disabled.
    pub voice_id: StageStatus,
    /// True when any stage is not running on its built-in engine: a reportable degradation,
    /// not a silent substitution.
    pub degraded: bool,
    /// Runtime degradation notes (fast-path failures, fallbacks taken at run time), appended
    /// to `lines()` so the CLI reports them instead of swallowing them.
    pub notes: Vec<String>,
}

impl VoiceStatus {
    pub fn is_ready(&self) -> bool {
        self.enabled
            && self.capture.is_ready()
            && self.asr.is_ready()
            && self.tts.is_ready()
            && self.playback.is_ready()
    }

    pub fn lines(&self) -> Vec<String> {
        let mut lines = vec![
            format!("enabled: {}", self.enabled),
            format!("capture:  {}", self.capture.label()),
            format!("asr:      {}", self.asr.label()),
            format!("tts:      {}", self.tts.label()),
            format!("playback: {}", self.playback.label()),
        ];
        if !matches!(self.wake, StageStatus::Disabled(_)) {
            lines.push(format!("wake:     {}", self.wake.label()));
        }
        if !matches!(self.voice_id, StageStatus::Disabled(_)) {
            lines.push(format!("voice_id: {}", self.voice_id.label()));
        }
        if self.degraded {
            lines.push("degraded: true (some stage is off its built-in engine)".into());
        }
        lines.extend(self.notes.iter().cloned());
        lines
    }
}

/// The audio devices the default host reports, by name. Enumeration never opens a stream, so an
/// operator can list devices without opting in to voice I/O.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize)]
pub struct Devices {
    pub inputs: Vec<String>,
    pub outputs: Vec<String>,
}

impl Devices {
    /// Build a report from raw device names, sorting and deduplicating each side.
    pub fn new(
        inputs: impl IntoIterator<Item = String>,
        outputs: impl IntoIterator<Item = String>,
    ) -> Self {
        Self {
            inputs: sorted_unique(inputs),
            outputs: sorted_unique(outputs),
        }
    }

    /// The operator-facing block: a heading per direction, then one indented name per line, or
    /// `none` so an empty machine is stated rather than looking like a truncated list.
    pub fn lines(&self) -> Vec<String> {
        let mut lines = Vec::with_capacity(2 + self.inputs.len() + self.outputs.len());
        push_device_lines(&mut lines, "input", &self.inputs);
        push_device_lines(&mut lines, "output", &self.outputs);
        lines
    }

    /// The `--json` shape: `{"inputs":[...],"outputs":[...]}`. Serializing strings cannot fail,
    /// but an empty report is returned rather than a panic if it ever does.
    pub fn to_json(&self) -> String {
        serde_json::to_string(self).unwrap_or_else(|_| r#"{"inputs":[],"outputs":[]}"#.to_string())
    }
}

/// Every input and output device on the default host. A host that cannot be created, or an
/// enumeration that fails, yields empty vectors; the caller prints them as `none`.
pub fn devices() -> Devices {
    Devices::new(default_host_input_names(), default_host_output_names())
}

/// cpal's default host, without the `expect` panic in `cpal::default_host`. The available hosts
/// are tried in cpal's own preference order, so the first one that constructs is the default;
/// when none does, there is no host and every list is empty.
fn default_host() -> Option<cpal::Host> {
    cpal::available_hosts()
        .into_iter()
        .find_map(|id| cpal::host_from_id(id).ok())
}

fn default_host_input_names() -> Vec<String> {
    let Some(host) = default_host() else {
        return Vec::new();
    };
    match host.input_devices() {
        Ok(devices) => devices
            .map(|device| capture::device_name(&device))
            .collect(),
        Err(_) => Vec::new(),
    }
}

fn default_host_output_names() -> Vec<String> {
    let Some(host) = default_host() else {
        return Vec::new();
    };
    match host.output_devices() {
        Ok(devices) => devices
            .map(|device| capture::device_name(&device))
            .collect(),
        Err(_) => Vec::new(),
    }
}

/// Sort names and collapse exact duplicates, keeping each device's own spelling.
fn sorted_unique(names: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut names: Vec<String> = names.into_iter().filter(|name| !name.is_empty()).collect();
    names.sort();
    names.dedup();
    names
}

fn push_device_lines(lines: &mut Vec<String>, label: &str, names: &[String]) {
    lines.push(format!("{label} devices:"));
    if names.is_empty() {
        lines.push("  none".to_string());
    } else {
        lines.extend(names.iter().map(|name| format!("  {name}")));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn devices_sort_and_deduplicate_their_names() {
        let devices = Devices::new(
            ["USB Mic", "Built-in Mic", "USB Mic", "HDMI"].map(str::to_string),
            ["Speakers", "Headphones", "Speakers"].map(str::to_string),
        );
        assert_eq!(devices.inputs, ["Built-in Mic", "HDMI", "USB Mic"]);
        assert_eq!(devices.outputs, ["Headphones", "Speakers"]);
    }

    #[test]
    fn an_empty_device_list_prints_none() {
        let devices = Devices::default();
        assert!(devices.inputs.is_empty());
        assert!(devices.outputs.is_empty());
        assert_eq!(
            devices.lines(),
            ["input devices:", "  none", "output devices:", "  none"]
        );
    }

    #[test]
    fn devices_print_one_indented_name_per_line() {
        let devices = Devices::new(["Mic B", "Mic A"].map(str::to_string), Vec::<String>::new());
        assert_eq!(
            devices.lines(),
            [
                "input devices:",
                "  Mic A",
                "  Mic B",
                "output devices:",
                "  none"
            ]
        );
    }

    #[test]
    fn devices_json_is_the_documented_shape() {
        let devices = Devices::new(
            ["Mic"].map(str::to_string),
            ["Speakers", "Headphones"].map(str::to_string),
        );
        assert_eq!(
            devices.to_json(),
            r#"{"inputs":["Mic"],"outputs":["Headphones","Speakers"]}"#
        );
        assert_eq!(
            Devices::default().to_json(),
            r#"{"inputs":[],"outputs":[]}"#
        );
    }

    #[test]
    fn defaults_are_off_until_the_operator_opts_in() {
        let config = VoiceConfig::default();
        assert!(!config.enabled);
        config.validate().expect("defaults must be valid");
        let status = probe(&config);
        assert!(!status.is_ready());
        // The status shape is what matters here, not how many stages happen to be degraded on
        // the machine running the test: a box with piper installed has one line fewer.
        let lines = status.lines();
        assert_eq!(lines[0], "enabled: false");
        for stage in ["capture:", "asr:", "tts:", "playback:"] {
            assert!(
                lines.iter().any(|line| line.starts_with(stage)),
                "{stage} missing from {lines:?}"
            );
        }
        assert!(lines.len() >= 5 && lines.len() <= 6, "{lines:?}");
    }

    #[test]
    fn a_fresh_install_defaults_to_the_tinyasr_engine() {
        let config = VoiceConfig::default();
        assert!(
            config.cactus_enabled,
            "the cactus switch is on out of the box"
        );
        assert_eq!(
            config.asr_engine,
            AsrEngineChoice::TinyAsr,
            "a fresh install transcribes with tinyasr; missing models are reported honestly"
        );
        assert_eq!(
            serde_json::to_value(&config).unwrap()["asr_engine"],
            serde_json::json!("tinyasr")
        );
        assert_eq!(AsrEngineChoice::TinyAsr.to_string(), "tinyasr");
        assert_eq!(
            AsrEngineChoice::parse("  TINYASR "),
            Some(AsrEngineChoice::TinyAsr)
        );
        assert_eq!(
            AsrEngineChoice::parse("tiny_asr"),
            Some(AsrEngineChoice::TinyAsr)
        );
        assert_eq!(
            AsrEngineChoice::parse("tiny-asr"),
            Some(AsrEngineChoice::TinyAsr)
        );
        assert_eq!(AsrEngineChoice::Wavo.to_string(), "wavo");
        assert_eq!(
            AsrEngineChoice::parse("  WAVO "),
            Some(AsrEngineChoice::Wavo)
        );
        assert_eq!(
            AsrEngineChoice::parse("Cactus"),
            Some(AsrEngineChoice::Cactus)
        );
        assert_eq!(AsrEngineChoice::parse("whistle"), None);
        assert!(AsrEngineChoice::TinyAsr.unavailable().is_none());
        assert!(AsrEngineChoice::Cactus.unavailable().is_none());
        assert!(AsrEngineChoice::Wavo.unavailable().is_none());
        assert_eq!(AsrEngineChoice::NAMES, "cactus, wavo, tinyasr");
    }

    #[test]
    fn all_engine_names_round_trip_through_the_config_file() {
        for (name, choice) in [
            ("tinyasr", AsrEngineChoice::TinyAsr),
            ("cactus", AsrEngineChoice::Cactus),
            ("wavo", AsrEngineChoice::Wavo),
        ] {
            let json = format!(r#"{{"asr_engine": "{name}"}}"#);
            let config: VoiceConfig = serde_json::from_str(&json).unwrap();
            assert_eq!(config.asr_engine, choice, "{name}");
            let written = serde_json::to_string(&config).unwrap();
            assert!(
                written.contains(&format!("\"asr_engine\":\"{name}\"")),
                "{written}"
            );
        }
        for alias in ["tiny_asr", "tiny-asr"] {
            let config: VoiceConfig =
                serde_json::from_str(&format!(r#"{{"asr_engine": "{alias}"}}"#)).unwrap();
            assert_eq!(config.asr_engine, AsrEngineChoice::TinyAsr, "{alias}");
        }
        let older: VoiceConfig = serde_json::from_str(r#"{"enabled": true}"#).unwrap();
        assert_eq!(
            older.asr_engine,
            AsrEngineChoice::TinyAsr,
            "an older voice.json inherits the tinyasr default"
        );
        assert!(
            older.cactus_enabled,
            "and it inherits the cactus switch, which is on by default"
        );
    }

    #[test]
    fn the_cactus_switch_and_engine_round_trip_through_the_config_file() {
        let config = VoiceConfig {
            cactus_enabled: true,
            asr_engine: AsrEngineChoice::Cactus,
            ..Default::default()
        };
        let json = serde_json::to_string(&config).unwrap();
        assert!(json.contains("\"cactus_enabled\":true"), "{json}");
        assert!(json.contains("\"asr_engine\":\"cactus\""), "{json}");
        let parsed: VoiceConfig = serde_json::from_str(&json).unwrap();
        assert!(parsed.cactus_enabled);
        assert_eq!(parsed.asr_engine, AsrEngineChoice::Cactus);
    }

    #[test]
    fn bad_config_is_rejected_before_any_device_is_opened() {
        let config = VoiceConfig {
            max_record_ms: 0,
            ..Default::default()
        };
        assert!(config.validate().is_err());
        let config = VoiceConfig {
            rms_threshold: 1.5,
            ..Default::default()
        };
        assert!(config.validate().is_err());
    }

    #[test]
    fn a_spoken_language_must_look_like_a_voice_tag() {
        let blank = VoiceConfig {
            tts_language: Some("  ".into()),
            ..Default::default()
        };
        assert!(blank.validate().is_err());
        let spaced = VoiceConfig {
            tts_language: Some("en gb".into()),
            ..Default::default()
        };
        assert!(spaced.validate().is_err());
        let fine = VoiceConfig {
            tts_language: Some("en-gb".into()),
            ..Default::default()
        };
        fine.validate().expect("a plain tag is accepted");
    }

    #[test]
    fn stage_labels_name_the_engine_or_the_problem() {
        assert_eq!(
            StageStatus::Ready("built-in cpal".into()).label(),
            "ready: built-in cpal"
        );
        assert_eq!(
            StageStatus::Degraded("no cpal device; using parec".into()).label(),
            "degraded: no cpal device; using parec"
        );
        assert_eq!(
            StageStatus::Missing("no piper".into()).label(),
            "missing: no piper"
        );
        assert_eq!(
            StageStatus::Disabled("operator opt-in".into()).label(),
            "disabled: operator opt-in"
        );
        assert!(StageStatus::Degraded("x".into()).is_ready());
        assert!(StageStatus::Degraded("x".into()).is_degraded());
        assert!(!StageStatus::Ready("built-in".into()).is_degraded());
    }

    #[test]
    fn runtime_notes_are_reported_not_swallowed() {
        let status = VoiceStatus {
            enabled: true,
            mic_profile: MicProfile::Laptop,
            capture: StageStatus::Ready("built-in cpal".into()),
            asr: StageStatus::Ready("built-in wavo".into()),
            tts: StageStatus::Degraded("no piper voice; using espeak-ng".into()),
            playback: StageStatus::Ready("built-in cpal".into()),
            wake: StageStatus::Disabled("off".into()),
            voice_id: StageStatus::Disabled("off".into()),
            degraded: true,
            notes: vec!["cloud stt failed; used local wavo".into()],
        };
        let lines = status.lines().join("\n");
        assert!(status.is_ready());
        assert!(lines.contains("cloud stt failed; used local wavo"));
        assert!(lines.contains("degraded: true"));
    }

    #[test]
    fn missing_helper_message_names_a_fix() {
        let text = missing_tool_message("parecord");
        assert!(text.contains("parecord"));
        assert!(text.contains("install"));
    }

    #[test]
    fn both_sides_default_on_for_an_old_voice_json() {
        let config: VoiceConfig = serde_json::from_str(r#"{"enabled": true}"#).unwrap();
        assert!(config.enabled);
        assert!(
            config.stt_enabled,
            "an older voice.json keeps its listening half on"
        );
        assert!(config.tts_enabled, "and keeps its speaking half on");
        let turned_off = VoiceConfig {
            stt_enabled: false,
            tts_enabled: false,
            ..config
        };
        let json = serde_json::to_string_pretty(&turned_off).unwrap();
        assert!(json.contains("\"stt_enabled\": false"), "{json}");
        assert!(json.contains("\"tts_enabled\": false"), "{json}");
    }

    #[test]
    fn a_partial_config_file_keeps_the_defaults() {
        let config: VoiceConfig =
            serde_json::from_str(r#"{"max_record_ms": 5000, "asr_language": "en"}"#)
                .expect("partial json parses");
        assert_eq!(config.max_record_ms, 5_000);
        assert_eq!(config.asr_language.as_deref(), Some("en"));
        assert_eq!(config.floor_ratio, 2.5);
        assert!(!config.enabled);
        assert_eq!(
            config.asr_quant, "q8_0",
            "an older voice.json keeps downloading Q8_0"
        );
        assert_eq!(config.asr_backend, "vulkan", "and keeps running on Vulkan");
    }

    #[test]
    fn the_asr_quant_and_backend_are_checked_against_what_the_engine_can_use() {
        let config = VoiceConfig::default();
        assert_eq!(config.asr_quant, "q8_0");
        assert_eq!(config.asr_backend, "vulkan");
        config.validate().expect("the defaults are valid");

        for quant in ["q8_0", "q4_k_m", "Q5_K_M", "q6_k", "f16"] {
            let config = VoiceConfig {
                asr_quant: quant.into(),
                ..Default::default()
            };
            config
                .validate()
                .unwrap_or_else(|err| panic!("{quant}: {err}"));
        }
        for backend in ["vulkan", "auto", "cpu", "CPU"] {
            let config = VoiceConfig {
                asr_backend: backend.into(),
                ..Default::default()
            };
            config
                .validate()
                .unwrap_or_else(|err| panic!("{backend}: {err}"));
        }

        let bad = VoiceConfig {
            asr_quant: "q3_k".into(),
            ..Default::default()
        };
        let err = bad.validate().unwrap_err().to_string();
        assert!(err.contains("asr_quant"), "{err}");
        assert!(err.contains("q4_k_m"), "the error lists the quants: {err}");

        let bad = VoiceConfig {
            asr_backend: "vulcan".into(),
            ..Default::default()
        };
        let err = bad.validate().unwrap_err().to_string();
        assert!(err.contains("asr_backend"), "{err}");
        assert!(err.contains("vulkan, auto, cpu"), "{err}");
    }

    #[test]
    fn the_config_path_follows_the_vikram_home_convention() {
        let path = voice_config_path(
            Some(OsStr::new("/srv/vikram")),
            Some(OsStr::new("/home/op")),
        );
        assert_eq!(path, PathBuf::from("/srv/vikram/voice.json"));
        assert!(
            !path.to_string_lossy().contains(".vikram"),
            "a set VIKRAM_HOME must not be doubled: {}",
            path.display()
        );
        let path = voice_config_path(None, Some(OsStr::new("/home/op")));
        assert_eq!(path, PathBuf::from("/home/op/.vikram/voice.json"));
        let path = voice_config_path(Some(OsStr::new("")), Some(OsStr::new("/home/op")));
        assert_eq!(path, PathBuf::from("/home/op/.vikram/voice.json"));
        assert!(VoiceConfig::config_path().ends_with("voice.json"));
    }

    #[test]
    fn a_ratio_at_or_below_one_is_refused() {
        let refused = VoiceConfig {
            floor_ratio: 0.5,
            ..Default::default()
        };
        assert!(refused.validate().is_err());
        let no_minimum = VoiceConfig {
            min_speech_ms: 0,
            ..Default::default()
        };
        assert!(no_minimum.validate().is_err());
    }

    #[test]
    fn the_vikram_voice_is_the_default_and_needs_no_key() {
        let config = VoiceConfig::default();
        config.validate().expect("the defaults are valid");
        assert_eq!(config.tts_provider, "vikram");
        assert_eq!(
            TtsProvider::parse(&config.tts_provider),
            Some(TtsProvider::Vikram)
        );
        assert_eq!(config.tts_api_key_env, "ELEVENLABS_API_KEY");
        assert!(
            config.tts_voice_id.is_empty(),
            "no voice id is baked in: a default would bill an operator who never chose one"
        );
        assert_eq!(
            config.tts_model, "",
            "empty means the provider's own default, so a preset is not stuck with another's model"
        );
        assert_eq!(
            TtsProvider::parse("ElevenLabs"),
            Some(TtsProvider::ElevenLabs)
        );
        assert_eq!(TtsProvider::ElevenLabs.as_str(), "elevenlabs");
        assert_eq!(TtsProvider::OpenAi.as_str(), "openai");
        assert_eq!(TtsProvider::Custom.as_str(), "custom");
    }

    #[test]
    fn the_local_voice_is_still_accepted_as_an_alias_for_vikram() {
        let config: VoiceConfig = serde_json::from_str(r#"{"tts_backend": "local"}"#).unwrap();
        assert_eq!(
            config.tts_provider, "local",
            "the file is read as it was written"
        );
        assert_eq!(
            TtsProvider::parse(&config.tts_provider),
            Some(TtsProvider::Vikram),
            "and it means the vikram voice"
        );
        config.validate().expect("an older file stays valid");
        assert_eq!(TtsProvider::parse("  LOCAL "), Some(TtsProvider::Vikram));
        assert_eq!(TtsProvider::Vikram.as_str(), "vikram");
    }

    #[test]
    fn an_unknown_tts_provider_is_refused_and_names_all_of_them() {
        let config = VoiceConfig {
            tts_provider: "azure".into(),
            ..Default::default()
        };
        let err = config.validate().unwrap_err().to_string();
        assert!(err.contains("tts_provider"), "{err}");
        assert!(err.contains("vikram, elevenlabs, openai, custom"), "{err}");

        let ok = VoiceConfig {
            tts_provider: "elevenlabs".into(),
            ..Default::default()
        };
        ok.validate().expect(
            "selecting the cloud voice before configuring it is legal: status says what is missing",
        );
    }

    #[test]
    fn an_unknown_stt_provider_is_refused_and_names_all_choices() {
        let config = VoiceConfig {
            stt_provider: "azure".into(),
            ..Default::default()
        };
        let err = config.validate().unwrap_err().to_string();
        assert!(err.contains("stt_provider"), "{err}");
        assert!(err.contains("local, webspeech, custom"), "{err}");

        for provider in ["local", "webspeech", "custom"] {
            let mut config = VoiceConfig {
                stt_provider: provider.into(),
                ..Default::default()
            };
            if provider == "custom" {
                config.stt_base_url = "https://speech.example.test/v1".into();
                config.stt_model = "whisper-1".into();
            }
            config
                .validate()
                .unwrap_or_else(|err| panic!("{provider}: {err}"));
        }
        for removed in ["google", "openai"] {
            assert_eq!(SttProvider::parse(removed), None, "{removed}");
        }
    }

    #[test]
    fn local_is_the_default_in_both_directions() {
        let config = VoiceConfig::default();
        assert_eq!(config.stt_provider, "local");
        assert_eq!(config.stt_api_key_env, "GOOGLE_API_KEY");
        assert_eq!(config.stt_language, "en-US");
        assert_eq!(config.stt_base_url, "");
        assert_eq!(config.stt_model, "");
        assert_eq!(
            config.webspeech_timeout_ms, 60_000,
            "the browser gets a minute by default"
        );
        assert_eq!(config.tts_provider, "vikram");
        assert_eq!(config.tts_base_url, "");
        config.validate().expect("the defaults are valid");
    }

    #[test]
    fn a_cloud_endpoint_must_be_http_or_empty() {
        let bad = VoiceConfig {
            stt_provider: "custom".into(),
            stt_base_url: "file:///etc/passwd".into(),
            ..Default::default()
        };
        let err = bad.validate().unwrap_err().to_string();
        assert!(err.contains("stt_base_url"), "{err}");
        assert!(err.contains("http"), "{err}");

        let no_url = VoiceConfig {
            tts_provider: "custom".into(),
            ..Default::default()
        };
        let err = no_url.validate().unwrap_err().to_string();
        assert!(err.contains("tts_provider is custom"), "{err}");
        assert!(err.contains("tts_base_url"), "{err}");
    }

    #[test]
    fn a_spoken_stt_language_must_look_like_a_tag() {
        let blank = VoiceConfig {
            stt_language: "  ".into(),
            ..Default::default()
        };
        assert!(blank.validate().is_err());
        let spaced = VoiceConfig {
            stt_language: "en US".into(),
            ..Default::default()
        };
        assert!(spaced.validate().is_err());
    }

    #[test]
    fn an_older_voice_json_keeps_the_local_voice() {
        let config: VoiceConfig = serde_json::from_str(r#"{"tts_helper": "piper"}"#).unwrap();
        assert_eq!(config.tts_provider, "vikram");
        assert_eq!(config.tts_api_key_env, "ELEVENLABS_API_KEY");
        assert!(config.tts_voice_id.is_empty());
        assert_eq!(config.stt_provider, "local");
        assert_eq!(config.stt_language, "en-US");
        assert_eq!(config.stt_api_key_env, "GOOGLE_API_KEY");
    }

    #[test]
    fn the_old_key_names_are_read_as_the_new_ones() {
        let config: VoiceConfig =
            serde_json::from_str(r#"{"stt_backend": "webspeech", "tts_backend": "elevenlabs"}"#)
                .unwrap();
        assert_eq!(config.stt_provider, "webspeech");
        assert_eq!(config.tts_provider, "elevenlabs");
        config.validate().expect("both names validate");
    }

    #[test]
    fn the_key_is_named_never_stored() {
        let config = VoiceConfig {
            tts_provider: "elevenlabs".into(),
            tts_voice_id: "abc".into(),
            stt_provider: "custom".into(),
            ..Default::default()
        };
        let json = serde_json::to_string_pretty(&config).unwrap();
        assert!(
            json.contains("\"tts_api_key_env\": \"ELEVENLABS_API_KEY\""),
            "{json}"
        );
        assert!(
            json.contains("\"stt_api_key_env\": \"GOOGLE_API_KEY\""),
            "{json}"
        );
        assert!(
            !json.contains("xi-api-key") && !json.contains("\"tts_api_key\""),
            "the config file stores the variable name, never a key: {json}"
        );
        assert!(
            !json.contains("\"stt_api_key\""),
            "the config file stores the variable name, never a key: {json}"
        );
    }

    #[test]
    fn webspeech_is_an_optional_provider_and_never_a_cloud_one() {
        assert_eq!(
            SttProvider::parse("webspeech"),
            Some(SttProvider::WebSpeech)
        );
        assert_eq!(
            SttProvider::parse("  WEB-SPEECH "),
            Some(SttProvider::WebSpeech),
            "the kebab spelling is accepted"
        );
        assert_eq!(SttProvider::WebSpeech.as_str(), "webspeech");
        assert!(SttProvider::WebSpeech.is_webspeech());
        assert!(
            !SttProvider::WebSpeech.is_cloud(),
            "its audio leaves from the browser, not from this process"
        );
        assert!(SttProvider::Custom.is_cloud());
        assert!(!SttProvider::Local.is_cloud());
        assert!(SttProvider::Custom.is_compatible());

        let config = VoiceConfig {
            stt_provider: "webspeech".into(),
            ..Default::default()
        };
        config
            .validate()
            .expect("webspeech needs no key, no model and no base url");
    }

    #[test]
    fn the_webspeech_timeout_is_positive_and_bounded() {
        let zero = VoiceConfig {
            webspeech_timeout_ms: 0,
            ..Default::default()
        };
        let err = zero.validate().unwrap_err().to_string();
        assert!(err.contains("webspeech_timeout_ms"), "{err}");
        assert!(err.contains("positive"), "{err}");

        let huge = VoiceConfig {
            webspeech_timeout_ms: 600_001,
            ..Default::default()
        };
        let err = huge.validate().unwrap_err().to_string();
        assert!(err.contains("webspeech_timeout_ms"), "{err}");
        assert!(err.contains("600000"), "{err}");

        let fine = VoiceConfig {
            webspeech_timeout_ms: 1_500,
            ..Default::default()
        };
        fine.validate().expect("a short wait is legal");
    }

    #[test]
    fn an_older_voice_json_gets_the_webspeech_default() {
        let config: VoiceConfig = serde_json::from_str(r#"{"stt_provider": "local"}"#).unwrap();
        assert_eq!(config.webspeech_timeout_ms, 60_000);
    }

    #[test]
    fn barge_in_is_off_by_default_and_an_older_config_keeps_it_off() {
        let config = VoiceConfig::default();
        assert!(
            !config.barge_in,
            "energy barge-in is opt-in so open speakers cannot self-interrupt"
        );
        config.validate().expect("the defaults are valid");

        let older: VoiceConfig = serde_json::from_str(r#"{"enabled": true}"#).unwrap();
        assert!(!older.barge_in, "an older voice.json inherits barge-in off");

        let on = VoiceConfig {
            barge_in: true,
            ..Default::default()
        };
        let json = serde_json::to_string(&on).unwrap();
        assert!(json.contains("\"barge_in\":true"), "{json}");
        let parsed: VoiceConfig = serde_json::from_str(&json).unwrap();
        assert!(parsed.barge_in, "an explicit opt-in round-trips");
    }

    #[test]
    fn wake_gating_is_off_and_named_vikram_by_default() {
        let config = VoiceConfig::default();
        assert!(
            !config.wake_enabled,
            "always-on ears stay the default until the operator opts in"
        );
        assert_eq!(config.wake_word, "vikram");
        config.validate().expect("the defaults are valid");

        let older: VoiceConfig = serde_json::from_str(r#"{"enabled": true}"#).unwrap();
        assert!(!older.wake_enabled, "an older voice.json inherits wake off");
        assert_eq!(older.wake_word, "vikram", "and the vikram wake phrase");
    }

    #[test]
    fn the_wake_settings_round_trip_through_the_config_file() {
        let config = VoiceConfig {
            wake_enabled: true,
            wake_word: "assistant".into(),
            ..Default::default()
        };
        let json = serde_json::to_string(&config).unwrap();
        assert!(json.contains("\"wake_enabled\":true"), "{json}");
        assert!(json.contains("\"wake_word\":\"assistant\""), "{json}");
        let parsed: VoiceConfig = serde_json::from_str(&json).unwrap();
        assert!(parsed.wake_enabled);
        assert_eq!(parsed.wake_word, "assistant");
        parsed.validate().expect("a named wake phrase is valid");
    }

    #[test]
    fn an_enabled_wake_word_must_not_be_blank() {
        let blank = VoiceConfig {
            wake_enabled: true,
            wake_word: "  ".into(),
            ..Default::default()
        };
        let err = blank.validate().unwrap_err().to_string();
        assert!(err.contains("wake_word"), "{err}");

        let off_and_blank = VoiceConfig {
            wake_enabled: false,
            wake_word: String::new(),
            ..Default::default()
        };
        off_and_blank
            .validate()
            .expect("a disabled gate does not brick an older file");
    }

    #[test]
    fn cartesia_and_kokoro_parse_and_round_trip_as_tts_providers() {
        for (name, provider) in [
            ("cartesia", TtsProvider::Cartesia),
            ("kokoro", TtsProvider::Kokoro),
        ] {
            assert_eq!(TtsProvider::parse(name), Some(provider));
            assert_eq!(provider.as_str(), name);
            assert!(TtsProvider::NAMES.contains(name));
            let config: VoiceConfig =
                serde_json::from_str(&format!(r#"{{"tts_provider":"{name}"}}"#)).unwrap();
            assert_eq!(config.tts_provider, name);
            config
                .validate()
                .expect("cartesia and kokoro need no base url to validate");
        }
        let err = VoiceConfig {
            tts_provider: "nope".into(),
            ..Default::default()
        }
        .validate()
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("vikram, elevenlabs, openai, custom"),
            "the old list stays a prefix of the error: {err}"
        );
    }

    #[test]
    fn tinyasr_engine_parses_and_serializes_with_aliases() {
        assert_eq!(
            AsrEngineChoice::parse("tinyasr"),
            Some(AsrEngineChoice::TinyAsr)
        );
        assert_eq!(
            AsrEngineChoice::parse("tiny_asr"),
            Some(AsrEngineChoice::TinyAsr)
        );
        assert_eq!(
            AsrEngineChoice::parse("tiny-asr"),
            Some(AsrEngineChoice::TinyAsr)
        );
        assert_eq!(
            AsrEngineChoice::parse("  TINYASR "),
            Some(AsrEngineChoice::TinyAsr)
        );
        assert_eq!(AsrEngineChoice::TinyAsr.as_str(), "tinyasr");
        assert!(AsrEngineChoice::TinyAsr.unavailable().is_none());
        let config: VoiceConfig = serde_json::from_str(r#"{"asr_engine": "tinyasr"}"#).unwrap();
        assert_eq!(config.asr_engine, AsrEngineChoice::TinyAsr);
        let json = serde_json::to_string(&config).unwrap();
        assert!(json.contains("\"asr_engine\":\"tinyasr\""), "{json}");
        for alias in ["tiny_asr", "tiny-asr"] {
            let parsed: VoiceConfig =
                serde_json::from_str(&format!(r#"{{"asr_engine": "{alias}"}}"#)).unwrap();
            assert_eq!(parsed.asr_engine, AsrEngineChoice::TinyAsr, "{alias}");
        }
    }

    #[test]
    fn tinyasr_language_override_is_validated_by_config() {
        for language in [
            "auto", "detect", "en", "en-IN", "ru", "uk", "hi", "mr", "ur",
        ] {
            let config = VoiceConfig {
                asr_language: Some(language.into()),
                ..Default::default()
            };
            config
                .validate()
                .unwrap_or_else(|err| panic!("{language}: {err}"));
        }
        let bad = VoiceConfig {
            asr_language: Some("de".into()),
            ..Default::default()
        };
        let err = bad.validate().unwrap_err().to_string();
        assert!(err.contains("unsupported tinyasr asr_language"), "{err}");
        assert!(err.contains("en, hi, ru, uk, mr, ur"), "{err}");
        // The legacy engines keep their own language rules.
        let wavo = VoiceConfig {
            asr_engine: AsrEngineChoice::Wavo,
            asr_language: Some("de".into()),
            ..Default::default()
        };
        wavo.validate()
            .expect("tinyasr's language list is not wavo's");
    }

    #[test]
    fn acoustic_wake_voice_id_and_helper_knobs_default_off_and_validate() {
        let config = VoiceConfig::default();
        assert!(!config.wake_acoustic);
        assert_eq!(config.wake_model, "whisper-tiny.en");
        assert!(!config.voice_id_enabled);
        assert_eq!(config.voice_id_threshold, 0.30);
        assert!(config.voice_id_model.is_none());
        assert!(config.voice_id_enrollment.is_none());
        assert_eq!(config.kokoro_python, "python3");
        assert_eq!(config.kokoro_model, "");
        config.validate().expect("the defaults are valid");

        let older: VoiceConfig = serde_json::from_str(r#"{"enabled": true}"#).unwrap();
        assert!(!older.wake_acoustic && !older.voice_id_enabled);
        assert_eq!(older.voice_id_threshold, 0.30);

        let configured = VoiceConfig {
            wake_acoustic: true,
            wake_model: "whisper-base.en".into(),
            voice_id_enabled: true,
            voice_id_threshold: 0.42,
            voice_id_model: Some("/models/speaker.onnx".into()),
            voice_id_enrollment: Some("/data/owner.json".into()),
            kokoro_model: "/models/kokoro.onnx".into(),
            ..Default::default()
        };
        configured.validate().unwrap();
        let json = serde_json::to_string(&configured).unwrap();
        let round: VoiceConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(round, configured);

        let blank_wake = VoiceConfig {
            wake_acoustic: true,
            wake_word: " ".into(),
            ..Default::default()
        };
        let err = blank_wake.validate().unwrap_err().to_string();
        assert!(err.contains("wake_word"), "{err}");
        let bad_threshold = VoiceConfig {
            voice_id_threshold: 1.2,
            ..Default::default()
        };
        let err = bad_threshold.validate().unwrap_err().to_string();
        assert!(err.contains("voice_id_threshold"), "{err}");
    }

    #[test]
    fn saving_to_a_path_creates_it_and_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("voice.json");
        let config = VoiceConfig {
            enabled: true,
            floor_ratio: 3.0,
            ..Default::default()
        };
        config.save_to(&path).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("\"enabled\": true"), "{text}");
        let parsed: VoiceConfig = serde_json::from_str(&text).unwrap();
        assert!(parsed.enabled);
        assert_eq!(parsed.floor_ratio, 3.0);
    }

    #[test]
    fn mic_profile_round_trips_and_older_voice_json_defaults_to_auto() {
        let older: VoiceConfig = serde_json::from_str("{}").unwrap();
        assert_eq!(older.mic_profile, MicProfile::Auto);
        assert_eq!(older.rms_threshold, 0.01);

        let mut cfg = older;
        cfg.apply_companion_defaults();
        assert_eq!(cfg.mic_profile, MicProfile::Laptop);
        assert_eq!(cfg.rms_threshold, 0.004);
        assert_eq!(cfg.floor_ratio, 2.2);
        assert_eq!(cfg.hangover_ms, 300);
        assert_eq!(cfg.min_speech_ms, 180);
        assert_eq!(
            cfg.asr_language, None,
            "tinyasr keeps auto-detect when the companion starts"
        );
        assert_eq!(cfg.asr_keywords, "Vikram");

        let mut legacy = VoiceConfig {
            asr_engine: AsrEngineChoice::Wavo,
            asr_language: None,
            ..Default::default()
        };
        legacy.apply_companion_defaults();
        assert_eq!(
            legacy.asr_language.as_deref(),
            Some("en"),
            "legacy engines keep the companion's explicit en default"
        );

        let json = serde_json::to_string(&cfg).unwrap();
        assert!(json.contains("\"mic_profile\":\"laptop\""), "{json}");
        let parsed: VoiceConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.mic_profile, MicProfile::Laptop);
        assert_eq!(MicProfile::parse("HEADSET"), Some(MicProfile::Headset));
        assert_eq!(MicProfile::parse("unknown"), None);
    }
}
