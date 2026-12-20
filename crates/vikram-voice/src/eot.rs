//! Semantic + silence end-of-turn (EOT) prediction for full-duplex voice turns.
//!
//! Combines acoustic silence duration with lightweight lexical cues on the partial
//! transcript so complete utterances ("What time is it?") endpoint quickly while
//! mid-thought pauses ("Wait, I want to...") are held longer.

/// Decision returned by [`EotPredictor::evaluate`] for the current partial turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EotVerdict {
    /// Keep listening; the speaker has not finished or speech is too brief.
    Hold,
    /// Normal silence threshold (or max hold) reached; end the turn.
    EndpointReady,
    /// Terminal punctuation plus fast silence threshold reached; end the turn early.
    FastEndpointReady,
}

/// Timing thresholds for [`EotPredictor`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EotConfig {
    /// Silence duration (ms) required to endpoint when terminal punctuation is present.
    pub fast_silence_ms: u64,
    /// Silence duration (ms) required to endpoint on a neutral partial transcript.
    pub normal_silence_ms: u64,
    /// Maximum silence duration (ms) to hold even when the trailing word looks incomplete.
    pub max_hold_silence_ms: u64,
    /// Minimum accumulated speech duration (ms) before any endpoint can fire.
    pub min_speech_ms: u64,
}

impl Default for EotConfig {
    fn default() -> Self {
        Self {
            fast_silence_ms: 250,
            normal_silence_ms: 650,
            max_hold_silence_ms: 1400,
            min_speech_ms: 180,
        }
    }
}

/// Predicts whether the user has finished their turn from partial text and timing.
#[derive(Debug, Clone, Copy, Default)]
pub struct EotPredictor {
    config: EotConfig,
}

impl EotPredictor {
    /// Create a predictor with the given [`EotConfig`].
    pub fn new(config: EotConfig) -> Self {
        Self { config }
    }

    /// Return the active configuration.
    pub fn config(&self) -> &EotConfig {
        &self.config
    }

    /// Evaluate whether the current turn should hold or endpoint.
    pub fn evaluate(
        &self,
        partial_transcript: &str,
        speech_ms: u64,
        silence_ms: u64,
    ) -> EotVerdict {
        if speech_ms < self.config.min_speech_ms || partial_transcript.trim().is_empty() {
            return EotVerdict::Hold;
        }

        if silence_ms >= self.config.max_hold_silence_ms {
            return EotVerdict::EndpointReady;
        }

        if is_incomplete_trailing_word(partial_transcript) {
            return EotVerdict::Hold;
        }

        if has_terminal_punctuation(partial_transcript) && silence_ms >= self.config.fast_silence_ms
        {
            return EotVerdict::FastEndpointReady;
        }

        if silence_ms >= self.config.normal_silence_ms {
            return EotVerdict::EndpointReady;
        }

        EotVerdict::Hold
    }
}

fn is_incomplete_trailing_word(text: &str) -> bool {
    let trimmed = text.trim_end();
    if trimmed.ends_with(',') || trimmed.ends_with("...") || trimmed.ends_with('…') {
        return true;
    }

    let Some(last_word) = trimmed.split_whitespace().last() else {
        return false;
    };

    matches!(
        last_word.to_ascii_lowercase().as_str(),
        "and"
            | "or"
            | "but"
            | "so"
            | "because"
            | "the"
            | "a"
            | "an"
            | "to"
            | "for"
            | "of"
            | "with"
            | "um"
            | "uh"
            | "wait"
    )
}

fn has_terminal_punctuation(text: &str) -> bool {
    text.trim_end().ends_with(['?', '!', '.'])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_match_spec() {
        let cfg = EotConfig::default();
        assert_eq!(cfg.fast_silence_ms, 250);
        assert_eq!(cfg.normal_silence_ms, 650);
        assert_eq!(cfg.max_hold_silence_ms, 1400);
        assert_eq!(cfg.min_speech_ms, 180);
    }

    #[test]
    fn holds_when_speech_too_short_or_transcript_empty() {
        let predictor = EotPredictor::default();
        assert_eq!(
            predictor.evaluate("Hello.", 100, 2000),
            EotVerdict::Hold,
            "speech below min_speech_ms must hold even with long silence"
        );
        assert_eq!(
            predictor.evaluate("   \t\n ", 500, 2000),
            EotVerdict::Hold,
            "empty/whitespace transcript must hold"
        );
    }

    #[test]
    fn fast_endpoints_on_terminal_punctuation() {
        let predictor = EotPredictor::default();
        assert_eq!(
            predictor.evaluate("What time is it?", 400, 249),
            EotVerdict::Hold
        );
        assert_eq!(
            predictor.evaluate("What time is it?", 400, 250),
            EotVerdict::FastEndpointReady
        );
        assert_eq!(
            predictor.evaluate("Stop right there!", 400, 300),
            EotVerdict::FastEndpointReady
        );
        assert_eq!(
            predictor.evaluate("Sounds good.  ", 400, 250),
            EotVerdict::FastEndpointReady
        );
    }

    #[test]
    fn normal_endpoints_without_punctuation() {
        let predictor = EotPredictor::default();
        assert_eq!(
            predictor.evaluate("Tell me a joke", 500, 400),
            EotVerdict::Hold
        );
        assert_eq!(
            predictor.evaluate("Tell me a joke", 500, 650),
            EotVerdict::EndpointReady
        );
    }

    #[test]
    fn incomplete_trailing_word_holds_until_max_hold() {
        let predictor = EotPredictor::default();
        for incomplete in [
            "I want to",
            "Tell me about the",
            "Wait, um",
            "Let me check and",
            "Because",
            "Hold on,",
            "Thinking...",
        ] {
            assert_eq!(
                predictor.evaluate(incomplete, 500, 800),
                EotVerdict::Hold,
                "expected Hold at 800ms for {incomplete:?}"
            );
            assert_eq!(
                predictor.evaluate(incomplete, 500, 1400),
                EotVerdict::EndpointReady,
                "expected EndpointReady at max_hold for {incomplete:?}"
            );
        }
    }
}
