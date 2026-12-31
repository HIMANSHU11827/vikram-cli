//! TinyASR: the built-in local speech-to-text engine.
//!
//! Models come from the pinned `TelegramMessenger/TinyASR` Hugging Face revision as gzipped
//! archives; downloads are verified against the pinned byte count and SHA-256 and stored
//! decompressed under `<models>/tinyasr/`. Missing models download automatically on first use
//! (or warm-up); `vikram voice model pull tinyasr` remains for pre-downloading.

use crate::engines::SpeechEngine;
use crate::{AsrEngineChoice, Result, StageStatus, VoiceConfig, VoiceError, models_dir};
use flate2::read::GzDecoder;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const TINYASR_HF_REV: &str = "0b8ad96c026b90e3d47e20fa2b3d7b0c87a68239";
pub const TINYASR_HF_BASE: &str = "https://huggingface.co/TelegramMessenger/TinyASR";
pub const TINYASR_PULL_SLUGS: &str =
    "tinyasr, tinyasr-all, tinyasr-en, tinyasr-hi, tinyasr-vad, tinyasr-lid, tinyasr-par";

/// One model file needed by TinyASR. `slug` is the short file identifier used in status and
/// installed-file listings; `file_name` is what sits under `<models>/tinyasr/`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TinyAsrFileInfo {
    pub slug: &'static str,
    pub file_name: &'static str,
    pub remote_name: &'static str,
    pub gz_bytes: u64,
    pub sha256: &'static str,
    pub languages: &'static str,
}

pub const TINYASR_FILES: [TinyAsrFileInfo; 5] = [
    TinyAsrFileInfo {
        slug: "en",
        file_name: "en-ru-uk.tzf",
        remote_name: "en-ru-uk.tzf.gz",
        gz_bytes: 33_400_935,
        sha256: "5215d4e6c90b9c119f1267862d83833ba5b6ea9c28c5df4ebefe4265e26f2f53",
        languages: "en, ru, uk",
    },
    TinyAsrFileInfo {
        slug: "hi",
        file_name: "hi-mr-ur.tzf",
        remote_name: "hi-mr-ur.tzf.gz",
        gz_bytes: 31_845_582,
        sha256: "e3e961db0dfb0fc7508b70015280a1e7aae97d5a458840ca08b7d475e59a94ed",
        languages: "hi, mr, ur",
    },
    TinyAsrFileInfo {
        slug: "vad",
        file_name: "silero_vad.onnx",
        remote_name: "silero_vad.onnx.gz",
        gz_bytes: 1_936_861,
        sha256: "4f4fd094f7d05a852d037c5c190c91fd2c0b87047f4f788da63ad7322e7fbc13",
        languages: "",
    },
    TinyAsrFileInfo {
        slug: "lid",
        file_name: "tinylid.bin",
        remote_name: "tinylid.bin.gz",
        gz_bytes: 3_877_996,
        sha256: "40237963d6012b31ac8a62a3efe887f0a1a1a07ed6dd99bf0b3e48b739029876",
        languages: "",
    },
    TinyAsrFileInfo {
        slug: "par",
        file_name: "tinypar.tpar",
        remote_name: "tinypar.tpar.gz",
        gz_bytes: 714_826,
        sha256: "cc84c450dd4e4fd84932e09f1e4154cced22ce2026a2e949d26ceeca072a4d50",
        languages: "",
    },
];

const EN_FILE: &TinyAsrFileInfo = &TINYASR_FILES[0];
const HI_FILE: &TinyAsrFileInfo = &TINYASR_FILES[1];
const VAD_FILE: &TinyAsrFileInfo = &TINYASR_FILES[2];
const LID_FILE: &TinyAsrFileInfo = &TINYASR_FILES[3];
const PAR_FILE: &TinyAsrFileInfo = &TINYASR_FILES[4];

const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(900);
const PROGRESS_STEP_BYTES: u64 = 512 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Pack {
    En,
    Hi,
}

