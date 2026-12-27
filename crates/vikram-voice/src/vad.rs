//! Energy-based voice activity detection with an adaptive noise floor.
//!
//! RMS over 10 ms frames. The gate is the measured quiet level of the take times a ratio, so a
//! steady fan or hum raises the gate instead of opening it; a run of voiced frames shorter than
//! `MIN_SPEECH_MS` is not a word. This still cannot separate speech from loud non-steady noise
//! (a door slam, music), which is why `docs/voice-plan.md` schedules a model-based VAD later.

use std::time::{Duration, Instant};

const FRAME_MS: u64 = 10;

/// RMS level of one arriving chunk, on the same 0..=1 scale `frame_rms` frames use. The
/// barge-in listen path reads levels chunk by chunk while a reply plays; a chunk is the
/// capture source's own quantum, so this is a level envelope, not a speech decision.
pub fn chunk_rms(pcm: &[i16]) -> f32 {
    if pcm.is_empty() {
        return 0.0;
    }
    let sum: f64 = pcm
        .iter()
        .map(|sample| {
            let value = *sample as f64 / i16::MAX as f64;
            value * value
        })
        .sum();
    (sum / pcm.len() as f64).sqrt() as f32
}

/// A barge-in gate over live chunk levels: sustained energy, not a loud moment.
///
/// Fed one RMS level per arriving chunk. Loud time accumulates only while chunks stay
/// over `gate`, and quiet time drains the credit at the same rate (a leaky bucket), so
/// the sparse transients of typing — a click every hundred-odd milliseconds — never
/// build up enough credit to fire, while a voice talking over playback, loud almost
/// continuously, reaches `sustain` of accumulated loud time in a few hundred
/// milliseconds even with natural dips between phonemes. A feed gap longer than
/// `sustain` (the caller paused feeding while playback was inaudible, or capture
/// stalled) expires the credit instead of crediting the whole gap to the last loud
/// chunk: stale loudness is not the operator starting to talk.
pub struct BargeGate {
    gate: f32,
    sustain: Duration,
    loud: Duration,
    last: Option<(Instant, bool)>,
    echo_estimate: f32,
    echo_scale: f32,
    echo_margin: f32,
}

impl BargeGate {
    pub fn new(gate: f32, sustain: Duration) -> Self {
        Self::with_echo_aware(gate, sustain, 0.0, 0.0)
    }

    /// Build an echo-aware barge-in gate that raises its effective threshold above
    /// a running estimate of the assistant's own playback level (`echo_estimate * echo_scale + echo_margin`).
    pub fn with_echo_aware(
        gate: f32,
        sustain: Duration,
        echo_scale: f32,
        echo_margin: f32,
    ) -> Self {
        Self {
            gate,
            sustain,
            loud: Duration::ZERO,
            last: None,
            echo_estimate: 0.0,
            echo_scale: echo_scale.max(0.0),
            echo_margin: echo_margin.max(0.0),
        }
    }

    /// Preset tuned for laptop microphones and open laptop speakers:
    /// low idle threshold (`0.006`), `200ms` sustain, and echo-aware speaker rejection.
    pub fn laptop() -> Self {
        Self::with_echo_aware(0.006, Duration::from_millis(200), 0.35, 0.012)
    }

    /// Drop accumulated loud credit, history and echo estimate; called on phase changes so
    /// stale energy from a previous state never fires a later gate decision.
    pub fn reset(&mut self) {
        self.loud = Duration::ZERO;
        self.last = None;
        self.echo_estimate = 0.0;
    }

    /// Current effective threshold including the running speaker-echo estimate.
    pub fn effective_gate(&self) -> f32 {
        let echo_gate = if self.echo_estimate > 0.001 && (self.echo_scale > 0.0 || self.echo_margin > 0.0) {
            self.echo_estimate * self.echo_scale + self.echo_margin
        } else {
            0.0
        };
        self.gate.max(echo_gate)
    }

    /// Offer one chunk's level at `now`. True once accumulated loud time reaches the
    /// sustain the gate was built with, and on every later feed while it stays there.
    pub fn feed(&mut self, rms: f32, now: Instant) -> bool {
        self.feed_with_output(rms, 0.0, now)
    }

