//! The operator's switch between the local ASR engines, and the one resident model behind it.
//!
//! Exactly one engine is ever in memory: [`EngineSet::select`] unloads and drops whatever was
//! resident before it installs the replacement, so switching engines never holds both models.
//! Nothing is built until the first utterance asks for it, so `voice status` costs no model read.

use crate::asr::WavoRecognizer;
use crate::{AsrEngineChoice, Result, VoiceConfig, VoiceError};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;
use vikram_cactus::{
    Availability, Cactus, ENGINE_LIBRARY_MIN_BYTES, ENGINE_SOURCE, LIBRARY_ENV, LINKER_PROGRAMS,
    ModelKind, Source, download_platform_error, engine_archive_path, engine_cache_root,
    engine_library_path, is_x86_64_elf_header, link_library_args, model_source, models_root,
    resolve_engine_library, resolve_model, verify_downloaded_file, weights_env,
};

/// A local ASR engine a session can hold. One method for each thing the session asks of it, and
/// nothing speculative: a call that has no caller does not belong here.
pub trait SpeechEngine: Send {
    /// The name for a status line, matching [`AsrEngineChoice::as_str`].
    fn name(&self) -> &'static str;

    /// True once a model is in memory. False is a built engine that has not loaded its weights.
    fn is_loaded(&self) -> bool;

    /// A transcript of `pcm`, 16 kHz mono, or the error that stopped it.
    fn transcribe(&mut self, pcm: &[f32]) -> Result<String>;

    /// Release the model. The next [`SpeechEngine::transcribe`] loads it again.
    fn unload(&mut self);

    /// Load the model without transcribing. Engines with nothing to warm do nothing.
    fn warm(&mut self) -> Result<()> {
        Ok(())
    }

    /// A caption for the audio so far, or `None` when this engine has no partial path.
    fn transcribe_partial(&mut self, _pcm: &[f32]) -> Option<Result<String>> {
        None
    }
}

/// wavo behind [`SpeechEngine`]. The model is resolved and loaded on the first `transcribe` and
/// dropped by `unload`, so the built engine costs only its config until an utterance arrives.
pub struct WavoSpeechEngine {
    recognizer: WavoRecognizer,
}

impl WavoSpeechEngine {
    /// Build from a config: an `asr_quant` or `asr_backend` the engine cannot use is an error
    /// here, never a silent default. No model is read.
    pub fn from_config(config: &VoiceConfig) -> Result<Self> {
        Ok(Self {
            recognizer: WavoRecognizer::from_config(config)?,
        })
    }
}

impl SpeechEngine for WavoSpeechEngine {
    fn name(&self) -> &'static str {
        AsrEngineChoice::Wavo.as_str()
    }

    fn is_loaded(&self) -> bool {
        self.recognizer.is_loaded()
    }

    fn transcribe(&mut self, pcm: &[f32]) -> Result<String> {
        self.recognizer.transcribe_audio(pcm)
    }

    fn unload(&mut self) {
        self.recognizer.unload();
    }

    fn warm(&mut self) -> Result<()> {
        self.recognizer.warm()
    }

    fn transcribe_partial(&mut self, pcm: &[f32]) -> Option<Result<String>> {
        Some(self.recognizer.transcribe_partial_audio(pcm))
    }
}

/// Cactus (Whistle) behind [`SpeechEngine`], a first-class engine once `cactus_enabled` is on.
///
/// The weight archive is resolved when the engine is built, but nothing is read until the first
/// utterance: `Cactus::open` is what loads the ~17 MB archive and takes the slot the C API keeps
/// for its one process-global model, and dropping the handle gives that slot back.
pub struct CactusSpeechEngine {
    weights: PathBuf,
    language: Option<String>,
    keywords: Vec<String>,
    engine: Option<Cactus>,
}

/// The thread count the engine is given. Measured on the i3-1315U this project targets: six of
/// its eight threads gave 39.0 ms to the first token against 44.9 ms for four, with decode
/// unchanged, so six is the default and two stay free for the interface.
const CACTUS_THREADS: usize = 6;

impl CactusSpeechEngine {
    /// Build from a config. A missing archive is an error here, before any audio is captured, and
    /// a switched-off Cactus is refused before the filesystem is even searched.
    pub fn from_config(config: &VoiceConfig) -> Result<Self> {
        cactus_guard(config)?;
        Ok(Self {
            weights: cactus_weights(config)?,
            language: config.asr_language.clone(),
            keywords: split_keywords(&config.asr_keywords),
            engine: None,
        })
    }

