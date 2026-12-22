//! The operator's switch between the local ASR engines, and the one resident model behind it.
//!
//! Cactus runs out-of-process via the external `vikram-cactus-plugin` binary
//! (`vikram_contracts::cactus_plugin`), so `vikram-voice` has zero compile-time
//! dependency on Cactus.

use crate::asr::WavoRecognizer;
use crate::{AsrEngineChoice, Result, VoiceConfig, VoiceError};
use std::path::PathBuf;
use vikram_contracts::cactus_plugin::{self, ModelKind};

/// A local ASR engine a session can hold.
pub trait SpeechEngine: Send {
    fn name(&self) -> &'static str;
    fn is_loaded(&self) -> bool;
    fn transcribe(&mut self, pcm: &[f32]) -> Result<String>;
    fn unload(&mut self);
    fn warm(&mut self) -> Result<()> {
        Ok(())
    }
    fn transcribe_partial(&mut self, _pcm: &[f32]) -> Option<Result<String>> {
        None
    }
}

/// wavo behind [`SpeechEngine`].
pub struct WavoSpeechEngine {
    recognizer: WavoRecognizer,
}

impl WavoSpeechEngine {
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

/// Cactus (Whistle) behind [`SpeechEngine`], backed by the external `vikram-cactus-plugin`.
pub struct CactusSpeechEngine {
    weights: PathBuf,
    language: Option<String>,
    loaded: bool,
}

const CACTUS_THREADS: usize = 6;

impl CactusSpeechEngine {
    pub fn from_config(config: &VoiceConfig) -> Result<Self> {
        cactus_guard(config)?;
        Ok(Self {
            weights: cactus_weights(config)?,
            language: config.asr_language.clone(),
            loaded: false,
        })
    }
}

impl SpeechEngine for CactusSpeechEngine {
    fn name(&self) -> &'static str {
        AsrEngineChoice::Cactus.as_str()
    }

    fn is_loaded(&self) -> bool {
        self.loaded
    }

    fn transcribe(&mut self, pcm: &[f32]) -> Result<String> {
        let text = cactus_plugin::transcribe_pcm(pcm, self.language.as_deref(), CACTUS_THREADS)
            .map_err(|error| VoiceError::Helper(format!("cactus: {error}")))?;
        self.loaded = true;
        Ok(text)
    }

    fn unload(&mut self) {
        self.loaded = false;
    }

    fn warm(&mut self) -> Result<()> {
        let _ = &self.weights;
        self.loaded = cactus_plugin::whistle_ready();
        Ok(())
    }

    fn transcribe_partial(&mut self, pcm: &[f32]) -> Option<Result<String>> {
        Some(self.transcribe(pcm))
    }
}

pub(crate) const CACTUS_DISABLED: &str = "the cactus models are switched off; run `vikram voice config set cactus_enabled true` to use them";

pub(crate) fn cactus_guard(config: &VoiceConfig) -> Result<()> {
    if config.cactus_enabled {
        Ok(())
    } else {
        Err(VoiceError::EngineUnavailable(CACTUS_DISABLED.to_owned()))
    }
}

pub(crate) fn cactus_weights(_config: &VoiceConfig) -> Result<PathBuf> {
    cactus_plugin::whistle_weights_path().map_err(VoiceError::ModelMissing)
}