    /// Offer one chunk's mic RMS alongside the current assistant playback level (`output_rms`).
    pub fn feed_with_output(&mut self, rms: f32, output_rms: f32, now: Instant) -> bool {
        let out = if output_rms.is_finite() {
            output_rms.clamp(0.0, 1.0)
        } else {
            0.0
        };
        // Fast attack so sudden TTS syllables raise the echo floor immediately;
        // slower release so room reverberation tail doesn't drop the gate too early.
        let alpha = if out > self.echo_estimate { 0.35 } else { 0.08 };
        self.echo_estimate = (1.0 - alpha) * self.echo_estimate + alpha * out;

        let above = rms > self.effective_gate();
        if let Some((previous_at, previous_above)) = self.last {
            let gap = now.saturating_duration_since(previous_at);
            if gap > self.sustain {
                self.loud = Duration::ZERO;
            } else if previous_above {
                self.loud += gap;
            } else {
                self.loud = self.loud.saturating_sub(gap);
            }
        }
        self.last = Some((now, above));
        self.loud >= self.sustain
    }
}

fn frame_rms(pcm: &[i16], frame: usize) -> Vec<f32> {
    pcm.chunks(frame)
        .map(|chunk| {
            let sum: f64 = chunk
                .iter()
                .map(|sample| {
                    let value = *sample as f64 / i16::MAX as f64;
                    value * value
                })
                .sum();
            (sum / chunk.len() as f64).sqrt() as f32
        })
        .collect()
}

/// The quiet level of a recording: the tenth percentile of frame energy. A fan, a hum or a
/// keyboard is steady, so it lands here and the gate rises above it.
pub fn noise_floor(frames: &[f32]) -> f32 {
    if frames.is_empty() {
        return 0.0;
    }
    let mut sorted = frames.to_vec();
    sorted.sort_by(|left, right| left.partial_cmp(right).unwrap_or(std::cmp::Ordering::Equal));
    let index = ((sorted.len() as f32 * 0.1) as usize).min(sorted.len() - 1);
    sorted[index]
}

/// A room this loud cannot be gated: playback, a fan at full speed or a clipped microphone puts
/// the whole take near full scale, so every frame looks voiced and the gate rises above the
/// speaker. Above this floor the honest answer is to say so, not to report "no speech".
pub const LOUD_FLOOR: f32 = 0.12;

/// Whether a take is so loud that energy gating cannot separate speech from background.
pub fn is_loud(pcm: &[i16], sample_rate: u16) -> bool {
    let frame = (sample_rate as usize * FRAME_MS as usize) / 1000;
    if pcm.is_empty() || frame == 0 {
        return false;
    }
    noise_floor(&frame_rms(pcm, frame)) >= LOUD_FLOOR
}

/// The level a frame must reach to be called voiced: above the noise floor by `FLOOR_RATIO`,
/// never below `absolute`.
pub fn speech_gate(frames: &[f32], absolute: f32, ratio: f32) -> f32 {
    (noise_floor(frames) * ratio).max(absolute)
}

/// Sample range of the first sustained speech run, extended by the hangover.
///
/// `None` means nothing in this recording was speech: either the whole take sat at the noise
/// floor (a fan, a hum, a keyboard) or it never stayed above the gate long enough to be a
/// word. Returning `None` here is what keeps a noise-only take from being sent to the model,
/// where it would be invented into a sentence.
pub fn detect_speech(
    pcm: &[i16],
    absolute: f32,
    ratio: f32,
    min_speech_ms: u64,
    hangover_ms: u64,
    sample_rate: u16,
) -> Option<(usize, usize)> {
    detect_speech_u32(
        pcm,
        absolute,
        ratio,
        min_speech_ms,
        hangover_ms,
        u32::from(sample_rate),
    )
}