    /// The loaded engine, opening the archive on the first call.
    fn resident(&mut self) -> Result<&Cactus> {
        if self.engine.is_none() {
            let engine = Cactus::open(&self.weights, CACTUS_THREADS)
                .map_err(|error| VoiceError::EngineUnavailable(format!("cactus: {error}")))?;
            self.engine = Some(engine);
        }
        Ok(self.engine.as_ref().expect("installed above"))
    }
}

impl SpeechEngine for CactusSpeechEngine {
    fn name(&self) -> &'static str {
        AsrEngineChoice::Cactus.as_str()
    }

    fn is_loaded(&self) -> bool {
        self.engine.is_some()
    }

    fn transcribe(&mut self, pcm: &[f32]) -> Result<String> {
        let language = self.language.clone();
        let keywords = self.keywords.clone();
        let keywords: Vec<&str> = keywords.iter().map(String::as_str).collect();
        let transcript = self
            .resident()?
            .transcribe_with(pcm, language.as_deref(), Some(&keywords))
            .map_err(|error| VoiceError::Helper(format!("cactus: {error}")))?;
        Ok(transcript.text)
    }

    fn unload(&mut self) {
        self.engine = None;
    }

    fn warm(&mut self) -> Result<()> {
        self.resident().map(|_| ())
    }

    fn transcribe_partial(&mut self, pcm: &[f32]) -> Option<Result<String>> {
        // Whistle has no partial path over the whole buffer: its stream entry point takes ordered
        // chunks, which the caption loop does not produce. Re-transcribing the window costs about
        // 40 ms, the same shape wavo's partial uses.
        Some(self.transcribe(pcm))
    }
}

/// The refusal every Cactus entry point gives when the operator has not switched the models on.
/// One sentence, so `voice status`, a spoken turn and the vision tool tell the same truth.
pub(crate) const CACTUS_DISABLED: &str = "the cactus models are switched off; run `vikram voice config set cactus_enabled true` to use them";

/// Gate a Cactus entry point on [`VoiceConfig::cactus_enabled`]. Nothing is resolved or loaded
/// while the switch is off: no download, no archive search, no engine library.
pub(crate) fn cactus_guard(config: &VoiceConfig) -> Result<()> {
    if config.cactus_enabled {
        Ok(())
    } else {
        Err(VoiceError::EngineUnavailable(CACTUS_DISABLED.to_owned()))
    }
}

/// Split the configured keywords into the list the engine takes. Both newlines and commas
/// separate, because the config file shows a newline-separated list badly and a comma-separated
/// one well, while the engine's own wire format is newline-separated.
pub(crate) fn split_keywords(configured: &str) -> Vec<String> {
    configured
        .split(['\n', ','])
        .map(str::trim)
        .filter(|word| !word.is_empty())
        .map(str::to_string)
        .collect()
}

/// The directories the Whistle archive is searched in, in order.
fn cactus_dirs(config: &VoiceConfig) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    if let Some(dir) = config.models_dir.clone() {
        dirs.push(dir);
    }
    if let Some(dir) = std::env::var_os(vikram_cactus::DEFAULT_DIR_ENV) {
        dirs.push(PathBuf::from(dir));
    }
    if let Some(root) = models_root(home_dir().as_deref()) {
        dirs.push(root);
    }
    dirs
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .map(PathBuf::from)
}

/// Where the Whistle archive is: `models_dir` from the config first, then the engine's own
/// `CACTUS_MODELS_DIR`, then `~/.cache/cactus/models`, with a `CACTUS_WHISTLE_WEIGHTS` file
/// overriding all of them. Nothing is downloaded here: a missing archive names the command.
pub(crate) fn cactus_weights(config: &VoiceConfig) -> Result<PathBuf> {
    let dirs = cactus_dirs(config);
    let override_file = std::env::var_os(weights_env(ModelKind::Whistle)).map(PathBuf::from);
    cactus_weights_in(&dirs, override_file.as_deref())
}

/// The resolver without the environment, so a test can decide what exists.
pub(crate) fn cactus_weights_in(dirs: &[PathBuf], override_file: Option<&Path>) -> Result<PathBuf> {
    let mut searched: Vec<PathBuf> = Vec::new();
    for dir in dirs {
        if !searched.contains(dir) {
            searched.push(dir.clone());
        }
    }
    match resolve_model(ModelKind::Whistle, &searched, override_file) {
        Availability::Ready(file) => Ok(file.path),
        Availability::Missing(reason) => Err(VoiceError::ModelMissing(reason)),
    }
}

/// One weight file a cactus pull left ready, and whether it was already there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CactusModelFile {
    pub slug: &'static str,
    pub path: PathBuf,
    pub already_present: bool,
}

