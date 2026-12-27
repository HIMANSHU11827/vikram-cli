//! Input audio conditioning for STT: DC-offset removal, 80 Hz high-pass filtering,
//! and bounded RMS/peak auto-gain normalization gated on detected speech.

use std::f32::consts::PI;

/// Cutoff frequency for the voice high-pass filter (removes DC, 50/60 Hz mains hum, and
/// laptop fan/desk rumble while preserving speech formants).
const HIGH_PASS_HZ: f32 = 80.0;

/// Target RMS level on the `0..=1` scale for conditioned speech takes (~ -18.4 dBFS).
const TARGET_RMS: f32 = 0.12;

/// Maximum positive gain applied to quiet speech: +24 dB (`10^(24/20)`).
const MAX_GAIN: f32 = 15.848_932;

/// Peak ceiling to avoid clipping when boosting quiet takes.
const PEAK_CEILING: f32 = 0.95;

/// Minimum RMS required before auto-gain engages, preventing amplification of near-zero noise.
const MIN_SIGNAL_RMS: f32 = 1e-4;

/// Subtract the sample mean to remove any DC bias from the microphone ADC.
pub fn remove_dc_offset(samples: &mut [f32]) {
    if samples.is_empty() {
        return;
    }
    let sum: f64 = samples.iter().map(|&s| f64::from(s)).sum();
    let mean = (sum / samples.len() as f64) as f32;
    for s in samples.iter_mut() {
        *s -= mean;
    }
}

/// Apply a first-order ~80 Hz high-pass filter in-place.
pub fn high_pass_80hz(samples: &mut [f32], sample_rate: u16) {
    if samples.is_empty() || sample_rate == 0 {
        return;
    }
    let dt = 1.0 / f32::from(sample_rate);
    let rc = 1.0 / (2.0 * PI * HIGH_PASS_HZ);
    let alpha = rc / (rc + dt);

    let mut prev_x = samples[0];
    let mut prev_y = samples[0] * alpha;
    samples[0] = prev_y;
    for s in samples.iter_mut().skip(1) {
        let x = *s;
        let y = alpha * (prev_y + x - prev_x);
        *s = y;
        prev_x = x;
        prev_y = y;
    }
}

/// Apply bounded RMS/peak auto-gain normalization (max +24 dB) when `speech_detected` is true.
///
/// Never amplifies pure noise (`speech_detected == false` is a no-op).
pub fn normalize_gain(samples: &mut [f32], speech_detected: bool) {
    if !speech_detected || samples.is_empty() {
        return;
    }
    let sum_sq: f64 = samples.iter().map(|&s| f64::from(s) * f64::from(s)).sum();
    let rms = (sum_sq / samples.len() as f64).sqrt() as f32;
    if !rms.is_finite() || rms < MIN_SIGNAL_RMS {
        return;
    }
    let peak = samples.iter().fold(0.0f32, |acc, &s| acc.max(s.abs()));
    if !peak.is_finite() || peak <= 0.0 {
        return;
    }

    let desired = (TARGET_RMS / rms).clamp(1.0, MAX_GAIN);
    let peak_cap = PEAK_CEILING / peak;
    let gain = if peak > PEAK_CEILING {
        peak_cap
    } else {
        desired.min(peak_cap).max(1.0)
    };

    if (gain - 1.0).abs() > 1e-4 {
        for s in samples.iter_mut() {
            *s = (*s * gain).clamp(-1.0, 1.0);
        }
    }
}