impl Pack {
    fn file(self) -> &'static TinyAsrFileInfo {
        match self {
            Self::En => EN_FILE,
            Self::Hi => HI_FILE,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum LanguageMode {
    Auto,
    Fixed { pack: Pack, lang: &'static str },
}

/// Where TinyASR's model files live: `<models_dir>/tinyasr`.
pub fn tinyasr_dir(config: &VoiceConfig) -> PathBuf {
    config
        .models_dir
        .clone()
        .unwrap_or_else(models_dir)
        .join("tinyasr")
}

fn valid_installed(path: &Path) -> bool {
    fs::metadata(path)
        .map(|meta| meta.is_file() && meta.len() > 0)
        .unwrap_or(false)
}

fn installed_specs(dir: &Path) -> Vec<(&'static TinyAsrFileInfo, PathBuf, u64)> {
    TINYASR_FILES
        .iter()
        .filter_map(|spec| {
            let path = dir.join(spec.file_name);
            let meta = fs::metadata(&path).ok()?;
            (meta.is_file() && meta.len() > 0).then_some((spec, path, meta.len()))
        })
        .collect()
}

fn missing_at(dir: &Path) -> Vec<&'static str> {
    TINYASR_FILES
        .iter()
        .filter(|spec| !valid_installed(&dir.join(spec.file_name)))
        .map(|spec| spec.file_name)
        .collect()
}

/// The installed TinyASR files as `(slug, path, bytes)`; missing or empty files are omitted.
pub fn tinyasr_installed(config: &VoiceConfig) -> Vec<(&'static str, PathBuf, u64)> {
    let dir = tinyasr_dir(config);
    installed_specs(&dir)
        .into_iter()
        .map(|(spec, path, bytes)| (spec.slug, path, bytes))
        .collect()
}

/// The local file names TinyASR still needs, in install order.
pub fn tinyasr_missing(config: &VoiceConfig) -> Vec<&'static str> {
    missing_at(&tinyasr_dir(config))
}

fn missing_message(dir: &Path, missing: &[&str]) -> String {
    format!(
        "tinyasr models missing under {}: {}; they download automatically on first use, or run `vikram voice model pull tinyasr` now",
        dir.display(),
        missing.join(", ")
    )
}

/// Configuration errors that block TinyASR before any download: an unsupported language override.
/// Missing model files are not an error here because the engine downloads them on first use.
pub(crate) fn config_error(config: &VoiceConfig) -> Option<String> {
    validate_language(config.asr_language.as_deref())
        .err()
        .map(|err| err.to_string())
}

/// Ensure all five TinyASR files are present under `<models>/tinyasr`, downloading any missing
/// ones on first use. A complete install returns silently; a failed download names the pull
/// command as the offline fallback.
pub fn ensure_tinyasr_models(config: &VoiceConfig) -> Result<PathBuf> {
    let dir = tinyasr_dir(config);
    let missing = missing_at(&dir);
    if missing.is_empty() {
        return Ok(dir);
    }
    let missing_bytes: u64 = TINYASR_FILES
        .iter()
        .filter(|spec| missing.contains(&spec.file_name))
        .map(|spec| spec.gz_bytes)
        .sum();
    eprintln!(
        "voice: downloading TinyASR voice models ({} files, one time, ~{:.0} MiB)...",
        missing.len(),
        missing_bytes as f64 / 1_048_576.0
    );
    let result = pull_tinyasr_into(&dir, "tinyasr", |label, done, total| {
        if done == total {
            eprintln!(
                "voice: tinyasr {label} ready ({:.1} MiB)",
                total as f64 / 1_048_576.0
            );
        }
    });
    match result {
        Ok(dir) => {
            eprintln!("voice: tinyasr ready at {}", dir.display());
            Ok(dir)
        }
        Err(err) => Err(VoiceError::ModelMissing(format!(
            "could not download tinyasr voice models: {err}; run `vikram voice model pull tinyasr` when online"
        ))),
    }
}

fn parse_language_override(raw: &str) -> Result<Option<(Pack, &'static str)>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let lowered = trimmed.to_ascii_lowercase();
    if lowered == "auto" || lowered == "detect" {
        return Ok(None);
    }
    let subtag = lowered.split(['-', '_']).next().unwrap_or(lowered.as_str());
    let choice = match subtag {
        "en" => (Pack::En, "en"),
        "ru" => (Pack::En, "ru"),
        "uk" => (Pack::En, "uk"),
        "hi" => (Pack::Hi, "hi"),
        "mr" => (Pack::Hi, "mr"),
        "ur" => (Pack::Hi, "ur"),
        _ => {
            return Err(VoiceError::Config(format!(
                "unsupported tinyasr asr_language `{}`; supported: en, hi, ru, uk, mr, ur, or auto",
                raw.trim()
            )));
        }
    };
    Ok(Some(choice))
}

fn language_mode(raw: Option<&str>) -> Result<LanguageMode> {
    match raw.map(str::trim).filter(|value| !value.is_empty()) {
        None => Ok(LanguageMode::Auto),
        Some(raw) => Ok(match parse_language_override(raw)? {
            None => LanguageMode::Auto,
            Some((pack, lang)) => LanguageMode::Fixed { pack, lang },
        }),
    }
}

pub(crate) fn validate_language(raw: Option<&str>) -> Result<()> {
    parse_language_override(raw.unwrap_or("")).map(|_| ())
}

/// `voice status` for the built-in engine: ready only when all five files are present and the
/// configured language override is valid.
pub fn probe_tinyasr(config: &VoiceConfig) -> StageStatus {
    if let Err(err) = validate_language(config.asr_language.as_deref()) {
        return StageStatus::Missing(err.to_string());
    }
    let dir = tinyasr_dir(config);
    let missing = missing_at(&dir);
    if !missing.is_empty() {
        return StageStatus::Missing(missing_message(&dir, &missing));
    }
    StageStatus::Ready(format!(
        "built-in tinyasr (en+hi packs, VAD, language ID, paragraphs) at {}",
        dir.display()
    ))
}

fn selected_files_for_slug(slug: &str) -> Result<Vec<&'static TinyAsrFileInfo>> {
    match slug.trim().to_ascii_lowercase().as_str() {
        "tinyasr" | "tinyasr-all" => Ok(TINYASR_FILES.iter().collect()),
        "tinyasr-en" => Ok(vec![EN_FILE]),
        "tinyasr-hi" => Ok(vec![HI_FILE]),
        "tinyasr-vad" => Ok(vec![VAD_FILE]),
        "tinyasr-lid" => Ok(vec![LID_FILE]),
        "tinyasr-par" => Ok(vec![PAR_FILE]),
        _ => Err(VoiceError::Config(format!(
            "unknown tinyasr model {slug:?}; valid: {TINYASR_PULL_SLUGS}"
        ))),
    }
}

