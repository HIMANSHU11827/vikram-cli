//! Freefall-inspired screen frame ring buffer and visual change-detection gate.
//!
//! - [`ChangeGate`]: compares downscaled grayscale luma thumbnails (`96x60` by
//!   default, or configurable) using mean absolute luma difference
//!   (`threshold = 1.5` by default) plus a periodic `heartbeat_ms` (`1500ms`
//!   by default) so unchanged screens are skipped without starving liveness.
//! - [`FrameRing`]: bounded ring buffer (`capacity = 8` by default) holding
//!   recent [`ScreenFrame`] entries (`ts_ms`, `width`, `height`, `jpeg_bytes`,
//!   `changed`).

use serde::{Deserialize, Serialize};
use std::collections::VecDeque;

/// Default thumbnail width in pixels used by [`ChangeGate`].
pub const DEFAULT_THUMB_WIDTH: usize = 96;
/// Default thumbnail height in pixels used by [`ChangeGate`].
pub const DEFAULT_THUMB_HEIGHT: usize = 60;
/// Default mean absolute luma difference threshold (`0.0..=255.0`).
pub const DEFAULT_CHANGE_GATE_THRESHOLD: f32 = 1.5;
/// Default heartbeat interval (in milliseconds) for keeping unchanged frames.
pub const DEFAULT_HEARTBEAT_MS: u64 = 1500;
/// Default bounded capacity for [`FrameRing`].
pub const DEFAULT_FRAME_RING_CAPACITY: usize = 8;

/// Verdict returned by [`ChangeGate::check`] indicating whether a frame should
/// be published downstream.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FrameGateVerdict {
    /// `true` when the frame should be kept (either changed or heartbeat due).
    pub keep: bool,
    /// `true` when the frame difference met or exceeded the gate threshold.
    pub changed: bool,
    /// Mean absolute luma difference (`0.0..=255.0`) against the last kept frame.
    pub score: f32,
}

/// Lightweight frame-difference gate that skips unchanged desktop frames until
/// visual change exceeds `threshold` or `heartbeat_ms` elapses.
#[derive(Debug, Clone)]
pub struct ChangeGate {
    threshold: f32,
    heartbeat_ms: u64,
    thumb_width: usize,
    thumb_height: usize,
    last_luma: Option<Vec<u8>>,
    last_kept_ms: Option<u64>,
}

impl Default for ChangeGate {
    fn default() -> Self {
        Self::new(DEFAULT_CHANGE_GATE_THRESHOLD, DEFAULT_HEARTBEAT_MS)
    }
}

impl ChangeGate {
    /// Creates a new [`ChangeGate`] with the given luma diff `threshold` and
    /// periodic `heartbeat_ms` keepalive interval using `96x60` thumbnails.
    pub fn new(threshold: f32, heartbeat_ms: u64) -> Self {
        Self::with_dimensions(
            threshold,
            heartbeat_ms,
            DEFAULT_THUMB_WIDTH,
            DEFAULT_THUMB_HEIGHT,
        )
    }

    /// Creates a new [`ChangeGate`] with configurable thumbnail dimensions.
    ///
    /// Zero dimensions are clamped to `1` so thumbnail buffers are never empty.
    pub fn with_dimensions(
        threshold: f32,
        heartbeat_ms: u64,
        thumb_width: usize,
        thumb_height: usize,
    ) -> Self {
        Self {
            threshold: threshold.max(0.0),
            heartbeat_ms,
            thumb_width: thumb_width.max(1),
            thumb_height: thumb_height.max(1),
            last_luma: None,
            last_kept_ms: None,
        }
    }

    /// Configured mean absolute luma difference threshold.
    pub fn threshold(&self) -> f32 {
        self.threshold
    }

    /// Configured heartbeat keepalive interval in milliseconds.
    pub fn heartbeat_ms(&self) -> u64 {
        self.heartbeat_ms
    }

    /// Configured thumbnail `(width, height)` in pixels.
    pub fn thumb_dimensions(&self) -> (usize, usize) {
        (self.thumb_width, self.thumb_height)
    }

    /// Clears stored frame history so the next frame is treated as a fresh change.
    pub fn reset(&mut self) {
        self.last_luma = None;
        self.last_kept_ms = None;
    }

