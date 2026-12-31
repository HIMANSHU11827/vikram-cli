//! Local ASR engines. TinyASR is the built-in default; Cactus (Whistle) and wavo are optional
//! engines the operator selects explicitly.
//!
//! TinyASR is a pure-Rust engine whose pinned model files auto-download on first use (the first
//! utterance or warm-up), like wavo's hub behavior; `vikram voice model pull tinyasr` can
//! pre-download them, and `voice status` (probe) reports missing files without downloading. A
//! download failure is an honest error naming the pull command, and no other engine is silently
//! substituted. Cactus's
//! Whistle archive (`whistle.cact`, 16.9 MB, CPU) is reached through `vikram-cactus` when the
//! operator switches `cactus_enabled` on; `asr_engine = "wavo"` selects the pure-Rust
//! Whisper/Parakeet/Moonshine engine on wgpu, whose models are GGUF files from wavo's hub
//! (`handy-computer/*-gguf`). All are local, exactly one is resident, and only the chosen one is
//! ever opened. The repo's durable-home convention (`$VIKRAM_HOME`, else `~/.vikram`) holds the
//! models under `<home>/models`; Cactus archives are looked for under the config's `models_dir`,
//! `CACTUS_MODELS_DIR` and `~/.cache/cactus/models`. A missing model is a real error naming what
//! to fetch — never a silent pass. An engine failure is recorded as a degrade note for
//! `VoiceStatus`.

use crate::cancel::CancelToken;
use crate::echo::{DEFAULT_MIN_AVG_LOGPROB, is_low_confidence_transcript};
use crate::engines::{
    CACTUS_DISABLED, CactusSpeechEngine, EngineSet, SpeechEngine, WavoSpeechEngine, cactus_guard,
    cactus_weights,
};
use crate::session::Recognizer;
use crate::{AsrEngineChoice, Result, StageStatus, VoiceConfig, VoiceError};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use wavo::hub::Hub;

/// The hub name of the default tier: 80 MB, English, 7× faster than whisper-turbo.
pub const DEFAULT_MODEL: &str = "whisper-base.en";

/// A caption needs at least 100 ms of 16 kHz audio; below that the answer is an empty string,
/// so a caller can caption from the first frame without an error.
const MIN_PARTIAL_SAMPLES: usize = 1_600;

/// Where the model runs, from `asr_backend`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AsrBackend {
    /// The GPU through Vulkan, with a CPU fallback that prints why it was taken. The default.
    Vulkan,
    /// Whatever wavo picks for the machine: the GPU unless it is a software one, such as llvmpipe.
    Auto,
    /// wavo's own kernels on the CPU: an order of magnitude slower, and no graphics driver in
    /// the way.
    Cpu,
}

impl AsrBackend {
    /// `vulkan`, `auto` or `cpu`; case and surrounding spaces don't matter.
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "vulkan" => Some(Self::Vulkan),
            "auto" => Some(Self::Auto),
            "cpu" => Some(Self::Cpu),
            _ => None,
        }
    }

    /// The name `parse` takes and `asr_backend` holds.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Vulkan => "vulkan",
            Self::Auto => "auto",
            Self::Cpu => "cpu",
        }
    }
}

/// Whether the configured quantization name is one an older config may hold. The hub download
/// itself always takes the pinned Q8_0 file; this only refuses a name nothing ever published.
fn quant_of(config: &VoiceConfig) -> Result<()> {
    crate::asr_quant_name(&config.asr_quant)
        .map(|_| ())
        .ok_or_else(|| {
            VoiceError::Config(format!(
                "asr_quant: unknown quantization {:?}; supported: {}",
                config.asr_quant.trim(),
                crate::ASR_QUANT_NAMES
            ))
        })
}

/// The configured backend, or the error naming the valid ones.
fn backend_of(config: &VoiceConfig) -> Result<AsrBackend> {
    AsrBackend::parse(&config.asr_backend).ok_or_else(|| {
        VoiceError::Config(format!(
            "asr_backend `{}` is not one of: vulkan, auto, cpu",
            config.asr_backend.trim()
        ))
    })
}

/// `$VIKRAM_HOME/models`, else `~/.vikram/models`: the same root
/// `vikram_runtime::config::vikram_home` uses, and the variable *is* that root. Mirrored here
/// because `docs/voice-plan.md` §3 keeps this crate off the runtime's dependency graph; the
/// mirror must track any change to the runtime's convention.
pub fn models_dir() -> PathBuf {
    models_dir_in(
        std::env::var_os("VIKRAM_HOME").as_deref(),
        std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .as_deref(),
    )
}

fn models_dir_in(home: Option<&OsStr>, user_home: Option<&OsStr>) -> PathBuf {
    match home.filter(|home| !home.is_empty()) {
        Some(home) => PathBuf::from(home).join("models"),
        None => user_home
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."))
            .join(".vikram")
            .join("models"),
    }
}

/// One token of a [`SpokenTranscript`], with the time it started and the boundary where the next
/// token starts. wavo exposes token starts alone, so `end_ms` is the next token's `start_ms`, or
/// the clip's end for the last token; it is a boundary derived from those starts, not a separate
/// measurement.
#[derive(Clone, Debug, PartialEq, Eq)]
struct TokenTiming {
    text: String,
    start_ms: u32,
    end_ms: u32,
}

/// The transcript shape `voice transcribe --json` prints. `tokens` is `None` for a backend whose
/// dependency exposes no token times at all (Cactus, or a cloud/provider bridge), so the JSON says
/// text and duration only instead of inventing a token list.
#[derive(Clone, Debug, PartialEq, Eq)]
struct SpokenTranscript {
    text: String,
    language: Option<String>,
    duration_ms: u64,
    tokens: Option<Vec<TokenTiming>>,
}

/// Shape a [`SpokenTranscript`] as JSON. Kept separate from the wavo call so its contract can be
/// tested with a fake value and no model.
fn transcript_json(transcript: &SpokenTranscript) -> String {
    let mut object = serde_json::Map::new();
    object.insert(
        "text".into(),
        serde_json::Value::String(transcript.text.clone()),
    );
    object.insert(
        "language".into(),
        transcript
            .language
            .clone()
            .map(serde_json::Value::String)
            .unwrap_or(serde_json::Value::Null),
    );
    object.insert(
        "duration_ms".into(),
        serde_json::Value::from(transcript.duration_ms),
    );
    if let Some(tokens) = &transcript.tokens {
        let tokens: Vec<serde_json::Value> = tokens
            .iter()
            .map(|token| {
                serde_json::json!({
                    "text": token.text,
                    "start_ms": token.start_ms,
                    "end_ms": token.end_ms,
                })
            })
            .collect();
        object.insert("tokens".into(), serde_json::Value::Array(tokens));
    }
    serde_json::Value::Object(object).to_string()
}

/// Where a model comes from: a file on disk, or a hub name the engine may download once.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum ModelSource {
    File(PathBuf),
    Hub(String),
}

/// A hub name has no path separator and no extension; anything else is a path.
fn is_hub_name(arg: &str) -> bool {
    !arg.contains(['/', '\\']) && !arg.ends_with(".gguf")
}

