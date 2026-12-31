//! Speaker identity: answer only the owner's voice.
//!
//! Ported from OpenUltron's `voice_id.py`: WeSpeaker ResNet34 (VoxCeleb, CC BY 4.0) run on
//! 80-band Kaldi-style log-mel filterbanks, a voiceprint stored as the normalised average of a
//! few enrolment clips, and cosine similarity against that print with a 0.30 threshold.
//! Clips shorter than 0.8 s of actual speech are not judged (a short "yes" in a mostly-silent
//! clip is mostly silence); while the model or the voiceprint is unavailable everyone is let
//! through, matching the reference, and the status says exactly what is missing.
//!
//! Inference is pure Rust through `tract-onnx`: no system ONNX Runtime library to install, and
//! the same process can run on any platform the rest of the voice stack builds on.

use std::f64::consts::PI;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{Result, StageStatus, VoiceConfig, VoiceError};

/// Published WeSpeaker ResNet34 ONNX model (same URL and checksum as OpenUltron).
pub const MODEL_URL: &str = "https://huggingface.co/Wespeaker/wespeaker-voxceleb-resnet34-LM/resolve/main/voxceleb_resnet34_LM.onnx";
/// SHA-256 of the pinned model file.
pub const MODEL_SHA256: &str = "7bb2f06e9df17cdf1ef14ee8a15ab08ed28e8d0ef5054ee135741560df2ec068";
/// Default cosine threshold from the reference (owner ~0.36-0.54, other voices ~0.1).
pub const DEFAULT_THRESHOLD: f32 = 0.30;
/// Clips with less actual speech than this are not judged.
pub const MIN_SPEECH_SECONDS: f32 = 0.8;
pub const SAMPLE_RATE: u32 = 16_000;
pub const EMBEDDING_DIM: usize = 256;
pub const MODEL_FILE: &str = "voxceleb_resnet34_LM.onnx";
pub const ENROLLMENT_FILE: &str = "owner.json";
pub const THRESHOLD_ENV: &str = "VIKRAM_VOICE_ID_THRESHOLD";
/// OpenUltron-compatible alias, accepted when the prefixed variable is unset.
pub const THRESHOLD_ENV_ALIAS_LEGACY: &str = "VIKRAM_VOICE_ID";
pub const MODEL_ENV: &str = "VIKRAM_VOICE_ID_MODEL";

/// Lines the operator reads aloud during `vikram voice enroll`; each is long enough to clear
/// [`MIN_SPEECH_SECONDS`] when spoken at a normal pace.
pub const ENROLLMENT_LINES: [&str; 5] = [
    "Vikram, this is my voice. Please remember me.",
    "The quick brown fox jumps over the lazy dog.",
    "Please answer only when you hear me speak.",
    "This recording teaches you the sound of my voice.",
    "My voice is my password, so listen carefully.",
];

const SAMPLE_RATE_F64: f64 = 16_000.0;
const FRAME_LEN: usize = 400;
const HOP_LEN: usize = 160;
const FFT_LEN: usize = 512;
const BANDS: usize = 80;
const MEL_BINS: usize = 256;
const ENERGY_FLOOR: f64 = 1.19e-7;

/// `$VIKRAM_HOME/voiceid`, else `~/.vikram/voiceid`.
pub fn voice_id_dir() -> PathBuf {
    crate::vikram_home().join("voiceid")
}

/// The model path: `VIKRAM_VOICE_ID_MODEL` when set, else `<voiceid dir>/<MODEL_FILE>`.
pub fn model_path() -> PathBuf {
    if let Some(path) = std::env::var_os(MODEL_ENV).filter(|value| !value.is_empty()) {
        return PathBuf::from(path);
    }
    voice_id_dir().join(MODEL_FILE)
}

/// The model path from config: an explicit `voice_id_model` wins, else [`model_path`].
pub fn model_path_for(config: &VoiceConfig) -> PathBuf {
    config
        .voice_id_model
        .clone()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(model_path)
}

/// The voiceprint path: `<voiceid dir>/owner.json`.
pub fn enrollment_path() -> PathBuf {
    voice_id_dir().join(ENROLLMENT_FILE)
}

/// The voiceprint path from config: an explicit `voice_id_enrollment` wins, else
/// [`enrollment_path`].
pub fn enrollment_path_for(config: &VoiceConfig) -> PathBuf {
    config
        .voice_id_enrollment
        .clone()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(enrollment_path)
}

/// Convert config-rate mono i16 samples into the 16 kHz mono f32 clip this module scores.
/// A different configured rate is linearly resampled first so the filterbanks always see 16 kHz.
pub fn clip_from_pcm16(pcm: &[i16], sample_rate: u16) -> Vec<f32> {
    if pcm.is_empty() {
        return Vec::new();
    }
    let resampled;
    let samples: &[i16] = if u32::from(sample_rate) == SAMPLE_RATE || sample_rate == 0 {
        pcm
    } else {
        resampled = crate::capture::resample(pcm, u32::from(sample_rate), SAMPLE_RATE);
        &resampled
    };
    samples
        .iter()
        .map(|sample| f32::from(*sample) / 32768.0)
        .collect()
}

/// Kaldi's 80 triangular mel filters over 256 FFT bins (20 Hz to 8 kHz), stored row-major.
fn mel_bank() -> &'static [f64; BANDS * MEL_BINS] {
    static BANK: OnceLock<[f64; BANDS * MEL_BINS]> = OnceLock::new();
    BANK.get_or_init(|| {
        let mel = |f: f64| 1127.0 * (1.0 + f / 700.0).ln();
        let lo_edge = mel(20.0);
        let hi_edge = mel(SAMPLE_RATE_F64 / 2.0);
        let mut edges = [0f64; 82];
        for (i, edge) in edges.iter_mut().enumerate() {
            *edge = lo_edge + (hi_edge - lo_edge) * i as f64 / 81.0;
        }
        let bins: Vec<f64> = (0..MEL_BINS)
            .map(|k| mel(k as f64 * SAMPLE_RATE_F64 / FFT_LEN as f64))
            .collect();
        let mut bank = [0f64; BANDS * MEL_BINS];
        for band in 0..BANDS {
            let left = edges[band];
            let center = edges[band + 1];
            let right = edges[band + 2];
            for (k, bin) in bins.iter().enumerate() {
                let up = (bin - left) / (center - left);
                let down = (right - bin) / (right - center);
                bank[band * MEL_BINS + k] = 0.0f64.max(up.min(down));
            }
        }
        bank
    })
}

