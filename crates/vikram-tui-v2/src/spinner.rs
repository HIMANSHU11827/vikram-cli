//! 6-frame Claude starburst spinner with 120ms tick cadence and reduced-motion support.

/// Exact 6-frame Claude spinner glyphs in animation order.
pub const CLAUDE_SPINNER_FRAMES: [&str; 6] = ["·", "✢", "✳", "✶", "✻", "✽"];

/// Spinner frame advance interval in milliseconds (3 x 40ms ticks).
pub const CLAUDE_SPINNER_INTERVAL_MS: u64 = 120;

/// Stateless Claude spinner calculator driven by the TUI's 40ms tick counter.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ClaudeSpinner;

impl ClaudeSpinner {
    /// Returns the active spinner glyph for `tick_40ms`, or `None` when inactive.
    ///
    /// Advances every 120ms (`tick_40ms / 3`) across [`CLAUDE_SPINNER_FRAMES`].
    /// When `reduced_motion` is true and `active` is true, returns static `Some("✳")`.
    pub fn frame_for_tick(
        tick_40ms: u64,
        active: bool,
        reduced_motion: bool,
    ) -> Option<&'static str> {
        if !active {
            return None;
        }
        if reduced_motion {
            return Some("✳");
        }
        Some(CLAUDE_SPINNER_FRAMES[((tick_40ms / 3) as usize) % CLAUDE_SPINNER_FRAMES.len()])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_six_frames_and_120ms_interval() {
        assert_eq!(CLAUDE_SPINNER_FRAMES, ["·", "✢", "✳", "✶", "✻", "✽"]);
        assert_eq!(CLAUDE_SPINNER_INTERVAL_MS, 120);
    }

    #[test]
    fn cadence_advances_every_three_40ms_ticks() {
        let expected_sequence = [
            (0, "·"),
            (1, "·"),
            (2, "·"),
            (3, "✢"),
            (4, "✢"),
            (5, "✢"),
            (6, "✳"),
            (7, "✳"),
            (8, "✳"),
            (9, "✶"),
            (10, "✶"),
            (11, "✶"),
            (12, "✻"),
            (13, "✻"),
            (14, "✻"),
            (15, "✽"),
            (16, "✽"),
            (17, "✽"),
            (18, "·"),
            (21, "✢"),
        ];
        for (tick, glyph) in expected_sequence {
            assert_eq!(
                ClaudeSpinner::frame_for_tick(tick, true, false),
                Some(glyph),
                "unexpected glyph at tick {tick}"
            );
        }
    }

    #[test]
    fn inactive_and_transition_states_return_none() {
        for tick in 0..24 {
            assert_eq!(ClaudeSpinner::frame_for_tick(tick, false, false), None);
            assert_eq!(ClaudeSpinner::frame_for_tick(tick, false, true), None);
        }

        // Transition: active -> inactive -> active
        assert_eq!(ClaudeSpinner::frame_for_tick(3, true, false), Some("✢"));
        assert_eq!(ClaudeSpinner::frame_for_tick(4, false, false), None);
        assert_eq!(ClaudeSpinner::frame_for_tick(6, true, false), Some("✳"));
    }

    #[test]
    fn reduced_motion_returns_static_glyph_when_active() {
        for tick in 0..24 {
            assert_eq!(ClaudeSpinner::frame_for_tick(tick, true, true), Some("✳"));
        }
    }
}
