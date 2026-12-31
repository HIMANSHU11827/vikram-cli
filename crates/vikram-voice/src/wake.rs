//! Acoustic wake-word detection.
//!
//! The companion's existing wake gate is a post-ASR transcript match. This module adds the
//! acoustic path the reference implementation uses: an energy-gated speech burst is decoded by a
//! small, fast Whisper model (`whisper-tiny.en` on wavo) with the wake term as a hint, and the
//! burst text is matched fuzzily against the wake word because tiny models spell "Vikram" a
//! dozen ways. A burst only wakes the assistant when the decoded text contains the wake word;
//! the transcript gate stays in place as the fallback and for the follow-up turn.
//!
//! Everything is synchronous and self-contained so the companion loop, a test, or a CLI probe
//! can drive the same gate and detector.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::mpsc;

use crate::{Result, StageStatus, VoiceConfig, VoiceError};

/// The default small/fast burst model: 45 MB English Whisper from wavo's hub.
pub const DEFAULT_WAKE_MODEL: &str = "whisper-tiny.en";
/// The gate's chunk duration in milliseconds; the live tap re-frames microphone chunks to this.
pub const DEFAULT_CHUNK_MS: u32 = 80;
/// Default sample rate for the burst gate.
pub const SAMPLE_RATE: u32 = 16_000;
/// Trailing silence appended to a burst so Whisper does not mishear clipped endings.
pub const BURST_TAIL_PADDING_SECS: f32 = 0.25;

/// A matched wake phrase and whatever followed it.
#[derive(Clone, Debug, PartialEq)]
pub struct WakeHit {
    /// The phrase as heard, e.g. `"Hey Vikram"`.
    pub phrase: String,
    /// The text after the matched phrase with leading punctuation/whitespace trimmed.
    pub rest: String,
    /// 1.0 for an exact match, lower for fuzzy variants.
    pub score: f32,
}

/// A completed speech burst handed to the wake decoder.
#[derive(Clone, Debug, PartialEq)]
pub struct Burst {
    /// 16 kHz mono float audio: pre-roll, voiced chunks and trailing zero padding.
    pub audio: Vec<f32>,
    /// Number of real chunks in the burst before padding.
    pub chunks: usize,
    /// Loudest chunk RMS (linear, 0..1).
    pub peak_rms: f32,
    /// Noise floor estimate when the burst ended.
    pub noise_rms: f32,
}

impl Burst {
    pub fn duration_secs(&self) -> f32 {
        self.audio.len() as f32 / SAMPLE_RATE as f32
    }
}

/// What a successful burst decode produced.
#[derive(Clone, Debug, PartialEq)]
pub struct BurstWake {
    /// The raw burst transcript (trimmed), useful for diagnostics and logs.
    pub heard: String,
    /// The fuzzy match inside that transcript.
    pub hit: WakeHit,
    pub peak_rms: f32,
    pub duration_secs: f32,
}

/// Readiness of an acoustic detector, without requiring it to load its model.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WakeReadiness {
    Ready(String),
    Missing(String),
    Disabled(String),
}

/// A streaming acoustic wake detector: feed it mic chunks, get a hit when a burst contains the
/// wake phrase.
pub trait WakeDetector: Send {
    fn name(&self) -> &'static str;
    fn readiness(&self) -> WakeReadiness;
    /// Feed one chunk of 16 kHz mono float audio. `echoing` is true while the assistant's own
    /// voice is playing (or in the echo tail), which raises the trigger threshold.
    fn feed_chunk(&mut self, chunk: &[f32], echoing: bool) -> Result<Option<BurstWake>>;
    fn reset(&mut self);
}

// -- fuzzy wake-word matching -------------------------------------------------------------

const GREETINGS: &[&str] = &["hey", "hi", "he", "ok", "okay", "hello"];

#[derive(Clone, Debug)]
struct Word {
    lower: String,
    start: usize,
    end: usize,
}

fn words(text: &str) -> Vec<Word> {
    let mut out = Vec::new();
    let mut start: Option<(usize, String)> = None;
    for (idx, ch) in text.char_indices() {
        if ch.is_alphanumeric() {
            match &mut start {
                Some((_, word)) => {
                    for lower in ch.to_lowercase() {
                        word.push(lower);
                    }
                }
                None => start = Some((idx, ch.to_lowercase().collect())),
            }
        } else if let Some((s, word)) = start.take() {
            out.push(Word {
                lower: word,
                start: s,
                end: idx,
            });
        }
    }
    if let Some((s, word)) = start {
        out.push(Word {
            lower: word,
            start: s,
            end: text.len(),
        });
    }
    out
}

fn osa_distance(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let rows = a.len() + 1;
    let cols = b.len() + 1;
    let mut d = vec![vec![0usize; cols]; rows];
    for (i, row) in d.iter_mut().enumerate() {
        row[0] = i;
    }
    for j in 0..cols {
        d[0][j] = j;
    }
    for i in 1..rows {
        for j in 1..cols {
            let cost = usize::from(a[i - 1] != b[j - 1]);
            let mut value = (d[i - 1][j] + 1)
                .min(d[i][j - 1] + 1)
                .min(d[i - 1][j - 1] + cost);
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                value = value.min(d[i - 2][j - 2] + 1);
            }
            d[i][j] = value;
        }
    }
    d[a.len()][b.len()]
}