fn source_of(config: &VoiceConfig) -> ModelSource {
    let arg = config.asr_model.to_string_lossy();
    if arg.trim().is_empty() {
        ModelSource::Hub(DEFAULT_MODEL.to_owned())
    } else if is_hub_name(&arg) {
        ModelSource::Hub(arg.into_owned())
    } else {
        ModelSource::File(config.asr_model.clone())
    }
}

fn hub(dir: &Path) -> Hub {
    Hub::at(dir)
}

/// Resolution: an explicit source wins (a file must exist; a hub name must be known);
/// otherwise the default tier is looked up offline under `dir`. A model that is known but not
/// downloaded yet is an honest error here — `probe` says it downloads on the first utterance.
pub fn resolve_model_in(dir: &Path, config: &VoiceConfig) -> Result<PathBuf> {
    match source_of(config) {
        ModelSource::File(model) => {
            if model.is_file() {
                Ok(model)
            } else {
                Err(VoiceError::ModelMissing(format!(
                    "asr_model {} is not a file; point it at a downloaded .gguf, or clear it to \
                     use {}",
                    model.display(),
                    DEFAULT_MODEL
                )))
            }
        }
        ModelSource::Hub(name) => {
            wavo::hub::lookup(&name).map_err(|err| VoiceError::ModelMissing(err.to_string()))?;
            quant_of(config)?;
            match hub(dir).find(&name) {
                Some(path) if path.is_file() => Ok(path),
                _ => Err(VoiceError::ModelMissing(format!(
                    "{name} (q8_0) is not downloaded under {}; it downloads on the first \
                     utterance, or run `vikram voice model pull {name}`",
                    dir.display()
                ))),
            }
        }
    }
}

/// Download a wavo hub ASR model (for example `whisper-base` for Hindi/multilingual or
/// `whisper-base.en`) into the voice models directory. Progress is printed by the caller.
pub fn pull_voice_model(name: &str) -> Result<PathBuf> {
    if name.trim().to_ascii_lowercase().starts_with("tinyasr") {
        return crate::tinyasr::pull_tinyasr_models(
            name,
            |_label: &'static str, _done: u64, _total: u64| {},
        );
    }
    let config = VoiceConfig::load()?;
    let dir = config.models_dir.clone().unwrap_or_else(models_dir);
    let hub = hub(&dir);
    hub.pull(name, |_progress| std::ops::ControlFlow::Continue(()))
        .map_err(|err| VoiceError::Helper(format!("pull voice model `{name}`: {err}")))
}

pub fn resolve_model(config: &VoiceConfig) -> Result<PathBuf> {
    let dir = config.models_dir.clone().unwrap_or_else(models_dir);
    resolve_model_in(&dir, config)
}

/// Whether Cactus (Whistle) is effectively enabled for `voice`, taking into account
/// [`VoiceConfig::cactus_enabled`] as well as an active [`vikram_contracts::cactus_plugin::CactusPluginConfig`]
/// with `"whistle"` enabled and ready on disk.
pub fn effective_cactus_enabled(voice: &VoiceConfig, home: Option<&Path>) -> bool {
    effective_cactus_enabled_with(voice, home, crate::engines::cactus_whistle_ready)
}

fn effective_cactus_enabled_with(
    voice: &VoiceConfig,
    home: Option<&Path>,
    whistle_ready: impl FnOnce(&VoiceConfig) -> bool,
) -> bool {
    if voice.cactus_enabled {
        return true;
    }
    let plugin = vikram_contracts::cactus_plugin::CactusPluginConfig::load_from_home(home);
    plugin.is_active()
        && plugin.is_model_enabled(vikram_contracts::cactus_plugin::ModelKind::Whistle.slug())
        && whistle_ready(voice)
}

/// Resolves the effective local ASR engine for `voice`.
///
/// [`AsrEngineChoice::TinyAsr`] is the operator's explicit built-in default and is never
/// overridden by the Cactus preference or an active plugin. For the legacy engines, respects an
/// explicit `wavo` override when `voice.cactus_enabled` is `false`; otherwise prefers
/// [`AsrEngineChoice::Cactus`] whenever [`effective_cactus_enabled`] is `true`.
pub fn effective_asr_engine(voice: &VoiceConfig, home: Option<&Path>) -> AsrEngineChoice {
    effective_asr_engine_with(voice, home, crate::engines::cactus_whistle_ready)
}

fn effective_asr_engine_with(
    voice: &VoiceConfig,
    home: Option<&Path>,
    whistle_ready: impl FnOnce(&VoiceConfig) -> bool,
) -> AsrEngineChoice {
    // TinyASR is the built-in default and an explicit choice: neither the Cactus preference nor
    // an active plugin may replace it with a different engine the operator did not select.
    if voice.asr_engine == AsrEngineChoice::TinyAsr {
        return AsrEngineChoice::TinyAsr;
    }
    if voice.asr_engine == AsrEngineChoice::Wavo && !voice.cactus_enabled {
        return AsrEngineChoice::Wavo;
    }
    if effective_cactus_enabled_with(voice, home, whistle_ready) {
        AsrEngineChoice::Cactus
    } else {
        voice.asr_engine
    }
}

pub fn probe_asr(config: &VoiceConfig) -> StageStatus {
    // A selected engine this build cannot run is said here, so `voice status` never reports the
    // other engine as if it were the one the operator chose.
    if let Some(reason) = config.asr_engine.unavailable() {
        return StageStatus::Degraded(reason.to_owned());
    }
    match config.asr_engine {
        AsrEngineChoice::Cactus => {
            // The master switch comes first, so `voice status` never promises a model an operator
            // has not allowed and never reports the other engine's readiness instead.
            if !config.cactus_enabled {
                return StageStatus::Missing(CACTUS_DISABLED.to_owned());
            }
            match cactus_weights(config) {
                Ok(weights) => StageStatus::Ready(format!(
                    "built-in cactus (Whistle) at {}",
                    weights.display()
                )),
                Err(err) => StageStatus::Missing(err.to_string()),
            }
        }
        AsrEngineChoice::Wavo => {
            // A backend or quant the engine cannot use is the ASR stage's problem, said here
            // rather than at the first utterance.
            if let Err(err) =
                backend_of(config).and_then(|backend| quant_of(config).map(|()| backend))
            {
                return StageStatus::Missing(err.to_string());
            }
            match resolve_model(config) {
                Ok(model) => StageStatus::Ready(format!(
                    "built-in wavo ({}) at {}",
                    describe(config),
                    model.display()
                )),
                Err(err) => StageStatus::Missing(err.to_string()),
            }
        }
        AsrEngineChoice::TinyAsr => crate::tinyasr::probe_tinyasr(config),
    }
}

/// `whisper-base.en, quant q8_0, backend vulkan` for a model named by hub (the pinned file
/// the hub publishes); `backend vulkan` for a file, whose quantization is whatever it was
/// downloaded as.
fn describe(config: &VoiceConfig) -> String {
    let backend = config.asr_backend.trim();
    match source_of(config) {
        ModelSource::Hub(name) => format!("{name}, quant q8_0, backend {backend}"),
        ModelSource::File(_) => format!("backend {backend}"),
    }
}

fn wavo_error(err: wavo::Error) -> VoiceError {
    VoiceError::Helper(format!("wavo: {err}"))
}

