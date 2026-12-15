//! Independent animated plasma indicator for Hive rows and workspace headers.

use ratatui::style::{Color, Style};
use ratatui::text::Span;

/// Dark charcoal cell background for compact horizontal plasma indicators.
pub const PLASMA_BG: Color = Color::Rgb(24, 21, 24);

/// Warm orange/amber RGB gradient palette for active plasma cells.
pub const PLASMA_COLORS: [Color; 5] = [
    Color::Rgb(96, 42, 12),
    Color::Rgb(168, 74, 18),
    Color::Rgb(232, 126, 28),
    Color::Rgb(255, 178, 64),
    Color::Rgb(255, 208, 102),
];

/// Default number of horizontal segments in a [`PlasmaIndicator`].
pub const DEFAULT_PLASMA_SEGMENTS: usize = 6;

const WAVE_INDICES: [usize; 10] = [0, 1, 2, 3, 4, 4, 3, 2, 1, 0];

/// Independent animated plasma indicator bound to a specific Hive identifier.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlasmaIndicator {
    hive_id: String,
    segments: usize,
}

impl PlasmaIndicator {
    /// Construct a plasma indicator for `hive_id` with `segments` horizontal cells (minimum 1).
    pub fn new(hive_id: impl Into<String>, segments: usize) -> Self {
        Self {
            hive_id: hive_id.into(),
            segments: segments.max(1),
        }
    }

    /// Construct a plasma indicator using [`DEFAULT_PLASMA_SEGMENTS`] (6 segments).
    pub fn for_hive(hive_id: impl Into<String>) -> Self {
        Self::new(hive_id, DEFAULT_PLASMA_SEGMENTS)
    }

    /// Associated Hive identifier.
    pub fn hive_id(&self) -> &str {
        &self.hive_id
    }

    /// Segment count rendered horizontally when active.
    pub fn segments(&self) -> usize {
        self.segments
    }

    /// Deterministic per-Hive phase offset derived from `hive_id`.
    pub fn phase_offset(&self) -> usize {
        let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
        for &b in self.hive_id.as_bytes() {
            hash ^= u64::from(b);
            hash = hash.wrapping_mul(0x0100_0000_01b3);
        }
        ((hash ^ (hash >> 32)) as usize) % WAVE_INDICES.len()
    }

    /// Compute per-segment foreground colors when `active` is true, or an empty vector when hidden.
    pub fn cell_colors(&self, tick_40ms: u64, active: bool, reduced_motion: bool) -> Vec<Color> {
        if !active {
            return Vec::new();
        }
        if reduced_motion {
            return (0..self.segments)
                .map(|i| {
                    let dist = (2 * i + 1).abs_diff(self.segments);
                    let drop = ((dist * 4) / self.segments.max(1)).min(3);
                    PLASMA_COLORS[4 - drop]
                })
                .collect();
        }
        let phase = (tick_40ms / 3) as usize + self.phase_offset();
        (0..self.segments)
            .map(|i| {
                let idx = WAVE_INDICES[(i + phase) % WAVE_INDICES.len()];
                PLASMA_COLORS[idx]
            })
            .collect()
    }

    /// Render the indicator as compact horizontal `ratatui` spans on [`PLASMA_BG`],
    /// returning an empty `Vec` (completely hidden) when `active` is false.
    pub fn render_spans(
        &self,
        tick_40ms: u64,
        active: bool,
        reduced_motion: bool,
    ) -> Vec<Span<'static>> {
        if !active {
            return Vec::new();
        }
        self.cell_colors(tick_40ms, true, reduced_motion)
            .into_iter()
            .map(|fg| Span::styled("▪", Style::default().fg(fg).bg(PLASMA_BG)))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spinner::CLAUDE_SPINNER_FRAMES;

    #[test]
    fn active_has_six_segments_and_warm_palette_on_charcoal_bg() {
        let indicator = PlasmaIndicator::new("berry", DEFAULT_PLASMA_SEGMENTS);
        assert_eq!(indicator.hive_id(), "berry");
        assert_eq!(indicator.segments(), 6);

        let spans = indicator.render_spans(0, true, false);
        assert_eq!(spans.len(), 6);
        for span in &spans {
            assert_eq!(span.content.as_ref(), "▪");
            assert_eq!(span.style.bg, Some(PLASMA_BG));
            let fg = span.style.fg.expect("fg color");
            assert!(PLASMA_COLORS.contains(&fg), "unexpected fg {fg:?}");
            assert!(
                !CLAUDE_SPINNER_FRAMES.contains(&span.content.as_ref()),
                "plasma must never use Claude spinner glyphs"
            );
        }
    }

    #[test]
    fn inactive_hive_hides_plasma_completely() {
        let indicator = PlasmaIndicator::new("berry", 6);
        for tick in [0, 1, 3, 6, 15, 30] {
            assert!(indicator.render_spans(tick, false, false).is_empty());
            assert!(indicator.render_spans(tick, false, true).is_empty());
            assert!(indicator.cell_colors(tick, false, false).is_empty());
        }
    }

    #[test]
    fn animates_on_tick_cadence_when_active_and_hives_are_independent() {
        let berry = PlasmaIndicator::new("berry", 6);
        let potato = PlasmaIndicator::new("potatoarmy", 6);

        // Different Hives get independent phase offsets / frames.
        assert_ne!(
            berry.cell_colors(0, true, false),
            potato.cell_colors(0, true, false),
            "distinct hives should animate with independent phase offsets"
        );

        // Smooth animation advances across 120ms steps (every 3 x 40ms ticks).
        let t0 = berry.cell_colors(0, true, false);
        let t1 = berry.cell_colors(3, true, false);
        let t2 = berry.cell_colors(6, true, false);
        assert_ne!(t0, t1);
        assert_ne!(t1, t2);
        // Same 120ms bucket stays stable.
        assert_eq!(
            berry.cell_colors(0, true, false),
            berry.cell_colors(2, true, false)
        );
    }

    #[test]
    fn reduced_motion_when_active_is_static_and_balanced() {
        let berry = PlasmaIndicator::new("berry", 6);
        let static_0 = berry.cell_colors(0, true, true);
        let static_9 = berry.cell_colors(9, true, true);
        let static_30 = berry.cell_colors(30, true, true);
        assert_eq!(static_0, static_9);
        assert_eq!(static_0, static_30);
        assert_eq!(
            static_0,
            vec![
                PLASMA_COLORS[1],
                PLASMA_COLORS[2],
                PLASMA_COLORS[4],
                PLASMA_COLORS[4],
                PLASMA_COLORS[2],
                PLASMA_COLORS[1],
            ]
        );
    }
}
