//! The operator's switch between the local ASR engines, and the one resident model behind it.
//!
//! Exactly one engine is ever in memory: [`EngineSet::select`] unloads and drops whatever was
//! resident before it installs the replacement, so switching engines never holds both models.
//! Nothing is built until the first utterance asks for it, so `voice status` costs no model read.

use crate::asr::WavoRecognizer;
use crate::{AsrEngineChoice, Result, VoiceConfig, VoiceError};
use std::path::{Path, PathBuf};
use vikram_cactus::{Availability, Cactus, ModelKind, models_root, resolve_model, weights_env};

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

/// Where the Whistle archive is: `models_dir` from the config first, then the engine's own
/// `CACTUS_MODELS_DIR`, then `~/.cache/cactus/models`, with a `CACTUS_WHISTLE_WEIGHTS` file
/// overriding all of them. Nothing is downloaded here: a missing archive names the command.
pub(crate) fn cactus_weights(config: &VoiceConfig) -> Result<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    if let Some(dir) = config.models_dir.clone() {
        dirs.push(dir);
    }
    if let Some(dir) = std::env::var_os(vikram_cactus::DEFAULT_DIR_ENV) {
        dirs.push(PathBuf::from(dir));
    }
    if let Some(root) = models_root(std::env::var_os("HOME").map(PathBuf::from).as_deref()) {
        dirs.push(root);
    }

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