/// The linked-in recognizer. Model load happens lazily on the first utterance so `status`
/// never costs a model read; a missing hub model is downloaded once, with a printed note.
pub struct WavoRecognizer {
    source: ModelSource,
    dir: PathBuf,
    language: Option<String>,
    /// The backend to ask wavo for.
    backend: AsrBackend,
    model: Option<wavo::Model>,
    /// Where the model actually runs, once it has loaded: adapter name and graphics API.
    adapter: Option<String>,
}

impl WavoRecognizer {
    pub(crate) fn new(
        source: ModelSource,
        dir: PathBuf,
        language: Option<String>,
        backend: AsrBackend,
    ) -> Self {
        Self {
            source,
            dir,
            language,
            backend,
            model: None,
            adapter: None,
        }
    }

    /// The adapter the model is running on, or `None` before the first utterance.
    pub fn adapter(&self) -> Option<&str> {
        self.adapter.as_deref()
    }

    /// True once the model is in memory.
    pub(crate) fn is_loaded(&self) -> bool {
        self.model.is_some()
    }

    /// Drop the model and its adapter label. The next transcription loads it again.
    pub(crate) fn unload(&mut self) {
        self.model = None;
        self.adapter = None;
    }

    /// Build from a resolved config: the same source rules the rest of the module uses. An
    /// `asr_quant` or `asr_backend` the config cannot use is an error here, never a silent
    /// default.
    pub fn from_config(config: &VoiceConfig) -> Result<Self> {
        quant_of(config)?;
        Ok(Self::new(
            source_of(config),
            config.models_dir.clone().unwrap_or_else(models_dir),
            config.asr_language.clone(),
            backend_of(config)?,
        ))
    }

    /// Load `path` on the configured backend, print where it landed, and remember that adapter.
    fn load(&mut self, path: &Path) -> Result<()> {
        let model = match self.backend {
            AsrBackend::Cpu => {
                wavo::Model::load_with(path, wavo::Backend::Cpu).map_err(wavo_error)?
            }
            AsrBackend::Auto => {
                wavo::Model::load_with(path, wavo::Backend::Auto).map_err(wavo_error)?
            }
            // Vulkan explicitly, as the operator asked: an integrated Intel part still runs these
            // kernels several times faster than the CPU. A driver that cannot give a GPU adapter
            // falls back to the CPU and says so, so the status line never lies about it.
            AsrBackend::Vulkan => match wavo::Model::load_with(path, wavo::Backend::Gpu) {
                Ok(model) => model,
                Err(err) => {
                    eprintln!("voice: no vulkan adapter ({err}); transcribing on the cpu");
                    wavo::Model::load_with(path, wavo::Backend::Cpu).map_err(wavo_error)?
                }
            },
        };
        let label = model.device().to_string();
        if std::env::var_os("VIKRAM_VOICE_DEBUG").is_some() {
            eprintln!("voice: asr on {label}");
        }
        self.adapter = Some(label);
        self.model = Some(model);
        Ok(())
    }

    fn download(&self, name: &str) -> Result<PathBuf> {
        let (tx, rx) = mpsc::channel();
        let dir = self.dir.clone();
        let owned = name.to_owned();
        eprintln!("voice: downloading wavo model {name} (q8_0, one time)");
        std::thread::spawn(move || {
            let pull = |_: wavo::hub::Progress<'_>| std::ops::ControlFlow::Continue(());
            let result = hub(&dir).pull(&owned, pull);
            let _ = tx.send(result.map_err(|err| err.to_string()));
        });
        let outcome = rx
            .recv()
            .unwrap_or_else(|_| Err("download thread died".into()));
        match outcome {
            Ok(path) => {
                eprintln!("voice: {name} ready at {}", path.display());
                Ok(path)
            }
            Err(err) => Err(VoiceError::ModelMissing(format!(
                "could not download {name}: {err}"
            ))),
        }
    }

    fn ensure_loaded(&mut self) -> Result<&wavo::Model> {
        if self.model.is_none() {
            let path = match &self.source {
                ModelSource::File(model) => {
                    if !model.is_file() {
                        return Err(VoiceError::ModelMissing(format!(
                            "model file {} disappeared since startup",
                            model.display()
                        )));
                    }
                    model.clone()
                }
                ModelSource::Hub(name) => match hub(&self.dir).find(name) {
                    Some(path) if path.is_file() => path,
                    _ => self.download(name)?,
                },
            };
            self.load(&path)?;
        }
        Ok(self.model.as_ref().expect("model loaded"))
    }

    /// The one place the configured language becomes wavo options: `None` leaves the model to
    /// detect the spoken language itself.
    fn options(&self) -> wavo::Options {
        let mut options = wavo::Options::default();
        options.language = self.language.clone();
        options
    }

    /// A transcript of already-decoded 16 kHz mono audio. wavo takes f32, so the i16 entry points
    /// convert once and land here.
    pub(crate) fn transcribe_audio(&mut self, audio: &[f32]) -> Result<String> {
        let options = self.options();
        let model = self.ensure_loaded()?;
        let transcript = model.transcribe_with(audio, &options).map_err(wavo_error)?;
        let text = transcript.text.trim().to_owned();
        if is_low_confidence_transcript(&text, transcript.avg_logprob, DEFAULT_MIN_AVG_LOGPROB) {
            return Ok(String::new());
        }
        Ok(text)
    }

    /// A transcript with wavo's token starts, shaped as the `--json` object. `duration_ms` comes
    /// from the decoded clip because wavo reports token starts, not an audio duration. A token's
    /// `end_ms` is derived from the next token's start (or the clip end for the last one); wavo
    /// exposes no separate end time.
    pub fn transcribe_json(&mut self, pcm: &[i16], duration_ms: u64) -> Result<String> {
        let audio: Vec<f32> = pcm.iter().map(|sample| *sample as f32 / 32768.0).collect();
        let options = self.options();
        let model = self.ensure_loaded()?;
        let transcript = model
            .transcribe_with(&audio, &options)
            .map_err(wavo_error)?;
        let clip_ms = duration_ms.min(u32::MAX as u64) as u32;
        let tokens = transcript
            .tokens
            .iter()
            .enumerate()
            .map(|(index, token)| {
                let end_ms = transcript
                    .tokens
                    .get(index + 1)
                    .map(|next| next.start_ms)
                    .unwrap_or(clip_ms)
                    .max(token.start_ms);
                TokenTiming {
                    // `▁` is SentencePiece's word-start marker, not text.
                    text: token.piece.replace('\u{2581}', " "),
                    start_ms: token.start_ms,
                    end_ms,
                }
            })
            .collect();
        Ok(transcript_json(&SpokenTranscript {
            text: transcript.text.trim().to_owned(),
            language: transcript.language.clone(),
            duration_ms,
            tokens: Some(tokens),
        }))
    }

    fn transcribe_impl(&mut self, pcm: &[i16], cancel: &CancelToken) -> Result<Option<String>> {
        cancel.check()?;
        let audio: Vec<f32> = pcm.iter().map(|sample| *sample as f32 / 32768.0).collect();
        let text = self.transcribe_audio(&audio)?;
        // wavo has no abort hook; cancellation lands before inference and on its completion.
        if cancel.is_cancelled() {
            return Err(VoiceError::Cancelled);
        }
        Ok((!text.is_empty()).then(|| text.to_owned()))
    }