/// Povey window: `(0.5 - 0.5 cos(2πn/(N-1)))^0.85`.
fn povey_window() -> [f64; FRAME_LEN] {
    let mut window = [0f64; FRAME_LEN];
    for (n, value) in window.iter_mut().enumerate() {
        let base = 0.5 - 0.5 * (2.0 * PI * n as f64 / (FRAME_LEN - 1) as f64).cos();
        *value = base.powf(0.85);
    }
    window
}

/// In-place radix-2 Cooley-Tukey FFT of length 512.
fn fft_512(real: &mut [f64; FFT_LEN], imag: &mut [f64; FFT_LEN]) {
    let n = FFT_LEN;
    let mut j = 0usize;
    for i in 1..n {
        let mut bit = n >> 1;
        while j & bit != 0 {
            j ^= bit;
            bit >>= 1;
        }
        j ^= bit;
        if i < j {
            real.swap(i, j);
            imag.swap(i, j);
        }
    }
    let mut len = 2usize;
    while len <= n {
        let angle = -2.0 * PI / len as f64;
        let (wlen_re, wlen_im) = (angle.cos(), angle.sin());
        let mut i = 0usize;
        while i < n {
            let (mut w_re, mut w_im) = (1.0f64, 0.0f64);
            for k in 0..len / 2 {
                let u_re = real[i + k];
                let u_im = imag[i + k];
                let v_re = real[i + k + len / 2] * w_re - imag[i + k + len / 2] * w_im;
                let v_im = real[i + k + len / 2] * w_im + imag[i + k + len / 2] * w_re;
                real[i + k] = u_re + v_re;
                imag[i + k] = u_im + v_im;
                real[i + k + len / 2] = u_re - v_re;
                imag[i + k + len / 2] = u_im - v_im;
                let next_re = w_re * wlen_re - w_im * wlen_im;
                w_im = w_re * wlen_im + w_im * wlen_re;
                w_re = next_re;
            }
            i += len;
        }
        len <<= 1;
    }
}

/// 80-band log-mel filterbank features, one `[f32; 80]` frame per 10 ms hop.
///
/// Mirrors OpenUltron's `fbank`: 16 kHz float audio scaled to int16 range, per-frame mean
/// removal, 0.97 pre-emphasis (first sample scaled by 0.03), Povey window, 512-point power
/// spectrum over the first 256 bins, 80 triangular mel bands, log floor `1.19e-7`, then
/// per-band mean normalisation across the clip. Empty for audio shorter than one frame.
pub fn fbank(audio: &[f32]) -> Vec<[f32; BANDS]> {
    if audio.len() < FRAME_LEN {
        return Vec::new();
    }
    let frames = 1 + (audio.len() - FRAME_LEN) / HOP_LEN;
    let bank = mel_bank();
    let window = povey_window();
    let mut feats = vec![[0f32; BANDS]; frames];
    let mut real = [0f64; FFT_LEN];
    let mut imag = [0f64; FFT_LEN];
    let mut frame = [0f64; FRAME_LEN];
    for (frame_idx, out) in feats.iter_mut().enumerate() {
        let start = frame_idx * HOP_LEN;
        let mut mean = 0f64;
        for (i, slot) in frame.iter_mut().enumerate() {
            let value = f64::from(audio[start + i]) * 32768.0;
            *slot = value;
            mean += value;
        }
        mean /= FRAME_LEN as f64;
        for slot in &mut frame {
            *slot -= mean;
        }
        for i in (1..FRAME_LEN).rev() {
            frame[i] -= 0.97 * frame[i - 1];
        }
        frame[0] *= 0.03;
        real.fill(0.0);
        imag.fill(0.0);
        for i in 0..FRAME_LEN {
            real[i] = frame[i] * window[i];
        }
        fft_512(&mut real, &mut imag);
        let mut power = [0f64; MEL_BINS];
        for (k, slot) in power.iter_mut().enumerate() {
            *slot = real[k] * real[k] + imag[k] * imag[k];
        }
        for band in 0..BANDS {
            let row = &bank[band * MEL_BINS..(band + 1) * MEL_BINS];
            let energy: f64 = row.iter().zip(power.iter()).map(|(m, p)| m * p).sum();
            out[band] = energy.max(ENERGY_FLOOR).ln() as f32;
        }
    }
    let inv_frames = 1.0 / frames as f32;
    for band in 0..BANDS {
        let mean: f32 = feats.iter().map(|frame| frame[band]).sum::<f32>() * inv_frames;
        for frame in &mut feats {
            frame[band] -= mean;
        }
    }
    feats
}

/// Flatten frame-major features into the `[1, frames, 80]` tensor the ONNX model expects.
fn flatten_features(feats: &[[f32; BANDS]]) -> Vec<f32> {
    let mut flat = Vec::with_capacity(feats.len() * BANDS);
    for frame in feats {
        flat.extend_from_slice(frame);
    }
    flat
}

/// Seconds of actual voice: 20 ms frames above 15% of the loudest frame. A short "yes" in a
/// 1.5 s clip is mostly silence, and counting the silence rejected the owner.
pub fn speech_seconds(audio: &[f32]) -> f32 {
    let frame_len = 320usize; // 20 ms at 16 kHz
    let usable = audio.len() / frame_len * frame_len;
    if usable == 0 {
        return 0.0;
    }
    let mut peak = 0f64;
    let mut rms = Vec::with_capacity(usable / frame_len);
    for chunk in audio[..usable].chunks_exact(frame_len) {
        let value = (chunk
            .iter()
            .map(|s| f64::from(*s) * f64::from(*s))
            .sum::<f64>()
            / frame_len as f64)
            .sqrt();
        peak = peak.max(value);
        rms.push(value);
    }
    if peak <= 0.0 {
        return 0.0;
    }
    let voiced = rms.iter().filter(|value| **value > 0.15 * peak).count();
    voiced as f32 * 0.02
}