/// What a cactus pull produced, in the order it was produced: the engine
/// library first, then each model's weights.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CactusPull {
    pub engine_library: PathBuf,
    pub engine_already_present: bool,
    pub models: Vec<CactusModelFile>,
}

/// The models a slug names: one kind, or all three for `all`.
fn cactus_kinds(slug: &str) -> Result<Vec<ModelKind>> {
    let normalized = slug.trim().to_ascii_lowercase();
    if normalized == "all" {
        return Ok(ModelKind::ALL.to_vec());
    }
    match ModelKind::ALL
        .iter()
        .copied()
        .find(|kind| kind.slug() == normalized)
    {
        Some(kind) => Ok(vec![kind]),
        None => Err(VoiceError::Config(format!(
            "unknown cactus model {slug:?}; valid: whistle, mirage, needle3, all"
        ))),
    }
}

/// The directory downloads land in: `CACTUS_MODELS_DIR` when set, else the
/// engine cache `~/.cache/cactus/models` — the layout every Cactus
/// consumer searches.
fn cactus_primary_models_dir() -> Result<PathBuf> {
    if let Some(dir) =
        std::env::var_os(vikram_cactus::DEFAULT_DIR_ENV).filter(|dir| !dir.is_empty())
    {
        return Ok(PathBuf::from(dir));
    }
    models_root(home_dir().as_deref()).ok_or_else(|| {
        VoiceError::ModelMissing(
            "cannot download cactus models: HOME is not set; set HOME or CACTUS_MODELS_DIR \
             to choose where weights live"
                .to_string(),
        )
    })
}

/// The directories a pull checks before downloading: the primary directory
/// and the cache root, with each model's `CACTUS_*_WEIGHTS` override
/// applied by the resolver.
fn cactus_search_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Ok(primary) = cactus_primary_models_dir() {
        dirs.push(primary);
    }
    if let Some(root) = models_root(home_dir().as_deref())
        && !dirs.contains(&root)
    {
        dirs.push(root);
    }
    dirs
}

/// Download the Cactus engine (once, shared by all three models) and then
/// the requested model weights — engine first, always. A missing engine is
/// fetched and verified before any weight file is requested, and an engine
/// failure stops the pull: no weights are downloaded for an engine that is
/// not ready. Already-present artifacts are reported, not re-downloaded.
///
/// `slug` is `whistle`, `mirage`, `needle3` or `all`. `progress(done,
/// total)` is called per chunk with that file's byte counts. Nothing here
/// activates the downloaded model: the saved `asr_engine` and
/// `cactus_enabled` are the caller's to change.
pub fn pull_cactus(slug: &str, mut progress: impl FnMut(u64, u64)) -> Result<CactusPull> {
    let kinds = cactus_kinds(slug)?;
    let (engine_library, engine_already_present) = ensure_cactus_engine(&mut progress)?;
    let mut models = Vec::new();
    for kind in kinds {
        models.push(ensure_cactus_model(kind, &mut progress)?);
    }
    Ok(CactusPull {
        engine_library,
        engine_already_present,
        models,
    })
}

/// Whether the engine library and the Whistle weights both resolve ready
/// under this config — the `voice setup --asr auto` test for choosing
/// Cactus without downloading anything new.
pub fn cactus_whistle_ready(config: &VoiceConfig) -> bool {
    let home = home_dir();
    let library_override = std::env::var_os(LIBRARY_ENV).map(PathBuf::from);
    if !resolve_engine_library(home.as_deref(), library_override.as_deref()).is_ready() {
        return false;
    }
    let override_file = std::env::var_os(weights_env(ModelKind::Whistle)).map(PathBuf::from);
    resolve_model(
        ModelKind::Whistle,
        &cactus_dirs(config),
        override_file.as_deref(),
    )
    .is_ready()
}

/// One status line per piece of the external Cactus plugin: the engine
/// library, then each model's weights, ready or missing with the
/// resolver's own reason.
pub fn cactus_status_lines(config: &VoiceConfig) -> Vec<String> {
    let home = home_dir();
    let library_override = std::env::var_os(LIBRARY_ENV).map(PathBuf::from);
    let mut lines = Vec::with_capacity(4);
    match resolve_engine_library(home.as_deref(), library_override.as_deref()) {
        Availability::Ready(path) => lines.push(format!("cactus engine: ready {}", path.display())),
        Availability::Missing(reason) => lines.push(format!("cactus engine: missing ({reason})")),
    }
    let dirs = cactus_dirs(config);
    for kind in ModelKind::ALL {
        let override_file = std::env::var_os(weights_env(kind)).map(PathBuf::from);
        match resolve_model(kind, &dirs, override_file.as_deref()) {
            Availability::Ready(file) => {
                let size = std::fs::metadata(&file.path)
                    .map(|meta| meta.len())
                    .unwrap_or(0);
                lines.push(format!(
                    "cactus {}: ready {} ({:.1} MB)",
                    kind.slug(),
                    file.path.display(),
                    size as f64 / 1_000_000.0
                ));
            }
            Availability::Missing(reason) => {
                lines.push(format!("cactus {}: missing ({reason})", kind.slug()))
            }
        }
    }
    lines
}