    /// Load the model only if it is already on disk: a caption never starts a download.
    fn ensure_resolved(&mut self) -> Result<&wavo::Model> {
        if self.model.is_none() {
            let path = match &self.source {
                ModelSource::File(model) => {
                    if !model.is_file() {
                        return Err(VoiceError::ModelMissing(format!(
                            "model file {} disappeared since startup",
                            model.display()
                        )));
                    }
                    model.clone()
                }
                ModelSource::Hub(name) => match hub(&self.dir).find(name) {
                    Some(path) if path.is_file() => path,
                    _ => {
                        return Err(VoiceError::ModelMissing(format!(
                            "{name} (q8_0) is not downloaded under {}; live captions never \
                             download mid-stream — run `vikram voice model pull {name}`",
                            self.dir.display()
                        )));
                    }
                },
            };
            self.load(&path)?;
        }
        Ok(self.model.as_ref().expect("model loaded"))
    }

    /// The transcript of the buffer so far, for captioning while the operator is still speaking.
    /// A buffer under 100 ms is an empty caption, not an error, and the model must already be on
    /// disk: a caption must never stall on a download or a model that is still missing.
    pub fn transcribe_partial(&mut self, pcm: &[i16]) -> Result<String> {
        let audio: Vec<f32> = pcm.iter().map(|sample| *sample as f32 / 32768.0).collect();
        self.transcribe_partial_audio(&audio)
    }

    /// [`WavoRecognizer::transcribe_partial`] for audio already decoded to f32.
    pub(crate) fn transcribe_partial_audio(&mut self, audio: &[f32]) -> Result<String> {
        if audio.len() < MIN_PARTIAL_SAMPLES {
            return Ok(String::new());
        }
        let options = self.options();
        let model = self.ensure_resolved()?;
        let transcript = model.transcribe_with(audio, &options).map_err(wavo_error)?;
        Ok(transcript.text.trim().to_owned())
    }

    /// Load the caption model if it is already on disk, so the first caption does not pay for a
    /// GPU kernel compile while the operator is talking.
    pub(crate) fn warm(&mut self) -> Result<()> {
        self.ensure_resolved().map(|_| ())
    }
}

impl Recognizer for WavoRecognizer {
    fn transcribe(&mut self, pcm: &[i16]) -> Result<Option<String>> {
        self.transcribe_impl(pcm, &crate::CancelToken::new())
    }

    fn transcribe_cancellable(
        &mut self,
        pcm: &[i16],
        cancel: &crate::CancelToken,
    ) -> Result<Option<String>> {
        self.transcribe_impl(pcm, cancel)
    }
}

/// The ASR engine behind a session: the operator's selected local engine, held through
/// [`EngineSet`] so only one model is ever resident. Nothing is built until the first utterance
/// asks for it. A failure is recorded as a degrade note for `VoiceStatus`, a model error or
/// failed download is reported as the model's own error, and a selection with no implementation
/// is reported as such rather than transcribed by the other engine.
pub struct AsrEngine {
    config: VoiceConfig,
    engines: EngineSet,
    /// A wavo model this build cannot use at all (an unknown quant or backend, a file that is not
    /// there): found at construction so the first utterance fails with the real reason.
    model_error: Option<String>,
    notes: Vec<String>,
}

impl AsrEngine {
    pub fn new(config: &VoiceConfig) -> Self {
        let model_error = match config.asr_engine {
            // A switched-off Cactus has no model reason to report: the guard in `unavailable`
            // owns that answer, and resolving weights here would touch the filesystem for a model
            // the operator has not allowed.
            AsrEngineChoice::Cactus if cactus_guard(config).is_err() => None,
            AsrEngineChoice::Cactus => cactus_weights(config).err().map(|err| err.to_string()),
            AsrEngineChoice::Wavo => wavo_model_error(config),
            AsrEngineChoice::TinyAsr => crate::tinyasr::config_error(config),
        };
        Self {
            config: config.clone(),
            engines: EngineSet::new(config.asr_engine),
            model_error,
            notes: Vec::new(),
        }
    }

    /// Load the caption model now, so the first caption does not pay for a GPU kernel compile
    /// while the operator is already talking. A missing model is not an error here: the mode can
    /// run without captions, and the utterance path reports the real problem when it is used.
    pub fn warm(&mut self) -> Result<()> {
        self.ensure_resident();
        match self.engines.active_mut() {
            Some(engine) => engine.warm(),
            None => Ok(()),
        }
    }

    /// A caption for the audio so far: the selected engine's partial path only, never a mid-stream
    /// model download, and an empty caption from an engine that has no partial path.
    pub fn transcribe_partial(&mut self, pcm: &[i16]) -> Result<String> {
        if pcm.len() < MIN_PARTIAL_SAMPLES {
            return Ok(String::new());
        }
        self.ensure_resident();
        let audio: Vec<f32> = pcm.iter().map(|sample| *sample as f32 / 32768.0).collect();
        match self
            .engines
            .active_mut()
            .and_then(|engine| engine.transcribe_partial(&audio))
        {
            Some(result) => result,
            None => match self.model_error.clone() {
                Some(err) => Err(VoiceError::ModelMissing(err)),
                None => Ok(String::new()),
            },
        }
    }

    /// Build and install the selected engine on first use, so nothing is read for a status line
    /// and only the chosen engine ever holds a model.
    fn ensure_resident(&mut self) {
        if self.engines.active().is_some() {
            return;
        }
        // The switch is checked before any engine is built, so a Cactus selection that is off
        // leaves no resident engine and the turn fails with the gate's own message.
        if self.config.asr_engine == AsrEngineChoice::Cactus && cactus_guard(&self.config).is_err()
        {
            self.engines.select(AsrEngineChoice::Cactus, None);
            return;
        }
        let choice = self.config.asr_engine;
        let engine = if self.model_error.is_none() {
            match build_engine(choice, &self.config) {
                Ok(engine) => Some(engine),
                Err(err) => {
                    self.model_error = Some(err.to_string());
                    None
                }
            }
        } else {
            None
        };
        self.engines.select(choice, engine);
    }

    /// The error for a selection with nothing resident: the model's own reason when there is one,
    /// otherwise the engine's.
    fn unavailable(&self) -> VoiceError {
        // The gate is the first answer, so a switched-off Cactus fails as an unavailable engine
        // rather than as a missing archive and never invites a retry that cannot work.
        if self.config.asr_engine == AsrEngineChoice::Cactus
            && let Err(err) = cactus_guard(&self.config)
        {
            return err;
        }
        if let Some(err) = self.model_error.clone() {
            return VoiceError::ModelMissing(err);
        }
        VoiceError::EngineUnavailable(self.engines.unavailable().unwrap_or(
            "the selected ASR engine is not resident; check `vikram voice config set asr_engine`",
        ).to_owned())
    }
}