pub(crate) fn detect_speech_u32(
    pcm: &[i16],
    absolute: f32,
    ratio: f32,
    min_speech_ms: u64,
    hangover_ms: u64,
    sample_rate: u32,
) -> Option<(usize, usize)> {
    if pcm.is_empty() || sample_rate == 0 {
        return None;
    }
    let frame = (sample_rate as usize * FRAME_MS as usize) / 1000;
    if frame == 0 {
        return None;
    }
    let frames = frame_rms(pcm, frame);
    let gate = speech_gate(&frames, absolute, ratio);
    let voiced: Vec<bool> = frames.iter().map(|rms| *rms >= gate).collect();
    let min_frames = (((min_speech_ms * u64::from(sample_rate)) / 1000) as usize / frame).max(1);
    let hangover_frames = ((hangover_ms * u64::from(sample_rate)) / 1000) as usize / frame;

    let mut start_frame = None;
    let mut run = 0usize;
    for (index, is_voiced) in voiced.iter().enumerate() {
        if *is_voiced {
            run += 1;
            if run >= min_frames {
                start_frame = Some(index + 1 - run);
                break;
            }
        } else {
            run = 0;
        }
    }
    let start_frame = start_frame?;

    let mut last_voiced = start_frame;
    let mut gap = 0usize;
    for (index, is_voiced) in voiced.iter().enumerate().skip(start_frame) {
        if *is_voiced {
            last_voiced = index;
            gap = 0;
        } else {
            gap += 1;
            if gap > hangover_frames {
                break;
            }
        }
    }

    let pre_roll_frames = ((40 * u64::from(sample_rate)) / 1000) as usize / frame;
    let start = start_frame.saturating_sub(pre_roll_frames) * frame;
    let end = ((last_voiced + 1 + hangover_frames) * frame).min(pcm.len());
    (start < end).then_some((start, end))
}

/// Whether `pcm` already holds a sustained speech run anywhere in it.
///
/// Used by capture to stop waiting for speech that has not started yet without waiting out the
/// whole take cap. Unlike [`detect_speech`], it needs no end pause: a single run of voiced frames
/// of at least `min_speech_ms` is enough.
pub fn speech_present(
    pcm: &[i16],
    absolute: f32,
    ratio: f32,
    min_speech_ms: u64,
    sample_rate: u16,
) -> bool {
    speech_present_u32(
        pcm,
        absolute,
        ratio,
        min_speech_ms,
        u32::from(sample_rate),
    )
}

pub(crate) fn speech_present_u32(
    pcm: &[i16],
    absolute: f32,
    ratio: f32,
    min_speech_ms: u64,
    sample_rate: u32,
) -> bool {
    if pcm.is_empty() || sample_rate == 0 {
        return false;
    }
    let frame = (sample_rate as usize * FRAME_MS as usize) / 1000;
    if frame == 0 {
        return false;
    }
    let frames = frame_rms(pcm, frame);
    let gate = speech_gate(&frames, absolute, ratio);
    let min_frames = (((min_speech_ms * u64::from(sample_rate)) / 1000) as usize / frame).max(1);
    let mut run = 0usize;
    for rms in frames {
        if rms >= gate {
            run += 1;
            if run >= min_frames {
                return true;
            }
        } else {
            run = 0;
        }
    }
    false
}

pub fn is_silent(pcm: &[i16], threshold: f32) -> bool {
    pcm.iter()
        .all(|sample| (*sample as f32 / i16::MAX as f32).abs() < threshold)
}

/// Returns the half-open sample range containing speech. `(0, 0)` means silence.
pub fn trim_silence(
    pcm: &[i16],
    threshold: f32,
    hangover_ms: u64,
    sample_rate: u16,
) -> (usize, usize) {
    if pcm.is_empty() || sample_rate == 0 {
        return (0, 0);
    }
    let frame = (sample_rate as usize * FRAME_MS as usize) / 1000;
    let hangover = ((hangover_ms * sample_rate as u64) / 1000) as usize / frame.max(1);
    let mut first = None;
    let mut last = None;
    for (index, chunk) in pcm.chunks(frame).enumerate() {
        let sum: f64 = chunk
            .iter()
            .map(|sample| {
                let value = *sample as f64 / i16::MAX as f64;
                value * value
            })
            .sum();
        let rms = (sum / chunk.len() as f64).sqrt() as f32;
        if rms >= threshold {
            if first.is_none() {
                first = Some(index * frame);
            }
            last = Some(((index + 1) * frame).min(pcm.len()));
        }
    }
    match (first, last) {
        (Some(start), Some(end)) if start < end => (start, (end + hangover * frame).min(pcm.len())),
        _ => (0, 0),
    }
}