/// The engine library, downloading and linking it first when it is not
/// already ready. Returns the library path and whether it was present.
fn ensure_cactus_engine(progress: &mut (dyn FnMut(u64, u64) + '_)) -> Result<(PathBuf, bool)> {
    let home = home_dir();
    let library_override = std::env::var_os(LIBRARY_ENV).map(PathBuf::from);
    if let Availability::Ready(path) =
        resolve_engine_library(home.as_deref(), library_override.as_deref())
    {
        return Ok((path, true));
    }
    if let Some(reason) = download_platform_error(std::env::consts::OS, std::env::consts::ARCH) {
        return Err(VoiceError::EngineUnavailable(reason));
    }
    let compiler = LINKER_PROGRAMS
        .iter()
        .find_map(|program| crate::which(program))
        .ok_or_else(|| {
            VoiceError::EngineUnavailable(
                "cannot link the cactus engine library: no cc or gcc found on PATH; \
                 install a C compiler (for example build-essential) and retry"
                    .to_string(),
            )
        })?;
    let home = home.ok_or_else(|| {
        VoiceError::EngineUnavailable(
            "cannot download the cactus engine: HOME is not set; set HOME or CACTUS_LIB_PATH"
                .to_string(),
        )
    })?;
    let root = engine_cache_root(Some(&home)).expect("a home anchors the engine cache");
    std::fs::create_dir_all(&root)
        .map_err(|err| VoiceError::Helper(format!("create {}: {err}", root.display())))?;
    let archive = engine_archive_path(Some(&home)).expect("a home anchors the engine cache");
    let library = engine_library_path(Some(&home)).expect("a home anchors the engine cache");

    eprintln!(
        "voice: downloading the cactus engine first ({}), then any models",
        ENGINE_SOURCE.url
    );
    download_verified(&ENGINE_SOURCE, &archive, progress).map_err(|err| {
        VoiceError::EngineUnavailable(format!(
            "cactus engine download failed, no models were fetched: {err}; \
             retry with `vikram voice model pull whistle`"
        ))
    })?;

    let temporary = temp_path_for(&library);
    let linked = link_engine_library(&compiler, &archive, &temporary).and_then(|()| {
        check_linked_library(&temporary)?;
        std::fs::rename(&temporary, &library)
            .map_err(|err| format!("cannot place {}: {err}", library.display()))
    });
    if let Err(reason) = linked {
        let _ = std::fs::remove_file(&temporary);
        return Err(VoiceError::EngineUnavailable(format!(
            "cactus engine download failed, no models were fetched: {reason}; \
             retry with `vikram voice model pull whistle`"
        )));
    }
    match resolve_engine_library(Some(&home), library_override.as_deref()) {
        Availability::Ready(path) => Ok((path, false)),
        Availability::Missing(reason) => Err(VoiceError::EngineUnavailable(format!(
            "the linked cactus engine is not usable: {reason}; \
             retry with `vikram voice model pull whistle`"
        ))),
    }
}

/// Link the downloaded archive into a shared library at `out`.
fn link_engine_library(
    compiler: &Path,
    archive: &Path,
    out: &Path,
) -> std::result::Result<(), String> {
    let args = link_library_args(archive, out);
    let output = std::process::Command::new(compiler)
        .args(&args)
        .output()
        .map_err(|err| format!("cannot run {}: {err}", compiler.display()))?;
    if output.status.success() {
        return Ok(());
    }
    let detail = String::from_utf8_lossy(&output.stderr);
    let detail = detail.trim();
    Err(format!(
        "{} {} failed ({}): {}",
        compiler.display(),
        args.join(" "),
        output.status,
        if detail.is_empty() {
            "no output"
        } else {
            detail
        }
    ))
}

/// The cheap probe on a freshly linked library: plausible size and an
/// x86-64 ELF header, without loading it into this process.
fn check_linked_library(path: &Path) -> std::result::Result<(), String> {
    let meta = std::fs::metadata(path).map_err(|err| format!("{}: {err}", path.display()))?;
    if meta.len() < ENGINE_LIBRARY_MIN_BYTES {
        return Err(format!(
            "{}: linked engine is {} bytes, expected at least {ENGINE_LIBRARY_MIN_BYTES}",
            path.display(),
            meta.len()
        ));
    }
    let mut header = [0u8; 20];
    let mut file = std::fs::File::open(path).map_err(|err| format!("{}: {err}", path.display()))?;
    file.read_exact(&mut header)
        .map_err(|err| format!("{}: {err}", path.display()))?;
    if !is_x86_64_elf_header(&header) {
        return Err(format!(
            "{}: linked engine is not an x86-64 ELF shared object",
            path.display()
        ));
    }
    Ok(())
}

/// One model's weights, downloading them only when the resolver does not
/// already find a plausible file.
fn ensure_cactus_model(
    kind: ModelKind,
    progress: &mut (dyn FnMut(u64, u64) + '_),
) -> Result<CactusModelFile> {
    let override_file = std::env::var_os(weights_env(kind)).map(PathBuf::from);
    if let Availability::Ready(file) =
        resolve_model(kind, &cactus_search_dirs(), override_file.as_deref())
    {
        return Ok(CactusModelFile {
            slug: kind.slug(),
            path: file.path,
            already_present: true,
        });
    }
    if let Some(path) = &override_file {
        let variable = weights_env(kind);
        return Err(VoiceError::ModelMissing(format!(
            "{variable} points at {} but no plausible {} file is there; \
             fix or unset {variable} to download",
            path.display(),
            kind.file_name()
        )));
    }
    let source = model_source(kind);
    let dir = cactus_primary_models_dir()?;
    let dest = dir.join(kind.file_name());
    eprintln!("voice: downloading cactus {} ({})", kind.slug(), source.url);
    download_verified(&source, &dest, progress).map_err(|err| {
        VoiceError::ModelMissing(format!("cactus {} download failed: {err}", kind.slug()))
    })?;
    Ok(CactusModelFile {
        slug: kind.slug(),
        path: dest,
        already_present: false,
    })
}

/// Download one pinned artifact to a temporary file beside `dest`, verify
/// its exact size and SHA-256 there, and only then rename it into place —
/// a failed download never leaves a plausible-looking file behind.
fn download_verified(
    source: &Source,
    dest: &Path,
    progress: &mut (dyn FnMut(u64, u64) + '_),
) -> Result<()> {
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|err| VoiceError::Helper(format!("create {}: {err}", parent.display())))?;
    }
    let temporary = temp_path_for(dest);
    let fetched = download_to_temp(source.url, &temporary, source.bytes, progress).and_then(|()| {
        verify_downloaded_file(&temporary, source).map_err(|err| {
            VoiceError::Helper(format!(
                "downloaded {} failed verification: {err}",
                source.url
            ))
        })
    });
    if let Err(err) = fetched {
        let _ = std::fs::remove_file(&temporary);
        return Err(err);
    }
    std::fs::rename(&temporary, dest).map_err(|err| {
        let _ = std::fs::remove_file(&temporary);
        VoiceError::Helper(format!("cannot place {}: {err}", dest.display()))
    })
}

/// A scratch sibling of `dest` in the same directory, so the rename into
/// place is atomic on one filesystem.
fn temp_path_for(dest: &Path) -> PathBuf {
    let name = dest
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("download");
    dest.with_file_name(format!(".{name}.tmp-{}", std::process::id()))
}

/// Stream one URL to `temp`, reporting progress. `ureq` is the blocking
/// client this crate already uses for the cloud voice (see `cloud_tts`):
/// it carries no async-runtime restriction, and a
/// stalled read times out per read so a mimicked download cannot hang
/// forever on a silent connection.
fn download_to_temp(
    url: &str,
    temp: &Path,
    expected: u64,
    progress: &mut (dyn FnMut(u64, u64) + '_),
) -> Result<()> {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .timeout_connect(Some(Duration::from_secs(30)))
        .timeout_recv_response(Some(Duration::from_secs(60)))
        .timeout_per_read(Some(Duration::from_secs(60)))
        .build()
        .into();
    let mut response = agent
        .get(url)
        .call()
        .map_err(|err| VoiceError::Helper(format!("download {url}: {err}")))?;
    let status = response.status();
    if !status.is_success() {
        let mut detail = String::new();
        let _ = response
            .body_mut()
            .as_reader()
            .take(300)
            .read_to_string(&mut detail);
        return Err(VoiceError::Helper(format!(
            "download {url}: HTTP {status}: {}",
            detail.trim()
        )));
    }
    let mut out = std::fs::File::create(temp)
        .map_err(|err| VoiceError::Helper(format!("create {}: {err}", temp.display())))?;
    let mut reader = response.body_mut().as_reader();
    let mut done = 0u64;
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(read) => {
                out.write_all(&buf[..read]).map_err(|err| {
                    VoiceError::Helper(format!("write {}: {err}", temp.display()))
                })?;
                done += read as u64;
                progress(done, expected);
            }
            Err(err) => {
                return Err(VoiceError::Helper(format!(
                    "download {url}: interrupted at {done} bytes: {err}"
                )));
            }
        }
    }
    out.flush()
        .map_err(|err| VoiceError::Helper(format!("write {}: {err}", temp.display())))?;
    if done != expected {
        return Err(VoiceError::Helper(format!(
            "download {url}: received {done} bytes, expected {expected}"
        )));
    }
    Ok(())
}