    /// Evaluates a downscaled grayscale luma frame at `now_ms` and updates
    /// internal state if kept.
    pub fn check(&mut self, luma: &[u8], now_ms: u64) -> FrameGateVerdict {
        let score = diff_score_luma(self.last_luma.as_deref(), luma);
        let changed = score >= self.threshold;
        let heartbeat_due = self
            .last_kept_ms
            .is_none_or(|prev_ms| now_ms.saturating_sub(prev_ms) >= self.heartbeat_ms);
        let keep = changed || heartbeat_due;
        if keep {
            self.last_luma = Some(luma.to_vec());
            self.last_kept_ms = Some(now_ms);
        }
        FrameGateVerdict {
            keep,
            changed,
            score,
        }
    }

    /// Downsamples tightly-packed RGBA pixels to the configured thumbnail size
    /// and evaluates them via [`ChangeGate::check`].
    pub fn check_rgba(
        &mut self,
        rgba: &[u8],
        width: u32,
        height: u32,
        now_ms: u64,
    ) -> FrameGateVerdict {
        let luma =
            downsample_rgba_to_luma(rgba, width, height, self.thumb_width, self.thumb_height);
        self.check(&luma, now_ms)
    }
}

/// Fast integer nearest-neighbor downsampler converting tightly-packed RGBA
/// pixels into a `dst_width * dst_height` grayscale luma buffer.
///
/// Returns an empty `Vec` if dimensions are zero or `rgba.len()` does not match.
pub fn downsample_rgba_to_luma(
    rgba: &[u8],
    width: u32,
    height: u32,
    dst_width: usize,
    dst_height: usize,
) -> Vec<u8> {
    let w = width as usize;
    let h = height as usize;
    if w == 0 || h == 0 || dst_width == 0 || dst_height == 0 {
        return Vec::new();
    }
    let Some(expected_len) = w.checked_mul(h).and_then(|pixels| pixels.checked_mul(4)) else {
        return Vec::new();
    };
    if rgba.len() != expected_len {
        return Vec::new();
    }
    let Some(out_len) = dst_width.checked_mul(dst_height) else {
        return Vec::new();
    };

    let mut out = Vec::with_capacity(out_len);
    for dy in 0..dst_height {
        let sy = (dy * h) / dst_height;
        let row_offset = sy * w;
        for dx in 0..dst_width {
            let sx = (dx * w) / dst_width;
            let idx = (row_offset + sx) * 4;
            let r = u32::from(rgba[idx]);
            let g = u32::from(rgba[idx + 1]);
            let b = u32::from(rgba[idx + 2]);
            let luma = ((77 * r + 150 * g + 29 * b) >> 8) as u8;
            out.push(luma);
        }
    }
    out
}

/// Fast integer nearest-neighbor downsampler converting tightly-packed RGBA
/// pixels into a `96x60` grayscale luma buffer (`5760` bytes).
/// Returns an empty `Vec` if dimensions are zero or `rgba.len()` does not match.
pub fn downsample_rgba_to_luma_96x60(rgba: &[u8], width: u32, height: u32) -> Vec<u8> {
    downsample_rgba_to_luma(
        rgba,
        width,
        height,
        DEFAULT_THUMB_WIDTH,
        DEFAULT_THUMB_HEIGHT,
    )
}

/// Computes mean absolute luma difference (`0.0..=255.0`) between `prev` and `curr`.
/// Returns `255.0` if `prev` is `None`, `curr` is empty, or lengths differ.
pub fn diff_score_luma(prev: Option<&[u8]>, curr: &[u8]) -> f32 {
    let Some(prev) = prev else {
        return 255.0;
    };
    if curr.is_empty() || prev.len() != curr.len() {
        return 255.0;
    }
    let sum: u64 = prev
        .iter()
        .zip(curr.iter())
        .map(|(&a, &b)| u64::from(a.abs_diff(b)))
        .sum();
    sum as f32 / curr.len() as f32
}

/// A captured screen frame stored in [`FrameRing`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScreenFrame {
    /// Capture timestamp in milliseconds since Unix epoch (or monotonic clock).
    pub ts_ms: u64,
    /// Frame width in pixels.
    pub width: u32,
    /// Frame height in pixels.
    pub height: u32,
    /// JPEG-encoded frame payload.
    pub jpeg_bytes: Vec<u8>,
    /// Whether this frame passed the [`ChangeGate`] as visually changed.
    pub changed: bool,
}

