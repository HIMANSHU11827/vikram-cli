//! Acoustic echo cancellation for the voice pipeline.
//!
//! `AecProcessor` wraps the pure-Rust WebRTC Audio Processing port in [`sonora`] (AEC3) in a
//! small mono processor. It takes the assistant's playback as a *render* reference, feeds it
//! into the echo canceller as 10 ms frames (resampling from the playback device's rate to the
//! capture rate when they differ), and returns the capture stream with the speaker's own voice
//! subtracted:
//!
//! ```text
//! render (what the speaker is playing) ──► sonora AEC3 reference
//! capture (what the microphone hears)  ──► sonora AEC3 ──► echo-reduced capture
//! ```
//!
//! The barge-in monitor uses this so the assistant's own TTS does not look like the operator
//! speaking, and so the pre-roll handed to the next listen is the operator's speech without the
//! reply bleeding into it.
//!
//! [`RenderReference`] is the shared hand-off between the playback callback (writer) and the
//! monitor (reader): a bounded ring of the most recently played mono samples plus its rate. The
//! playback callback never blocks on it (`try_lock` / bounded push), and a stopped or slow
//! monitor can only ever read the latest window.

use crate::{Result, VoiceError};
use sonora::config::{
    AdaptiveDigital, EchoCanceller, GainController2, NoiseSuppression, NoiseSuppressionLevel,
};
use sonora::{AudioProcessing, Config, StreamConfig};
use std::collections::VecDeque;

/// Frames handed to sonora are 10 ms long; this is the WebRTC APM contract.
const FRAME_MS: u32 = 10;

/// The sample-rate range sonora accepts (its `MIN_SAMPLE_RATE`..=`MAX_SAMPLE_RATE`).
const MIN_RATE_HZ: u32 = 8_000;
const MAX_RATE_HZ: u32 = 384_000;

/// How much playback audio a [`RenderReference`] keeps by default: enough for the AEC's
/// adaptive filter and a slow monitor, small enough to stay in L2.
pub const DEFAULT_RENDER_REFERENCE_SECS: f32 = 2.0;

/// Which optional stages run in the echo canceller alongside AEC3.
///
/// Echo cancellation itself is always on when this config is handed to an [`AecProcessor`] or
/// `BargeMonitor::start_with_aec`. Noise suppression and AGC are opt-in: they change the
/// signal the gate measures, so an operator turns them on deliberately.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AecConfig {
    /// Run AEC3 echo cancellation. `false` makes the processor (and `start_with_aec`) a
    /// passthrough, which is the same behaviour as the plain non-AEC barge monitor.
    pub enabled: bool,
    /// Run background noise suppression (moderate) after echo cancellation.
    pub noise_suppression: bool,
    /// Run AGC2's adaptive digital gain after echo cancellation.
    pub agc: bool,
}

impl Default for AecConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            noise_suppression: false,
            agc: false,
        }
    }
}

impl AecConfig {
    /// AEC off: the capture stream passes through unchanged (no echo cancellation).
    pub fn disabled() -> Self {
        Self {
            enabled: false,
            noise_suppression: false,
            agc: false,
        }
    }

    /// Enable or disable moderate noise suppression after echo cancellation.
    pub fn with_noise_suppression(mut self, enabled: bool) -> Self {
        self.noise_suppression = enabled;
        self
    }

    /// Enable or disable AGC2's adaptive digital gain after echo cancellation.
    pub fn with_agc(mut self, enabled: bool) -> Self {
        self.agc = enabled;
        self
    }
}