/// Convert linear RMS (0..=1) to dBFS, clamped at `-120.0` dB.
pub fn rms_to_db(rms: f32) -> f32 {
    if !rms.is_finite() || rms <= 0.0 {
        return -120.0;
    }
    (20.0 * rms.max(1e-6).log10()).clamp(-120.0, 0.0)
}

/// Configuration for [`NoiseEscapeVad`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct NoiseEscapeConfig {
    /// Initial adaptive noise floor in dBFS.
    pub initial_noise_db: f32,
    /// Margin above `noise_db` required for speech energy.
    pub speech_margin_db: f32,
    /// Consecutive speech duration required to trigger [`NoiseEscapeEvent::SpeechStart`].
    pub start_ms: u64,
    /// Quiet duration below threshold required to close an utterance normally.
    pub hangover_ms: u64,
    /// Duration of steady post-speech noise before force-closing and raising `noise_db`.
    pub noise_escape_ms: u64,
    /// Maximum dB spread for post-speech audio to count as steady noise.
    pub noise_escape_band_db: f32,
    /// Minimum drop below peak speech dB for post-speech audio to be treated as background noise.
    pub noise_escape_drop_db: f32,
    /// EMA smoothing factor for adaptive noise floor updates (`0.05` => `0.95 * old + 0.05 * db`).
    pub noise_ema_alpha: f32,
}

impl NoiseEscapeConfig {
    /// Tuned for quiet/noisy laptop microphones: lower initial floor (`-60 dBFS`) and
    /// `8.5 dB` speech margin so soft speech opens the gate without triggering on fans.
    pub fn laptop() -> Self {
        Self {
            initial_noise_db: -60.0,
            speech_margin_db: 8.5,
            start_ms: 80,
            hangover_ms: 450,
            ..Self::default()
        }
    }
}

impl Default for NoiseEscapeConfig {
    fn default() -> Self {
        Self {
            initial_noise_db: -55.0,
            speech_margin_db: 10.0,
            start_ms: 90,
            hangover_ms: 500,
            noise_escape_ms: 750,
            noise_escape_band_db: 6.0,
            noise_escape_drop_db: 10.0,
            noise_ema_alpha: 0.05,
        }
    }
}

/// Frame-by-frame transition emitted by [`NoiseEscapeVad`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoiseEscapeEvent {
    Silence,
    SpeechStart,
    Speaking,
    SpeechEnd { noise_escaped: bool },
}

/// Adaptive energy VAD with steady-noise escape (inspired by Freefall's `EnergyVAD`).
///
/// Tracks an adaptive noise floor (`noise_db = 0.95 * noise_db + 0.05 * db`), requires
/// `start_ms` (90ms) of speech to open an utterance, and closes after `hangover_ms` (500ms)
/// of silence — or after `750ms` of steady post-speech noise within `6.0 dB` and at least
/// `10.0 dB` below peak speech, raising `noise_db` so steady fans/HVAC don't hold the mic open.
#[derive(Debug, Clone)]
pub struct NoiseEscapeVad {
    config: NoiseEscapeConfig,
    noise_db: f32,
    speaking: bool,
    speech_run_ms: u64,
    trigger_peak_db: f32,
    peak_speech_db: f32,
    hangover_elapsed_ms: u64,
    escape_elapsed_ms: u64,
    escape_min_db: f32,
    escape_max_db: f32,
}

impl Default for NoiseEscapeVad {
    fn default() -> Self {
        Self::new(NoiseEscapeConfig::default())
    }
}

impl NoiseEscapeVad {
    pub fn new(config: NoiseEscapeConfig) -> Self {
        Self {
            noise_db: config.initial_noise_db,
            config,
            speaking: false,
            speech_run_ms: 0,
            trigger_peak_db: f32::NEG_INFINITY,
            peak_speech_db: f32::NEG_INFINITY,
            hangover_elapsed_ms: 0,
            escape_elapsed_ms: 0,
            escape_min_db: f32::INFINITY,
            escape_max_db: f32::NEG_INFINITY,
        }
    }