/// Match one target word at `idx`, allowing one insertion/deletion/substitution/transposition
/// for words of four or more letters, and a two-token split such as "vi kram" or "wi kram".
/// Returns the number of input words consumed and a confidence score.
fn match_target(words: &[Word], idx: usize, target: &str) -> Option<(usize, f32)> {
    let token = &words[idx].lower;
    if token == target {
        return Some((1, 1.0));
    }
    let target_len = target.chars().count();
    if target_len < 4 {
        return None;
    }
    if token.chars().count() >= 3 && osa_distance(token, target) <= 1 {
        return Some((1, 0.85));
    }
    if let Some(next) = words.get(idx + 1) {
        let joined = format!("{token}{}", next.lower);
        if joined == target {
            return Some((2, 0.85));
        }
        if target_len >= 5 && osa_distance(&joined, target) <= 1 {
            return Some((2, 0.8));
        }
    }
    None
}

fn match_phrase_from(words: &[Word], start: usize, wake_tokens: &[String]) -> Option<(usize, f32)> {
    let mut idx = start;
    let mut total = 0.0f32;
    for target in wake_tokens {
        let word = words.get(idx)?;
        let (consumed, score) = match_target(words, idx, target)?;
        let _ = word;
        idx += consumed;
        total += score;
    }
    Some((idx, total / wake_tokens.len() as f32))
}

fn hit_from(
    text: &str,
    words: &[Word],
    match_start_idx: usize,
    match_end_idx: usize,
    score: f32,
) -> Option<WakeHit> {
    let first = words.get(match_start_idx)?;
    let last = words.get(match_end_idx.checked_sub(1)?)?;
    let phrase = text.get(first.start..last.end)?.trim().to_owned();
    let rest = text[last.end..]
        .trim_start_matches(|c: char| {
            c.is_whitespace() || matches!(c, ',' | '.' | '!' | '?' | ':' | ';' | '-')
        })
        .trim()
        .to_owned();
    Some(WakeHit {
        phrase,
        rest,
        score,
    })
}

/// Match the wake word at the start of an utterance, after an optional greeting (hey/hi/ok/
/// okay/hello). This is the transcript-gate matcher: `"tell me about vikram"` does not start
/// an address, while `"Hey Vikram, what time is it?"` yields the rest.
pub fn match_wake_phrase(text: &str, wake_word: &str) -> Option<WakeHit> {
    let wake_tokens: Vec<String> = words(wake_word).into_iter().map(|w| w.lower).collect();
    if wake_tokens.is_empty() {
        return None;
    }
    let input = words(text);
    if input.is_empty() {
        return None;
    }
    // Direct match at the very start first (covers a wake word that itself starts with "hey").
    if let Some((end, score)) = match_phrase_from(&input, 0, &wake_tokens) {
        return hit_from(text, &input, 0, end, score);
    }
    if GREETINGS.contains(&input[0].lower.as_str()) {
        if let Some((end, score)) = match_phrase_from(&input, 1, &wake_tokens) {
            return hit_from(text, &input, 1, end, score);
        }
    }
    None
}

/// Find the wake word anywhere in a short burst transcript. The burst is only a couple of
/// seconds long, so a model that prefixes "um" or "and" before the name must still wake us.
pub fn find_wake_phrase(text: &str, wake_word: &str) -> Option<WakeHit> {
    let wake_tokens: Vec<String> = words(wake_word).into_iter().map(|w| w.lower).collect();
    if wake_tokens.is_empty() {
        return None;
    }
    let input = words(text);
    if input.is_empty() {
        return None;
    }
    let mut best: Option<(usize, usize, f32)> = None;
    for start in 0..input.len() {
        if let Some((end, score)) = match_phrase_from(&input, start, &wake_tokens) {
            if best.is_none_or(|(_, _, best_score)| score > best_score) {
                best = Some((start, end, score));
            }
        }
    }
    let (start, end, score) = best?;
    hit_from(text, &input, start, end, score)
}

// -- energy-gated burst capture ------------------------------------------------------------

/// Tunables for [`BurstGate`]. Defaults follow the reference's 80 ms chunks, 0.4 s pre-roll,
/// 1.6 s maximum burst and 0.48 s silence end.
#[derive(Clone, Debug, PartialEq)]
pub struct BurstGateConfig {
    pub chunk_samples: usize,
    pub pre_roll_chunks: usize,
    pub max_chunks: usize,
    pub quiet_chunks_to_end: usize,
    /// Linear RMS floor for entering a burst, on top of the noise multiplier.
    pub min_peak_rms: f32,
    pub initial_noise_rms: f32,
    /// Noise floor multiplier while the assistant is not speaking.
    pub noise_multiplier: f32,
    /// Higher multiplier while the assistant's own voice can reach the mic.
    pub echo_noise_multiplier: f32,
    /// Noise floor multiplier below which a chunk counts as quiet inside a burst.
    pub quiet_noise_multiplier: f32,
    /// Absolute quiet floor inside a burst (linear RMS).
    pub quiet_floor_rms: f32,
    pub noise_adapt: f32,
}