/// Condition a 16-bit mono PCM take for STT:
/// 1. DC-offset removal
/// 2. ~80 Hz high-pass filter
/// 3. Bounded auto-gain normalization (max +24 dB), only when `speech_detected` is true.
pub fn condition_for_stt(pcm: &mut [i16], sample_rate: u16, speech_detected: bool) {
    if pcm.is_empty() {
        return;
    }
    let mut floats: Vec<f32> = pcm
        .iter()
        .map(|&s| f32::from(s) / f32::from(i16::MAX))
        .collect();
    remove_dc_offset(&mut floats);
    high_pass_80hz(&mut floats, sample_rate);
    normalize_gain(&mut floats, speech_detected);
    for (dst, src) in pcm.iter_mut().zip(floats.iter()) {
        *dst = (src.clamp(-1.0, 1.0) * f32::from(i16::MAX)).round() as i16;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rms_i16(pcm: &[i16]) -> f32 {
        let sum: f64 = pcm
            .iter()
            .map(|&s| {
                let v = f64::from(s) / f64::from(i16::MAX);
                v * v
            })
            .sum();
        (sum / pcm.len().max(1) as f64).sqrt() as f32
    }

    #[test]
    fn removes_dc_offset() {
        let mut samples = vec![0.25f32; 400];
        for (i, s) in samples.iter_mut().enumerate() {
            *s += 0.1 * (i as f32 * 0.2).sin();
        }
        remove_dc_offset(&mut samples);
        let mean: f32 = samples.iter().sum::<f32>() / samples.len() as f32;
        assert!(mean.abs() < 1e-4, "expected near-zero mean, got {mean}");
    }

    #[test]
    fn high_pass_attenuates_low_hum_and_preserves_speech_band() {
        let sr = 16_000u16;
        let n = 8_000;
        let mut hum: Vec<f32> = (0..n)
            .map(|i| 0.5 * (2.0 * PI * 30.0 * i as f32 / f32::from(sr)).sin())
            .collect();
        let mut speech: Vec<f32> = (0..n)
            .map(|i| 0.5 * (2.0 * PI * 500.0 * i as f32 / f32::from(sr)).sin())
            .collect();

        high_pass_80hz(&mut hum, sr);
        high_pass_80hz(&mut speech, sr);

        let hum_tail_rms =
            (hum[4000..].iter().map(|s| s * s).sum::<f32>() / 4000.0).sqrt();
        let speech_tail_rms =
            (speech[4000..].iter().map(|s| s * s).sum::<f32>() / 4000.0).sqrt();

        assert!(
            hum_tail_rms < 0.15,
            "30 Hz hum should be strongly attenuated, got {hum_tail_rms}"
        );
        assert!(
            speech_tail_rms > 0.33,
            "500 Hz speech band should pass cleanly, got {speech_tail_rms}"
        );
    }

    #[test]
    fn quiet_speech_is_boosted_within_24db_without_clipping() {
        let sr = 16_000u16;
        // Very quiet ~300 Hz speech (~0.005 RMS, typical quiet laptop mic).
        let mut pcm: Vec<i16> = (0..4_800)
            .map(|i| {
                let v = 0.007 * (2.0 * PI * 300.0 * i as f32 / f32::from(sr)).sin();
                (v * f32::from(i16::MAX)) as i16
            })
            .collect();
        let before = rms_i16(&pcm);
        condition_for_stt(&mut pcm, sr, true);
        let after = rms_i16(&pcm);

        assert!(
            after > before * 5.0,
            "quiet speech should be boosted: before={before}, after={after}"
        );
        assert!(
            after <= before * (MAX_GAIN + 0.2),
            "gain must not exceed +24 dB: before={before}, after={after}"
        );
        let max_abs = pcm.iter().map(|s| s.unsigned_abs()).max().unwrap_or(0);
        assert!(max_abs < i16::MAX as u16, "must not clip: {max_abs}");
    }

    #[test]
    fn pure_noise_is_never_amplified_when_speech_not_detected() {
        let sr = 16_000u16;
        let mut pcm: Vec<i16> = (0..3_200)
            .map(|i| {
                let v = 0.003 * (2.0 * PI * 400.0 * i as f32 / f32::from(sr)).sin();
                (v * f32::from(i16::MAX)) as i16
            })
            .collect();
        let before = rms_i16(&pcm);
        condition_for_stt(&mut pcm, sr, false);
        let after = rms_i16(&pcm);

        assert!(
            after <= before * 1.05,
            "noise must not be amplified when speech_detected=false: before={before}, after={after}"
        );
    }

    #[test]
    fn handles_empty_and_zero_sample_rate() {
        let mut empty: Vec<i16> = Vec::new();
        condition_for_stt(&mut empty, 16_000, true);
        let mut one = vec![100i16; 16];
        condition_for_stt(&mut one, 0, true);
    }
}
