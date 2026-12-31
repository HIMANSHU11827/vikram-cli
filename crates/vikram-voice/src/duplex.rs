//! Streaming TTS sentence chunking and full-duplex turn state control.

use crate::{BargeGate, CancelToken};
use std::time::Instant;

const DEFAULT_MIN_CHARS: usize = 18;

/// Accumulates streaming LLM text deltas and emits speakable sentence/clause chunks.
///
/// Splits at `.`, `!`, `?`, `\n`, `;`, or `:` once the trimmed chunk reaches `min_chars`,
/// while avoiding splits inside numbers (`3.14`, `v3.1`, `12:30`) or ellipses (`...`).
#[derive(Debug, Clone)]
pub struct TtsChunker {
    buffer: String,
    min_chars: usize,
}

impl Default for TtsChunker {
    fn default() -> Self {
        Self {
            buffer: String::new(),
            min_chars: DEFAULT_MIN_CHARS,
        }
    }
}

impl TtsChunker {
    /// Create a chunker with the default minimum chunk length (`18` characters).
    pub fn new() -> Self {
        Self::default()
    }

    /// Create a chunker with a custom minimum chunk length.
    pub fn with_min_chars(min_chars: usize) -> Self {
        Self {
            buffer: String::new(),
            min_chars,
        }
    }

    /// Push a streaming text delta and return any complete speakable chunks ready for TTS.
    pub fn push_delta(&mut self, delta: &str) -> Vec<String> {
        self.buffer.push_str(delta);
        let mut chunks = Vec::new();

        while let Some(split_at) = self.find_split_index() {
            let chunk = self.buffer[..split_at].trim().to_string();
            self.buffer.drain(..split_at);
            if !chunk.is_empty() {
                chunks.push(chunk);
            }
        }

        chunks
    }

    /// Flush any remaining non-empty text at the end of a turn.
    pub fn flush(&mut self) -> Option<String> {
        let trimmed = self.buffer.trim().to_string();
        self.buffer.clear();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed)
        }
    }

    fn find_split_index(&self) -> Option<usize> {
        for (idx, ch) in self.buffer.char_indices() {
            if !matches!(ch, '.' | '!' | '?' | '\n' | ';' | ':') {
                continue;
            }

            let end = idx + ch.len_utf8();
            let prev = self.buffer[..idx].chars().next_back();
            let next = self.buffer[end..].chars().next();

            // Do not split in the middle of an ellipsis (`...`).
            if ch == '.' && next == Some('.') {
                continue;
            }

            // Avoid splitting inside numbers (`3.14`, `v3.1`, `12:30`), and wait if a
            // digit-followed `.` or `:` sits at the end of the buffer pending the next delta.
            if matches!(ch, '.' | ':')
                && prev.is_some_and(|c| c.is_ascii_digit())
                && (next.is_none() || next.is_some_and(|c| c.is_ascii_digit()))
            {
                continue;
            }

            let candidate = self.buffer[..end].trim();
            if candidate.chars().count() >= self.min_chars {
                return Some(end);
            }
        }
        None
    }
}

/// Current phase of a full-duplex voice turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DuplexPhase {
    #[default]
    Idle,
    Listening,
    Thinking,
    Speaking,
}

/// Coordinates turn phase transitions and barge-in cancellation during TTS playback.
pub struct DuplexController {
    phase: DuplexPhase,
    barge_gate: BargeGate,
    active_tts_cancel: Option<CancelToken>,
}

impl DuplexController {
    /// Create a controller in [`DuplexPhase::Idle`] with the given [`BargeGate`].
    pub fn new(barge_gate: BargeGate) -> Self {
        Self {
            phase: DuplexPhase::Idle,
            barge_gate,
            active_tts_cancel: None,
        }
    }

    /// Return the current [`DuplexPhase`].
    pub fn phase(&self) -> DuplexPhase {
        self.phase
    }

    /// Transition to [`DuplexPhase::Listening`], cancelling any active TTS token.
    pub fn start_listening(&mut self) {
        if let Some(token) = self.active_tts_cancel.take() {
            token.cancel();
        }
        self.barge_gate.reset();
        self.phase = DuplexPhase::Listening;
    }

    /// Transition to [`DuplexPhase::Thinking`], cancelling any active TTS token.
    pub fn start_thinking(&mut self) {
        if let Some(token) = self.active_tts_cancel.take() {
            token.cancel();
        }
        self.barge_gate.reset();
        self.phase = DuplexPhase::Thinking;
    }

    /// Transition to [`DuplexPhase::Speaking`] and return a fresh [`CancelToken`] for TTS.
    pub fn start_speaking(&mut self) -> CancelToken {
        if let Some(prev) = self.active_tts_cancel.take() {
            prev.cancel();
        }
        if self.phase != DuplexPhase::Speaking {
            self.barge_gate.reset();
        }
        let token = CancelToken::new();
        self.active_tts_cancel = Some(token.clone());
        self.phase = DuplexPhase::Speaking;
        token
    }

    /// Feed a microphone RMS sample at `now`.
    ///
    /// Returns `true` when the speaking barge gate fires during audible playback, cancelling
    /// the active TTS token and transitioning to [`DuplexPhase::Listening`].
    pub fn on_mic_rms(&mut self, rms: f32, now: Instant) -> bool {
        self.on_mic_rms_with_output(rms, 0.0, now)
    }