impl Default for BurstGateConfig {
    fn default() -> Self {
        Self {
            chunk_samples: (SAMPLE_RATE as usize * DEFAULT_CHUNK_MS as usize) / 1000,
            pre_roll_chunks: 5,
            max_chunks: 20,
            quiet_chunks_to_end: 6,
            // 500 int16 RMS / 32768
            min_peak_rms: 500.0 / 32768.0,
            // 300 int16 RMS / 32768
            initial_noise_rms: 300.0 / 32768.0,
            noise_multiplier: 3.0,
            echo_noise_multiplier: 6.0,
            quiet_noise_multiplier: 1.8,
            // 250 int16 RMS / 32768
            quiet_floor_rms: 250.0 / 32768.0,
            noise_adapt: 0.02,
        }
    }
}

fn chunk_rms(chunk: &[f32]) -> f32 {
    if chunk.is_empty() {
        return 0.0;
    }
    let sum: f64 = chunk.iter().map(|s| f64::from(*s) * f64::from(*s)).sum();
    (sum / chunk.len() as f64).sqrt() as f32
}

struct ActiveBurst {
    frames: Vec<f32>,
    chunks: usize,
    quiet: usize,
    peak: f32,
}

/// Stateful energy gate turning a stream of mic chunks into complete speech bursts.
pub struct BurstGate {
    config: BurstGateConfig,
    noise_rms: f32,
    pre_roll: VecDeque<Vec<f32>>,
    active: Option<ActiveBurst>,
}

impl BurstGate {
    pub fn new(config: BurstGateConfig) -> Self {
        let noise_rms = config.initial_noise_rms;
        Self {
            config,
            noise_rms,
            pre_roll: VecDeque::new(),
            active: None,
        }
    }

    pub fn config(&self) -> &BurstGateConfig {
        &self.config
    }

    pub fn noise_rms(&self) -> f32 {
        self.noise_rms
    }

    pub fn in_burst(&self) -> bool {
        self.active.is_some()
    }

    pub fn reset(&mut self) {
        self.noise_rms = self.config.initial_noise_rms;
        self.pre_roll.clear();
        self.active = None;
    }

    /// Feed one chunk. Returns `Some(Burst)` on the chunk that ends a burst (max length or
    /// enough trailing silence), `None` otherwise.
    pub fn feed_chunk(&mut self, chunk: &[f32], echoing: bool) -> Option<Burst> {
        let level = chunk_rms(chunk);
        let multiplier = if echoing {
            self.config.echo_noise_multiplier
        } else {
            self.config.noise_multiplier
        };
        let threshold = (self.noise_rms * multiplier).max(self.config.min_peak_rms);

        if let Some(active) = self.active.as_mut() {
            active.frames.extend_from_slice(chunk);
            active.chunks += 1;
            active.peak = active.peak.max(level);
            let quiet_level = (self.noise_rms * self.config.quiet_noise_multiplier)
                .max(self.config.quiet_floor_rms);
            active.quiet = if level < quiet_level {
                active.quiet + 1
            } else {
                0
            };
            let done = active.chunks >= self.config.max_chunks
                || active.quiet >= self.config.quiet_chunks_to_end;
            if done {
                let burst = self.finish_burst();
                return Some(burst);
            }
            return None;
        }

        if level > threshold {
            let mut frames = Vec::with_capacity(
                (self.config.pre_roll_chunks + self.config.max_chunks) * self.config.chunk_samples,
            );
            for old in self.pre_roll.drain(..) {
                frames.extend_from_slice(&old);
            }
            frames.extend_from_slice(chunk);
            self.active = Some(ActiveBurst {
                frames,
                chunks: 1,
                quiet: 0,
                peak: level,
            });
            return None;
        }

        self.pre_roll.push_back(chunk.to_vec());
        while self.pre_roll.len() > self.config.pre_roll_chunks {
            self.pre_roll.pop_front();
        }
        if !echoing {
            let adapt = self.config.noise_adapt;
            self.noise_rms = self.noise_rms * (1.0 - adapt) + level * adapt;
        }
        None
    }

    fn finish_burst(&mut self) -> Burst {
        let active = self.active.take().expect("active burst");
        let mut audio = active.frames;
        audio.extend(std::iter::repeat_n(
            0.0f32,
            (SAMPLE_RATE as f32 * BURST_TAIL_PADDING_SECS) as usize,
        ));
        self.pre_roll.clear();
        Burst {
            audio,
            chunks: active.chunks,
            peak_rms: active.peak,
            noise_rms: self.noise_rms,
        }
    }
}

// -- burst transcription and detector ------------------------------------------------------