/// A bounded ring of recent playback (render) samples shared between the output callback and
/// the echo canceller.
///
/// The writer pushes the mono samples it just handed to the device, at the device's sample
/// rate; the reader (`BargeMonitor`'s `AecProcessor` feed) drains what is new since its cursor
/// with [`RenderReference::read_since`]. The ring is bounded: once `capacity` samples are held,
/// the oldest are dropped, so a stalled reader loses history rather than growing memory.
///
/// Absolute sample positions (`total_pushed`, `dropped`) never decrease, including across
/// [`RenderReference::clear`] and rate changes, so a reader's cursor only ever needs to clamp
/// to the bounds the ring reports.
#[derive(Debug)]
pub struct RenderReference {
    ring: VecDeque<f32>,
    /// Ring length in samples, sized to hold `capacity_secs` at `sample_rate`.
    capacity: usize,
    /// How many seconds of audio the ring is sized for; kept so a rate change can rescale the
    /// capacity and keep the same duration.
    capacity_secs: f32,
    /// Sample rate of the samples in the ring (updated by [`Self::push_with_rate`]).
    sample_rate: u32,
    /// Absolute index one past the newest sample ever pushed.
    total_pushed: u64,
    /// Absolute index of the oldest sample currently held in the ring.
    dropped: u64,
}

impl RenderReference {
    /// A ring holding `max_seconds` of audio at `sample_rate`. The rate is updated by the
    /// writer through [`Self::push_with_rate`] (and the ring rescaled to keep the duration) when
    /// the actual output device runs at a different rate.
    pub fn new(sample_rate: u32, max_seconds: f32) -> Self {
        let rate = sample_rate.max(1);
        let secs = max_seconds.max(0.001);
        let capacity = ((rate as f32) * secs).ceil().max(1.0) as usize;
        Self::with_capacity_secs(rate, capacity, secs)
    }

    /// A ring holding exactly `capacity_samples` samples at `sample_rate`.
    pub fn with_capacity(sample_rate: u32, capacity_samples: usize) -> Self {
        let rate = sample_rate.max(1);
        let capacity = capacity_samples.max(1);
        let secs = capacity as f32 / rate as f32;
        Self::with_capacity_secs(rate, capacity, secs)
    }

    fn with_capacity_secs(sample_rate: u32, capacity: usize, capacity_secs: f32) -> Self {
        Self {
            ring: VecDeque::with_capacity(capacity),
            capacity,
            capacity_secs,
            sample_rate,
            total_pushed: 0,
            dropped: 0,
        }
    }

    /// The sample rate of the samples currently in the ring (the playback device's rate after
    /// the writer has pushed).
    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    /// The maximum number of samples the ring holds.
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// The number of samples currently held.
    pub fn len(&self) -> usize {
        self.ring.len()
    }

    /// True when the ring holds no samples.
    pub fn is_empty(&self) -> bool {
        self.ring.is_empty()
    }

    /// Absolute index one past the newest sample pushed.
    pub fn total_pushed(&self) -> u64 {
        self.total_pushed
    }

    /// Absolute index of the oldest sample currently held.
    pub fn dropped(&self) -> u64 {
        self.dropped
    }

    /// Push mono playback samples at the ring's current rate. Non-finite samples become silence.
    pub fn push(&mut self, samples: &[f32]) {
        if samples.is_empty() {
            return;
        }
        if samples.len() >= self.capacity {
            // Only the newest `capacity` samples survive; everything older is dropped.
            let keep_from = samples.len() - self.capacity;
            self.ring.clear();
            self.ring
                .extend(samples[keep_from..].iter().map(|s| sanitize(*s)));
            let dropped_now = keep_from as u64;
            self.dropped = self.total_pushed + dropped_now;
            self.total_pushed += samples.len() as u64;
            return;
        }
        for &sample in samples {
            if self.ring.len() == self.capacity {
                self.ring.pop_front();
                self.dropped += 1;
            }
            self.ring.push_back(sanitize(sample));
        }
        self.total_pushed += samples.len() as u64;
    }