/// Unit-length copy of `values`, or an error for an empty or all-zero vector.
pub fn l2_normalize(values: &[f32]) -> Result<Vec<f32>> {
    let norm = values
        .iter()
        .map(|v| f64::from(*v) * f64::from(*v))
        .sum::<f64>()
        .sqrt();
    if values.is_empty() || !norm.is_finite() || norm <= 0.0 {
        return Err(VoiceError::InvalidAudio(
            "cannot normalise an empty or zero embedding".into(),
        ));
    }
    Ok(values.iter().map(|v| (*v as f64 / norm) as f32).collect())
}

/// Cosine similarity, about -1..1. Errors on mismatched or empty vectors.
pub fn cosine_similarity(a: &[f32], b: &[f32]) -> Result<f32> {
    if a.is_empty() || a.len() != b.len() {
        return Err(VoiceError::InvalidAudio(format!(
            "embedding dimensions differ: {} vs {}",
            a.len(),
            b.len()
        )));
    }
    let mut dot = 0f64;
    let mut norm_a = 0f64;
    let mut norm_b = 0f64;
    for (x, y) in a.iter().zip(b.iter()) {
        let (x, y) = (f64::from(*x), f64::from(*y));
        dot += x * y;
        norm_a += x * x;
        norm_b += y * y;
    }
    if norm_a <= 0.0 || norm_b <= 0.0 {
        return Err(VoiceError::InvalidAudio(
            "cosine similarity with a zero embedding".into(),
        ));
    }
    let score = dot / (norm_a.sqrt() * norm_b.sqrt());
    if !score.is_finite() {
        return Err(VoiceError::InvalidAudio(
            "cosine similarity is not finite".into(),
        ));
    }
    Ok(score as f32)
}

/// The backend that turns a clip into a unit-length speaker embedding.
pub trait Embedder: Send {
    fn embed(&mut self, audio: &[f32]) -> Result<Vec<f32>>;
    /// Whether the backend can run right now, or why not.
    fn available(&self) -> std::result::Result<(), String>;
}

/// Pure-Rust ONNX inference through tract; the model is loaded lazily on the first embedding.
pub struct OnnxEmbedder {
    path: PathBuf,
    model: Option<Arc<tract_onnx::prelude::TypedRunnableModel>>,
    error: Option<String>,
}

impl OnnxEmbedder {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            model: None,
            error: None,
        }
    }

    fn ensure_loaded(
        &mut self,
    ) -> std::result::Result<&Arc<tract_onnx::prelude::TypedRunnableModel>, String> {
        if let Some(error) = &self.error {
            return Err(error.clone());
        }
        if self.model.is_none() {
            use tract_onnx::prelude::*;
            let loaded = tract_onnx::onnx()
                .model_for_path(&self.path)
                .map_err(|err| format!("load {}: {err}", self.path.display()))
                .and_then(|model| {
                    model
                        .into_optimized()
                        .map_err(|err| format!("optimise {}: {err}", self.path.display()))
                })
                .and_then(|model| {
                    model
                        .into_runnable()
                        .map_err(|err| format!("plan {}: {err}", self.path.display()))
                });
            match loaded {
                Ok(model) => self.model = Some(model),
                Err(err) => {
                    self.error = Some(err.clone());
                    return Err(err);
                }
            }
        }
        Ok(self.model.as_ref().expect("model loaded above"))
    }

    fn embed_with(&mut self, feats: &[[f32; BANDS]]) -> std::result::Result<Vec<f32>, String> {
        use tract_onnx::prelude::*;
        if feats.is_empty() {
            return Err("audio is shorter than one 25 ms fbank frame".into());
        }
        let frames = feats.len();
        let flat = flatten_features(feats);
        let model = self.ensure_loaded()?;
        let input = Tensor::from_shape(&[1, frames, BANDS], &flat)
            .map_err(|err| format!("shape input tensor: {err}"))?;
        let outputs = model
            .run(tvec!(input.into()))
            .map_err(|err| format!("run model: {err}"))?;
        let output = outputs
            .first()
            .ok_or_else(|| "model returned no outputs".to_string())?;
        let view = output
            .to_plain_array_view::<f32>()
            .map_err(|err| format!("read model output: {err}"))?;
        let embedding: Vec<f32> = view.iter().copied().collect();
        l2_normalize(&embedding).map_err(|err| err.to_string())
    }
}

impl Embedder for OnnxEmbedder {
    fn embed(&mut self, audio: &[f32]) -> Result<Vec<f32>> {
        let feats = fbank(audio);
        self.embed_with(&feats)
            .map_err(|err| VoiceError::Helper(format!("voice id: {err}")))
    }

    fn available(&self) -> std::result::Result<(), String> {
        if self.error.is_some() {
            return Err(self.error.clone().unwrap_or_default());
        }
        if !self.path.is_file() {
            return Err(format!(
                "speaker model {} is missing; enable voice_id or run \
                 `vikram voice config set voice_id_enabled true` to download it",
                self.path.display()
            ));
        }
        Ok(())
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

/// Ensure the pinned model is cached in `dir`, downloading it when absent and verifying the
/// SHA-256 in both cases. A mismatched cache is removed and fetched again.
pub fn ensure_model_in(dir: &Path) -> Result<PathBuf> {
    std::fs::create_dir_all(dir)
        .map_err(|err| VoiceError::ModelMissing(format!("create {}: {err}", dir.display())))?;
    let path = dir.join(MODEL_FILE);
    if path.is_file() {
        let bytes = std::fs::read(&path)
            .map_err(|err| VoiceError::ModelMissing(format!("read {}: {err}", path.display())))?;
        if sha256_hex(&bytes) == MODEL_SHA256 {
            return Ok(path);
        }
        let _ = std::fs::remove_file(&path);
    }
    let part = dir.join(format!("{MODEL_FILE}.part"));
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(120)))
        .build()
        .into();
    let mut response = agent
        .get(MODEL_URL)
        .call()
        .map_err(|err| VoiceError::ModelMissing(format!("download speaker model: {err}")))?;
    let status = response.status();
    if !status.is_success() {
        return Err(VoiceError::ModelMissing(format!(
            "download speaker model: HTTP {}",
            status.as_u16()
        )));
    }
    let mut bytes = Vec::new();
    response
        .body_mut()
        .as_reader()
        .read_to_end(&mut bytes)
        .map_err(|err| VoiceError::ModelMissing(format!("read speaker model download: {err}")))?;
    if sha256_hex(&bytes) != MODEL_SHA256 {
        let _ = std::fs::remove_file(&part);
        return Err(VoiceError::ModelMissing(
            "speaker model download did not match its pinned SHA-256".into(),
        ));
    }
    std::fs::write(&part, &bytes)
        .map_err(|err| VoiceError::ModelMissing(format!("write {}: {err}", part.display())))?;
    std::fs::rename(&part, &path)
        .map_err(|err| VoiceError::ModelMissing(format!("place {}: {err}", path.display())))?;
    Ok(path)
}