/// A decoder that turns one speech burst into text. Implemented by wavo's Whisper engine and by
/// fakes in tests.
pub trait BurstTranscriber: Send {
    fn transcribe_burst(&mut self, audio: &[f32], hotwords: &[String]) -> Result<String>;
    fn readiness(&self) -> WakeReadiness;
}

/// wavo burst transcriber: lazily loads the configured small Whisper model from the hub or a
/// file. The tiny model takes roughly 0.3 s on an idle CPU (the reference's measurement).
pub struct WavoBurstTranscriber {
    source: WakeModelSource,
    dir: PathBuf,
    model: Option<wavo::Model>,
    error: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WakeModelSource {
    File(PathBuf),
    Hub(String),
}

fn wake_model_source(name: &str) -> WakeModelSource {
    let name = name.trim();
    if name.contains('/') || name.contains('\\') || name.ends_with(".gguf") {
        WakeModelSource::File(PathBuf::from(name))
    } else {
        WakeModelSource::Hub(name.to_owned())
    }
}

impl WavoBurstTranscriber {
    pub fn from_config(config: &VoiceConfig) -> Self {
        let model = config.wake_model.trim();
        let model = if model.is_empty() {
            DEFAULT_WAKE_MODEL
        } else {
            model
        };
        Self {
            source: wake_model_source(model),
            dir: config.models_dir.clone().unwrap_or_else(crate::models_dir),
            model: None,
            error: None,
        }
    }

    pub fn from_source(source: WakeModelSource, dir: PathBuf) -> Self {
        Self {
            source,
            dir,
            model: None,
            error: None,
        }
    }

    fn describe(&self) -> String {
        match &self.source {
            WakeModelSource::File(path) => format!("wavo whisper ({})", path.display()),
            WakeModelSource::Hub(name) => format!("wavo {name}"),
        }
    }

    fn ensure_loaded(&mut self) -> Result<&wavo::Model> {
        if self.model.is_none() {
            let source = self.source.clone();
            let path = match source {
                WakeModelSource::File(path) => {
                    if !path.is_file() {
                        return Err(VoiceError::ModelMissing(format!(
                            "wake model file {} not found",
                            path.display()
                        )));
                    }
                    path
                }
                WakeModelSource::Hub(name) => {
                    let hub = wavo::hub::Hub::at(&self.dir);
                    match hub.find(&name) {
                        Some(path) if path.is_file() => path,
                        _ => self.download(&name)?,
                    }
                }
            };
            match wavo::Model::load(&path) {
                Ok(model) => {
                    self.model = Some(model);
                    self.error = None;
                }
                Err(err) => {
                    let message = format!("load wake model {}: {err}", path.display());
                    self.error = Some(message.clone());
                    return Err(VoiceError::Helper(message));
                }
            }
        }
        Ok(self.model.as_ref().expect("wake model loaded"))
    }

    fn download(&mut self, name: &str) -> Result<PathBuf> {
        let (tx, rx) = mpsc::channel();
        let dir = self.dir.clone();
        let owned = name.to_owned();
        std::thread::spawn(move || {
            let pull = |_: wavo::hub::Progress<'_>| std::ops::ControlFlow::Continue(());
            let result = wavo::hub::Hub::at(&dir).pull(&owned, pull);
            let _ = tx.send(result.map_err(|err| err.to_string()));
        });
        match rx
            .recv()
            .unwrap_or_else(|_| Err("wake model download thread died".into()))
        {
            Ok(path) => Ok(path),
            Err(err) => Err(VoiceError::ModelMissing(format!(
                "could not download wake model {name}: {err}"
            ))),
        }
    }
}

impl BurstTranscriber for WavoBurstTranscriber {
    fn transcribe_burst(&mut self, audio: &[f32], hotwords: &[String]) -> Result<String> {
        let mut options = wavo::Options::default();
        options.language = Some("en".to_owned());
        options.hotwords = hotwords.to_vec();
        let model = self.ensure_loaded()?;
        let transcript = model
            .transcribe_with(audio, &options)
            .map_err(|err| VoiceError::Helper(format!("wake decode: {err}")))?;
        Ok(transcript.text.trim().to_owned())
    }