#[cfg(test)]
pub(crate) fn cactus_weights_in(
    dirs: &[PathBuf],
    override_file: Option<&std::path::Path>,
) -> Result<PathBuf> {
    if let Some(ov) = override_file {
        if ov.is_file() {
            return Ok(ov.to_path_buf());
        }
        return Err(VoiceError::ModelMissing(format!(
            "{} not found",
            ov.display()
        )));
    }
    for dir in dirs {
        let p = dir.join("whistle.cact");
        if p.is_file() {
            return Ok(p);
        }
    }
    Err(VoiceError::ModelMissing(
        "whistle.cact not found; run `cactus download whistle` or `vikram voice model pull whistle`".to_owned(),
    ))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CactusModelFile {
    pub slug: &'static str,
    pub path: PathBuf,
    pub already_present: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CactusPull {
    pub engine_library: PathBuf,
    pub engine_already_present: bool,
    pub models: Vec<CactusModelFile>,
}

pub fn pull_cactus(slug: &str, _progress: impl FnMut(u64, u64)) -> Result<CactusPull> {
    let st = cactus_plugin::plugin_status()
        .map_err(|err| VoiceError::EngineUnavailable(format!("cactus plugin: {err}")))?;
    let engine_path = st
        .get("engine")
        .and_then(|e| e.get("path"))
        .and_then(|p| p.as_str())
        .map(PathBuf::from)
        .ok_or_else(|| VoiceError::EngineUnavailable("cactus engine not ready in plugin".into()))?;
    let mut models = Vec::new();
    let targets: Vec<ModelKind> = if slug.trim().eq_ignore_ascii_case("all") {
        ModelKind::ALL.to_vec()
    } else if let Some(k) = ModelKind::ALL
        .iter()
        .copied()
        .find(|k| k.slug() == slug.trim().to_ascii_lowercase())
    {
        vec![k]
    } else {
        return Err(VoiceError::Config(format!(
            "unknown cactus model {slug:?}; valid: whistle, mirage, needle3, all"
        )));
    };
    for kind in targets {
        let m = &st["models"][kind.slug()];
        if m["ready"].as_bool() == Some(true)
            && let Some(p) = m["path"].as_str()
        {
            models.push(CactusModelFile {
                slug: kind.slug(),
                path: PathBuf::from(p),
                already_present: true,
            });
        } else {
            return Err(VoiceError::ModelMissing(
                m["reason"]
                    .as_str()
                    .unwrap_or("model not ready in cactus plugin")
                    .to_owned(),
            ));
        }
    }
    Ok(CactusPull {
        engine_library: engine_path,
        engine_already_present: true,
        models,
    })
}

pub fn cactus_whistle_ready(_config: &VoiceConfig) -> bool {
    cactus_plugin::whistle_ready()
}

pub fn cactus_status_lines(_config: &VoiceConfig) -> Vec<String> {
    let Ok(st) = cactus_plugin::plugin_status() else {
        return vec![
            "cactus plugin: missing (~/.vikram/plugins/cactus/vikram-cactus-plugin)".into(),
        ];
    };
    let mut lines = Vec::with_capacity(4);
    if st["engine"]["ready"].as_bool() == Some(true) {
        lines.push(format!(
            "cactus engine: ready {}",
            st["engine"]["path"].as_str().unwrap_or("")
        ));
    } else {
        lines.push(format!(
            "cactus engine: missing ({})",
            st["engine"]["reason"].as_str().unwrap_or("missing")
        ));
    }
    for kind in ModelKind::ALL {
        let slug = kind.slug();
        let m = &st["models"][slug];
        if m["ready"].as_bool() == Some(true) {
            let size = m["bytes"].as_u64().unwrap_or(0);
            lines.push(format!(
                "cactus {slug}: ready {} ({:.1} MB)",
                m["path"].as_str().unwrap_or(""),
                size as f64 / 1_000_000.0
            ));
        } else {
            lines.push(format!(
                "cactus {slug}: missing ({})",
                m["reason"].as_str().unwrap_or("missing")
            ));
        }
    }
    lines
}

pub struct EngineSet {
    choice: AsrEngineChoice,
    resident: Option<Box<dyn SpeechEngine>>,
    reason: Option<String>,
}

impl EngineSet {
    pub fn new(choice: AsrEngineChoice) -> Self {
        Self {
            choice,
            resident: None,
            reason: None,
        }
    }

    pub fn choice(&self) -> AsrEngineChoice {
        self.choice
    }

    pub fn active(&self) -> Option<&dyn SpeechEngine> {
        self.resident.as_deref()
    }

    pub fn active_mut(&mut self) -> Option<&mut (dyn SpeechEngine + 'static)> {
        self.resident.as_deref_mut()
    }

    pub fn unavailable(&self) -> Option<&str> {
        self.reason.as_deref()
    }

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
        set.select(AsrEngineChoice::Cactus, None);
        assert_eq!(live.load(Ordering::SeqCst), 0);
        assert_eq!(unloads.load(Ordering::SeqCst), 1);
        let reason = set
            .unavailable()
            .expect("cactus says why it is not resident");
        assert!(reason.contains("cactus"), "{reason}");
    }

    #[test]
    fn a_switched_off_cactus_is_refused_before_any_archive_is_looked_for() {
        let off = VoiceConfig {
            cactus_enabled: false,
            ..Default::default()
        };
        let err = cactus_guard(&off).expect_err("a switched-off cactus may not run");
        assert!(matches!(err, VoiceError::EngineUnavailable(_)), "{err}");
        let on = VoiceConfig {
            cactus_enabled: true,
            ..Default::default()
        };
        cactus_guard(&on).expect("switching it on opens the gate");
    }
}