    pub fn noise_db(&self) -> f32 {
        self.noise_db
    }

    pub fn is_speaking(&self) -> bool {
        self.speaking
    }

    pub fn peak_speech_db(&self) -> f32 {
        self.peak_speech_db
    }

    /// Process one frame given its level in dBFS and duration in milliseconds.
    pub fn feed_db(&mut self, db: f32, frame_ms: u64) -> NoiseEscapeEvent {
        let db = if db.is_finite() {
            db.clamp(-120.0, 0.0)
        } else {
            -120.0
        };
        let threshold = self.noise_db + self.config.speech_margin_db;

        if !self.speaking {
            if db >= threshold {
                self.speech_run_ms += frame_ms;
                self.trigger_peak_db = self.trigger_peak_db.max(db);
                if self.speech_run_ms >= self.config.start_ms {
                    self.speaking = true;
                    self.peak_speech_db = self.trigger_peak_db;
                    self.hangover_elapsed_ms = 0;
                    self.reset_escape_window();
                    return NoiseEscapeEvent::SpeechStart;
                }
            } else {
                self.speech_run_ms = 0;
                self.trigger_peak_db = f32::NEG_INFINITY;
                let alpha = self.config.noise_ema_alpha;
                self.noise_db = (1.0 - alpha) * self.noise_db + alpha * db;
            }
            return NoiseEscapeEvent::Silence;
        }

        self.peak_speech_db = self.peak_speech_db.max(db);

        if db < threshold {
            self.hangover_elapsed_ms += frame_ms;
            if self.hangover_elapsed_ms >= self.config.hangover_ms {
                self.close_utterance();
                return NoiseEscapeEvent::SpeechEnd {
                    noise_escaped: false,
                };
            }
        } else {
            self.hangover_elapsed_ms = 0;
        }

        if db <= self.peak_speech_db - self.config.noise_escape_drop_db {
            let new_min = self.escape_min_db.min(db);
            let new_max = self.escape_max_db.max(db);
            if new_max - new_min <= self.config.noise_escape_band_db {
                self.escape_min_db = new_min;
                self.escape_max_db = new_max;
                self.escape_elapsed_ms += frame_ms;
                if self.escape_elapsed_ms >= self.config.noise_escape_ms {
                    self.noise_db = self.noise_db.max(self.escape_max_db);
                    self.close_utterance();
                    return NoiseEscapeEvent::SpeechEnd {
                        noise_escaped: true,
                    };
                }
            } else {
                self.escape_min_db = db;
                self.escape_max_db = db;
                self.escape_elapsed_ms = frame_ms;
            }
        } else {
            self.reset_escape_window();
        }

        NoiseEscapeEvent::Speaking
    }

    /// Process one frame given its linear RMS (`0..=1`) and duration in milliseconds.
    pub fn feed_rms(&mut self, rms: f32, frame_ms: u64) -> NoiseEscapeEvent {
        self.feed_db(rms_to_db(rms), frame_ms)
    }

    /// Process a PCM chunk at `sample_rate` Hz.
    pub fn feed_pcm(&mut self, pcm: &[i16], sample_rate: u16) -> NoiseEscapeEvent {
        if pcm.is_empty() || sample_rate == 0 {
            return if self.speaking {
                NoiseEscapeEvent::Speaking
            } else {
                NoiseEscapeEvent::Silence
            };
        }
        let frame_ms = ((pcm.len() as u64) * 1000 / sample_rate as u64).max(1);
        self.feed_rms(chunk_rms(pcm), frame_ms)
    }

    fn reset_escape_window(&mut self) {
        self.escape_elapsed_ms = 0;
        self.escape_min_db = f32::INFINITY;
        self.escape_max_db = f32::NEG_INFINITY;
    }