    /// Push mono playback samples tagged with the rate they were played at (the output device's
    /// rate). When the rate differs from the ring's, the buffered samples are discarded (they
    /// belong to another timeline) and the capacity is rescaled to keep the same duration.
    pub fn push_with_rate(&mut self, samples: &[f32], sample_rate: u32) {
        if sample_rate != 0 && sample_rate != self.sample_rate {
            let rescaled = ((self.capacity as f64)
                * (f64::from(sample_rate) / f64::from(self.sample_rate.max(1))))
            .ceil()
            .max(1.0) as usize;
            self.capacity = rescaled;
            self.capacity_secs = rescaled as f32 / sample_rate as f32;
            self.sample_rate = sample_rate;
            self.ring.clear();
            self.ring
                .reserve(rescaled.saturating_sub(self.ring.capacity()));
            // Keep the timeline monotonic; the cleared range is simply never read.
            self.dropped = self.total_pushed;
        }
        self.push(samples);
    }

    /// Discard the buffered samples, keeping the absolute timeline monotonic (a reader's cursor
    /// will resume at the next sample pushed).
    pub fn clear(&mut self) {
        self.ring.clear();
        self.dropped = self.total_pushed;
    }

    /// A copy of every sample currently held, oldest first.
    pub fn snapshot(&self) -> Vec<f32> {
        self.ring.iter().copied().collect()
    }

    /// Copy every sample pushed since `cursor` into `out` (cleared first) and advance `cursor`
    /// to the newest pushed sample. If the ring overflowed past the cursor, only the retained
    /// tail is returned. Reuses `out`'s allocation so the reader does not allocate per chunk.
    pub fn read_since(&mut self, cursor: &mut u64, out: &mut Vec<f32>) {
        out.clear();
        // A cursor ahead of `total_pushed` means the timeline was reset from under the reader
        // (only possible if a writer was swapped); restart at the oldest retained sample.
        let start = (*cursor).min(self.total_pushed).max(self.dropped);
        let end = self.total_pushed;
        if start < end {
            let first = (start - self.dropped) as usize;
            let count = (end - start) as usize;
            let ring = self.ring.make_contiguous();
            let first = first.min(ring.len());
            let last = (first + count).min(ring.len());
            out.reserve(last - first);
            out.extend_from_slice(&ring[first..last]);
        }
        *cursor = end;
    }
}

fn sanitize(sample: f32) -> f32 {
    if sample.is_finite() {
        sample.clamp(-1.0, 1.0)
    } else {
        0.0
    }
}

/// Streaming linear-interpolation resampler for mono f32 render audio.
///
/// Keeps the last input sample between calls so chunk boundaries do not introduce a click, and
/// returns only whole output samples that can be interpolated right now (one input sample of
/// lookahead is retained).
struct LinearResampler {
    step: f64,
    pos: f64,
    pending: Vec<f32>,
}

impl LinearResampler {
    fn new(from_rate: u32, to_rate: u32) -> Self {
        Self {
            step: f64::from(from_rate) / f64::from(to_rate.max(1)),
            pos: 0.0,
            pending: Vec::new(),
        }
    }

    fn process_into(&mut self, input: &[f32], out: &mut Vec<f32>) {
        self.pending.extend(input.iter().map(|s| sanitize(*s)));
        if self.pending.is_empty() {
            return;
        }
        loop {
            let index = self.pos.floor() as usize;
            if index + 1 >= self.pending.len() {
                break;
            }
            let frac = (self.pos - index as f64) as f32;
            let left = self.pending[index];
            let right = self.pending[index + 1];
            out.push(left + (right - left) * frac);
            self.pos += self.step;
        }
        // Drop everything fully behind `pos`, retaining the sample the next interpolation starts
        // from (if any input has arrived).
        let keep_from = (self.pos.floor() as usize).min(self.pending.len().saturating_sub(1));
        if keep_from > 0 {
            self.pending.drain(..keep_from);
            self.pos -= keep_from as f64;
        }
    }
}