/// Ensure the model at the configured location (`VIKRAM_VOICE_ID_MODEL` or the voiceid dir).
pub fn ensure_model() -> Result<PathBuf> {
    let configured = std::env::var_os(MODEL_ENV).filter(|value| !value.is_empty());
    if let Some(path) = configured {
        let path = PathBuf::from(path);
        if path.is_file() {
            return Ok(path);
        }
        return Err(VoiceError::ModelMissing(format!(
            "{MODEL_ENV} points at {}, which does not exist",
            path.display()
        )));
    }
    ensure_model_in(&voice_id_dir())
}

/// Ensure the model this config points at is present, downloading the default into the voiceid
/// directory when it is absent. An explicit `voice_id_model` path is never overwritten: a
/// missing explicit file is reported instead of silently fetching another copy.
pub fn ensure_model_for_config(config: &VoiceConfig) -> Result<PathBuf> {
    let explicit = config
        .voice_id_model
        .as_ref()
        .filter(|path| !path.as_os_str().is_empty());
    if let Some(path) = explicit {
        if path.is_file() {
            return Ok(path.clone());
        }
        return Err(VoiceError::ModelMissing(format!(
            "voice_id_model points at {}, which does not exist",
            path.display()
        )));
    }
    ensure_model()
}

/// A stored voiceprint, JSON so it is inspectable and survives upgrades.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Enrollment {
    pub version: u32,
    pub model: String,
    pub dim: usize,
    pub embedding: Vec<f32>,
    pub samples: usize,
    pub updated_unix: u64,
}

impl Enrollment {
    fn validate(&self) -> Result<()> {
        if self.embedding.is_empty() {
            return Err(VoiceError::Config(
                "voiceprint enrollment has an empty embedding".into(),
            ));
        }
        if self.dim != 0 && self.dim != self.embedding.len() {
            return Err(VoiceError::Config(format!(
                "voiceprint enrollment says dim {} but holds {} values",
                self.dim,
                self.embedding.len()
            )));
        }
        if self.embedding.iter().any(|value| !value.is_finite()) {
            return Err(VoiceError::Config(
                "voiceprint enrollment contains non-finite values".into(),
            ));
        }
        Ok(())
    }
}

/// Load a stored voiceprint; a missing file is `None`, a malformed one is a typed error.
pub fn load_enrollment(path: &Path) -> Result<Option<Enrollment>> {
    if !path.is_file() {
        return Ok(None);
    }
    let text = std::fs::read_to_string(path)
        .map_err(|err| VoiceError::Config(format!("read {}: {err}", path.display())))?;
    let enrollment: Enrollment = serde_json::from_str(&text)
        .map_err(|err| VoiceError::Config(format!("parse {}: {err}", path.display())))?;
    enrollment.validate()?;
    Ok(Some(enrollment))
}

/// Persist a voiceprint as pretty JSON, creating its directory.
pub fn save_enrollment(path: &Path, enrollment: &Enrollment) -> Result<()> {
    enrollment.validate()?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|err| VoiceError::Config(format!("create {}: {err}", parent.display())))?;
    }
    let text = serde_json::to_string_pretty(enrollment)
        .map_err(|err| VoiceError::Config(format!("serialize voiceprint: {err}")))?;
    std::fs::write(path, text)
        .map_err(|err| VoiceError::Config(format!("write {}: {err}", path.display())))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let perms = std::fs::Permissions::from_mode(0o600);
        std::fs::set_permissions(path, perms).map_err(|err| {
            VoiceError::Config(format!("set permissions on {}: {err}", path.display()))
        })?;
    }
    Ok(())
}