    fn close_utterance(&mut self) {
        self.speaking = false;
        self.speech_run_ms = 0;
        self.trigger_peak_db = f32::NEG_INFINITY;
        self.peak_speech_db = f32::NEG_INFINITY;
        self.hangover_elapsed_ms = 0;
        self.reset_escape_window();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(samples: usize) -> Vec<i16> {
        (0..samples)
            .map(|i| {
                let phase = (i as f64 * 0.08).sin();
                (phase * i16::MAX as f64 * 0.5) as i16
            })
            .collect()
    }

    #[test]
    fn silence_trims_to_nothing() {
        let pcm = vec![0i16; 16_000];
        assert!(is_silent(&pcm, 0.01));
        assert_eq!(trim_silence(&pcm, 0.01, 200, 16_000), (0, 0));
    }

    #[test]
    fn speech_in_the_middle_is_kept_with_hangover() {
        let mut pcm = vec![0i16; 1_600];
        pcm.extend_from_slice(&tone(1_600));
        pcm.extend_from_slice(&vec![0i16; 1_600]);
        let (start, end) = trim_silence(&pcm, 0.01, 100, 16_000);
        assert_eq!(start, 1_600);
        assert!(end > 3_200, "hangover should extend past the tone: {end}");
        assert!(end <= pcm.len());
    }

    #[test]
    fn zero_sample_rate_is_not_a_panic() {
        assert_eq!(trim_silence(&tone(100), 0.01, 100, 0), (0, 0));
    }

    fn steady(amplitude: f32, samples: usize) -> Vec<i16> {
        let peak = (i16::MAX as f32 * amplitude) as i16;
        (0..samples)
            .map(|i| if (i / 8) % 2 == 0 { peak } else { -peak })
            .collect()
    }

    #[test]
    fn a_steady_fan_is_not_speech() {
        let pcm = steady(0.2, 16_000);
        assert_eq!(detect_speech(&pcm, 0.01, 2.5, 250, 200, 16_000), None);
    }

    #[test]
    fn a_short_click_is_not_speech() {
        let mut pcm = vec![0i16; 4_000];
        pcm.extend_from_slice(&steady(0.4, 800));
        pcm.extend_from_slice(&vec![0i16; 4_000]);
        assert_eq!(detect_speech(&pcm, 0.01, 2.5, 250, 200, 16_000), None);
    }

    #[test]
    fn a_word_over_room_noise_is_speech() {
        let mut pcm = steady(0.002, 4_800);
        pcm.extend_from_slice(&steady(0.15, 8_000));
        pcm.extend_from_slice(&steady(0.002, 4_800));
        let (start, end) =
            detect_speech(&pcm, 0.01, 2.5, 250, 200, 16_000).expect("speech expected");
        assert!(start >= 4_000, "leading noise should be trimmed: {start}");
        assert!(start <= 5_000, "speech starts around 4800 samples: {start}");
        assert!(end >= 12_800, "the word must be inside the range: {end}");
    }

    #[test]
    fn the_gate_follows_a_loud_room() {
        let quiet = vec![0.001f32; 100];
        let loud = vec![0.05f32; 100];
        assert!(speech_gate(&loud, 0.01, 2.5) > speech_gate(&quiet, 0.01, 2.5));
        assert!(
            speech_gate(&quiet, 0.01, 2.5) >= 0.01,
            "absolute floor still applies"
        );
    }

    #[test]
    fn speech_present_detects_a_run_without_an_end_pause() {
        let mut pcm = steady(0.002, 4_800);
        assert!(!speech_present(&pcm, 0.01, 2.5, 250, 16_000));
        pcm.extend_from_slice(&steady(0.15, 8_000));
        assert!(speech_present(&pcm, 0.01, 2.5, 250, 16_000));
        assert!(!speech_present(&pcm, 0.01, 2.5, 2_000, 16_000));
    }

    #[test]
    fn a_single_loud_chunk_does_not_barge_in() {
        let mut gate = BargeGate::new(0.02, Duration::from_millis(300));
        let start = Instant::now();
        assert!(!gate.feed(0.5, start));
        assert!(!gate.feed(0.001, start + Duration::from_millis(20)));
    }

    #[test]
    fn typing_clicks_do_not_accumulate_into_a_barge_in() {
        // Rapid typing: one loud chunk every 150 ms, quiet in between. The leak drains
        // each click's credit long before the next lands.
        let mut gate = BargeGate::new(0.02, Duration::from_millis(300));
        let start = Instant::now();
        let mut fired = false;
        for click in 0..20 {
            let click_at = start + Duration::from_millis(click * 150);
            fired |= gate.feed(0.4, click_at);
            fired |= gate.feed(0.001, click_at + Duration::from_millis(20));
            fired |= gate.feed(0.001, click_at + Duration::from_millis(100));
        }
        assert!(
            !fired,
            "sparse keypress transients must never trip the gate"
        );
    }

    #[test]
    fn sustained_voice_over_playback_barges_in() {
        let mut gate = BargeGate::new(0.02, Duration::from_millis(300));
        let start = Instant::now();
        let mut fired_at = None;
        for step in 0..30 {
            let now = start + Duration::from_millis(step * 20);
            if gate.feed(0.3, now) {
                fired_at = Some(step * 20);
                break;
            }
        }
        let fired_at = fired_at.expect("continuous loud must reach the sustain");
        assert!(
            (300..=400).contains(&fired_at),
            "fires at about the sustain, not before: {fired_at} ms"
        );
    }

    #[test]
    fn a_brief_dip_between_phonemes_does_not_spend_the_credit() {
        let mut gate = BargeGate::new(0.02, Duration::from_millis(300));
        let start = Instant::now();
        let mut fired = false;
        // 200 ms loud, a 60 ms dip, then loud again: the dip leaks only its own length.
        for step in 0..30 {
            let rms = if (10..13).contains(&step) { 0.001 } else { 0.3 };
            fired |= gate.feed(rms, start + Duration::from_millis(step * 20));
        }
        assert!(fired, "voice with a natural dip still barges in");
    }

    #[test]
    fn a_long_feed_gap_expires_stale_loud_credit() {
        // Loud, then the caller stops feeding for a second (playback inaudible), then
        // one loud chunk: that chunk alone is a transient, not 300 ms of talk.
        let mut gate = BargeGate::new(0.02, Duration::from_millis(300));
        let start = Instant::now();
        for step in 0..10 {
            assert!(!gate.feed(0.3, start + Duration::from_millis(step * 20)));
        }
        let resumed = start + Duration::from_millis(1_200);
        assert!(!gate.feed(0.3, resumed));
        assert!(!gate.feed(0.001, resumed + Duration::from_millis(20)));
    }

    #[test]
    fn a_loud_room_is_reported_as_too_loud_to_gate() {
        assert!(
            !is_loud(&vec![200i16; 16_000], 16_000),
            "a quiet room is fine"
        );
        assert!(
            is_loud(&vec![12_000i16; 16_000], 16_000),
            "playback or a clipped mic puts the floor above LOUD_FLOOR"
        );
        assert!(!is_loud(&[], 16_000), "an empty take is not loud");
    }

    #[test]
    fn noise_escape_vad_triggers_after_start_ms_and_adapts_noise_floor() {
        let mut vad = NoiseEscapeVad::default();
        let initial = vad.noise_db();

        // Quiet frames adapt noise_db via 0.95 * noise_db + 0.05 * db.
        assert_eq!(vad.feed_db(-50.0, 30), NoiseEscapeEvent::Silence);
        let expected = 0.95 * initial + 0.05 * -50.0;
        assert!((vad.noise_db() - expected).abs() < 1e-4);

        // Brief 60ms burst (< 90ms start_ms) does not open an utterance.
        assert_eq!(vad.feed_db(-20.0, 30), NoiseEscapeEvent::Silence);
        assert_eq!(vad.feed_db(-20.0, 30), NoiseEscapeEvent::Silence);
        assert!(!vad.is_speaking());

        // Silence resets the trigger run.
        assert_eq!(vad.feed_db(-55.0, 30), NoiseEscapeEvent::Silence);

        // Sustained 90ms speech opens the utterance on the 3rd 30ms frame.
        assert_eq!(vad.feed_db(-20.0, 30), NoiseEscapeEvent::Silence);
        assert_eq!(vad.feed_db(-20.0, 30), NoiseEscapeEvent::Silence);
        assert_eq!(vad.feed_db(-20.0, 30), NoiseEscapeEvent::SpeechStart);
        assert!(vad.is_speaking());
    }

    #[test]
    fn noise_escape_vad_closes_on_hangover_ms() {
        let mut vad = NoiseEscapeVad::default();
        for _ in 0..3 {
            vad.feed_db(-20.0, 30);
        }
        assert!(vad.is_speaking());

        // 480ms of quiet (< 500ms hangover_ms) keeps the utterance open.
        for _ in 0..16 {
            assert_eq!(vad.feed_db(-60.0, 30), NoiseEscapeEvent::Speaking);
        }
        assert!(vad.is_speaking());

        // Reaching 500ms closes normally without noise escape.
        assert_eq!(
            vad.feed_db(-60.0, 20),
            NoiseEscapeEvent::SpeechEnd {
                noise_escaped: false
            }
        );
        assert!(!vad.is_speaking());
    }

    #[test]
    fn noise_escape_vad_escapes_steady_fan_and_raises_noise_db() {
        let mut vad = NoiseEscapeVad::default();
        // Start speech at -15 dB (peak_speech_db = -15.0).
        for _ in 0..3 {
            vad.feed_db(-15.0, 30);
        }
        assert!(vad.is_speaking());
        let noise_before = vad.noise_db();

        // Steady HVAC/fan at -36..-33 dB:
        // - Above speech threshold (-55 + 10 = -45 dB), so normal hangover won't close it.
        // - >= 10 dB below peak speech (-15 - 10 = -25 dB).
        // - Spread is 3 dB (<= 6.0 dB).
        let fan_levels = [-35.0, -34.0, -36.0, -33.0, -35.0];
        for step in 0..24 {
            let db = fan_levels[step % fan_levels.len()];
            assert_eq!(vad.feed_db(db, 30), NoiseEscapeEvent::Speaking);
        }
        // 24 * 30 = 720ms; next 30ms frame reaches 750ms and triggers noise escape.
        assert_eq!(
            vad.feed_db(-34.0, 30),
            NoiseEscapeEvent::SpeechEnd {
                noise_escaped: true
            }
        );
        assert!(!vad.is_speaking());
        assert!(
            vad.noise_db() > noise_before && vad.noise_db() >= -33.0,
            "noise_db should rise to cover the steady fan: {}",
            vad.noise_db()
        );

        // Subsequent fan frames no longer re-open the mic.
        assert_eq!(vad.feed_db(-34.0, 30), NoiseEscapeEvent::Silence);
        assert!(!vad.is_speaking());
    }

    #[test]
    fn echo_aware_barge_gate_ignores_tts_echo_and_allows_real_voice() {
        let mut gate = BargeGate::laptop();
        let t0 = Instant::now();

        // Assistant speaking loudly on laptop speakers (output_rms = 0.50);
        // mic picks up ~0.08 acoustic echo. Must NOT barge in.
        for i in 0..20 {
            let now = t0 + Duration::from_millis(i * 25);
            assert!(
                !gate.feed_with_output(0.08, 0.50, now),
                "TTS echo at step {i} must not self-interrupt (effective_gate={})",
                gate.effective_gate()
            );
        }

        // Real user speaks clearly over the laptop speakers (mic_rms = 0.28) for >200ms.
        let t1 = t0 + Duration::from_millis(550);
        let mut barged = false;
        for i in 0..12 {
            let now = t1 + Duration::from_millis(i * 25);
            if gate.feed_with_output(0.28, 0.50, now) {
                barged = true;
                break;
            }
        }
        assert!(barged, "sustained user voice above echo must barge in");
    }

    #[test]
    fn laptop_barge_gate_triggers_on_quiet_mic_when_assistant_silent() {
        let mut gate = BargeGate::laptop();
        let t0 = Instant::now();
        // Quiet laptop mic speech (~0.010 RMS) while assistant is silent (output_rms = 0.0).
        assert!(!gate.feed_with_output(0.010, 0.0, t0));
        assert!(!gate.feed_with_output(0.010, 0.0, t0 + Duration::from_millis(100)));
        assert!(gate.feed_with_output(0.010, 0.0, t0 + Duration::from_millis(210)));
    }
}