/// A mono acoustic echo canceller around sonora's [`AudioProcessing`].
///
/// Feed playback audio to [`Self::push_render`] as it is played and microphone audio to
/// [`Self::process_capture`]; the latter returns the echo-reduced capture audio in 10 ms
/// quanta. Arbitrary chunk sizes are accepted on both sides; samples that do not yet fill a
/// 10 ms frame are held for the next call. When `render_rate` differs from `capture_rate`,
/// render audio is linearly resampled to the capture rate before it reaches the canceller.
///
/// The processor is intentionally not `Clone` and owns its sonora instance; one instance
/// belongs to one monitor/thread.
pub struct AecProcessor {
    apm: AudioProcessing,
    capture_rate: u32,
    render_rate: u32,
    frame_samples: usize,
    config: AecConfig,
    /// Capture samples not yet forming a full 10 ms frame.
    capture_pending: Vec<f32>,
    /// Render samples (already at the capture rate) not yet forming a full 10 ms frame.
    render_pending: Vec<f32>,
    /// Render resampler; `None` when the rates already match.
    resampler: Option<LinearResampler>,
    /// Reusable frame output buffer for the render feed (sonora requires a destination).
    render_out: Vec<f32>,
    /// Reusable 10 ms capture input frame.
    capture_in: Vec<f32>,
    /// Reusable 10 ms capture output frame.
    capture_out: Vec<f32>,
}

impl AecProcessor {
    /// A processor with default [`AecConfig`] (AEC3 on, noise suppression and AGC off).
    ///
    /// `capture_rate` is the microphone stream rate; `render_rate` is the playback device rate.
    /// Both must be in `8000..=384000` Hz, the range sonora accepts.
    pub fn new(capture_rate: u32, render_rate: u32) -> Result<Self> {
        Self::with_config(capture_rate, render_rate, AecConfig::default())
    }

    /// As [`Self::new`], with explicit optional stages.
    pub fn with_config(capture_rate: u32, render_rate: u32, config: AecConfig) -> Result<Self> {
        for (label, rate) in [("capture", capture_rate), ("render", render_rate)] {
            if !(MIN_RATE_HZ..=MAX_RATE_HZ).contains(&rate) {
                return Err(VoiceError::Config(format!(
                    "aec: unsupported {label} sample rate {rate} Hz (sonora accepts \
                     {MIN_RATE_HZ}..={MAX_RATE_HZ})"
                )));
            }
        }
        let capture_config = StreamConfig::new(capture_rate, 1);
        // Render is resampled to the capture rate before it reaches the canceller, so both
        // sides of the processor speak one rate and one 10 ms frame size.
        let render_config = capture_config;
        let mut processing = Config::default();
        if config.enabled {
            processing.echo_canceller = Some(EchoCanceller::default());
        }
        if config.noise_suppression {
            processing.noise_suppression = Some(NoiseSuppression {
                level: NoiseSuppressionLevel::Moderate,
                ..Default::default()
            });
        }
        if config.agc {
            processing.gain_controller2 = Some(GainController2 {
                adaptive_digital: Some(AdaptiveDigital::default()),
                ..Default::default()
            });
        }
        let apm = AudioProcessing::builder()
            .config(processing)
            .capture_config(capture_config)
            .render_config(render_config)
            .build();
        let frame_samples =
            ((u64::from(capture_rate) * u64::from(FRAME_MS)) / 1_000).max(1) as usize;
        Ok(Self {
            apm,
            capture_rate,
            render_rate,
            frame_samples,
            config,
            capture_pending: Vec::with_capacity(frame_samples),
            render_pending: Vec::with_capacity(frame_samples),
            resampler: (render_rate != capture_rate)
                .then(|| LinearResampler::new(render_rate, capture_rate)),
            render_out: vec![0.0; frame_samples],
            capture_in: vec![0.0; frame_samples],
            capture_out: vec![0.0; frame_samples],
        })
    }

    /// The microphone rate the processor was built for.
    pub fn capture_rate(&self) -> u32 {
        self.capture_rate
    }

    /// The playback rate the processor was built for.
    pub fn render_rate(&self) -> u32 {
        self.render_rate
    }

    /// Samples per 10 ms frame at the capture rate.
    pub fn frame_samples(&self) -> usize {
        self.frame_samples
    }