    fn readiness(&self) -> WakeReadiness {
        if let Some(error) = &self.error {
            return WakeReadiness::Missing(error.clone());
        }
        match &self.source {
            WakeModelSource::File(path) => {
                if path.is_file() {
                    WakeReadiness::Ready(self.describe())
                } else {
                    WakeReadiness::Missing(format!("{} does not exist", path.display()))
                }
            }
            WakeModelSource::Hub(name) => match wavo::hub::lookup(name) {
                Ok(_) => WakeReadiness::Ready(format!(
                    "{} (downloads on first use into {})",
                    self.describe(),
                    self.dir.display()
                )),
                Err(_) => WakeReadiness::Missing(format!(
                    "wake model {name:?} is not in wavo's hub; set wake_model to a hub name such as {DEFAULT_WAKE_MODEL} or a .gguf file"
                )),
            },
        }
    }
}

/// Burst-gated, wake-phrase-match detector. Generic over the transcriber so tests can drive it
/// with a fake and production uses [`WavoBurstTranscriber`].
pub struct BurstWakeDetector<T: BurstTranscriber> {
    gate: BurstGate,
    transcriber: T,
    wake_word: String,
    hotwords: Vec<String>,
}

impl<T: BurstTranscriber> BurstWakeDetector<T> {
    pub fn new(transcriber: T, wake_word: impl Into<String>, gate: BurstGateConfig) -> Self {
        let wake_word = wake_word.into();
        let trimmed = wake_word.trim();
        let mut hotwords = vec![trimmed.to_owned()];
        if !trimmed.is_empty() {
            hotwords.push(format!("hey {trimmed}"));
            hotwords.push(format!("ok {trimmed}"));
        }
        Self {
            gate: BurstGate::new(gate),
            transcriber,
            wake_word,
            hotwords,
        }
    }

    pub fn wake_word(&self) -> &str {
        &self.wake_word
    }

    pub fn gate(&self) -> &BurstGate {
        &self.gate
    }

    pub fn gate_mut(&mut self) -> &mut BurstGate {
        &mut self.gate
    }

    /// Decode an already-captured burst and match the wake word anywhere inside it.
    pub fn detect_burst(&mut self, burst: &Burst) -> Result<Option<BurstWake>> {
        let heard = self
            .transcriber
            .transcribe_burst(&burst.audio, &self.hotwords)?;
        Ok(fuzzy_burst_wake(
            &heard,
            &self.wake_word,
            burst.peak_rms,
            burst.duration_secs(),
        ))
    }

    pub fn reset(&mut self) {
        self.gate.reset();
    }
}

fn fuzzy_burst_wake(
    heard: &str,
    wake_word: &str,
    peak_rms: f32,
    duration_secs: f32,
) -> Option<BurstWake> {
    let hit = find_wake_phrase(heard, wake_word)?;
    Some(BurstWake {
        heard: heard.trim().to_owned(),
        hit,
        peak_rms,
        duration_secs,
    })
}

impl<T: BurstTranscriber> WakeDetector for BurstWakeDetector<T> {
    fn name(&self) -> &'static str {
        "burst-wavo"
    }

    fn readiness(&self) -> WakeReadiness {
        self.transcriber.readiness()
    }

    fn feed_chunk(&mut self, chunk: &[f32], echoing: bool) -> Result<Option<BurstWake>> {
        let Some(burst) = self.gate.feed_chunk(chunk, echoing) else {
            return Ok(None);
        };
        self.detect_burst(&burst)
    }

    fn reset(&mut self) {
        BurstWakeDetector::reset(self);
    }
}

/// A detector built from the config, ready to feed mic chunks.
pub fn detector_from_config(config: &VoiceConfig) -> BurstWakeDetector<WavoBurstTranscriber> {
    BurstWakeDetector::new(
        WavoBurstTranscriber::from_config(config),
        config.wake_word.clone(),
        BurstGateConfig::default(),
    )
}

/// A live microphone adapter for [`detector_from_config`]: accepts config-rate `i16` chunks of
/// any size, re-frames them to the gate's 80 ms chunk at 16 kHz, and returns a hit when a burst
/// ends with the wake phrase in it. Keeping it behind one struct means the caller never has to
/// know the gate's chunk size or worry about a partial frame at a chunk boundary.
pub struct AcousticWakeTap {
    detector: BurstWakeDetector<WavoBurstTranscriber>,
    sample_rate: u16,
    pending: Vec<i16>,
    frame_samples: usize,
    last_error: Option<String>,
}

impl AcousticWakeTap {
    pub fn from_config(config: &VoiceConfig) -> Self {
        let sample_rate = if config.sample_rate == 0 {
            SAMPLE_RATE as u16
        } else {
            config.sample_rate
        };
        let frame_samples = (usize::from(sample_rate) * DEFAULT_CHUNK_MS as usize / 1000).max(1);
        Self {
            detector: detector_from_config(config),
            sample_rate,
            pending: Vec::new(),
            frame_samples,
            last_error: None,
        }
    }

    /// Feed one config-rate `i16` chunk. Returns a hit only on the call whose chunk completed a
    /// burst containing the wake phrase. A decode failure is stored for [`Self::take_error`] so
    /// one bad burst does not stop the listener.
    pub fn feed_pcm16(&mut self, pcm: &[i16], echoing: bool) -> Option<BurstWake> {
        self.pending.extend_from_slice(pcm);
        let mut hit = None;
        while self.pending.len() >= self.frame_samples {
            let frame: Vec<i16> = self.pending.drain(..self.frame_samples).collect();
            let resampled;
            let samples: &[i16] = if u32::from(self.sample_rate) == SAMPLE_RATE {
                &frame
            } else {
                resampled =
                    crate::capture::resample(&frame, u32::from(self.sample_rate), SAMPLE_RATE);
                &resampled
            };
            let chunk: Vec<f32> = samples
                .iter()
                .map(|sample| f32::from(*sample) / 32768.0)
                .collect();
            match self.detector.feed_chunk(&chunk, echoing) {
                Ok(Some(found)) => hit = Some(found),
                Ok(None) => {}
                Err(err) => self.last_error = Some(err.to_string()),
            }
        }
        hit
    }