/// Average several embeddings and normalise the result, refusing mismatched dimensions.
pub fn average_embeddings(clips: &[Vec<f32>]) -> Result<Vec<f32>> {
    let Some(first) = clips.first() else {
        return Err(VoiceError::InvalidAudio(
            "no clips to build a voiceprint from".into(),
        ));
    };
    if first.is_empty() {
        return Err(VoiceError::InvalidAudio(
            "cannot average an empty embedding".into(),
        ));
    }
    let mut mean = vec![0f64; first.len()];
    for clip in clips {
        if clip.len() != first.len() {
            return Err(VoiceError::InvalidAudio(format!(
                "enrollment embedding dimensions differ: {} vs {}",
                first.len(),
                clip.len()
            )));
        }
        for (slot, value) in mean.iter_mut().zip(clip.iter()) {
            *slot += f64::from(*value);
        }
    }
    let count = clips.len() as f64;
    let averaged: Vec<f32> = mean.into_iter().map(|v| (v / count) as f32).collect();
    l2_normalize(&averaged)
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

/// Parse a threshold override; outside `0.0..=1.0` or unparseable returns the fallback.
pub fn parse_threshold(raw: &str, fallback: f32) -> f32 {
    match raw.trim().parse::<f32>() {
        Ok(value) if value.is_finite() && (0.0..=1.0).contains(&value) => value,
        _ => fallback,
    }
}

fn threshold_from_env(fallback: f32) -> f32 {
    for name in [THRESHOLD_ENV, THRESHOLD_ENV_ALIAS_LEGACY] {
        if let Ok(raw) = std::env::var(name)
            && !raw.trim().is_empty()
        {
            return parse_threshold(&raw, fallback);
        }
    }
    fallback
}

/// The result of judging one clip. Every non-scored outcome is fail-open (accepted), matching
/// the reference: a missing model, an unenrolled voiceprint, too-short speech or a broken
/// model never makes the assistant deaf.
#[derive(Clone, Debug, PartialEq)]
pub enum VerifyOutcome {
    Disabled,
    ModelUnavailable(String),
    NotEnrolled,
    TooShort { seconds: f32 },
    Failed(String),
    Accepted { score: f32, threshold: f32 },
    Rejected { score: f32, threshold: f32 },
}

impl VerifyOutcome {
    /// The similarity when one was computed.
    pub fn score(&self) -> Option<f32> {
        match self {
            Self::Accepted { score, .. } | Self::Rejected { score, .. } => Some(*score),
            _ => None,
        }
    }

    /// Whether the owner check passes; fail-open outcomes return true.
    pub fn accepted(&self) -> bool {
        !matches!(self, Self::Rejected { .. })
    }

    pub fn is_owner(&self) -> bool {
        self.accepted()
    }

    /// A short operator-facing reason, never containing audio or secrets.
    pub fn reason(&self) -> String {
        match self {
            Self::Disabled => "voice_id is off".into(),
            Self::ModelUnavailable(reason) => format!("speaker model unavailable: {reason}"),
            Self::NotEnrolled => "no voiceprint enrolled".into(),
            Self::TooShort { seconds } => {
                format!("only {seconds:.2}s of speech, below {MIN_SPEECH_SECONDS:.2}s; not judged")
            }
            Self::Failed(reason) => format!("voice id failed: {reason}"),
            Self::Accepted { score, threshold } => {
                format!("owner score {score:.2} (threshold {threshold:.2})")
            }
            Self::Rejected { score, threshold } => {
                format!("other voice score {score:.2} (threshold {threshold:.2})")
            }
        }
    }
}

/// Configured speaker verifier: owns the embedder and the cached voiceprint.
pub struct VoiceIdentifier {
    enabled: bool,
    threshold: f32,
    min_speech_seconds: f32,
    model_path: PathBuf,
    enrollment_path: PathBuf,
    embedder: Box<dyn Embedder>,
    enrollment: Option<Enrollment>,
    enrollment_error: Option<String>,
}

impl VoiceIdentifier {
    pub fn new(config: &VoiceConfig) -> Self {
        let model_path = model_path_for(config);
        let enrollment_path = enrollment_path_for(config);
        let (enrollment, enrollment_error) = match load_enrollment(&enrollment_path) {
            Ok(value) => (value, None),
            Err(err) => (None, Some(err.to_string())),
        };
        let embedder = Box::new(OnnxEmbedder::new(model_path.clone()));
        Self {
            enabled: config.voice_id_enabled,
            threshold: threshold_from_env(config.voice_id_threshold),
            min_speech_seconds: MIN_SPEECH_SECONDS,
            model_path,
            enrollment_path,
            embedder,
            enrollment,
            enrollment_error,
        }
    }

    /// Build a verifier around an injected embedder and voiceprint, for tests and callers that
    /// already hold embeddings.
    pub fn with_parts(
        embedder: Box<dyn Embedder>,
        enrollment: Option<Enrollment>,
        threshold: f32,
        enabled: bool,
    ) -> Self {
        Self {
            enabled,
            threshold,
            min_speech_seconds: MIN_SPEECH_SECONDS,
            model_path: PathBuf::new(),
            enrollment_path: PathBuf::new(),
            embedder,
            enrollment,
            enrollment_error: None,
        }
    }

    pub fn enabled(&self) -> bool {
        self.enabled
    }

    pub fn threshold(&self) -> f32 {
        self.threshold
    }

    pub fn model_path(&self) -> &Path {
        &self.model_path
    }

    pub fn enrollment_path(&self) -> &Path {
        &self.enrollment_path
    }

    /// Judge one 16 kHz mono clip. See [`VerifyOutcome`] for the fail-open cases.
    pub fn verify(&mut self, audio: &[f32]) -> VerifyOutcome {
        if !self.enabled {
            return VerifyOutcome::Disabled;
        }
        if let Some(error) = &self.enrollment_error {
            return VerifyOutcome::Failed(format!("enrollment unreadable: {error}"));
        }
        if let Err(reason) = self.embedder.available() {
            return VerifyOutcome::ModelUnavailable(reason);
        }
        let Some(enrollment) = self.enrollment.clone() else {
            return VerifyOutcome::NotEnrolled;
        };
        let seconds = speech_seconds(audio);
        if seconds < self.min_speech_seconds {
            return VerifyOutcome::TooShort { seconds };
        }
        let embedding = match self.embedder.embed(audio) {
            Ok(embedding) => embedding,
            Err(err) => return VerifyOutcome::Failed(err.to_string()),
        };
        match cosine_similarity(&embedding, &enrollment.embedding) {
            Ok(score) => {
                if score >= self.threshold {
                    VerifyOutcome::Accepted {
                        score,
                        threshold: self.threshold,
                    }
                } else {
                    VerifyOutcome::Rejected {
                        score,
                        threshold: self.threshold,
                    }
                }
            }
            Err(err) => VerifyOutcome::Failed(err.to_string()),
        }
    }

    /// Bool form used by hot paths; fail-open outcomes return true.
    pub fn is_owner(&mut self, audio: &[f32]) -> bool {
        self.verify(audio).accepted()
    }

    /// Enrol the owner: average the embeddings of `clips` and persist the voiceprint.
    pub fn enroll(&mut self, clips: &[Vec<f32>]) -> Result<Enrollment> {
        if let Err(reason) = self.embedder.available() {
            return Err(VoiceError::ModelMissing(reason));
        }
        let mut embeddings = Vec::with_capacity(clips.len());
        for clip in clips {
            embeddings.push(self.embedder.embed(clip)?);
        }
        let embedding = average_embeddings(&embeddings)?;
        let enrollment = Enrollment {
            version: 1,
            model: MODEL_FILE.to_owned(),
            dim: embedding.len(),
            embedding,
            samples: clips.len(),
            updated_unix: now_unix(),
        };
        save_enrollment(&self.enrollment_path, &enrollment)?;
        self.enrollment = Some(enrollment.clone());
        self.enrollment_error = None;
        Ok(enrollment)
    }

    /// Delete the stored voiceprint; returns whether one existed.
    pub fn forget(&mut self) -> Result<bool> {
        let had = self.enrollment.is_some() || self.enrollment_path.is_file();
        if self.enrollment_path.is_file() {
            std::fs::remove_file(&self.enrollment_path).map_err(|err| {
                VoiceError::Config(format!("remove {}: {err}", self.enrollment_path.display()))
            })?;
        }
        self.enrollment = None;
        self.enrollment_error = None;
        Ok(had)
    }

    /// Whether a voiceprint is loaded and usable.
    pub fn is_enrolled(&self) -> bool {
        self.enrollment.is_some()
    }

    /// A JSON-friendly status summary.
    pub fn status(&self) -> VoiceIdStatus {
        let model_ready = self.embedder.available().is_ok();
        let model_reason = self.embedder.available().err();
        VoiceIdStatus {
            enabled: self.enabled,
            model_ready,
            model_reason,
            enrolled: self.enrollment.is_some(),
            threshold: self.threshold,
            model_path: self.model_path.clone(),
            enrollment_path: self.enrollment_path.clone(),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct VoiceIdStatus {
    pub enabled: bool,
    pub model_ready: bool,
    pub model_reason: Option<String>,
    pub enrolled: bool,
    pub threshold: f32,
    pub model_path: PathBuf,
    pub enrollment_path: PathBuf,
}

/// Stage status for `vikram voice status`: disabled when off, missing when the model is not
/// cached, degraded when the model is ready but nobody is enrolled, ready when both are there.
pub fn probe_voice_id(config: &VoiceConfig) -> StageStatus {
    if !config.voice_id_enabled {
        return StageStatus::Disabled(
            "voice_id is off; set `voice_id_enabled true` to answer only the enrolled owner".into(),
        );
    }
    let model = model_path_for(config);
    let enrollment = enrollment_path_for(config);
    let threshold = threshold_from_env(config.voice_id_threshold);
    if !model.is_file() {
        return StageStatus::Missing(format!(
            "WeSpeaker ResNet34 model is not at {}; it is downloaded on first enable/enroll",
            model.display()
        ));
    }
    if !enrollment.is_file() {
        return StageStatus::Degraded(format!(
            "model ready at {} but no voiceprint at {}; everyone is heard until enrolled",
            model.display(),
            enrollment.display()
        ));
    }
    match load_enrollment(&enrollment) {
        Ok(Some(enrollment)) => StageStatus::Ready(format!(
            "wespeaker resnet34 ({}, threshold {threshold:.2}, {} samples)",
            enrollment_path_summary(&enrollment),
            enrollment.samples
        )),
        Ok(None) => StageStatus::Degraded(format!(
            "voiceprint {} vanished; everyone is heard until enrolled",
            enrollment.display()
        )),
        Err(err) => StageStatus::Degraded(format!("voiceprint unreadable: {err}")),
    }
}

fn enrollment_path_summary(enrollment: &Enrollment) -> String {
    format!("{:?}, {}d", enrollment.model, enrollment.dim)
}

/// Ensure the model is present before enrolling, then average the supplied clips' embeddings.
pub fn enroll_owner(clips: &[Vec<f32>], config: &VoiceConfig) -> Result<Enrollment> {
    ensure_model_for_config(config)?;
    let mut verifier = VoiceIdentifier::new(config);
    verifier.enroll(clips)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FixedEmbedder {
        vector: Vec<f32>,
        available: bool,
    }

    impl Embedder for FixedEmbedder {
        fn embed(&mut self, _audio: &[f32]) -> Result<Vec<f32>> {
            l2_normalize(&self.vector)
        }
        fn available(&self) -> std::result::Result<(), String> {
            if self.available {
                Ok(())
            } else {
                Err("model file missing".into())
            }
        }
    }

    fn tone(seconds: f32, amplitude: f32) -> Vec<f32> {
        let samples = (seconds * 16_000.0) as usize;
        (0..samples)
            .map(|i| {
                let t = i as f32 / 16_000.0;
                amplitude * (2.0 * std::f32::consts::PI * 440.0 * t).sin()
            })
            .collect()
    }

    fn enrollment(vector: [f32; 4]) -> Enrollment {
        Enrollment {
            version: 1,
            model: MODEL_FILE.into(),
            dim: 4,
            embedding: l2_normalize(&vector).unwrap(),
            samples: 3,
            updated_unix: 1,
        }
    }

    #[test]
    fn fbank_has_one_frame_per_ten_ms_hop_and_finite_values() {
        let audio = tone(1.0, 0.5);
        let feats = fbank(&audio);
        assert_eq!(feats.len(), 1 + (audio.len() - 400) / 160);
        assert!(feats.iter().flatten().all(|value| value.is_finite()));
        assert!(fbank(&[0.0; 399]).is_empty());
        assert_eq!(fbank(&[0.0; 400]).len(), 1);
    }

    #[test]
    fn fbank_is_mean_normalised_per_band_and_separates_tone_from_noise() {
        let tone_feats = fbank(&tone(0.5, 0.4));
        let mean: f32 =
            tone_feats.iter().map(|frame| frame[10]).sum::<f32>() / tone_feats.len() as f32;
        assert!(mean.abs() < 1e-4, "band mean {mean}");
        let mut seed = 0x1234_5678u32;
        let noise: Vec<f32> = (0..8000)
            .map(|_| {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (seed as f32 / u32::MAX as f32 - 0.5) * 0.2
            })
            .collect();
        let noise_feats = fbank(&noise);
        let energy_tone: f32 = tone_feats[0].iter().map(|v| v.abs()).sum();
        let energy_noise: f32 = noise_feats[0].iter().map(|v| v.abs()).sum();
        assert!(
            (energy_tone - energy_noise).abs() > 0.01,
            "tone and noise should not produce identical features"
        );
    }

    #[test]
    fn mel_bank_is_non_negative_and_has_energy_in_every_band() {
        let bank = mel_bank();
        assert!(bank.iter().all(|value| *value >= 0.0 && value.is_finite()));
        for band in 0..BANDS {
            let sum: f64 = bank[band * MEL_BINS..(band + 1) * MEL_BINS].iter().sum();
            assert!(sum > 0.0, "band {band} is empty");
        }
    }

    #[test]
    fn cosine_similarity_and_normalisation_behave() {
        let a = l2_normalize(&[3.0, 4.0]).unwrap();
        assert!((a[0] - 0.6).abs() < 1e-6 && (a[1] - 0.8).abs() < 1e-6);
        let score = cosine_similarity(&a, &a).unwrap();
        assert!((score - 1.0).abs() < 1e-5);
        let opposite = cosine_similarity(&a, &[-a[0], -a[1]]).unwrap();
        assert!((opposite + 1.0).abs() < 1e-5);
        assert!(cosine_similarity(&a, &[1.0]).is_err());
        assert!(cosine_similarity(&[], &[]).is_err());
        assert!(cosine_similarity(&[0.0, 0.0], &[1.0, 0.0]).is_err());
        assert!(l2_normalize(&[0.0, 0.0]).is_err());
    }

    #[test]
    fn speech_seconds_ignores_silence_and_counts_voiced_frames() {
        let mut clip = vec![0.0f32; 16_000];
        let voiced = tone(0.6, 0.5);
        clip[..voiced.len()].copy_from_slice(&voiced);
        let seconds = speech_seconds(&clip);
        assert!((0.55..=0.65).contains(&seconds), "{seconds}");
        assert_eq!(speech_seconds(&[0.0; 16_000]), 0.0);
        assert_eq!(speech_seconds(&[]), 0.0);
    }

    #[test]
    fn average_embeddings_normalises_and_rejects_mismatches() {
        let mean = average_embeddings(&[vec![1.0, 0.0], vec![1.0, 0.0]]).unwrap();
        assert!((mean[0] - 1.0).abs() < 1e-6);
        let mean = average_embeddings(&[vec![1.0, 0.0], vec![0.0, 1.0]]).unwrap();
        assert!((mean[0] - 0.70710677).abs() < 1e-5);
        assert!(average_embeddings(&[]).is_err());
        assert!(average_embeddings(&[vec![1.0], vec![1.0, 2.0]]).is_err());
    }

    #[test]
    fn enrollment_store_round_trips_and_rejects_malformed_files() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("owner.json");
        assert!(load_enrollment(&path).unwrap().is_none());
        let stored = enrollment([1.0, 2.0, 3.0, 4.0]);
        save_enrollment(&path, &stored).unwrap();
        let loaded = load_enrollment(&path).unwrap().unwrap();
        assert_eq!(loaded, stored);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "voiceprint must be owner-only, got {mode:04o}");
        }

        std::fs::write(&path, "{not json").unwrap();
        assert!(load_enrollment(&path).is_err());
        let bad = Enrollment {
            embedding: vec![f32::NAN],
            dim: 1,
            ..stored.clone()
        };
        assert!(save_enrollment(&dir.path().join("bad.json"), &bad).is_err());
        std::fs::write(&dir.path().join("bad.json"), "{}").unwrap();
        assert!(load_enrollment(&dir.path().join("bad.json")).is_err());
    }

    #[test]
    fn disabled_and_unavailable_model_and_missing_print_fail_open() {
        let embedder = FixedEmbedder {
            vector: vec![1.0, 0.0, 0.0, 0.0],
            available: true,
        };
        let mut disabled = VoiceIdentifier::with_parts(
            Box::new(FixedEmbedder {
                vector: vec![1.0, 0.0, 0.0, 0.0],
                available: true,
            }),
            Some(enrollment([1.0, 0.0, 0.0, 0.0])),
            0.3,
            false,
        );
        assert_eq!(disabled.verify(&tone(1.5, 0.5)), VerifyOutcome::Disabled);
        assert!(disabled.is_owner(&tone(1.5, 0.5)));

        let mut missing_model = VoiceIdentifier::with_parts(
            Box::new(FixedEmbedder {
                vector: vec![1.0, 0.0, 0.0, 0.0],
                available: false,
            }),
            Some(enrollment([1.0, 0.0, 0.0, 0.0])),
            0.3,
            true,
        );
        assert!(matches!(
            missing_model.verify(&tone(1.5, 0.5)),
            VerifyOutcome::ModelUnavailable(_)
        ));
        assert!(missing_model.is_owner(&tone(1.5, 0.5)));

        let mut not_enrolled = VoiceIdentifier::with_parts(Box::new(embedder), None, 0.3, true);
        assert_eq!(
            not_enrolled.verify(&tone(1.5, 0.5)),
            VerifyOutcome::NotEnrolled
        );
        assert!(not_enrolled.is_owner(&tone(1.5, 0.5)));
    }

    #[test]
    fn short_speech_is_not_judged_and_is_fail_open() {
        let mut verifier = VoiceIdentifier::with_parts(
            Box::new(FixedEmbedder {
                vector: vec![0.0, 1.0, 0.0, 0.0],
                available: true,
            }),
            Some(enrollment([1.0, 0.0, 0.0, 0.0])),
            0.3,
            true,
        );
        let outcome = verifier.verify(&tone(0.4, 0.5));
        assert!(matches!(outcome, VerifyOutcome::TooShort { .. }));
        assert!(outcome.accepted());
        assert!(verifier.is_owner(&tone(0.4, 0.5)));
    }

    #[test]
    fn threshold_accepts_owner_and_rejects_another_voice() {
        let mut owner = VoiceIdentifier::with_parts(
            Box::new(FixedEmbedder {
                vector: vec![0.9, 0.1, 0.0, 0.0],
                available: true,
            }),
            Some(enrollment([1.0, 0.0, 0.0, 0.0])),
            0.3,
            true,
        );
        let outcome = owner.verify(&tone(1.5, 0.5));
        match outcome {
            VerifyOutcome::Accepted { score, threshold } => {
                assert!(score >= 0.3, "{score}");
                assert_eq!(threshold, 0.3);
            }
            other => panic!("expected accepted, got {other:?}"),
        }
        assert!(matches!(
            owner.verify(&tone(1.5, 0.5)),
            VerifyOutcome::Accepted { .. }
        ));
        assert!(owner.is_owner(&tone(1.5, 0.5)));

        let mut stranger = VoiceIdentifier::with_parts(
            Box::new(FixedEmbedder {
                vector: vec![0.0, 1.0, 0.0, 0.0],
                available: true,
            }),
            Some(enrollment([1.0, 0.0, 0.0, 0.0])),
            0.3,
            true,
        );
        let outcome = stranger.verify(&tone(1.5, 0.5));
        assert!(matches!(outcome, VerifyOutcome::Rejected { .. }));
        assert!(!outcome.accepted());
        assert!(!stranger.is_owner(&tone(1.5, 0.5)));
    }

    #[test]
    fn enroll_averages_clips_persists_and_forget_removes_the_print() {
        let dir = tempfile::TempDir::new().unwrap();
        let model_path = dir.path().join("model.onnx");
        std::fs::write(&model_path, b"placeholder").unwrap();
        let config = VoiceConfig {
            voice_id_enabled: true,
            voice_id_model: Some(model_path),
            voice_id_enrollment: Some(dir.path().join("owner.json")),
            ..Default::default()
        };
        let mut verifier = VoiceIdentifier::with_parts(
            Box::new(FixedEmbedder {
                vector: vec![2.0, 0.0, 0.0, 0.0],
                available: true,
            }),
            None,
            DEFAULT_THRESHOLD,
            true,
        );
        verifier.enrollment_path = config.voice_id_enrollment.clone().unwrap();
        let clip = tone(1.5, 0.5);
        let saved = verifier.enroll(&[clip.clone(), clip.clone()]).unwrap();
        assert_eq!(saved.samples, 2);
        assert_eq!(saved.dim, 4);
        assert!(verifier.is_enrolled());
        assert!(verifier.enrollment_path.is_file());
        assert!(verifier.forget().unwrap());
        assert!(!verifier.is_enrolled());
        assert!(!verifier.enrollment_path.is_file());
        assert!(!verifier.forget().unwrap());
    }

    #[test]
    fn threshold_parsing_keeps_valid_values_and_falls_back_otherwise() {
        assert_eq!(parse_threshold("0.42", 0.3), 0.42);
        assert_eq!(parse_threshold(" 0.5 ", 0.3), 0.5);
        assert_eq!(parse_threshold("1.5", 0.3), 0.3);
        assert_eq!(parse_threshold("-0.1", 0.3), 0.3);
        assert_eq!(parse_threshold("nope", 0.3), 0.3);
    }

    #[test]
    #[ignore = "needs the real WeSpeaker ONNX model; set VIKRAM_VOICE_ID_MODEL to run"]
    fn real_onnx_model_produces_a_unit_256_dimensional_embedding() {
        let path = std::env::var_os(MODEL_ENV)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .expect("set VIKRAM_VOICE_ID_MODEL to the vespeaker ONNX model path");
        assert!(path.is_file(), "{} is missing", path.display());
        let mut embedder = OnnxEmbedder::new(path);
        let audio = tone(1.5, 0.4);
        let embedding = embedder.embed(&audio).expect("tract embeds the clip");
        assert_eq!(embedding.len(), EMBEDDING_DIM);
        assert!(embedding.iter().all(|value| value.is_finite()));
        let norm = embedding
            .iter()
            .map(|value| f64::from(*value) * f64::from(*value))
            .sum::<f64>()
            .sqrt();
        assert!((norm - 1.0).abs() < 1e-4, "embedding norm {norm}");
    }

    #[test]
    fn probe_reports_disabled_missing_degraded_and_ready_honestly() {
        let dir = tempfile::TempDir::new().unwrap();
        let off = VoiceConfig::default();
        assert!(matches!(probe_voice_id(&off), StageStatus::Disabled(_)));
        let model = dir.path().join("model.onnx");
        let enrollment_path = dir.path().join("owner.json");
        let config = VoiceConfig {
            voice_id_enabled: true,
            voice_id_model: Some(model.clone()),
            voice_id_enrollment: Some(enrollment_path.clone()),
            ..Default::default()
        };
        assert!(matches!(probe_voice_id(&config), StageStatus::Missing(_)));
        std::fs::write(&model, b"x").unwrap();
        assert!(matches!(probe_voice_id(&config), StageStatus::Degraded(_)));
        save_enrollment(&enrollment_path, &enrollment([1.0, 0.0, 0.0, 0.0])).unwrap();
        let status = probe_voice_id(&config);
        assert!(matches!(status, StageStatus::Ready(_)), "{status:?}");
    }

    #[test]
    fn pcm16_clips_convert_and_resample_to_16k_float() {
        let native: Vec<i16> = (0..16_000)
            .map(|i| (i as f32 * 0.1).sin() as i16 * 12_000)
            .collect();
        let converted = clip_from_pcm16(&native, 16_000);
        assert_eq!(converted.len(), native.len());
        assert!((converted[0] - f32::from(native[0]) / 32768.0).abs() < 1e-6);
        let from_48k = clip_from_pcm16(&vec![0i16; 48_000], 48_000);
        assert_eq!(from_48k.len(), 16_000);
        assert!(clip_from_pcm16(&[], 16_000).is_empty());
    }

    #[test]
    fn explicit_model_path_wins_and_is_never_overwritten() {
        let dir = tempfile::TempDir::new().unwrap();
        let custom = dir.path().join("custom.onnx");
        let config = VoiceConfig {
            voice_id_model: Some(custom.clone()),
            ..Default::default()
        };
        assert_eq!(model_path_for(&config), custom);
        let err = ensure_model_for_config(&config).unwrap_err().to_string();
        assert!(err.contains("voice_id_model"), "{err}");
        assert!(err.contains("does not exist"), "{err}");
        std::fs::write(&custom, b"x").unwrap();
        assert_eq!(ensure_model_for_config(&config).unwrap(), custom);

        let enrollment_custom = dir.path().join("owner.json");
        let config = VoiceConfig {
            voice_id_enrollment: Some(enrollment_custom.clone()),
            ..Default::default()
        };
        assert_eq!(enrollment_path_for(&config), enrollment_custom);
    }
}