fn download_agent() -> ureq::Agent {
    let config = ureq::Agent::config_builder()
        .timeout_global(Some(DOWNLOAD_TIMEOUT))
        .http_status_as_error(false)
        .build();
    config.into()
}

#[cfg(test)]
fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn sha256_file(path: &Path) -> Result<String> {
    let mut file = File::open(path)
        .map_err(|err| VoiceError::Helper(format!("tinyasr: open {}: {err}", path.display())))?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer).map_err(|err| {
            VoiceError::Helper(format!("tinyasr: read {}: {err}", path.display()))
        })?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    let digest = hasher.finalize();
    let mut out = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    Ok(out)
}

fn verify_gz(path: &Path, expected_bytes: u64, expected_sha256: &str) -> Result<()> {
    let actual_bytes = fs::metadata(path)
        .map_err(|err| VoiceError::Helper(format!("tinyasr: stat {}: {err}", path.display())))?
        .len();
    if actual_bytes != expected_bytes {
        return Err(VoiceError::Helper(format!(
            "tinyasr: {} is {actual_bytes} bytes; expected {expected_bytes}",
            path.display()
        )));
    }
    let actual_sha256 = sha256_file(path)?;
    if !actual_sha256.eq_ignore_ascii_case(expected_sha256) {
        return Err(VoiceError::Helper(format!(
            "tinyasr: {} sha256 mismatch; expected {expected_sha256}, got {actual_sha256}",
            path.display()
        )));
    }
    Ok(())
}

fn decompress_and_store(gz_path: &Path, dest: &Path) -> Result<()> {
    let parent = dest.parent().ok_or_else(|| {
        VoiceError::Helper(format!("tinyasr: {} has no parent dir", dest.display()))
    })?;
    fs::create_dir_all(parent).map_err(|err| {
        VoiceError::Helper(format!("tinyasr: create {}: {err}", parent.display()))
    })?;
    let file_name = dest
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("model");
    let tmp = dest.with_file_name(format!(".{file_name}.tmp"));
    let result = (|| -> Result<u64> {
        let gz = File::open(gz_path).map_err(|err| {
            VoiceError::Helper(format!("tinyasr: open {}: {err}", gz_path.display()))
        })?;
        let mut decoder = GzDecoder::new(gz);
        let mut out = File::create(&tmp).map_err(|err| {
            VoiceError::Helper(format!("tinyasr: create {}: {err}", tmp.display()))
        })?;
        let bytes = io::copy(&mut decoder, &mut out).map_err(|err| {
            VoiceError::Helper(format!("tinyasr: gunzip {}: {err}", gz_path.display()))
        })?;
        out.sync_all()
            .map_err(|err| VoiceError::Helper(format!("tinyasr: sync {}: {err}", tmp.display())))?;
        Ok(bytes)
    })();
    match result {
        Ok(bytes) if bytes > 0 => {}
        Ok(_) => {
            let _ = fs::remove_file(&tmp);
            return Err(VoiceError::Helper(format!(
                "tinyasr: {} decompressed to an empty file",
                gz_path.display()
            )));
        }
        Err(err) => {
            let _ = fs::remove_file(&tmp);
            return Err(err);
        }
    }
    if let Err(err) = fs::rename(&tmp, dest) {
        let _ = fs::remove_file(&tmp);
        return Err(VoiceError::Helper(format!(
            "tinyasr: install {}: {err}",
            dest.display()
        )));
    }
    Ok(())
}