/// Build the concrete engine for `choice`. Each engine keeps its own honest error; a failure
/// here is never used to swap in another engine.
fn build_engine(choice: AsrEngineChoice, config: &VoiceConfig) -> Result<Box<dyn SpeechEngine>> {
    match choice {
        AsrEngineChoice::Cactus => Ok(Box::new(CactusSpeechEngine::from_config(config)?)),
        AsrEngineChoice::Wavo => Ok(Box::new(WavoSpeechEngine::from_config(config)?)),
        AsrEngineChoice::TinyAsr => Ok(Box::new(crate::tinyasr::TinyAsrSpeechEngine::from_config(
            config,
        )?)),
    }
}

/// The reason a wavo selection cannot run at all: a config the engine cannot use, or a model file
/// that is not there. A hub model that is known but not downloaded is armed, not an error.
fn wavo_model_error(config: &VoiceConfig) -> Option<String> {
    if let Err(err) = quant_of(config).and_then(|()| backend_of(config).map(|_| ())) {
        return Some(err.to_string());
    }
    match resolve_model(config) {
        Ok(_) => None,
        Err(err) => {
            let armed = matches!(source_of(config), ModelSource::Hub(name)
                if wavo::hub::lookup(&name).is_ok());
            (!armed).then(|| err.to_string())
        }
    }
}

impl Recognizer for AsrEngine {
    fn transcribe(&mut self, pcm: &[i16]) -> Result<Option<String>> {
        self.transcribe_cancellable(pcm, &CancelToken::new())
    }

    fn transcribe_cancellable(
        &mut self,
        pcm: &[i16],
        cancel: &CancelToken,
    ) -> Result<Option<String>> {
        cancel.check()?;
        self.ensure_resident();
        let audio: Vec<f32> = pcm.iter().map(|sample| *sample as f32 / 32768.0).collect();
        let outcome = match self.engines.active_mut() {
            Some(engine) => engine.transcribe(&audio),
            None => Err(self.unavailable()),
        };
        match outcome {
            // wavo has no abort hook; the engines check before inference and here on its
            // completion, so a cancel is reported rather than a transcript nobody is waiting for.
            Ok(_) if cancel.is_cancelled() => Err(VoiceError::Cancelled),
            Ok(text) => Ok((!text.is_empty()).then_some(text)),
            Err(VoiceError::Cancelled) => Err(VoiceError::Cancelled),
            Err(err) => {
                let engine = self.engines.choice();
                self.notes.push(format!("{engine} engine failed: {err}"));
                Err(match self.model_error.clone() {
                    Some(model_err) => VoiceError::ModelMissing(model_err),
                    None => err,
                })
            }
        }
    }

