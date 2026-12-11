//! The reaction glyph: one 7×13 character floating above the globe.
//!
//! The glyph is one cell per font pixel, the same face the bubble and the cards use, so it reads as
//! part of the same interface rather than as a sprite. Its fade is a brightness step in palette
//! space — a dim glyph at levels 1–2, a lit one at 3–4 — because the design language never fades a
//! colour, only a level.

use crate::Scene;
use crate::clamp01;
use crate::font::{self, GLYPH_H, GLYPH_W};
use crate::grid::Grid;

/// Cells between the top of the globe and the bottom of the glyph.
const GAP: i32 = 4;
/// The glyph's box is centred on the sphere's axis.
const HALF_GLYPH_W: i32 = GLYPH_W / 2;

pub(crate) fn draw(grid: &mut Grid, scene: &Scene) {
    if scene.emote == crate::Emote::None {
        return;
    }
    let fade = clamp01(scene.emote_t);
    if fade <= 0.0 {
        return;
    }
    let level = (1.0 + 3.0 * fade).round().clamp(1.0, 4.0);
    let top = -(scene.radius.round() as i32) - GLYPH_H - GAP;
    font::draw(
        grid,
        -HALF_GLYPH_W,
        top,
        scene.emote.glyph(),
        level,
        1,
        HALF_GLYPH_W + 1,
    );
}