impl ScreenFrame {
    /// Creates a new [`ScreenFrame`].
    pub fn new(ts_ms: u64, width: u32, height: u32, jpeg_bytes: Vec<u8>, changed: bool) -> Self {
        Self {
            ts_ms,
            width,
            height,
            jpeg_bytes,
            changed,
        }
    }
}

/// Bounded ring buffer holding recent [`ScreenFrame`] entries.
///
/// Oldest frames are evicted when `push` exceeds `capacity` (default `8`).
#[derive(Debug, Clone)]
pub struct FrameRing {
    capacity: usize,
    frames: VecDeque<ScreenFrame>,
    total_pushed: u64,
    changes: u64,
    last_changed_ms: Option<u64>,
}

impl Default for FrameRing {
    fn default() -> Self {
        Self::new(DEFAULT_FRAME_RING_CAPACITY)
    }
}

impl FrameRing {
    /// Creates a new [`FrameRing`] with the given `capacity` (clamped to at least `1`).
    pub fn new(capacity: usize) -> Self {
        let capacity = capacity.max(1);
        Self {
            capacity,
            frames: VecDeque::with_capacity(capacity),
            total_pushed: 0,
            changes: 0,
            last_changed_ms: None,
        }
    }

    /// Maximum number of frames retained by the ring buffer.
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// Current number of frames in the ring buffer.
    pub fn len(&self) -> usize {
        self.frames.len()
    }

    /// Returns `true` when the ring buffer holds no frames.
    pub fn is_empty(&self) -> bool {
        self.frames.is_empty()
    }

    /// Total number of frames pushed since creation (or last [`FrameRing::clear`]).
    pub fn total_pushed(&self) -> u64 {
        self.total_pushed
    }

    /// Total number of `changed == true` frames pushed since creation (or last [`FrameRing::clear`]).
    pub fn changes(&self) -> u64 {
        self.changes
    }

    /// Timestamp (`ts_ms`) of the most recent `changed == true` frame pushed, if any.
    pub fn last_changed_ms(&self) -> Option<u64> {
        self.last_changed_ms
    }

    /// Appends `frame` to the ring, evicting the oldest frame if at capacity.
    pub fn push(&mut self, frame: ScreenFrame) {
        if self.frames.len() == self.capacity {
            self.frames.pop_front();
        }
        self.total_pushed += 1;
        if frame.changed {
            self.changes += 1;
            self.last_changed_ms = Some(frame.ts_ms);
        }
        self.frames.push_back(frame);
    }

    /// Returns the most recently pushed frame, if any.
    pub fn newest(&self) -> Option<&ScreenFrame> {
        self.frames.back()
    }

    /// Returns the oldest frame still in the ring, if any.
    pub fn oldest(&self) -> Option<&ScreenFrame> {
        self.frames.front()
    }

    /// Returns up to `n` most recent frames in chronological (oldest-to-newest) order.
    pub fn latest(&self, n: usize) -> Vec<&ScreenFrame> {
        if n == 0 || self.frames.is_empty() {
            return Vec::new();
        }
        let skip = self.frames.len().saturating_sub(n);
        self.frames.iter().skip(skip).collect()
    }

    /// Returns the first retained frame marked `changed` with `ts_ms > after_ts_ms`.
    pub fn changed_after(&self, after_ts_ms: u64) -> Option<&ScreenFrame> {
        self.frames
            .iter()
            .find(|frame| frame.changed && frame.ts_ms > after_ts_ms)
    }

    /// Iterates over retained frames from oldest to newest.
    pub fn iter(&self) -> impl Iterator<Item = &ScreenFrame> {
        self.frames.iter()
    }