    /// The processing configuration in use.
    pub fn config(&self) -> AecConfig {
        self.config
    }

    /// Feed the assistant's playback audio (mono, at `render_rate`) into the canceller's
    /// reference. Arbitrary chunk sizes are buffered into 10 ms frames; the final partial frame
    /// is held until more playback arrives. No-op when AEC is disabled.
    pub fn push_render(&mut self, samples: &[f32]) {
        if !self.config.enabled || samples.is_empty() {
            return;
        }
        let before = self.render_pending.len();
        match self.resampler.as_mut() {
            Some(resampler) => resampler.process_into(samples, &mut self.render_pending),
            None => self
                .render_pending
                .extend(samples.iter().map(|s| sanitize(*s))),
        }
        if self.render_pending.len() == before {
            // Not enough input for even one resampled sample yet.
            return;
        }
        let frame = self.frame_samples;
        let mut consumed = 0;
        while self.render_pending.len() - consumed >= frame {
            let end = consumed + frame;
            let ok = self
                .apm
                .process_render_f32(
                    &[&self.render_pending[consumed..end]],
                    &mut [&mut self.render_out[..frame]],
                )
                .is_ok();
            if !ok {
                self.render_out[..frame].copy_from_slice(&self.render_pending[consumed..end]);
            }
            consumed = end;
        }
        if consumed > 0 {
            self.render_pending.drain(..consumed);
        }
    }

    /// Process microphone audio (mono, at `capture_rate`), returning the echo-reduced samples
    /// for the completed 10 ms frames. The returned vector may be shorter than `samples` by up
    /// to one frame minus one sample; the remainder is held for the next call. No-op
    /// (passthrough) when AEC is disabled.
    pub fn process_capture(&mut self, samples: &[f32]) -> Vec<f32> {
        if samples.is_empty() {
            return Vec::new();
        }
        let frame = self.frame_samples;
        if !self.config.enabled {
            // Passthrough still goes through the frame buffering contract so callers see one
            // consistent length rule: whole 10 ms frames out, remainder held.
            self.capture_pending
                .extend(samples.iter().map(|s| sanitize(*s)));
            let complete = self.capture_pending.len() / frame * frame;
            if complete == 0 {
                return Vec::new();
            }
            let out: Vec<f32> = self.capture_pending[..complete].to_vec();
            self.capture_pending.drain(..complete);
            return out;
        }
        self.capture_pending
            .extend(samples.iter().map(|s| sanitize(*s)));
        let frames = self.capture_pending.len() / frame;
        if frames == 0 {
            return Vec::new();
        }
        let mut out = Vec::with_capacity(frames * frame);
        let mut consumed = 0;
        for _ in 0..frames {
            let end = consumed + frame;
            self.capture_in
                .copy_from_slice(&self.capture_pending[consumed..end]);
            let ok = self
                .apm
                .process_capture_f32(
                    &[&self.capture_in[..frame]],
                    &mut [&mut self.capture_out[..frame]],
                )
                .is_ok();
            if ok {
                out.extend_from_slice(&self.capture_out[..frame]);
            } else {
                // A processing error must not drop audio: pass the frame through.
                out.extend_from_slice(&self.capture_in[..frame]);
            }
            consumed = end;
        }
        self.capture_pending.drain(..consumed);
        out
    }