    fn notes(&mut self) -> Vec<String> {
        std::mem::take(&mut self.notes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_models_dir_follows_the_vikram_home_convention() {
        assert_eq!(
            models_dir_in(
                Some(OsStr::new("/srv/vikram")),
                Some(OsStr::new("/home/op"))
            ),
            PathBuf::from("/srv/vikram/models"),
            "a set VIKRAM_HOME must not be doubled"
        );
        assert_eq!(
            models_dir_in(None, Some(OsStr::new("/home/op"))),
            PathBuf::from("/home/op/.vikram/models")
        );
        assert_eq!(
            models_dir_in(Some(OsStr::new("")), Some(OsStr::new("/home/op"))),
            PathBuf::from("/home/op/.vikram/models")
        );
    }

    #[test]
    fn the_json_shape_names_tokens_and_omits_them_when_the_backend_has_none() {
        let fake = SpokenTranscript {
            text: "hello \"world\"".into(),
            language: Some("en".into()),
            duration_ms: 1_234,
            tokens: Some(vec![
                TokenTiming {
                    text: " hello".into(),
                    start_ms: 0,
                    end_ms: 480,
                },
                TokenTiming {
                    text: " world".into(),
                    start_ms: 480,
                    end_ms: 1_234,
                },
            ]),
        };
        let value: serde_json::Value = serde_json::from_str(&transcript_json(&fake)).unwrap();
        assert_eq!(value["text"], "hello \"world\"");
        assert_eq!(value["language"], "en");
        assert_eq!(value["duration_ms"], 1_234);
        assert_eq!(value["tokens"][0]["text"], " hello");
        assert_eq!(value["tokens"][0]["start_ms"], 0);
        assert_eq!(value["tokens"][0]["end_ms"], 480);
        assert_eq!(value["tokens"][1]["start_ms"], 480);

        let text_only = SpokenTranscript {
            tokens: None,
            ..fake
        };
        let value: serde_json::Value = serde_json::from_str(&transcript_json(&text_only)).unwrap();
        assert_eq!(value["text"], "hello \"world\"");
        assert_eq!(value["duration_ms"], 1_234);
        assert!(
            value.get("tokens").is_none(),
            "a backend with no timings must not invent a token list"
        );
    }

    #[test]
    fn a_hub_name_is_not_a_path() {
        assert!(is_hub_name("whisper-base.en"));
        assert!(!is_hub_name("weights.gguf"));
        assert!(!is_hub_name("/tmp/weights.gguf"));
        assert!(!is_hub_name("models/weights"));
    }

    /// A model file in the Hub cache layout `Hub::find_file` reads, so no test needs the network.
    fn hub_file(dir: &Path, repo: &str, file: &str, snapshot_name: &str) {
        let snapshot = dir
            .join(format!("models--{}", repo.replace('/', "--")))
            .join("snapshots")
            .join(snapshot_name);
        std::fs::create_dir_all(&snapshot).unwrap();
        std::fs::write(snapshot.join(file), b"weights").unwrap();
    }

    /// `whisper-base.en`'s pinned commit in wavo 0.9's hub: the snapshot folder its Q8_0 file
    /// must sit in for `Hub::find` to count it as downloaded.
    const WHISPER_BASE_EN_PIN: &str = "0dd374130837de419035c77d76440aad61ca135c";

    #[test]
    fn the_backend_names_are_the_three_the_engine_takes() {
        for (text, backend) in [
            ("vulkan", AsrBackend::Vulkan),
            (" CPU ", AsrBackend::Cpu),
            ("Auto", AsrBackend::Auto),
        ] {
            assert_eq!(AsrBackend::parse(text), Some(backend), "{text}");
            assert_eq!(backend.as_str(), text.trim().to_ascii_lowercase());
        }
        assert_eq!(AsrBackend::parse("vulcan"), None);
    }

    #[test]
    fn a_hub_model_is_looked_up_by_its_pinned_file() {
        let dir = tempfile::tempdir().unwrap();
        hub_file(
            dir.path(),
            "handy-computer/whisper-base.en-gguf",
            "whisper-base.en-Q8_0.gguf",
            WHISPER_BASE_EN_PIN,
        );
        // A legacy `asr_quant` in the config no longer selects a different file: the hub's
        // pinned Q8_0 is the one file it publishes now.
        let config = VoiceConfig {
            asr_quant: "q4_k_m".into(),
            ..config_with_dir(dir.path())
        };
        let path = resolve_model(&config).unwrap();
        assert!(
            path.ends_with("whisper-base.en-Q8_0.gguf"),
            "{}",
            path.display()
        );

        let missing = tempfile::tempdir().unwrap();
        let err = resolve_model(&config_with_dir(missing.path()))
            .unwrap_err()
            .to_string();
        assert!(err.contains("whisper-base.en (q8_0)"), "{err}");
        assert!(err.contains("model pull whisper-base.en`"), "{err}");
    }

    #[test]
    fn an_unknown_quant_or_backend_is_refused_with_the_valid_ones() {
        let dir = tempfile::tempdir().unwrap();
        let bad_quant = VoiceConfig {
            asr_quant: "q3_k".into(),
            ..config_with_dir(dir.path())
        };
        let err = resolve_model(&bad_quant).unwrap_err().to_string();
        assert!(err.contains("q3_k") && err.contains("q4_k_m"), "{err}");

        let bad_backend = VoiceConfig {
            asr_backend: "vulcan".into(),
            ..config_with_dir(dir.path())
        };
        let err = WavoRecognizer::from_config(&bad_backend)
            .err()
            .expect("a bad backend is refused")
            .to_string();
        assert!(err.contains("vulkan, auto, cpu"), "{err}");
        let mut engine = AsrEngine::new(&bad_backend);
        let err = engine.transcribe(&[0i16; 160]).unwrap_err();
        assert!(matches!(err, VoiceError::ModelMissing(_)), "{err}");
        assert!(err.to_string().contains("vulcan"), "{err}");
    }

    #[test]
    fn the_status_line_names_the_pinned_quant_and_backend() {
        let dir = tempfile::tempdir().unwrap();
        hub_file(
            dir.path(),
            "handy-computer/whisper-base.en-gguf",
            "whisper-base.en-Q8_0.gguf",
            WHISPER_BASE_EN_PIN,
        );
        let config = VoiceConfig {
            asr_quant: "q4_k_m".into(),
            asr_backend: "cpu".into(),
            ..config_with_dir(dir.path())
        };
        let StageStatus::Ready(detail) = probe_asr(&config) else {
            panic!("a downloaded q8_0 model must probe ready")
        };
        assert!(
            detail.contains("whisper-base.en, quant q8_0, backend cpu"),
            "{detail}"
        );
        assert!(detail.contains("Q8_0.gguf"), "{detail}");
    }

    /// A wavo config: the engine these tests drive. Cactus is the opt-in engine and has its own
    /// test below.
    fn config_with_dir(dir: &Path) -> VoiceConfig {
        VoiceConfig {
            asr_engine: AsrEngineChoice::Wavo,
            models_dir: Some(dir.to_path_buf()),
            ..Default::default()
        }
    }

    #[test]
    fn an_explicit_model_that_exists_wins() {
        let dir = tempfile::tempdir().unwrap();
        let model = dir.path().join("my-model.gguf");
        std::fs::write(&model, b"weights").unwrap();
        let config = VoiceConfig {
            asr_model: model.clone(),
            ..config_with_dir(dir.path())
        };
        assert_eq!(resolve_model(&config).unwrap(), model);
    }

    #[test]
    fn an_explicit_model_that_is_missing_names_it() {
        let dir = tempfile::tempdir().unwrap();
        let config = VoiceConfig {
            asr_model: dir.path().join("gone.gguf"),
            ..config_with_dir(dir.path())
        };
        let err = resolve_model(&config).unwrap_err().to_string();
        assert!(err.contains("gone.gguf"), "error names the path: {err}");
    }

    #[test]
    fn an_unknown_hub_name_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let config = VoiceConfig {
            asr_model: dir.path().join("not-a-model").to_path_buf(),
            ..config_with_dir(dir.path())
        };
        let err = resolve_model(&config).unwrap_err().to_string();
        assert!(err.contains("not-a-model"), "{err}");
    }

    #[test]
    fn a_missing_default_model_says_it_downloads_on_first_utterance() {
        let dir = tempfile::tempdir().unwrap();
        let config = config_with_dir(dir.path());
        let err = resolve_model(&config).unwrap_err().to_string();
        assert!(err.contains(DEFAULT_MODEL), "{err}");
        assert!(
            err.contains(dir.path().display().to_string().as_str()),
            "{err}"
        );
        assert!(
            err.contains("first utterance") || err.contains("wavo pull"),
            "{err}"
        );
    }

    #[test]
    fn probe_reports_wavo_ready_only_when_the_model_is_on_disk() {
        let missing_dir = tempfile::tempdir().unwrap();
        match probe_asr(&config_with_dir(missing_dir.path())) {
            StageStatus::Missing(reason) => assert!(reason.contains(DEFAULT_MODEL), "{reason}"),
            other => panic!("a missing model must not look ready: {other:?}"),
        }
    }

    #[test]
    fn a_chain_without_a_model_fails_with_the_model_error() {
        let dir = tempfile::tempdir().unwrap();
        let config = VoiceConfig {
            asr_model: dir.path().join("missing.gguf"),
            ..config_with_dir(dir.path())
        };
        let mut engine = AsrEngine::new(&config);
        let err = engine.transcribe(&[0i16; 160]).unwrap_err();
        assert!(matches!(err, VoiceError::ModelMissing(_)));
        assert!(err.to_string().contains("missing.gguf"));
        let notes = engine.notes();
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert!(notes[0].contains("missing.gguf"), "{notes:?}");
    }

    #[test]
    fn a_known_model_that_is_not_downloaded_still_arms_the_engine() {
        let dir = tempfile::tempdir().unwrap();
        let config = config_with_dir(dir.path());
        let mut engine = AsrEngine::new(&config);
        assert!(engine.model_error.is_none());
        engine.ensure_resident();
        assert!(
            engine.engines.active().is_some(),
            "the first utterance downloads the default model"
        );
    }

    #[test]
    fn probe_names_the_built_in_wavo_engine() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("model.gguf"), b"weights").unwrap();
        let config = VoiceConfig {
            asr_model: dir.path().join("model.gguf"),
            ..config_with_dir(dir.path())
        };
        let StageStatus::Ready(detail) = probe_asr(&config) else {
            panic!("model resolves, so ASR must be ready")
        };
        assert!(detail.contains("built-in wavo"), "{detail}");
    }

    #[test]
    fn probe_reports_the_selected_engine() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("model.gguf"), b"weights").unwrap();

        let StageStatus::Ready(ready) = probe_asr(&VoiceConfig {
            asr_model: dir.path().join("model.gguf"),
            asr_engine: AsrEngineChoice::Wavo,
            ..config_with_dir(dir.path())
        }) else {
            panic!("the wavo model resolves, so wavo must probe ready")
        };
        assert!(ready.contains("built-in wavo"), "{ready}");

        // No whistle.cact in this directory, so the selected engine says what is missing instead
        // of reporting the engine nobody chose.
        if let StageStatus::Missing(reason) = probe_asr(&VoiceConfig {
            asr_engine: AsrEngineChoice::Cactus,
            cactus_enabled: true,
            ..config_with_dir(dir.path())
        }) {
            assert!(reason.contains("whistle.cact"), "{reason}");
            assert!(reason.contains("cactus download whistle"), "{reason}");
        }
    }

    #[test]
    fn probe_reports_tinyasr_missing_and_ready_from_the_models_dir() {
        let dir = tempfile::tempdir().unwrap();
        let config = VoiceConfig {
            models_dir: Some(dir.path().to_path_buf()),
            ..Default::default()
        };
        assert_eq!(config.asr_engine, AsrEngineChoice::TinyAsr);
        let StageStatus::Missing(reason) = probe_asr(&config) else {
            panic!("tinyasr models are not installed, so ASR must be missing");
        };
        assert!(reason.contains("en-ru-uk.tzf"), "{reason}");
        assert!(
            reason.contains("vikram voice model pull tinyasr"),
            "{reason}"
        );

        let tiny = dir.path().join("tinyasr");
        std::fs::create_dir_all(&tiny).unwrap();
        for spec in crate::TINYASR_FILES {
            std::fs::write(tiny.join(spec.file_name), b"x").unwrap();
        }
        let StageStatus::Ready(detail) = probe_asr(&config) else {
            panic!("all tinyasr files present, so ASR must be ready");
        };
        assert!(detail.contains("built-in tinyasr"), "{detail}");
        assert!(detail.contains("en+hi packs"), "{detail}");
    }

    #[test]
    fn a_missing_tinyasr_model_is_armed_for_auto_download_on_first_use() {
        let dir = tempfile::tempdir().unwrap();
        let config = VoiceConfig {
            models_dir: Some(dir.path().to_path_buf()),
            ..Default::default()
        };
        assert_eq!(config.asr_engine, AsrEngineChoice::TinyAsr);
        let engine = AsrEngine::new(&config);
        assert_eq!(engine.engines.choice(), AsrEngineChoice::TinyAsr);
        assert!(
            engine.model_error.is_none(),
            "missing tinyasr files must not block first-use auto-download: {:?}",
            engine.model_error
        );
        assert!(
            !dir.path().join("tinyasr").exists(),
            "constructing the engine must not download on the network"
        );
    }

    #[test]
    fn a_tinyasr_config_error_fails_without_substituting_another_engine() {
        let dir = tempfile::tempdir().unwrap();
        let config = VoiceConfig {
            models_dir: Some(dir.path().to_path_buf()),
            asr_language: Some("de".into()),
            ..Default::default()
        };
        let mut engine = AsrEngine::new(&config);
        assert_eq!(engine.engines.choice(), AsrEngineChoice::TinyAsr);
        let error = engine
            .model_error
            .clone()
            .expect("an unsupported language is a tinyasr config error");
        assert!(
            error.contains("de") && error.contains("supported"),
            "{error}"
        );
        let err = engine.transcribe(&[0i16; 160]).unwrap_err();
        assert!(matches!(err, VoiceError::ModelMissing(_)), "{err}");
        assert!(
            err.to_string().contains("de") && err.to_string().contains("supported"),
            "{err}"
        );
        assert!(
            engine.engines.active().is_none(),
            "no other engine is built as a substitute"
        );
        let notes = engine.notes();
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert!(notes[0].contains("tinyasr"), "{notes:?}");
        assert!(
            !dir.path().join("tinyasr").exists(),
            "an invalid language must not trigger a download"
        );
    }

    #[test]
    fn pull_voice_model_routes_tinyasr_names_to_tinyasr_pull() {
        let err = pull_voice_model("tinyasr-bogus").unwrap_err().to_string();
        assert!(err.contains("unknown tinyasr model"), "{err}");
        assert!(err.contains("tinyasr, tinyasr-all"), "{err}");
        assert!(err.contains("tinyasr-en"), "{err}");
    }

    #[test]
    fn probe_finds_the_whistle_archive_the_operator_put_in_models_dir() {
        let dir = tempfile::tempdir().unwrap();
        let weights = dir.path().join("whistle.cact");
        // Sparse on purpose: the resolver judges the byte count, and 17 MB of real bytes would
        // make this test slow for nothing.
        std::fs::File::create(&weights)
            .unwrap()
            .set_len(17_000_000)
            .unwrap();

        let StageStatus::Ready(detail) = probe_asr(&VoiceConfig {
            asr_engine: AsrEngineChoice::Cactus,
            cactus_enabled: true,
            ..config_with_dir(dir.path())
        }) else {
            panic!("whistle.cact is in models_dir, so cactus must probe ready")
        };
        assert!(detail.contains("cactus (Whistle)"), "{detail}");
        assert!(detail.contains("whistle.cact"), "{detail}");
    }

    #[test]
    fn a_cactus_selection_without_weights_names_the_missing_archive() {
        // Resolved without the environment: `whistle.cact` really is installed in this
        // machine's cache, so asking the environment would test the cache, not the resolver.
        let dir = tempfile::tempdir().unwrap();
        let err = crate::engines::cactus_weights_in(&[dir.path().to_path_buf()], None)
            .expect_err("an empty directory holds no archive");
        assert!(
            matches!(err, VoiceError::ModelMissing(_)),
            "a missing archive is the model's own error: {err}"
        );
        assert!(
            err.to_string().contains("whistle.cact"),
            "the error names the file to fetch: {err}"
        );
        assert!(
            err.to_string().contains("cactus download whistle"),
            "the error names the command that fetches it: {err}"
        );
    }

    #[test]
    fn the_configured_language_reaches_the_wavo_options() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("model.gguf"), b"weights").unwrap();
        let config = VoiceConfig {
            asr_model: dir.path().join("model.gguf"),
            asr_language: Some("en".into()),
            ..config_with_dir(dir.path())
        };
        let recognizer =
            WavoRecognizer::from_config(&config).expect("a model file is a valid config");
        assert_eq!(recognizer.options().language.as_deref(), Some("en"));
    }

    #[test]
    fn no_configured_language_leaves_wavo_auto_detection_on() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("model.gguf"), b"weights").unwrap();
        let config = VoiceConfig {
            asr_model: dir.path().join("model.gguf"),
            asr_language: None,
            ..config_with_dir(dir.path())
        };
        let recognizer = WavoRecognizer::from_config(&config).expect("a valid config");
        assert!(recognizer.options().language.is_none());
    }

    #[test]
    fn a_short_buffer_is_an_empty_caption_not_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let config = config_with_dir(dir.path());
        let mut recognizer = WavoRecognizer::from_config(&config).expect("a valid config");
        assert_eq!(recognizer.transcribe_partial(&[]).unwrap(), "");
        assert_eq!(
            recognizer
                .transcribe_partial(&vec![0i16; MIN_PARTIAL_SAMPLES - 1])
                .unwrap(),
            ""
        );
        let mut engine = AsrEngine::new(&config);
        assert_eq!(engine.transcribe_partial(&[0i16; 10]).unwrap(), "");
    }

    #[test]
    fn an_unresolved_hub_model_is_an_error_that_names_it_and_downloads_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let config = config_with_dir(dir.path());
        let mut recognizer = WavoRecognizer::from_config(&config).expect("a valid config");
        let err = recognizer
            .transcribe_partial(&vec![0i16; MIN_PARTIAL_SAMPLES])
            .unwrap_err();
        assert!(err.to_string().contains(DEFAULT_MODEL), "{err}");
        assert_eq!(
            std::fs::read_dir(dir.path()).unwrap().count(),
            0,
            "a caption must never download mid-stream"
        );
        let mut engine = AsrEngine::new(&config);
        let err = engine
            .transcribe_partial(&vec![0i16; MIN_PARTIAL_SAMPLES])
            .unwrap_err();
        assert!(err.to_string().contains(DEFAULT_MODEL), "{err}");
    }

    #[test]
    fn a_cactus_selection_switched_off_is_refused_and_never_transcribed_by_wavo() {
        let dir = tempfile::tempdir().unwrap();
        // A real-looking archive is present, so the only reason to refuse is the switch.
        std::fs::File::create(dir.path().join("whistle.cact"))
            .unwrap()
            .set_len(17_000_000)
            .unwrap();
        let config = VoiceConfig {
            asr_engine: AsrEngineChoice::Cactus,
            cactus_enabled: false,
            ..config_with_dir(dir.path())
        };
        let mut engine = AsrEngine::new(&config);
        let err = engine.transcribe(&[0i16; 160]).unwrap_err();
        assert!(matches!(err, VoiceError::EngineUnavailable(_)), "{err}");
        assert!(err.to_string().contains("cactus_enabled"), "{err}");
        assert!(
            engine.engines.active().is_none(),
            "a switched-off cactus must leave no engine resident"
        );
        assert_eq!(
            engine.engines.choice(),
            AsrEngineChoice::Cactus,
            "the selection is never swapped for another engine"
        );
        assert!(
            engine.notes().iter().all(|note| !note.contains("wavo")),
            "wavo must not have run: {:?}",
            engine.notes()
        );
    }

    #[test]
    fn probe_reports_a_switched_off_cactus_as_off_even_when_the_archive_exists() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::File::create(dir.path().join("whistle.cact"))
            .unwrap()
            .set_len(17_000_000)
            .unwrap();
        let status = probe_asr(&VoiceConfig {
            asr_engine: AsrEngineChoice::Cactus,
            cactus_enabled: false,
            ..config_with_dir(dir.path())
        });
        let StageStatus::Missing(reason) = status else {
            panic!("a switched-off cactus must not probe ready: {status:?}")
        };
        assert!(reason.contains("cactus_enabled"), "{reason}");
        assert!(
            reason.contains("vikram voice config set cactus_enabled true"),
            "{reason}"
        );
        assert!(!reason.contains("wavo"), "{reason}");
    }

    #[test]
    #[ignore = "hardware/model test: needs a downloaded wavo model and VIKRAM_VOICE_TEST_WAV"]
    fn a_partial_transcript_captions_a_resolved_model() {
        let Ok(wav) = std::env::var("VIKRAM_VOICE_TEST_WAV") else {
            return;
        };
        let config = VoiceConfig::default();
        resolve_model(&config).expect("a model must be downloaded");
        let mut reader = hound::WavReader::open(&wav).expect("fixture wav must decode");
        let pcm: Vec<i16> = reader.samples::<i16>().map(|s| s.unwrap()).collect();
        let mut recognizer = WavoRecognizer::from_config(&config).expect("a valid config");
        let text = recognizer
            .transcribe_partial(&pcm)
            .expect("partial inference must run on a resolved model");
        eprintln!("partial: {text}");
        assert!(!text.is_empty(), "a full utterance must caption something");
    }

    #[test]
    #[ignore = "hardware/model test: needs a downloaded wavo model and VIKRAM_VOICE_TEST_WAV"]
    fn transcribes_real_speech_with_a_downloaded_model() {
        let Ok(wav) = std::env::var("VIKRAM_VOICE_TEST_WAV") else {
            return;
        };
        let config = VoiceConfig::default();
        resolve_model(&config).expect("a model must be downloaded");
        let mut reader = hound::WavReader::open(&wav).expect("fixture wav must decode");
        let pcm: Vec<i16> = reader.samples::<i16>().map(|s| s.unwrap()).collect();
        assert!(
            pcm.len() > 16_000,
            "fixture must hold at least one second of audio"
        );
        let started = std::time::Instant::now();
        let mut recognizer = WavoRecognizer::from_config(&config).expect("a valid config");
        let text = recognizer
            .transcribe(&pcm)
            .expect("wavo must run")
            .expect("real speech must produce a transcript");
        eprintln!("transcript ({:?}): {text}", started.elapsed());
        assert!(text.split_whitespace().count() >= 3);
    }

    #[test]
    fn effective_asr_engine_prefers_cactus_when_plugin_active_and_whistle_ready() {
        let dir = tempfile::tempdir().expect("tempdir");
        let plugin = vikram_contracts::cactus_plugin::CactusPluginConfig::default();
        plugin.save_to_home(Some(dir.path())).expect("save");

        let voice = VoiceConfig {
            cactus_enabled: false,
            asr_engine: AsrEngineChoice::Cactus,
            ..Default::default()
        };
        assert!(effective_cactus_enabled_with(
            &voice,
            Some(dir.path()),
            |_| true
        ));
        assert_eq!(
            effective_asr_engine_with(&voice, Some(dir.path()), |_| true),
            AsrEngineChoice::Cactus
        );
        assert!(!effective_cactus_enabled_with(
            &voice,
            Some(dir.path()),
            |_| false
        ));
    }

    #[test]
    fn effective_asr_engine_respects_explicit_wavo_when_cactus_disabled() {
        let dir = tempfile::tempdir().expect("tempdir");
        let plugin = vikram_contracts::cactus_plugin::CactusPluginConfig::default();
        plugin.save_to_home(Some(dir.path())).expect("save");

        let forced_wavo = VoiceConfig {
            cactus_enabled: false,
            asr_engine: AsrEngineChoice::Wavo,
            ..Default::default()
        };
        assert_eq!(
            effective_asr_engine_with(&forced_wavo, Some(dir.path()), |_| true),
            AsrEngineChoice::Wavo
        );
    }

    #[test]
    fn effective_asr_engine_never_lets_cactus_override_tinyasr() {
        let dir = tempfile::tempdir().expect("tempdir");
        let plugin = vikram_contracts::cactus_plugin::CactusPluginConfig::default();
        plugin.save_to_home(Some(dir.path())).expect("save");

        let tinyasr = VoiceConfig {
            cactus_enabled: true,
            asr_engine: AsrEngineChoice::TinyAsr,
            ..Default::default()
        };
        assert_eq!(
            effective_asr_engine_with(&tinyasr, Some(dir.path()), |_| true),
            AsrEngineChoice::TinyAsr,
            "the built-in tinyasr choice is not replaced by Whistle"
        );

        let default_config = VoiceConfig::default();
        assert_eq!(
            effective_asr_engine_with(&default_config, Some(dir.path()), |_| true),
            AsrEngineChoice::TinyAsr,
            "a fresh install stays on tinyasr"
        );
    }

    #[test]
    fn effective_asr_engine_respects_disabled_plugin_or_whistle() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut plugin = vikram_contracts::cactus_plugin::CactusPluginConfig::default();
        plugin.set_model_enabled("whistle", false);
        plugin.save_to_home(Some(dir.path())).expect("save");

        let voice = VoiceConfig {
            cactus_enabled: false,
            asr_engine: AsrEngineChoice::Cactus,
            ..Default::default()
        };
        assert!(!effective_cactus_enabled_with(
            &voice,
            Some(dir.path()),
            |_| true
        ));

        let off_plugin = vikram_contracts::cactus_plugin::CactusPluginConfig {
            enabled: false,
            ..Default::default()
        };
        off_plugin.save_to_home(Some(dir.path())).expect("save");
        assert!(!effective_cactus_enabled_with(
            &voice,
            Some(dir.path()),
            |_| true
        ));
    }
}