    pub fn take_error(&mut self) -> Option<String> {
        self.last_error.take()
    }

    pub fn reset(&mut self) {
        self.detector.reset();
        self.pending.clear();
        self.last_error = None;
    }
}

/// Stage status for the companion's acoustic wake path.
pub fn probe_acoustic_wake(config: &VoiceConfig) -> StageStatus {
    if !config.wake_acoustic {
        return StageStatus::Disabled(
            "acoustic wake is off; the transcript wake gate remains available".into(),
        );
    }
    if config.wake_word.trim().is_empty() {
        return StageStatus::Missing(
            "wake_acoustic is on but wake_word is empty; name the wake phrase".into(),
        );
    }
    let transcriber = WavoBurstTranscriber::from_config(config);
    match transcriber.readiness() {
        WakeReadiness::Ready(detail) => StageStatus::Ready(format!(
            "{detail} for wake word {:?}",
            config.wake_word.trim()
        )),
        WakeReadiness::Missing(reason) => StageStatus::Missing(reason),
        WakeReadiness::Disabled(reason) => StageStatus::Disabled(reason),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FakeTranscriber {
        reply: std::result::Result<String, String>,
        seen_hotwords: Vec<String>,
        seen_seconds: f32,
    }

    impl FakeTranscriber {
        fn saying(text: &str) -> Self {
            Self {
                reply: Ok(text.into()),
                seen_hotwords: Vec::new(),
                seen_seconds: 0.0,
            }
        }

        fn failing(reason: &str) -> Self {
            Self {
                reply: Err(reason.into()),
                seen_hotwords: Vec::new(),
                seen_seconds: 0.0,
            }
        }
    }

    impl BurstTranscriber for FakeTranscriber {
        fn transcribe_burst(&mut self, audio: &[f32], hotwords: &[String]) -> Result<String> {
            self.seen_hotwords = hotwords.to_vec();
            self.seen_seconds = audio.len() as f32 / SAMPLE_RATE as f32;
            self.reply.clone().map_err(VoiceError::Helper)
        }

        fn readiness(&self) -> WakeReadiness {
            WakeReadiness::Ready("fake".into())
        }
    }

    fn chunk(amplitude: f32) -> Vec<f32> {
        (0..1280)
            .map(|i| amplitude * (i as f32 * 0.1).sin())
            .collect()
    }

    #[test]
    fn exact_and_greeting_prefixed_wake_words_match_at_the_start() {
        let hit = match_wake_phrase("Vikram", "vikram").unwrap();
        assert_eq!(hit.phrase, "Vikram");
        assert_eq!(hit.rest, "");
        assert_eq!(hit.score, 1.0);

        let hit = match_wake_phrase("Hey Vikram, what time is it?", "vikram").unwrap();
        assert_eq!(hit.phrase, "Vikram");
        assert_eq!(hit.rest, "what time is it?");
        assert_eq!(hit.score, 1.0);

        let hit = match_wake_phrase("ok vikram reminder", "vikram").unwrap();
        assert_eq!(hit.rest, "reminder");

        assert!(match_wake_phrase("hello there", "vikram").is_none());
        assert!(match_wake_phrase("vikramesh is here", "vikram").is_none());
        assert!(match_wake_phrase("tell me about vikram", "vikram").is_none());
    }

    #[test]
    fn fuzzy_variants_the_reference_lists_match_with_a_lower_score() {
        for spelling in [
            "vikramm", "vikramj", "vikrum", "vikrim", "wikram", "vikram?", "Vikram.", "vi kram",
            "vik ram", "wi kram",
        ] {
            let hit = match_wake_phrase(spelling, "vikram")
                .unwrap_or_else(|| panic!("{spelling:?} should match"));
            assert!(hit.score >= 0.8, "{spelling}: {:?}", hit.score);
        }
        let hit = match_wake_phrase("hey vikramm, open the pod bay doors", "vikram").unwrap();
        assert_eq!(hit.rest, "open the pod bay doors");
        assert!(hit.score < 1.0);
        assert!(match_wake_phrase("vikramesh", "vikram").is_none());
        assert!(match_wake_phrase("vikrambling about it", "vikram").is_none());
    }

    #[test]
    fn multi_word_wake_phrases_work_in_both_matchers() {
        let hit = match_wake_phrase("Hey assistant vikram, status", "assistant vikram").unwrap();
        assert_eq!(hit.phrase, "assistant vikram");
        assert_eq!(hit.rest, "status");
        let hit = find_wake_phrase("um assistant vikram status", "assistant vikram").unwrap();
        assert_eq!(hit.rest, "status");
        assert!(match_wake_phrase("assistant", "assistant vikram").is_none());
    }

    #[test]
    fn burst_search_finds_the_wake_word_anywhere_in_a_short_transcript() {
        let hit = find_wake_phrase("uh hey Vikram", "vikram").unwrap();
        assert_eq!(hit.rest, "");
        let hit = find_wake_phrase("please Vikram turn on the lights", "vikram").unwrap();
        assert_eq!(hit.rest, "turn on the lights");
        assert!(find_wake_phrase("thank you for watching", "vikram").is_none());
        assert!(find_wake_phrase("", "vikram").is_none());
    }

    #[test]
    fn empty_wake_word_never_matches() {
        assert!(match_wake_phrase("vikram", "").is_none());
        assert!(find_wake_phrase("vikram", "   ").is_none());
    }

    #[test]
    fn gate_ignores_quiet_chunks_and_adapts_the_noise_floor() {
        let mut gate = BurstGate::new(BurstGateConfig::default());
        let quiet = chunk(0.005);
        for _ in 0..20 {
            assert!(gate.feed_chunk(&quiet, false).is_none());
            assert!(!gate.in_burst());
        }
        // Quiet speech-level chunks stay quiet: a 0.005 tone never crosses the floor.
        assert!(gate.noise_rms() < 0.01);
    }

    #[test]
    fn gate_captures_a_speech_burst_with_pre_roll_and_trailing_padding() {
        let mut gate = BurstGate::new(BurstGateConfig::default());
        let quiet = chunk(0.002);
        for _ in 0..5 {
            gate.feed_chunk(&quiet, false);
        }
        let loud = chunk(0.2);
        assert!(gate.feed_chunk(&loud, false).is_none());
        assert!(gate.in_burst());
        assert!(gate.feed_chunk(&loud, false).is_none());
        // Trailing silence ends the burst after the configured number of quiet chunks.
        let mut burst = None;
        for _ in 0..10 {
            if let Some(done) = gate.feed_chunk(&quiet, false) {
                burst = Some(done);
                break;
            }
        }
        let burst = burst.expect("quiet tail should end the burst");
        assert!(!gate.in_burst());
        assert!(burst.chunks >= 3);
        // 5 pre-roll + 2 loud + quiet tail, plus 0.25 s trailing padding.
        assert!(burst.audio.len() > burst.chunks * 1279);
        let padded = (SAMPLE_RATE as f32 * BURST_TAIL_PADDING_SECS) as usize;
        assert!(burst.audio.len() >= 7 * 1280 + padded - 1280);
        assert!(burst.peak_rms > 0.1);
        assert!((burst.duration_secs() - burst.audio.len() as f32 / 16_000.0).abs() < 1e-6);
    }

    #[test]
    fn gate_caps_a_long_burst_at_max_chunks() {
        let mut config = BurstGateConfig::default();
        config.max_chunks = 4;
        let mut gate = BurstGate::new(config);
        let loud = chunk(0.2);
        for _ in 0..3 {
            assert!(gate.feed_chunk(&loud, false).is_none());
        }
        let burst = gate
            .feed_chunk(&loud, false)
            .expect("the fourth chunk hits max_chunks");
        assert_eq!(burst.chunks, 4);
        assert!(!gate.in_burst());
    }

    #[test]
    fn echoing_raises_the_trigger_threshold() {
        let mut config = BurstGateConfig {
            initial_noise_rms: 0.02,
            noise_multiplier: 3.0,
            echo_noise_multiplier: 6.0,
            min_peak_rms: 0.015,
            ..Default::default()
        };
        config.noise_adapt = 0.0;
        let mut gate = BurstGate::new(config);
        // RMS ~0.08: above 3 * 0.02 = 0.06, below 6 * 0.02 = 0.12.
        let medium = chunk(0.11);
        assert!(gate.feed_chunk(&medium, true).is_none());
        assert!(!gate.in_burst());
        assert!(gate.feed_chunk(&medium, false).is_none());
        assert!(gate.in_burst());
    }

    #[test]
    fn detector_decodes_only_completed_bursts_and_matches_the_wake_word() {
        let mut detector = BurstWakeDetector::new(
            FakeTranscriber::saying("Hey Vikram"),
            "vikram",
            BurstGateConfig::default(),
        );
        let loud = chunk(0.2);
        let quiet = chunk(0.002);
        assert!(detector.feed_chunk(&loud, false).unwrap().is_none());
        let mut hit = None;
        for _ in 0..12 {
            if let Some(found) = detector.feed_chunk(&quiet, false).unwrap() {
                hit = Some(found);
                break;
            }
        }
        let hit = hit.expect("burst should complete and match");
        assert_eq!(hit.heard, "Hey Vikram");
        assert_eq!(hit.hit.phrase, "Vikram");
        assert_eq!(hit.hit.score, 1.0);
        assert!(
            detector
                .transcriber
                .seen_hotwords
                .iter()
                .any(|h| h == "vikram")
        );
        assert!(detector.transcriber.seen_seconds >= 0.5);
    }

    #[test]
    fn detector_ignores_a_burst_without_the_wake_word() {
        let mut detector = BurstWakeDetector::new(
            FakeTranscriber::saying("thank you for watching"),
            "vikram",
            BurstGateConfig::default(),
        );
        let loud = chunk(0.2);
        let quiet = chunk(0.002);
        detector.feed_chunk(&loud, false).unwrap();
        let mut result = None;
        for _ in 0..12 {
            if let Some(found) = detector.feed_chunk(&quiet, false).unwrap() {
                result = Some(found);
                break;
            }
        }
        // A completed burst with no match yields Some burst decoded then None? The detector
        // returns Ok(None) for a non-matching burst, so keep feeding no more bursts.
        assert!(result.is_none());
        assert!(!detector.gate().in_burst());
    }

    #[test]
    fn detector_propagates_decoder_failures_and_reports_readiness() {
        let mut detector = BurstWakeDetector::new(
            FakeTranscriber::failing("model crashed"),
            "vikram",
            BurstGateConfig::default(),
        );
        let loud = chunk(0.2);
        let quiet = chunk(0.002);
        detector.feed_chunk(&loud, false).unwrap();
        let mut error = None;
        for _ in 0..12 {
            match detector.feed_chunk(&quiet, false) {
                Ok(Some(_)) => panic!("no match expected"),
                Ok(None) => {}
                Err(err) => {
                    error = Some(err.to_string());
                    break;
                }
            }
        }
        assert!(error.unwrap_or_default().contains("model crashed"));
        assert_eq!(detector.readiness(), WakeReadiness::Ready("fake".into()));
        assert_eq!(detector.name(), "burst-wavo");
    }

    #[test]
    fn readiness_is_honest_about_missing_models() {
        let missing_file = WavoBurstTranscriber::from_source(
            WakeModelSource::File(PathBuf::from("/nonexistent/wake.gguf")),
            PathBuf::from("/tmp"),
        );
        assert!(matches!(
            missing_file.readiness(),
            WakeReadiness::Missing(_)
        ));
        let unknown_hub = WavoBurstTranscriber::from_source(
            WakeModelSource::Hub("no-such-wake-model".into()),
            PathBuf::from("/tmp"),
        );
        assert!(matches!(unknown_hub.readiness(), WakeReadiness::Missing(_)));
        let known_hub = WavoBurstTranscriber::from_source(
            WakeModelSource::Hub(DEFAULT_WAKE_MODEL.into()),
            PathBuf::from("/tmp"),
        );
        assert!(matches!(known_hub.readiness(), WakeReadiness::Ready(_)));
    }

    #[test]
    fn probe_reports_disabled_until_enabled_and_named() {
        let off = VoiceConfig::default();
        assert!(matches!(
            probe_acoustic_wake(&off),
            StageStatus::Disabled(_)
        ));
        let blank = VoiceConfig {
            wake_acoustic: true,
            wake_word: "".into(),
            ..Default::default()
        };
        assert!(matches!(
            probe_acoustic_wake(&blank),
            StageStatus::Missing(_)
        ));
        let on = VoiceConfig {
            wake_acoustic: true,
            wake_word: "vikram".into(),
            ..Default::default()
        };
        assert!(matches!(probe_acoustic_wake(&on), StageStatus::Ready(_)));
    }

    #[test]
    fn gate_reset_clears_state() {
        let mut gate = BurstGate::new(BurstGateConfig::default());
        gate.feed_chunk(&chunk(0.2), false);
        assert!(gate.in_burst());
        gate.reset();
        assert!(!gate.in_burst());
        assert_eq!(gate.noise_rms(), gate.config().initial_noise_rms);
    }

    #[test]
    fn live_tap_reframes_partial_chunks_and_keeps_quiet_audio_silent() {
        let config = VoiceConfig {
            wake_acoustic: true,
            wake_word: "vikram".into(),
            ..Default::default()
        };
        let mut tap = AcousticWakeTap::from_config(&config);
        // Feed a quiet signal in awkward chunk sizes that do not line up with the 80 ms frame;
        // nothing crosses the gate, so no model is loaded and no hit is produced.
        let quiet = vec![0i16; 1600];
        for piece in quiet.chunks(331) {
            assert!(tap.feed_pcm16(piece, false).is_none());
        }
        assert!(tap.take_error().is_none());
        tap.reset();
        assert!(tap.feed_pcm16(&vec![0i16; 1280], false).is_none());
        assert!(tap.take_error().is_none());
    }

    #[test]
    fn live_tap_resamples_a_non_16k_configured_rate_without_error() {
        let config = VoiceConfig {
            wake_acoustic: true,
            wake_word: "vikram".into(),
            sample_rate: 48_000,
            ..Default::default()
        };
        let mut tap = AcousticWakeTap::from_config(&config);
        // 48 kHz microphone chunks buffered into 80 ms frames (3840 samples) and resampled.
        let quiet = vec![0i16; 3840];
        assert!(tap.feed_pcm16(&quiet[..1000], false).is_none());
        assert!(tap.feed_pcm16(&quiet[1000..], false).is_none());
        assert!(tap.take_error().is_none());
    }
}