    /// Feed a microphone RMS sample alongside the assistant's current playback level (`output_rms`).
    ///
    /// Barge-in only fires while the assistant is actually audible (`output_rms >= 0.01`) in
    /// `Speaking`. Thinking and synthesis gaps never cancel the turn: ambient noise or the
    /// user's own trailing utterance while no audio is playing must not interrupt the LLM
    /// request. Uses [`BargeGate::feed_with_output`] so speaker echo is rejected while
    /// sustained user speech over playback still cancels it.
    pub fn on_mic_rms_with_output(&mut self, rms: f32, output_rms: f32, now: Instant) -> bool {
        if self.phase != DuplexPhase::Speaking {
            return false;
        }
        let out = if output_rms.is_finite() {
            output_rms.clamp(0.0, 1.0)
        } else {
            0.0
        };
        if out < 0.01 {
            return false;
        }
        let fired = self.barge_gate.feed_with_output(rms, out, now);
        if fired {
            if let Some(token) = self.active_tts_cancel.take() {
                token.cancel();
            }
            self.phase = DuplexPhase::Listening;
            return true;
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn chunker_emits_at_sentence_boundaries_respecting_min_chars() {
        let mut chunker = TtsChunker::new();
        // Short sentence below 18 chars stays buffered until the next boundary pushes it over.
        assert!(chunker.push_delta("Hi there! ").is_empty());
        let chunks = chunker.push_delta("How is your day going?");
        assert_eq!(chunks, vec!["Hi there! How is your day going?"]);
        assert_eq!(chunker.flush(), None);
    }

    #[test]
    fn chunker_splits_multiple_sentences_and_flushes_remainder() {
        let mut chunker = TtsChunker::new();
        let chunks = chunker
            .push_delta("This is the first complete sentence. Here is a second sentence! Trailing");
        assert_eq!(
            chunks,
            vec![
                "This is the first complete sentence.",
                "Here is a second sentence!",
            ]
        );
        assert_eq!(chunker.flush(), Some("Trailing".to_string()));
        assert_eq!(chunker.flush(), None);
    }

    #[test]
    fn chunker_does_not_split_inside_numbers_or_versions() {
        let mut chunker = TtsChunker::new();
        assert!(chunker.push_delta("Pi is roughly 3.").is_empty());
        assert!(chunker.push_delta("14 and version v3.").is_empty());
        let chunks = chunker.push_delta("1 is ready now.");
        assert_eq!(
            chunks,
            vec!["Pi is roughly 3.14 and version v3.1 is ready now."]
        );
    }

    #[test]
    fn chunker_splits_after_trailing_number_when_followed_by_space() {
        let mut chunker = TtsChunker::new();
        assert!(chunker.push_delta("The current year is 2026.").is_empty());
        let chunks = chunker.push_delta(" Next sentence");
        assert_eq!(chunks, vec!["The current year is 2026."]);
        assert_eq!(chunker.flush(), Some("Next sentence".to_string()));
    }

    #[test]
    fn thinking_and_silent_output_never_cancel_the_turn() {
        let mut controller =
            DuplexController::new(BargeGate::new(0.02, Duration::from_millis(100)));
        controller.start_thinking();
        let t0 = Instant::now();
        for i in 0..30 {
            assert!(!controller.on_mic_rms_with_output(
                0.5,
                0.0,
                t0 + Duration::from_millis(i * 25)
            ));
        }
        assert_eq!(controller.phase(), DuplexPhase::Thinking);
        controller.start_speaking();
        for i in 0..30 {
            assert!(!controller.on_mic_rms_with_output(
                0.5,
                0.0,
                t0 + Duration::from_millis(i * 25)
            ));
        }
        assert_eq!(controller.phase(), DuplexPhase::Speaking);
    }

    #[test]
    fn duplex_controller_barge_in_cancels_tts_and_switches_to_listening() {
        let gate = BargeGate::new(0.1, Duration::from_millis(150));
        let mut controller = DuplexController::new(gate);
        assert_eq!(controller.phase(), DuplexPhase::Idle);

        let t0 = Instant::now();
        // Loud mic during Listening does not trigger barge-in.
        controller.start_listening();
        assert_eq!(controller.phase(), DuplexPhase::Listening);
        assert!(!controller.on_mic_rms(0.5, t0));
        assert!(!controller.on_mic_rms(0.5, t0 + Duration::from_millis(200)));

        controller.start_thinking();
        assert_eq!(controller.phase(), DuplexPhase::Thinking);

        let token = controller.start_speaking();
        assert_eq!(controller.phase(), DuplexPhase::Speaking);
        assert!(!token.is_cancelled());

        let t1 = t0 + Duration::from_millis(500);
        assert!(!controller.on_mic_rms_with_output(0.5, 0.5, t1));
        assert!(!controller.on_mic_rms_with_output(0.5, 0.5, t1 + Duration::from_millis(100)));
        assert!(!token.is_cancelled());

        // Reaching sustain (150ms) triggers barge-in.
        assert!(controller.on_mic_rms_with_output(0.5, 0.5, t1 + Duration::from_millis(160)));
        assert!(token.is_cancelled());
        assert_eq!(controller.phase(), DuplexPhase::Listening);
    }

    #[test]
    fn duplex_controller_rejects_tts_echo_and_allows_loud_user_barge_in() {
        let mut controller = DuplexController::new(BargeGate::laptop());
        let token = controller.start_speaking();
        let t0 = Instant::now();

        for i in 0..15 {
            assert!(!controller.on_mic_rms_with_output(
                0.08,
                0.50,
                t0 + Duration::from_millis(i * 25),
            ));
        }
        assert!(!token.is_cancelled());
        assert_eq!(controller.phase(), DuplexPhase::Speaking);

        let t1 = t0 + Duration::from_millis(450);
        let mut barged = false;
        for i in 0..12 {
            if controller.on_mic_rms_with_output(0.30, 0.50, t1 + Duration::from_millis(i * 25)) {
                barged = true;
                break;
            }
        }
        assert!(barged);
        assert!(token.is_cancelled());
        assert_eq!(controller.phase(), DuplexPhase::Listening);
    }
}
