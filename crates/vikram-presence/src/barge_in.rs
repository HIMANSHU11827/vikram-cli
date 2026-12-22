//! Barge-in epoch tracking for voice interruptions.

use std::sync::atomic::{AtomicU64, Ordering};

/// Tracks a monotonically increasing epoch used to invalidate stale speech/TTS
/// work when a barge-in occurs.
#[derive(Debug, Default)]
pub struct BargeInController {
    epoch: AtomicU64,
}

impl BargeInController {
    pub fn new() -> Self {
        Self {
            epoch: AtomicU64::new(0),
        }
    }

    /// Increment the epoch and return the new value.
    pub fn interrupt(&self) -> u64 {
        self.epoch.fetch_add(1, Ordering::AcqRel) + 1
    }

    pub fn current_epoch(&self) -> u64 {
        self.epoch.load(Ordering::Acquire)
    }

    /// Returns true if `epoch` is older than the current epoch.
    pub fn is_stale(&self, epoch: u64) -> bool {
        epoch < self.current_epoch()
    }

    pub fn reset(&self) {
        self.epoch.store(0, Ordering::Release);
    }

    /// Set the epoch to a specific value (used to sync with an external epoch).
    pub fn set_epoch(&self, epoch: u64) {
        self.epoch.store(epoch, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interrupt_increments_and_stale_check() {
        let c = BargeInController::new();
        assert_eq!(c.current_epoch(), 0);
        assert!(!c.is_stale(0));
        let e1 = c.interrupt();
        assert_eq!(e1, 1);
        assert_eq!(c.current_epoch(), 1);
        assert!(c.is_stale(0));
        assert!(!c.is_stale(1));
        let e2 = c.interrupt();
        assert_eq!(e2, 2);
        assert!(c.is_stale(1));
    }

    #[test]
    fn reset_clears_epoch() {
        let c = BargeInController::new();
        c.interrupt();
        c.reset();
        assert_eq!(c.current_epoch(), 0);
        assert!(!c.is_stale(0));
    }
}
