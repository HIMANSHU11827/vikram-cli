use crate::{Result, VoiceError};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// Cooperative cancellation shared between the voice loop and every audio stage.
///
/// Stages poll the token between buffers rather than blocking uninterruptibly, so a cancel
/// lands within one poll interval, not at the end of a full recording or inference.
#[derive(Clone, Debug, Default)]
pub struct CancelToken(Arc<AtomicBool>);

impl CancelToken {
    pub fn new() -> Self {
        Self(Arc::new(AtomicBool::new(false)))
    }

    pub fn cancel(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }

    pub fn reset(&self) {
        self.0.store(false, Ordering::SeqCst);
    }

    pub fn check(&self) -> Result<()> {
        if self.is_cancelled() {
            Err(VoiceError::Cancelled)
        } else {
            Ok(())
        }
    }
}

/// Stale-turn firewall (Qwen Audio Agent pattern): every assistant turn gets a
/// generation number; a barge-in advances it. TTS chunks, playback receipts and
/// transcript returns carry the generation they were produced for and are
/// dropped once it is no longer current, so interrupted audio can never leak
/// back into the conversation.
#[derive(Clone, Debug, Default)]
pub struct TurnFirewall(Arc<std::sync::atomic::AtomicU64>);

impl TurnFirewall {
    pub fn new() -> Self {
        Self(Arc::new(std::sync::atomic::AtomicU64::new(0)))
    }

    /// Start a new assistant turn and return its generation.
    pub fn next_turn(&self) -> u64 {
        self.0.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// Advance the generation (barge-in). Everything older is now stale.
    pub fn barge_in(&self) -> u64 {
        self.next_turn()
    }

    pub fn current(&self) -> u64 {
        self.0.load(Ordering::SeqCst)
    }

    /// True when output tagged with `generation` may still be played or shown.
    pub fn accepts(&self, generation: u64) -> bool {
        generation == self.current()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cancelled_token_fails_the_check_and_reset_clears_it() {
        let token = CancelToken::new();
        token.check().expect("fresh token is not cancelled");
        token.cancel();
        assert!(token.is_cancelled());
        assert!(matches!(token.check(), Err(VoiceError::Cancelled)));
        token.reset();
        token.check().expect("reset token is usable again");
    }

    #[test]
    fn clones_share_the_same_flag() {
        let token = CancelToken::new();
        let twin = token.clone();
        twin.cancel();
        assert!(token.is_cancelled());
    }

    #[test]
    fn barge_in_makes_previous_turn_stale_but_accepts_new_one() {
        let firewall = TurnFirewall::new();
        let first = firewall.next_turn();
        assert!(firewall.accepts(first));
        let second = firewall.barge_in();
        assert!(!firewall.accepts(first), "old turn audio must be dropped");
        assert!(firewall.accepts(second));
        // Cloned handles share the generation, like the audio stages do.
        firewall.clone().barge_in();
        assert!(!firewall.accepts(second));
    }
}