fn download_stream(
    agent: &ureq::Agent,
    spec: &TinyAsrFileInfo,
    gz_tmp: &Path,
    progress: &mut impl FnMut(&'static str, u64, u64),
) -> Result<()> {
    let url = format!(
        "{TINYASR_HF_BASE}/resolve/{TINYASR_HF_REV}/models/{}",
        spec.remote_name
    );
    let mut response = agent.get(&url).call().map_err(|err| {
        VoiceError::Helper(format!("tinyasr: download {}: {err}", spec.file_name))
    })?;
    let status = response.status();
    if !status.is_success() {
        return Err(VoiceError::Helper(format!(
            "tinyasr: download {}: HTTP {}",
            spec.file_name,
            status.as_u16()
        )));
    }
    let mut reader = response.body_mut().as_reader();
    let mut file = File::create(gz_tmp).map_err(|err| {
        VoiceError::Helper(format!("tinyasr: create {}: {err}", gz_tmp.display()))
    })?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    let mut done = 0u64;
    let mut last_reported = 0u64;
    let total = spec.gz_bytes;
    progress(spec.file_name, 0, total);
    let write_result = (|| -> Result<()> {
        loop {
            let read = reader.read(&mut buffer).map_err(|err| {
                VoiceError::Helper(format!("tinyasr: download {}: {err}", spec.file_name))
            })?;
            if read == 0 {
                break;
            }
            done += read as u64;
            if done > total {
                return Err(VoiceError::Helper(format!(
                    "tinyasr: download {} is larger than the pinned {total} bytes",
                    spec.file_name
                )));
            }
            hasher.update(&buffer[..read]);
            file.write_all(&buffer[..read]).map_err(|err| {
                VoiceError::Helper(format!("tinyasr: write {}: {err}", gz_tmp.display()))
            })?;
            if done == total || done - last_reported >= PROGRESS_STEP_BYTES {
                last_reported = done;
                progress(spec.file_name, done, total);
            }
        }
        file.sync_all().map_err(|err| {
            VoiceError::Helper(format!("tinyasr: sync {}: {err}", gz_tmp.display()))
        })?;
        Ok(())
    })();
    if let Err(err) = write_result {
        let _ = fs::remove_file(gz_tmp);
        return Err(err);
    }
    if done != total {
        let _ = fs::remove_file(gz_tmp);
        return Err(VoiceError::Helper(format!(
            "tinyasr: download {} is {done} bytes; expected {total}",
            spec.file_name
        )));
    }
    let actual_sha256 = {
        let mut out = String::with_capacity(64);
        for byte in hasher.finalize() {
            use std::fmt::Write as _;
            let _ = write!(out, "{byte:02x}");
        }
        out
    };
    if !actual_sha256.eq_ignore_ascii_case(spec.sha256) {
        let _ = fs::remove_file(gz_tmp);
        return Err(VoiceError::Helper(format!(
            "tinyasr: download {} sha256 mismatch; expected {}, got {actual_sha256}",
            spec.file_name, spec.sha256
        )));
    }
    // `progress(total, total)` was already emitted inside the loop when `done == total`.
    Ok(())
}

fn download_and_install(
    agent: &ureq::Agent,
    spec: &TinyAsrFileInfo,
    dir: &Path,
    progress: &mut impl FnMut(&'static str, u64, u64),
) -> Result<()> {
    let dest = dir.join(spec.file_name);
    let gz_tmp = dir.join(format!(".{}.gz.download", spec.file_name));
    let _ = fs::remove_file(&gz_tmp);
    let download_result = download_stream(agent, spec, &gz_tmp, progress);
    if let Err(err) = download_result {
        let _ = fs::remove_file(&gz_tmp);
        return Err(err);
    }
    if let Err(err) = verify_gz(&gz_tmp, spec.gz_bytes, spec.sha256) {
        let _ = fs::remove_file(&gz_tmp);
        return Err(err);
    }
    let install_result = decompress_and_store(&gz_tmp, &dest);
    let _ = fs::remove_file(&gz_tmp);
    install_result
}

/// Download the requested TinyASR model subset into `dir` and return that directory. Files
/// already present and non-empty are kept. Progress is `(label, done, total)` in bytes of the
/// compressed download.
fn pull_tinyasr_into(
    dir: &Path,
    slug: &str,
    mut progress: impl FnMut(&'static str, u64, u64),
) -> Result<PathBuf> {
    let files = selected_files_for_slug(slug)?;
    fs::create_dir_all(dir)
        .map_err(|err| VoiceError::Helper(format!("tinyasr: create {}: {err}", dir.display())))?;
    let agent = download_agent();
    for spec in files {
        let dest = dir.join(spec.file_name);
        if valid_installed(&dest) {
            progress(spec.file_name, spec.gz_bytes, spec.gz_bytes);
            continue;
        }
        download_and_install(&agent, spec, dir, &mut progress)?;
    }
    Ok(dir.to_path_buf())
}

/// Download the requested TinyASR model subset into `<models>/tinyasr/` and return that
/// directory. Files already present and non-empty are kept. Progress is `(label, done, total)`
/// in bytes of the compressed download.
pub fn pull_tinyasr_models(
    slug: &str,
    progress: impl FnMut(&'static str, u64, u64),
) -> Result<PathBuf> {
    let _ = selected_files_for_slug(slug)?;
    let config = VoiceConfig::load()?;
    let dir = tinyasr_dir(&config);
    pull_tinyasr_into(&dir, slug, progress)
}

struct Loaded {
    lid: Option<tinyasr::lid::Model>,
    packs: HashMap<Pack, tinyasr::Models>,
}

/// TinyASR behind [`SpeechEngine`]: model files are read lazily on the first transcription or
/// warm-up, and both language packs stay cached once loaded for fast language switching.
pub struct TinyAsrSpeechEngine {
    dir: PathBuf,
    language: LanguageMode,
    phrases: Vec<String>,
    threads: usize,
    loaded: Option<Loaded>,
}

impl TinyAsrSpeechEngine {
    pub fn from_config(config: &VoiceConfig) -> Result<Self> {
        Self::from_config_with(config, ensure_tinyasr_models)
    }

    fn from_config_with(
        config: &VoiceConfig,
        install: impl FnOnce(&VoiceConfig) -> Result<PathBuf>,
    ) -> Result<Self> {
        let language = language_mode(config.asr_language.as_deref())?;
        let dir = tinyasr_dir(config);
        let dir = if missing_at(&dir).is_empty() {
            dir
        } else {
            install(config)?
        };
        let phrases = config
            .asr_keywords
            .split(['\n', ','])
            .map(str::trim)
            .filter(|phrase| !phrase.is_empty())
            .map(str::to_owned)
            .collect();
        let threads = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1)
            .clamp(1, 4);
        Ok(Self {
            dir,
            language,
            phrases,
            threads,
            loaded: None,
        })
    }

    fn ensure_loaded(&mut self) -> Result<()> {
        if self.loaded.is_some() {
            return Ok(());
        }
        let vad_path = self.dir.join(VAD_FILE.file_name);
        let lid_path = self.dir.join(LID_FILE.file_name);
        for spec in TINYASR_FILES {
            let path = self.dir.join(spec.file_name);
            if !valid_installed(&path) {
                return Err(VoiceError::ModelMissing(format!(
                    "tinyasr model {} is missing from {}; run `vikram voice model pull tinyasr`",
                    spec.file_name,
                    self.dir.display()
                )));
            }
        }
        let vad_bytes = fs::read(&vad_path).map_err(|err| {
            VoiceError::Helper(format!("tinyasr: read {}: {err}", vad_path.display()))
        })?;
        let lid = if self.language == LanguageMode::Auto {
            let mut lid = tinyasr::lid::Model::from_file(&lid_path)
                .map_err(|err| VoiceError::Helper(format!("tinyasr: language ID load: {err}")))?;
            lid.set_vad(&vad_bytes)
                .map_err(|err| VoiceError::Helper(format!("tinyasr: language ID VAD: {err}")))?;
            lid.set_threads(self.threads);
            Some(lid)
        } else {
            None
        };
        self.loaded = Some(Loaded {
            lid,
            packs: HashMap::new(),
        });
        Ok(())
    }

    fn ensure_pack(&mut self, pack: Pack) -> Result<()> {
        self.ensure_loaded()?;
        if self
            .loaded
            .as_ref()
            .is_some_and(|loaded| loaded.packs.contains_key(&pack))
        {
            return Ok(());
        }
        let asr_path = self.dir.join(pack.file().file_name);
        let vad_path = self.dir.join(VAD_FILE.file_name);
        let par_path = self.dir.join(PAR_FILE.file_name);
        for path in [&asr_path, &vad_path, &par_path] {
            if !valid_installed(path) {
                return Err(VoiceError::ModelMissing(format!(
                    "tinyasr model {} is missing from {}; run `vikram voice model pull tinyasr`",
                    path.display(),
                    self.dir.display()
                )));
            }
        }
        let mut models = tinyasr::Models::load_file(&asr_path, &vad_path)
            .map_err(|err| VoiceError::Helper(format!("tinyasr: model load: {err}")))?;
        models.set_threads(self.threads);
        models
            .set_para_file(Some(&par_path))
            .map_err(|err| VoiceError::Helper(format!("tinyasr: paragraph model load: {err}")))?;
        let loaded = self.loaded.as_mut().expect("loaded state initialized");
        loaded.packs.insert(pack, models);
        Ok(())
    }

    fn choose_language(&mut self, pcm: &[f32]) -> Result<(Pack, &'static str)> {
        if let LanguageMode::Fixed { pack, lang } = self.language {
            return Ok((pack, lang));
        }
        let loaded = self.loaded.as_ref().expect("loaded state initialized");
        let lid = loaded
            .lid
            .as_ref()
            .ok_or_else(|| VoiceError::Helper("tinyasr: language ID model is not loaded".into()))?;
        match lid.detect(pcm, &["en", "hi"]) {
            Some((lang, _score)) => {
                let lowered = lang.trim().to_ascii_lowercase();
                let subtag = lowered.split(['-', '_']).next().unwrap_or(lowered.as_str());
                match subtag {
                    "en" => Ok((Pack::En, "en")),
                    "hi" => Ok((Pack::Hi, "hi")),
                    "ru" => Ok((Pack::En, "ru")),
                    "uk" => Ok((Pack::En, "uk")),
                    _ => Err(VoiceError::Helper(format!(
                        "tinyasr: language ID returned unsupported language {lang:?}; supported: en, hi"
                    ))),
                }
            }
            None => Err(VoiceError::Helper(
                "tinyasr: language detection failed on this audio; set asr_language to en or hi"
                    .into(),
            )),
        }
    }

    fn transcribe_impl(&mut self, pcm: &[f32]) -> Result<String> {
        if pcm.is_empty() {
            return Ok(String::new());
        }
        self.ensure_loaded()?;
        let (pack, lang) = self.choose_language(pcm)?;
        self.ensure_pack(pack)?;
        let loaded = self.loaded.as_ref().expect("loaded state initialized");
        let models = loaded.packs.get(&pack).expect("pack loaded");
        let mut transcription = tinyasr::Transcription::new(models, lang, tinyasr::DEFAULT_BEAM)
            .map_err(|err| VoiceError::Helper(format!("tinyasr: {err}")))?;
        if !self.phrases.is_empty() {
            let phrases: Vec<&str> = self.phrases.iter().map(String::as_str).collect();
            transcription.set_context_phrases(&phrases, tinyasr::DEFAULT_CONTEXT_SCORE);
        }
        transcription.push(pcm);
        transcription.finish();
        let mut words = Vec::new();
        for piece in transcription {
            words.extend(piece);
        }
        Ok(join_words(&words))
    }

    /// Transcribe 16 kHz mono PCM; an empty slice succeeds with an empty string without loading
    /// any model.
    pub fn transcribe(&mut self, pcm: &[f32]) -> Result<String> {
        self.transcribe_impl(pcm)
    }
}

fn join_words(words: &[tinyasr::Word]) -> String {
    let mut out = String::new();
    for (index, word) in words.iter().enumerate() {
        if index > 0 && !word.join {
            out.push(' ');
        }
        out.push_str(&word.text);
    }
    out.trim().to_owned()
}

impl SpeechEngine for TinyAsrSpeechEngine {
    fn name(&self) -> &'static str {
        AsrEngineChoice::TinyAsr.as_str()
    }

    fn is_loaded(&self) -> bool {
        self.loaded.is_some()
    }

    fn transcribe(&mut self, pcm: &[f32]) -> Result<String> {
        TinyAsrSpeechEngine::transcribe(self, pcm)
    }

    fn unload(&mut self) {
        self.loaded = None;
    }

    fn warm(&mut self) -> Result<()> {
        self.ensure_loaded()?;
        match self.language {
            LanguageMode::Auto => {
                self.ensure_pack(Pack::En)?;
                self.ensure_pack(Pack::Hi)?;
            }
            LanguageMode::Fixed { pack, .. } => self.ensure_pack(pack)?,
        }
        Ok(())
    }

    fn transcribe_partial(&mut self, pcm: &[f32]) -> Option<Result<String>> {
        Some(self.transcribe(pcm))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::Compression;
    use flate2::write::GzEncoder;

    fn config_in(dir: &Path) -> VoiceConfig {
        VoiceConfig {
            models_dir: Some(dir.to_path_buf()),
            asr_engine: AsrEngineChoice::TinyAsr,
            ..Default::default()
        }
    }

    fn touch_all(dir: &Path) {
        let tiny = dir.join("tinyasr");
        fs::create_dir_all(&tiny).unwrap();
        for spec in TINYASR_FILES {
            fs::write(tiny.join(spec.file_name), b"x").unwrap();
        }
    }

    #[test]
    fn tinyasr_dir_is_under_models_dir() {
        let dir = tempfile::tempdir().unwrap();
        let config = config_in(dir.path());
        assert_eq!(tinyasr_dir(&config), dir.path().join("tinyasr"));
    }

    #[test]
    fn the_file_table_has_all_five_verified_specs() {
        assert_eq!(TINYASR_FILES.len(), 5);
        assert_eq!(
            TINYASR_FILES.iter().map(|f| f.slug).collect::<Vec<_>>(),
            vec!["en", "hi", "vad", "lid", "par"]
        );
        for spec in TINYASR_FILES {
            assert_eq!(spec.sha256.len(), 64, "{}", spec.slug);
            assert!(spec.gz_bytes > 0, "{}", spec.slug);
            assert!(
                spec.file_name.ends_with(".tzf")
                    || spec.file_name.ends_with(".onnx")
                    || spec.file_name.ends_with(".bin")
                    || spec.file_name.ends_with(".tpar")
            );
        }
    }

    #[test]
    fn language_override_parses_supported_codes_and_rejects_unknown() {
        assert_eq!(language_mode(None).unwrap(), LanguageMode::Auto);
        assert_eq!(language_mode(Some("")).unwrap(), LanguageMode::Auto);
        assert_eq!(language_mode(Some(" auto ")).unwrap(), LanguageMode::Auto);
        assert_eq!(language_mode(Some("DETECT")).unwrap(), LanguageMode::Auto);
        assert_eq!(
            language_mode(Some("en-US")).unwrap(),
            LanguageMode::Fixed {
                pack: Pack::En,
                lang: "en"
            }
        );
        assert_eq!(
            language_mode(Some("ru_RU")).unwrap(),
            LanguageMode::Fixed {
                pack: Pack::En,
                lang: "ru"
            }
        );
        assert_eq!(
            language_mode(Some("UK")).unwrap(),
            LanguageMode::Fixed {
                pack: Pack::En,
                lang: "uk"
            }
        );
        assert_eq!(
            language_mode(Some("hi_IN")).unwrap(),
            LanguageMode::Fixed {
                pack: Pack::Hi,
                lang: "hi"
            }
        );
        assert_eq!(
            language_mode(Some("mr")).unwrap(),
            LanguageMode::Fixed {
                pack: Pack::Hi,
                lang: "mr"
            }
        );
        assert_eq!(
            language_mode(Some("ur")).unwrap(),
            LanguageMode::Fixed {
                pack: Pack::Hi,
                lang: "ur"
            }
        );
        let err = language_mode(Some("de-DE")).unwrap_err().to_string();
        assert!(err.contains("de-DE"), "{err}");
        assert!(err.contains("en, hi, ru, uk, mr, ur"), "{err}");
    }

    #[test]
    fn pull_slugs_select_the_expected_files() {
        let all: Vec<&str> = selected_files_for_slug("tinyasr")
            .unwrap()
            .iter()
            .map(|f| f.slug)
            .collect();
        assert_eq!(all, vec!["en", "hi", "vad", "lid", "par"]);
        assert_eq!(selected_files_for_slug(" TINYASR-ALL ").unwrap().len(), 5);
        for (slug, expected) in [
            ("tinyasr-en", "en"),
            ("tinyasr-hi", "hi"),
            ("tinyasr-vad", "vad"),
            ("tinyasr-lid", "lid"),
            ("tinyasr-par", "par"),
        ] {
            let files = selected_files_for_slug(slug).unwrap();
            assert_eq!(files.len(), 1);
            assert_eq!(files[0].slug, expected);
        }
        let err = selected_files_for_slug("tinyasr-bogus")
            .unwrap_err()
            .to_string();
        assert!(err.contains("unknown tinyasr model"), "{err}");
        assert!(err.contains("tinyasr, tinyasr-all"), "{err}");
        assert!(err.contains("tinyasr-en"), "{err}");
    }

    #[test]
    fn probe_reports_missing_files_with_dir_names_and_hint() {
        let dir = tempfile::tempdir().unwrap();
        let config = config_in(dir.path());
        let StageStatus::Missing(reason) = probe_tinyasr(&config) else {
            panic!("missing files must not probe ready");
        };
        assert!(
            reason.contains(&dir.path().join("tinyasr").display().to_string()),
            "{reason}"
        );
        assert!(reason.contains("en-ru-uk.tzf"), "{reason}");
        assert!(reason.contains("tinypar.tpar"), "{reason}");
        assert!(
            reason.contains("vikram voice model pull tinyasr"),
            "{reason}"
        );
    }

    #[test]
    fn probe_reports_ready_with_all_five_files() {
        let dir = tempfile::tempdir().unwrap();
        touch_all(dir.path());
        let config = config_in(dir.path());
        let StageStatus::Ready(detail) = probe_tinyasr(&config) else {
            panic!("all files present must probe ready");
        };
        assert!(detail.contains("tinyasr"), "{detail}");
        assert!(detail.contains("en+hi packs"), "{detail}");
        assert!(detail.contains("VAD"), "{detail}");
        assert!(detail.contains("language ID"), "{detail}");
        assert!(detail.contains("paragraphs"), "{detail}");
        assert!(
            detail.contains(&dir.path().join("tinyasr").display().to_string()),
            "{detail}"
        );
    }

    #[test]
    fn probe_rejects_an_unsupported_language_override() {
        let dir = tempfile::tempdir().unwrap();
        touch_all(dir.path());
        let config = VoiceConfig {
            asr_language: Some("de".into()),
            ..config_in(dir.path())
        };
        let StageStatus::Missing(reason) = probe_tinyasr(&config) else {
            panic!("bad language must not probe ready");
        };
        assert!(
            reason.contains("unsupported tinyasr asr_language"),
            "{reason}"
        );
    }

    #[test]
    fn installed_and_missing_lists_reflect_the_directory() {
        let dir = tempfile::tempdir().unwrap();
        let config = config_in(dir.path());
        assert!(tinyasr_installed(&config).is_empty());
        assert_eq!(tinyasr_missing(&config).len(), 5);

        // An empty file does not count as installed.
        let tiny = dir.path().join("tinyasr");
        fs::create_dir_all(&tiny).unwrap();
        fs::write(tiny.join("en-ru-uk.tzf"), b"").unwrap();
        assert!(tinyasr_installed(&config).is_empty());
        assert!(tinyasr_missing(&config).contains(&"en-ru-uk.tzf"));

        touch_all(dir.path());
        let installed = tinyasr_installed(&config);
        assert_eq!(installed.len(), 5);
        assert!(tinyasr_missing(&config).is_empty());
        let en = installed
            .iter()
            .find(|(slug, _, _)| *slug == "en")
            .expect("the English pack is listed");
        assert_eq!(en.1, tiny.join("en-ru-uk.tzf"));
        assert_eq!(en.2, 1);
    }

    #[test]
    fn from_config_downloads_missing_models_once_before_constructing() {
        let dir = tempfile::tempdir().unwrap();
        let config = config_in(dir.path());
        let calls = std::cell::Cell::new(0u32);
        let engine = TinyAsrSpeechEngine::from_config_with(&config, |cfg| {
            calls.set(calls.get() + 1);
            touch_all(cfg.models_dir.as_deref().unwrap());
            Ok(tinyasr_dir(cfg))
        })
        .unwrap();
        assert_eq!(calls.get(), 1);
        assert_eq!(engine.dir, dir.path().join("tinyasr"));
        assert!(!engine.is_loaded());
    }

    #[test]
    fn from_config_surfaces_auto_download_failure_without_panicking() {
        let dir = tempfile::tempdir().unwrap();
        let config = config_in(dir.path());
        let err = TinyAsrSpeechEngine::from_config_with(&config, |_| {
            Err(VoiceError::ModelMissing(
                "could not download tinyasr voice models: offline; run `vikram voice model pull tinyasr` when online".into(),
            ))
        })
        .err()
        .expect("a failed download must return the model error");
        assert!(matches!(err, VoiceError::ModelMissing(_)), "{err}");
        let msg = err.to_string();
        assert!(msg.contains("offline"), "{msg}");
        assert!(msg.contains("vikram voice model pull tinyasr"), "{msg}");
    }

    #[test]
    fn from_config_does_not_call_the_installer_when_files_exist() {
        let dir = tempfile::tempdir().unwrap();
        touch_all(dir.path());
        let config = config_in(dir.path());
        let engine = TinyAsrSpeechEngine::from_config_with(&config, |_| {
            panic!("installer must not be called when all files exist")
        })
        .unwrap();
        assert_eq!(engine.dir, dir.path().join("tinyasr"));
    }

    #[test]
    fn ensure_tinyasr_models_is_silent_and_offline_when_files_exist() {
        let dir = tempfile::tempdir().unwrap();
        touch_all(dir.path());
        let config = config_in(dir.path());
        assert_eq!(
            ensure_tinyasr_models(&config).unwrap(),
            dir.path().join("tinyasr")
        );
    }

    #[test]
    fn from_config_parses_hotwords_and_threads_without_loading_models() {
        let dir = tempfile::tempdir().unwrap();
        touch_all(dir.path());
        let config = VoiceConfig {
            asr_keywords: "Vikram,\n OpenCode , , Hindi ".into(),
            ..config_in(dir.path())
        };
        let engine = TinyAsrSpeechEngine::from_config(&config).unwrap();
        assert_eq!(engine.phrases, vec!["Vikram", "OpenCode", "Hindi"]);
        assert!((1..=4).contains(&engine.threads));
        assert!(!engine.is_loaded());
        assert_eq!(engine.name(), "tinyasr");
    }

    #[test]
    fn word_joining_respects_join_flags_and_trims() {
        let word = |text: &str, join: bool| tinyasr::Word {
            text: text.into(),
            start: 0.0,
            end: 0.1,
            join,
        };
        let words = vec![word(" hello", false), word("world", false), word("!", true)];
        assert_eq!(join_words(&words), "hello world!");
        assert_eq!(join_words(&[word("  hi ", false)]), "hi");
        assert_eq!(join_words(&[]), "");
        let newline = vec![word("one", false), word("\n", true), word("two", false)];
        assert_eq!(join_words(&newline), "one\n two");
    }

    #[test]
    fn gzip_verification_and_decompression_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let payload = b"tinyasr model fixture bytes";
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(payload).unwrap();
        let gz_bytes = encoder.finish().unwrap();
        let expected_sha = sha256_hex(&gz_bytes);
        let gz_path = dir.path().join("fixture.gz");
        fs::write(&gz_path, &gz_bytes).unwrap();

        verify_gz(&gz_path, gz_bytes.len() as u64, &expected_sha).unwrap();
        let wrong_size = verify_gz(&gz_path, gz_bytes.len() as u64 + 1, &expected_sha).unwrap_err();
        assert!(wrong_size.to_string().contains("expected"), "{wrong_size}");
        let wrong_hash = verify_gz(&gz_path, gz_bytes.len() as u64, &"0".repeat(64)).unwrap_err();
        assert!(
            wrong_hash.to_string().contains("sha256 mismatch"),
            "{wrong_hash}"
        );

        let dest = dir.path().join("out").join("model.tzf");
        decompress_and_store(&gz_path, &dest).unwrap();
        assert_eq!(fs::read(&dest).unwrap(), payload);
        let leftovers: Vec<_> = fs::read_dir(dest.parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(leftovers, vec![std::ffi::OsString::from("model.tzf")]);
    }

    #[test]
    fn a_corrupt_gzip_fails_and_leaves_no_destination_or_temp() {
        let dir = tempfile::tempdir().unwrap();
        let gz_path = dir.path().join("corrupt.gz");
        fs::write(&gz_path, b"not gzip").unwrap();
        let dest = dir.path().join("model.tzf");
        assert!(decompress_and_store(&gz_path, &dest).is_err());
        assert!(!dest.exists());
        assert!(!dir.path().join(".model.tzf.tmp").exists());
    }

    #[test]
    fn empty_pcm_returns_empty_without_loading() {
        let dir = tempfile::tempdir().unwrap();
        touch_all(dir.path());
        let mut engine = TinyAsrSpeechEngine::from_config(&config_in(dir.path())).unwrap();
        assert_eq!(engine.transcribe(&[]).unwrap(), "");
        assert_eq!(engine.transcribe_partial(&[]).unwrap().unwrap(), "");
        assert!(!engine.is_loaded());
    }
}