/// The selection, and at most one engine resident for it. `select` is the only way in, and it
/// releases the old engine before it takes the new one, so peak memory never holds both.
pub struct EngineSet {
    choice: AsrEngineChoice,
    resident: Option<Box<dyn SpeechEngine>>,
    /// Why nothing is resident, when the selected engine cannot run.
    reason: Option<String>,
}

impl EngineSet {
    /// `choice` is what will be selected; nothing is built or loaded until [`EngineSet::select`].
    pub fn new(choice: AsrEngineChoice) -> Self {
        Self {
            choice,
            resident: None,
            reason: None,
        }
    }

    /// The engine the operator selected.
    pub fn choice(&self) -> AsrEngineChoice {
        self.choice
    }

    /// The resident engine, or `None` until the first utterance and for a selection that has no
    /// implementation.
    pub fn active(&self) -> Option<&dyn SpeechEngine> {
        self.resident.as_deref()
    }

    /// The resident engine, for the call that transcribes.
    pub fn active_mut(&mut self) -> Option<&mut (dyn SpeechEngine + 'static)> {
        self.resident.as_deref_mut()
    }

    /// Why nothing is resident: `None` while an engine is, or before anything was selected.
    pub fn unavailable(&self) -> Option<&str> {
        self.reason.as_deref()
    }

