//! The HUD readout: a bracketed panel that opens above the globe for a big moment — a heart, a
//! bolt, an alarm, a clock, anger, a flame. Corner brackets fly out and settle around a glyph, a
//! scan line drops through as it opens, the glyph flickers in like a projector, and a timer bar
//! under the panel fills over the moment's duration before the panel closes near the end.
//!
//! The caller owns the clock: [`Scene`](crate::Scene) carries seconds-since-triggered, and this
//! module derives the open, scan, flicker and timer phases from it against [`DUR`]. The bitmaps
//! below are original 7×7 shapes drawn through the same LED grid as the sphere and the emote.

use crate::Scene;
use crate::clamp01;
use crate::grid::Grid;

/// How long a readout moment stays on screen, in seconds.
pub const DUR: f32 = 2.8;

/// The glyph a readout panel carries. `None` draws no panel and leaves the frame untouched.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Readout {
    /// No panel.
    #[default]
    None,
    /// A heart.
    Heart,
    /// A bolt.
    Bolt,
    /// An alarm: an exclamation mark.
    Alarm,
    /// A clock.
    Clock,
    /// Anger: a bursting vein.
    Anger,
    /// A flame.
    Flame,
}

impl Readout {
    /// The glyph's seven rows, seven cells wide, `#` for a lit cell.
    pub(crate) const fn bitmap(self) -> [&'static str; 7] {
        match self {
            Readout::None => [
                ".......", ".......", ".......", ".......", ".......", ".......", ".......",
            ],
            Readout::Heart => [
                ".##.##.", "#######", "#######", ".#####.", "..###..", "...#...", ".......",
            ],
            Readout::Bolt => [
                "....###", "...##..", "..####.", "...##..", "..##...", ".##....", "##.....",
            ],
            Readout::Alarm => [
                "..##...", "..##...", "..##...", "..##...", "..##...", ".......", "..##...",
            ],
            Readout::Clock => [
                "..###..", ".#...#.", "#..#..#", "#..####", "#.....#", ".#...#.", "..###..",
            ],
            Readout::Anger => [
                "#..#..#", ".#.#.#.", "..###..", ".#####.", "..###..", ".#.#.#.", "#..#..#",
            ],
            Readout::Flame => [
                "...#...", "..###..", "..####.", ".##.##.", ".######", ".######", "..####.",
            ],
        }
    }
}

/// Glyph size in cells.
const GLYPH_W: i32 = 7;
const GLYPH_H: i32 = 7;
/// Cells between the timer bar and the top of the globe, the emote's gap.
const GAP: i32 = 4;
/// Blank rows between the panel at its widest and the timer bar under it.
const TIMER_GAP: i32 = 2;
/// Bracket padding at the extremes of the open phase: a settled panel sits this far out.
const PAD_MIN: i32 = 2;
const PAD_MAX: i32 = 4;
/// The opening sweep and the closing sweep, in seconds.
const OPEN_SECS: f32 = 0.22;
const CLOSE_SECS: f32 = 0.2;
const CLOSE_START: f32 = DUR - CLOSE_SECS;
/// The scan line drops through the panel over this window.
const SCAN_SECS: f32 = 0.4;
/// The projector flicker runs over this window.
const FLICKER_SECS: f32 = 0.3;

pub(crate) fn draw(grid: &mut Grid, scene: &Scene) {
    if scene.readout == Readout::None {
        return;
    }
    let age = scene.readout_age;
    if !age.is_finite() || age < 0.0 || age >= DUR {
        return;
    }
    let open = smoothstep(age / OPEN_SECS) * (1.0 - smoothstep((age - CLOSE_START) / CLOSE_SECS));
    if open < 0.02 {
        return;
    }

    let pad = (PAD_MIN as f32 + (PAD_MAX - PAD_MIN) as f32 * open).round() as i32;
    let arm = ((3.0 * open).round() as i32).max(1);

    // The glyph is centred on the sphere's axis and anchored like the emote — its box ends a
    // fixed gap above the globe, with the timer row in between — so only the brackets move as
    // the panel opens and closes.
    let glyph_left = -(GLYPH_W / 2);
    let glyph_right = glyph_left + GLYPH_W - 1;
    let timer_y = -(scene.radius.round() as i32) - GAP;
    let glyph_bottom = timer_y - TIMER_GAP - PAD_MAX;
    let glyph_top = glyph_bottom - GLYPH_H + 1;
    let panel_left = glyph_left - pad;
    let panel_right = glyph_right + pad;
    let panel_top = glyph_top - pad;
    let panel_bottom = glyph_bottom + pad;

    bracket(grid, panel_left, panel_top, 1, 1, arm);
    bracket(grid, panel_right, panel_top, -1, 1, arm);
    bracket(grid, panel_left, panel_bottom, 1, -1, arm);
    bracket(grid, panel_right, panel_bottom, -1, -1, arm);

    if age < SCAN_SECS {
        let scan_y = panel_top
            + ((panel_bottom - panel_top) as f32 * clamp01(age / SCAN_SECS)).round() as i32;
        for x in panel_left..=panel_right {
            grid.put(x, scan_y, 3.0);
        }
    }

    let flicker_tick = (age * 40.0).floor() as i32;
    for (row, line) in scene.readout.bitmap().iter().enumerate() {
        for (col, cell) in line.bytes().enumerate() {
            if cell != b'#' {
                continue;
            }
            if age < FLICKER_SECS && (col as i32 * 7 + row as i32 * 3 + flicker_tick) % 3 == 0 {
                continue;
            }
            grid.put(glyph_left + col as i32, glyph_top + row as i32, 4.0);
        }
    }

    let width = panel_right - panel_left + 1;
    let filled = ((age / DUR) * width as f32).round() as i32;
    let filled = filled.clamp(0, width);
    for i in 0..width {
        grid.put(panel_left + i, timer_y, if i < filled { 2.0 } else { 1.0 });
    }
}

/// One corner bracket: a cell at the corner and an arm of `arm` cells along each edge.
fn bracket(grid: &mut Grid, x: i32, y: i32, dx: i32, dy: i32, arm: i32) {
    for step in 0..arm {
        grid.put(x + dx * step, y, 3.0);
        grid.put(x, y + dy * step, 3.0);
    }
}

fn smoothstep(x: f32) -> f32 {
    let x = clamp01(x);
    x * x * (3.0 - 2.0 * x)
}
