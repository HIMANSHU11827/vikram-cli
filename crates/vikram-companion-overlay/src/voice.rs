//! The voice envelope a host can feed the sphere.
//!
//! `CompanionState::speaking` and `CompanionState::listening` are the renderer's two voice
//! inputs, and until now nothing produced them: the event feed says what the runtime is *doing*,
//! never what it *sounds* like. `vikram companion` is the one topology where the audio lives in
//! the same process as the surface — its speaker thread owns a voice session and its ears thread
//! owns the microphone — so it raises these levels directly and hands them to the
//! surface through [`crate::surface::Spec::voice`]. No socket, no wire event, no amplitude
//! decoding: the levels are the honest start/stop facts those threads already know.
//!
//! The standalone `vikram-companion-overlay` binary has no audio at all, so its `Spec::voice` is
//! `None` and both envelopes stay at zero — which is what silence looks like, and what the
//! renderer already draws.

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

/// Two 0..1 envelopes shared between the voice threads and the surface.
///
/// Written by whoever owns the audio — `speaking` for the length of a `speak`, `listening` for
/// the time the microphone is open — and read once per frame. Both default to silence.
#[derive(Debug, Default)]
pub struct VoiceLevels {
    speaking: Arc<AtomicU32>,
    listening: AtomicU32,
}

impl VoiceLevels {
    /// A fresh pair of silent envelopes, ready to be shared with a [`crate::surface::Spec`].
    pub fn shared() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Raw atomic backing the speaking envelope (`f32::to_bits`, 0..=1), so an audio playback
    /// callback can write live per-frame RMS levels directly without polling.
    pub fn speaking_handle(&self) -> Arc<AtomicU32> {
        Arc::clone(&self.speaking)
    }

    /// Raise or lower the "the sphere is talking" envelope.
    pub fn set_speaking(&self, level: f32) {
        self.speaking.store(level_bits(level), Ordering::Relaxed);
    }

    /// Raise or lower the "the sphere is listening" envelope.
    pub fn set_listening(&self, level: f32) {
        self.listening.store(level_bits(level), Ordering::Relaxed);
    }

    /// The speaking envelope as the renderer wants it: 0..1, silence on anything unreadable.
    pub fn speaking(&self) -> f32 {
        let value = f32::from_bits(self.speaking.load(Ordering::Relaxed));
        if value.is_finite() {
            value.clamp(0.0, 1.0)
        } else {
            0.0
        }
    }

    /// The listening envelope, same contract as [`Self::speaking`].
    pub fn listening(&self) -> f32 {
        let value = f32::from_bits(self.listening.load(Ordering::Relaxed));
        if value.is_finite() {
            value.clamp(0.0, 1.0)
        } else {
            0.0
        }
    }
}

/// A level as storable bits: clamped to the renderer's 0..1, and a non-finite value is silence
/// rather than a NaN the sphere would have to survive.
fn level_bits(level: f32) -> u32 {
    if level.is_finite() {
        level.clamp(0.0, 1.0).to_bits()
    } else {
        0.0f32.to_bits()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_envelopes_start_silent_and_round_trip() {
        let levels = VoiceLevels::shared();
        assert_eq!(levels.speaking(), 0.0);
        assert_eq!(levels.listening(), 0.0);

        levels.set_speaking(0.7);
        levels.set_listening(1.0);
        assert_eq!(levels.speaking(), 0.7);
        assert_eq!(levels.listening(), 1.0);

        levels.set_speaking(0.0);
        levels.set_listening(0.0);
        assert_eq!(levels.speaking(), 0.0);
        assert_eq!(levels.listening(), 0.0);
    }

    #[test]
    fn out_of_range_and_non_finite_levels_are_silence_or_clamped() {
        let levels = VoiceLevels::shared();
        levels.set_speaking(1.4);
        assert_eq!(levels.speaking(), 1.0, "the renderer's ceiling is 1");
        levels.set_listening(-0.2);
        assert_eq!(levels.listening(), 0.0);
        levels.set_speaking(f32::NAN);
        assert_eq!(
            levels.speaking(),
            0.0,
            "a NaN is silence, not a stuck level"
        );
        levels.set_listening(f32::NAN);
        assert_eq!(
            levels.listening(),
            0.0,
            "listening follows the same contract"
        );
        levels.set_listening(1.4);
        assert_eq!(levels.listening(), 1.0);
    }

    #[test]
    fn speaking_handle_shares_live_levels_and_clamps_invalid_bits() {
        let levels = VoiceLevels::shared();
        let handle = levels.speaking_handle();
        handle.store(0.42f32.to_bits(), Ordering::Relaxed);
        assert!((levels.speaking() - 0.42).abs() < 1e-6);
        handle.store(f32::NAN.to_bits(), Ordering::Relaxed);
        assert_eq!(levels.speaking(), 0.0);
        handle.store(2.5f32.to_bits(), Ordering::Relaxed);
        assert_eq!(levels.speaking(), 1.0);
    }
}