    /// Make `choice` the selected engine and install `engine` as the only resident one. Whatever
    /// was resident is unloaded and dropped first. `None` records why the choice cannot run
    /// instead of leaving a slot that silently answers with another engine.
    pub fn select(&mut self, choice: AsrEngineChoice, engine: Option<Box<dyn SpeechEngine>>) {
        self.unload();
        self.choice = choice;
        self.resident = engine;
        self.reason = if self.resident.is_some() {
            None
        } else {
            Some(choice.unavailable().map_or_else(
                || {
                    format!(
                        "{choice} is selected but no engine could be built; the engines are: {}",
                        AsrEngineChoice::NAMES
                    )
                },
                str::to_owned,
            ))
        };
    }

    /// Release the resident engine without forgetting the selection. The next `select` or the
    /// next utterance rebuilds it.
    pub fn unload(&mut self) {
        if let Some(mut engine) = self.resident.take() {
            engine.unload();
        }
        self.reason = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A stand-in engine: it counts itself while it is alive, so a test can prove the old engine
    /// was dropped, not merely replaced.
    struct TestEngine {
        name: &'static str,
        live: Arc<AtomicUsize>,
        unloads: Arc<AtomicUsize>,
    }

    impl TestEngine {
        fn boxed(
            name: &'static str,
            live: &Arc<AtomicUsize>,
            unloads: &Arc<AtomicUsize>,
        ) -> Box<dyn SpeechEngine> {
            live.fetch_add(1, Ordering::SeqCst);
            Box::new(Self {
                name,
                live: Arc::clone(live),
                unloads: Arc::clone(unloads),
            })
        }
    }

    impl SpeechEngine for TestEngine {
        fn name(&self) -> &'static str {
            self.name
        }

        fn is_loaded(&self) -> bool {
            true
        }

        fn transcribe(&mut self, pcm: &[f32]) -> Result<String> {
            Ok(format!("{} words for {} samples", self.name, pcm.len()))
        }

        fn unload(&mut self) {
            self.unloads.fetch_add(1, Ordering::SeqCst);
        }
    }

    impl Drop for TestEngine {
        fn drop(&mut self) {
            self.live.fetch_sub(1, Ordering::SeqCst);
        }
    }