    /// Removes all frames and resets counters.
    pub fn clear(&mut self) {
        self.frames.clear();
        self.total_pushed = 0;
        self.changes = 0;
        self.last_changed_ms = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn change_gate_defaults_match_spec() {
        let gate = ChangeGate::default();
        assert_eq!(gate.threshold(), 1.5);
        assert_eq!(gate.heartbeat_ms(), 1500);
        assert_eq!(gate.thumb_dimensions(), (96, 60));
    }

    #[test]
    fn change_gate_skips_unchanged_until_heartbeat_or_visual_change() {
        let mut gate = ChangeGate::default();
        let dark = vec![20u8; 96 * 60];

        // First frame is always kept and marked changed.
        let v1 = gate.check(&dark, 1000);
        assert!(v1.keep);
        assert!(v1.changed);
        assert_eq!(v1.score, 255.0);

        // Identical frame within 1500ms heartbeat is skipped.
        let v2 = gate.check(&dark, 2000);
        assert!(!v2.keep);
        assert!(!v2.changed);
        assert_eq!(v2.score, 0.0);

        // Sub-threshold change (< 1.5) within heartbeat is also skipped.
        let mut slight = dark.clone();
        slight[0] = 21; // mean diff = 1 / 5760 < 1.5
        let v3 = gate.check(&slight, 2400);
        assert!(!v3.keep);
        assert!(!v3.changed);
        assert!(v3.score < 1.5);

        // Identical frame at heartbeat boundary (1000 + 1500 = 2500) is kept as heartbeat.
        let v4 = gate.check(&dark, 2500);
        assert!(v4.keep);
        assert!(!v4.changed);
        assert_eq!(v4.score, 0.0);

        // Visual change >= 1.5 is kept immediately even within heartbeat.
        let bright = vec![25u8; 96 * 60]; // mean diff = 5.0 >= 1.5
        let v5 = gate.check(&bright, 2600);
        assert!(v5.keep);
        assert!(v5.changed);
        assert!((v5.score - 5.0).abs() < 1e-4);
    }

    #[test]
    fn change_gate_supports_configurable_thumbnail_dimensions() {
        let mut gate = ChangeGate::with_dimensions(1.5, 1500, 16, 10);
        assert_eq!(gate.thumb_dimensions(), (16, 10));

        let rgba_a = vec![40u8; 64 * 40 * 4];
        let v1 = gate.check_rgba(&rgba_a, 64, 40, 100);
        assert!(v1.keep && v1.changed);

        let v2 = gate.check_rgba(&rgba_a, 64, 40, 500);
        assert!(!v2.keep && !v2.changed);

        let rgba_b = vec![60u8; 64 * 40 * 4];
        let v3 = gate.check_rgba(&rgba_b, 64, 40, 600);
        assert!(v3.keep && v3.changed);
        assert!(v3.score >= 1.5);

        gate.reset();
        let v4 = gate.check_rgba(&rgba_b, 64, 40, 700);
        assert!(v4.keep && v4.changed);
        assert_eq!(v4.score, 255.0);
    }

    #[test]
    fn frame_ring_bounded_capacity_evicts_oldest_and_tracks_changes() {
        let mut ring = FrameRing::default();
        assert_eq!(ring.capacity(), 8);
        assert!(ring.is_empty());
        assert!(ring.newest().is_none());

        for i in 0..12u64 {
            let changed = i % 3 == 0;
            ring.push(ScreenFrame::new(
                1000 + i * 100,
                1920,
                1080,
                vec![i as u8; 4],
                changed,
            ));
        }

        assert_eq!(ring.len(), 8);
        assert_eq!(ring.total_pushed(), 12);
        assert_eq!(ring.changes(), 4); // i = 0, 3, 6, 9
        assert_eq!(ring.last_changed_ms(), Some(1900));

        // Oldest retained is i = 4 (ts_ms = 1400), newest is i = 11 (ts_ms = 2100).
        assert_eq!(ring.oldest().unwrap().ts_ms, 1400);
        assert_eq!(ring.newest().unwrap().ts_ms, 2100);

        let last_three: Vec<u64> = ring.latest(3).iter().map(|f| f.ts_ms).collect();
        assert_eq!(last_three, vec![1900, 2000, 2100]);

        // First changed frame after 1400 is i = 6 (ts_ms = 1600).
        assert_eq!(ring.changed_after(1400).unwrap().ts_ms, 1600);
        assert!(ring.changed_after(1900).is_none());

        ring.clear();
        assert!(ring.is_empty());
        assert_eq!(ring.total_pushed(), 0);
        assert_eq!(ring.changes(), 0);
        assert_eq!(ring.last_changed_ms(), None);
    }
}
