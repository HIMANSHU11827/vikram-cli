//! Pure-Rust procedural sound effects (`sfx.js` equivalent) using `cpal`.

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use std::f32::consts::TAU;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::Duration;

/// Companion audio cues.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SfxKind {
    Listen,
    Tick,
    Shutter,
    Done,
    Error,
}

impl SfxKind {
    /// `(freq_start_hz, freq_end_hz, duration_ms)`
    pub const fn tone_spec(self) -> (f32, f32, u64) {
        match self {
            Self::Listen => (520.0, 780.0, 90),
            Self::Tick => (880.0, 880.0, 35),
            Self::Shutter => (1200.0, 420.0, 55),
            Self::Done => (587.3, 880.0, 120),
            Self::Error => (320.0, 210.0, 150),
        }
    }
}

/// Synthesizes normalized mono `f32` samples at `sample_rate`.
pub fn synthesize_chime(kind: SfxKind, sample_rate: u32, volume: f32) -> Vec<f32> {
    let (f0, f1, dur_ms) = kind.tone_spec();
    let count = ((sample_rate as u64 * dur_ms) / 1000).max(1) as usize;
    let vol = volume.clamp(0.0, 0.5);
    let mut phase = 0.0_f32;
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let p = i as f32 / count as f32;
        let freq = f0 + (f1 - f0) * p;
        let env = (p * std::f32::consts::PI).sin();
        phase += TAU * freq / sample_rate as f32;
        out.push(phase.sin() * env * vol);
    }
    out
}

/// Plays a short non-blocking procedural chime on the default audio output device.
pub fn play_chime(kind: SfxKind, volume: f32) {
    let _ = thread::Builder::new()
        .name("vikram-sfx".into())
        .spawn(move || {
            let host = cpal::default_host();
            let Some(device) = host.default_output_device() else {
                return;
            };
            let Ok(cfg) = device.default_output_config() else {
                return;
            };
            let sr = cfg.sample_rate();
            let channels = cfg.channels() as usize;
            let samples = Arc::new(synthesize_chime(kind, sr, volume));
            let cursor = Arc::new(AtomicUsize::new(0));
            let c2 = Arc::clone(&cursor);
            let s2 = Arc::clone(&samples);

            let stream = device.build_output_stream(
                cfg.into(),
                move |data: &mut [f32], _| {
                    let mut idx = c2.load(Ordering::Relaxed);
                    for frame in data.chunks_mut(channels.max(1)) {
                        let v = s2.get(idx).copied().unwrap_or(0.0);
                        for ch in frame.iter_mut() {
                            *ch = v;
                        }
                        idx = idx.saturating_add(1);
                    }
                    c2.store(idx, Ordering::Relaxed);
                },
                |_| {},
                None,
            );
            if let Ok(stream) = stream
                && stream.play().is_ok()
            {
                let (_, _, dur_ms) = kind.tone_spec();
                thread::sleep(Duration::from_millis(dur_ms + 30));
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn synthesizes_bounded_chime_samples() {
        let samples = synthesize_chime(SfxKind::Listen, 48_000, 0.25);
        assert_eq!(samples.len(), 4320);
        assert!(samples.iter().all(|&s| s.is_finite() && s.abs() <= 0.26));
    }
}