    #[test]
    fn nothing_is_resident_until_the_first_use() {
        let set = EngineSet::new(AsrEngineChoice::Wavo);
        assert!(set.active().is_none());
        assert!(set.unavailable().is_none());
        assert_eq!(set.choice(), AsrEngineChoice::Wavo);
    }

    #[test]
    fn switching_engines_leaves_only_one_resident() {
        let live = Arc::new(AtomicUsize::new(0));
        let unloads = Arc::new(AtomicUsize::new(0));
        let mut set = EngineSet::new(AsrEngineChoice::Wavo);

        set.select(
            AsrEngineChoice::Wavo,
            Some(TestEngine::boxed("wavo", &live, &unloads)),
        );
        assert_eq!(live.load(Ordering::SeqCst), 1);
        assert_eq!(
            set.active().map(|engine| engine.name()),
            Some("wavo"),
            "the selected engine is the resident one"
        );

        set.select(AsrEngineChoice::Cactus, None);
        assert_eq!(
            live.load(Ordering::SeqCst),
            0,
            "the wavo engine is unloaded and dropped before anything replaces it"
        );
        assert_eq!(unloads.load(Ordering::SeqCst), 1);
        assert!(set.active().is_none());
        let reason = set
            .unavailable()
            .expect("cactus says why it is not resident");
        assert!(reason.contains("cactus"), "{reason}");
        assert!(
            reason.contains("wavo"),
            "the alternative is named: {reason}"
        );
    }

    #[test]
    fn selecting_twice_releases_the_first_engine_before_taking_the_second() {
        let live = Arc::new(AtomicUsize::new(0));
        let unloads = Arc::new(AtomicUsize::new(0));
        let mut set = EngineSet::new(AsrEngineChoice::Wavo);

        for round in 0..3 {
            set.select(
                AsrEngineChoice::Wavo,
                Some(TestEngine::boxed("wavo", &live, &unloads)),
            );
            assert_eq!(
                live.load(Ordering::SeqCst),
                1,
                "round {round} holds exactly one engine"
            );
            assert_eq!(unloads.load(Ordering::SeqCst), round);
        }
        assert_eq!(set.active().map(|engine| engine.name()), Some("wavo"));
    }