    /// Drop buffered partial frames (and any linear-resampler lookup state). The sonora
    /// instance keeps its adaptive state; call between unrelated turns if a clean slate is
    /// wanted for the frame buffers only.
    pub fn reset_buffers(&mut self) {
        self.capture_pending.clear();
        self.render_pending.clear();
        if self.resampler.is_some() {
            self.resampler = Some(LinearResampler::new(self.render_rate, self.capture_rate));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f32::consts::TAU;

    fn rms(samples: &[f32]) -> f32 {
        if samples.is_empty() {
            return 0.0;
        }
        let sum: f64 = samples.iter().map(|s| f64::from(*s) * f64::from(*s)).sum();
        (sum / samples.len() as f64).sqrt() as f32
    }

    /// Deterministic speech-like render: a mix of harmonics with a slowly wandering pitch and
    /// envelope, so the adaptive filter has broadband content to work with (a pure sine leaves
    /// most of the filter unexcited). Returns `(render, speech)` at 16 kHz.
    fn synthetic_signals(len: usize, rate: u32) -> (Vec<f32>, Vec<f32>) {
        let rate_f = rate as f32;
        let (mut render, mut speech) = (Vec::with_capacity(len), Vec::with_capacity(len));
        for i in 0..len {
            let t = i as f32 / rate_f;
            let wobble = 1.0 + 0.08 * (TAU * 0.7 * t).sin();
            let mut r = 0.0f32;
            for harmonic in 1..=7 {
                let f = 180.0 * harmonic as f32 * wobble;
                let amp = 0.30 / (harmonic as f32).sqrt();
                r += amp * (TAU * f * t).sin();
            }
            // Slow amplitude envelope like syllables.
            let envelope = 0.55 + 0.45 * (TAU * 2.5 * t).sin().abs();
            render.push((r * envelope).clamp(-0.9, 0.9));

            // Different harmonic series so the speech is not a scaled copy of the render.
            let mut s = 0.0f32;
            for harmonic in 1..=5 {
                let f = 320.0 * harmonic as f32;
                let amp = 0.20 / (harmonic as f32);
                s += amp * (TAU * f * t + 0.3 * harmonic as f32).sin();
            }
            speech.push((s * envelope).clamp(-0.8, 0.8));
        }
        (render, speech)
    }

    #[test]
    fn render_reference_is_bounded_and_reads_incrementally() {
        let mut reference = RenderReference::with_capacity(48_000, 4);
        assert!(reference.is_empty());
        reference.push(&[0.1, 0.2, 0.3, 0.4]);
        assert_eq!(reference.snapshot(), vec![0.1, 0.2, 0.3, 0.4]);
        assert_eq!(reference.total_pushed(), 4);
        assert_eq!(reference.dropped(), 0);

        let mut cursor = 0u64;
        let mut out = Vec::new();
        reference.read_since(&mut cursor, &mut out);
        assert_eq!(out, vec![0.1, 0.2, 0.3, 0.4]);
        assert_eq!(cursor, 4);
        reference.read_since(&mut cursor, &mut out);
        assert!(out.is_empty(), "nothing new is read twice");

        // Bounded: older samples fall off the front, and a stale cursor resumes at the tail.
        reference.push(&[0.5, 0.6]);
        assert_eq!(reference.snapshot(), vec![0.3, 0.4, 0.5, 0.6]);
        assert_eq!(reference.len(), 4);
        assert_eq!(reference.total_pushed(), 6);
        assert_eq!(reference.dropped(), 2);
        let mut stale = 0u64;
        reference.read_since(&mut stale, &mut out);
        assert_eq!(out, vec![0.3, 0.4, 0.5, 0.6]);
        assert_eq!(stale, 6);

        // Clearing keeps the timeline monotonic and yields nothing to a reader.
        reference.clear();
        assert!(reference.is_empty());
        reference.read_since(&mut stale, &mut out);
        assert!(out.is_empty());
        reference.push(&[0.7]);
        reference.read_since(&mut stale, &mut out);
        assert_eq!(out, vec![0.7]);
        assert_eq!(stale, 7);

        // Non-finite input becomes silence rather than poisoning the canceller.
        reference.push(&[f32::NAN, f32::INFINITY]);
        assert_eq!(reference.snapshot(), vec![0.7, 0.0, 0.0]);

        // A rate change drops stale buffers, updates the rate, and rescales capacity.
        let mut reference = RenderReference::with_capacity(16_000, 16_000);
        reference.push(&vec![0.5; 16_000]);
        reference.push_with_rate(&[0.25; 16], 48_000);
        assert_eq!(reference.sample_rate(), 48_000);
        assert_eq!(reference.capacity(), 48_000, "capacity keeps its duration");
        assert_eq!(reference.snapshot(), vec![0.25; 16]);
    }

    #[test]
    fn aec_reduces_speaker_echo_and_keeps_user_speech() {
        let rate = 16_000u32;
        let len = 3 * rate as usize; // 3 s is long enough for AEC3 to converge
        let (render, speech) = synthetic_signals(len, rate);
        let leak = 0.25; // speaker echo leaking into the microphone at -12 dB

        let feed = |capture: Vec<f32>| -> Vec<f32> {
            let mut aec = AecProcessor::new(rate, rate).unwrap();
            let mut processed = Vec::new();
            // Feed render and capture in 20 ms chunks (320 samples), like real device callbacks.
            for chunk in render.chunks(320).zip(capture.chunks(320)) {
                aec.push_render(chunk.0);
                processed.extend(aec.process_capture(chunk.1));
            }
            processed
        };
        let echo_only_capture: Vec<f32> = render.iter().map(|r| r * leak).collect();
        let echo_plus_speech: Vec<f32> = render
            .iter()
            .zip(&speech)
            .map(|(r, s)| (r * leak + s).clamp(-0.95, 0.95))
            .collect();

        let echo_processed = feed(echo_only_capture.clone());
        let speech_processed = feed(echo_plus_speech.clone());
        assert_eq!(echo_processed.len(), len);
        assert_eq!(speech_processed.len(), len);

        // Compare the last second (after convergence).
        let tail = (len - rate as usize)..len;
        let echo_in_rms = rms(&echo_only_capture[tail.clone()]);
        let echo_out_rms = rms(&echo_processed[tail.clone()]);
        let speech_in_rms = rms(&echo_plus_speech[tail.clone()]);
        let speech_out_rms = rms(&speech_processed[tail.clone()]);
        let speech_alone_rms = rms(&speech[tail.clone()]);

        assert!(
            echo_out_rms < echo_in_rms * 0.5,
            "AEC must cut the echo: in {echo_in_rms:.4}, out {echo_out_rms:.4}"
        );
        assert!(
            speech_out_rms < speech_in_rms,
            "the echo component is removed from the mixed capture too: in {speech_in_rms:.4}, \
             out {speech_out_rms:.4}"
        );
        // The user's speech survives: the mixed capture's output still carries most of the
        // speech energy, and is clearly louder than the cancelled echo-only residual.
        assert!(
            speech_out_rms > echo_out_rms * 1.5,
            "speech must remain after echo cancellation: speech out {speech_out_rms:.4}, echo \
             out {echo_out_rms:.4}"
        );
        assert!(
            speech_out_rms > speech_alone_rms * 0.5,
            "most of the user's speech energy survives: speech alone {speech_alone_rms:.4}, \
             out {speech_out_rms:.4}"
        );
    }

    #[test]
    fn arbitrary_chunk_sizes_are_buffered_into_ten_ms_frames() {
        // Capture 16 kHz: a frame is 160 samples. A 100-sample chunk is not a frame yet.
        let mut aec = AecProcessor::new(16_000, 16_000).unwrap();
        assert_eq!(aec.frame_samples(), 160);
        assert!(aec.process_capture(&vec![0.1; 100]).is_empty());
        let out = aec.process_capture(&vec![0.1; 60]);
        assert_eq!(out.len(), 160);
        assert_eq!(aec.process_capture(&vec![0.1; 700]).len(), 4 * 160);

        // Render at a different rate (48 kHz playback -> 16 kHz capture). Feeding arbitrary
        // render chunks must neither panic nor block capture processing; resampling produces
        // roughly the expected ratio (1/3).
        let mut aec = AecProcessor::new(16_000, 48_000).unwrap();
        let render: Vec<f32> = (0..4_800)
            .map(|i| (TAU * 440.0 * i as f32 / 48_000.0).sin() * 0.4)
            .collect();
        for chunk in render.chunks(333) {
            aec.push_render(chunk);
        }
        // 4_800 render samples at 48 kHz is 100 ms -> 1_600 capture-rate samples, which is ten
        // 160-sample frames ready for the capture side.
        let out = aec.process_capture(&vec![0.0; 1_600]);
        assert_eq!(out.len(), 1_600);
        assert!(out.iter().all(|s| s.is_finite()));

        // Odd-sized capture chunks accumulate exactly one frame per 160 samples.
        let mut aec = AecProcessor::new(16_000, 16_000).unwrap();
        let mut total = 0usize;
        for _ in 0..37 {
            total += aec.process_capture(&[0.0; 47]).len();
        }
        assert_eq!(total, (37 * 47 / 160) * 160);
    }

    #[test]
    fn resampled_render_still_cancels_echo_from_a_higher_rate_device() {
        let capture_rate = 16_000u32;
        let render_rate = 48_000u32;
        let len = 3 * capture_rate as usize;
        // Build render at 48 kHz, then the echo the 16 kHz mic hears is a linear downsample of it.
        let (render_48k, _) = synthetic_signals(len * 3, render_rate);
        let echo_16k: Vec<f32> = render_48k
            .chunks(3)
            .map(|triple| (triple[0] + triple[1] + triple[2]) / 3.0 * 0.25)
            .collect();
        let mut aec = AecProcessor::new(capture_rate, render_rate).unwrap();
        let mut processed = Vec::new();
        // Feed render as it would be played (48 kHz chunks) alongside 16 kHz capture chunks.
        let mut render_index = 0usize;
        for capture_chunk in echo_16k.chunks(320) {
            let needed = capture_chunk.len() * 3;
            let end = (render_index + needed).min(render_48k.len());
            for render_chunk in render_48k[render_index..end].chunks(480) {
                aec.push_render(render_chunk);
            }
            render_index = end;
            processed.extend(aec.process_capture(capture_chunk));
        }
        let tail = (len - capture_rate as usize)..len;
        let input_rms = rms(&echo_16k[tail.clone()]);
        let output_rms = rms(&processed[tail]);
        assert!(
            output_rms < input_rms * 0.6,
            "resampled render must still cancel echo: in {input_rms:.4}, out {output_rms:.4}"
        );
    }

    #[test]
    fn an_unsupported_rate_is_refused_honestly() {
        let err = AecProcessor::new(0, 16_000).err().expect("0 Hz is refused");
        let message = err.to_string();
        assert!(message.contains("capture"), "{message}");
        assert!(message.contains("8000"), "{message}");
        assert!(AecProcessor::new(4_000, 16_000).is_err());
        assert!(AecProcessor::new(16_000, 500_000).is_err());
        assert!(AecProcessor::new(16_000, 48_000).is_ok());
        assert!(AecProcessor::new(48_000, 48_000).is_ok());
    }

    #[test]
    fn a_disabled_processor_passes_capture_through() {
        let mut aec = AecProcessor::with_config(16_000, 16_000, AecConfig::disabled()).unwrap();
        let input = vec![0.42f32; 320];
        let out = aec.process_capture(&input);
        assert_eq!(out, input);
        // Push render is a no-op when disabled.
        aec.push_render(&[0.9; 480]);
        assert!(aec.render_pending.is_empty());
    }

    #[test]
    fn optional_noise_suppression_and_agc_build_and_process() {
        let config = AecConfig::default()
            .with_noise_suppression(true)
            .with_agc(true);
        let mut aec = AecProcessor::with_config(16_000, 16_000, config).unwrap();
        let (render, speech) = synthetic_signals(16_000, 16_000);
        let mut out = Vec::new();
        for (r, s) in render.chunks(320).zip(speech.chunks(320)) {
            aec.push_render(r);
            out.extend(aec.process_capture(s));
        }
        assert_eq!(out.len(), 16_000);
        assert!(out.iter().all(|s| s.is_finite()));
    }
}