    #[test]
    fn switching_back_and_forth_stays_at_one_resident_engine() {
        let live = Arc::new(AtomicUsize::new(0));
        let unloads = Arc::new(AtomicUsize::new(0));
        let mut set = EngineSet::new(AsrEngineChoice::Wavo);

        for choice in [
            AsrEngineChoice::Wavo,
            AsrEngineChoice::Cactus,
            AsrEngineChoice::Wavo,
            AsrEngineChoice::Cactus,
        ] {
            let engine = (choice == AsrEngineChoice::Wavo)
                .then(|| TestEngine::boxed("wavo", &live, &unloads));
            set.select(choice, engine);
            assert_eq!(set.choice(), choice);
            assert!(
                live.load(Ordering::SeqCst) <= 1,
                "both engines were in memory at once after selecting {choice}"
            );
        }
        assert_eq!(live.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn unload_releases_the_model_and_keeps_the_selection() {
        let live = Arc::new(AtomicUsize::new(0));
        let unloads = Arc::new(AtomicUsize::new(0));
        let mut set = EngineSet::new(AsrEngineChoice::Wavo);
        set.select(
            AsrEngineChoice::Wavo,
            Some(TestEngine::boxed("wavo", &live, &unloads)),
        );
        set.unload();
        assert!(set.active().is_none());
        assert_eq!(live.load(Ordering::SeqCst), 0);
        assert_eq!(set.choice(), AsrEngineChoice::Wavo);
    }

    #[test]
    fn the_resident_engine_transcribes_the_samples_it_is_given() {
        let live = Arc::new(AtomicUsize::new(0));
        let unloads = Arc::new(AtomicUsize::new(0));
        let mut set = EngineSet::new(AsrEngineChoice::Wavo);
        set.select(
            AsrEngineChoice::Wavo,
            Some(TestEngine::boxed("wavo", &live, &unloads)),
        );
        let text = set
            .active_mut()
            .expect("an engine is resident")
            .transcribe(&[0.0; 4])
            .unwrap();
        assert_eq!(text, "wavo words for 4 samples");
    }

    #[test]
    fn cactus_slugs_name_the_models_and_all_names_the_three() {
        assert_eq!(
            cactus_kinds("whistle").expect("whistle"),
            vec![ModelKind::Whistle]
        );
        assert_eq!(
            cactus_kinds(" Mirage ").expect("mirage"),
            vec![ModelKind::Mirage]
        );
        assert_eq!(
            cactus_kinds("NEEDLE3").expect("needle3"),
            vec![ModelKind::Needle3]
        );
        assert_eq!(cactus_kinds("all").expect("all"), ModelKind::ALL.to_vec());

        let err = cactus_kinds("bogus").expect_err("no such model");
        assert!(err.to_string().contains("whistle"), "{err}");
        assert!(err.to_string().contains("needle3"), "{err}");
    }

    #[test]
    fn cactus_slugs_are_not_wavo_hub_names() {
        // The routing premise of `vikram voice model pull <slug>`: the wavo
        // hub must not know these names, or the pull could land in the
        // wrong engine.
        for slug in ["whistle", "mirage", "needle3", "all"] {
            assert!(
                wavo::hub::lookup(slug).is_err(),
                "{slug} must not be a wavo name"
            );
        }
    }

    #[test]
    fn cactus_status_lines_name_the_engine_then_each_model() {
        let dir = tempfile::tempdir().unwrap();
        let config = VoiceConfig {
            models_dir: Some(dir.path().to_path_buf()),
            ..Default::default()
        };
        let lines = cactus_status_lines(&config);
        assert_eq!(lines.len(), 4, "{lines:?}");
        assert!(lines[0].starts_with("cactus engine:"), "{lines:?}");
        assert!(lines[1].starts_with("cactus whistle:"), "{lines:?}");
        assert!(lines[2].starts_with("cactus mirage:"), "{lines:?}");
        assert!(lines[3].starts_with("cactus needle3:"), "{lines:?}");
    }

    #[test]
    fn a_temporary_download_path_sits_beside_its_destination() {
        let temp = temp_path_for(Path::new("/models/whistle.cact"));
        assert_eq!(temp.parent(), Some(Path::new("/models")));
        let name = temp
            .file_name()
            .expect("name")
            .to_string_lossy()
            .into_owned();
        assert!(name.starts_with(".whistle.cact.tmp-"), "{name}");
    }

    /// Live download probe, never run by the suite: with `HOME` pointed at
    /// a scratch home it downloads the engine archive, links it, then
    /// Mirage's weights, and proves a second pull downloads nothing.
    ///
    /// HOME=/tmp/opencode/cactus-live \
    /// cargo test -p vikram-voice live_pull_downloads_engine_then_mirage -- --ignored --nocapture
    #[test]
    #[ignore = "live network download: needs HOME pointed at a scratch home"]
    fn live_pull_downloads_engine_then_mirage() {
        let pulled = pull_cactus("mirage", |done, total| {
            eprintln!("{done}/{total}");
        })
        .expect("live pull");
        eprintln!(
            "engine: {} (already_present={})",
            pulled.engine_library.display(),
            pulled.engine_already_present
        );
        assert!(pulled.engine_library.is_file());
        assert_eq!(pulled.models.len(), 1);
        let mirage = &pulled.models[0];
        assert_eq!(mirage.slug, "mirage");
        assert!(mirage.path.is_file(), "{}", mirage.path.display());
        assert!(
            !mirage.already_present,
            "a fresh home cannot already have it"
        );

        let home = home_dir().expect("HOME set by the caller");
        let library_override = std::env::var_os(LIBRARY_ENV).map(PathBuf::from);
        assert!(
            resolve_engine_library(Some(&home), library_override.as_deref()).is_ready(),
            "the linked engine library must resolve after the pull"
        );
        let dirs = vec![cactus_primary_models_dir().expect("primary dir")];
        assert!(
            resolve_model(ModelKind::Mirage, &dirs, None).is_ready(),
            "mirage must resolve in the primary models dir"
        );

        let again = pull_cactus("mirage", |_, _| {}).expect("second pull");
        assert!(again.engine_already_present, "engine must be skipped");
        assert!(
            again.models[0].already_present,
            "mirage must be skipped on the second pull"
        );
    }

    #[test]
    fn a_switched_off_cactus_is_refused_before_any_archive_is_looked_for() {
        let off = VoiceConfig {
            cactus_enabled: false,
            ..Default::default()
        };
        assert!(
            !off.cactus_enabled,
            "the switch can be turned off explicitly"
        );
        let err = cactus_guard(&off).expect_err("a switched-off cactus may not run");
        assert!(matches!(err, VoiceError::EngineUnavailable(_)), "{err}");
        assert!(err.to_string().contains("cactus_enabled"), "{err}");
        assert!(
            err.to_string()
                .contains("vikram voice config set cactus_enabled true"),
            "{err}"
        );

        let on = VoiceConfig {
            cactus_enabled: true,
            ..Default::default()
        };
        cactus_guard(&on).expect("switching it on opens the gate");
    }
}
