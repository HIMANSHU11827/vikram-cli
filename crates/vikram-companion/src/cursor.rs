//! The cursor form: a HUD reticle on the same LED grid instead of the globe.
//!
//! The reticle is measured in cells, like the sphere, and every mark is one LED. Its radii are
//! the reference's: a 4.6-cell ring of 64 segments with four gaps, four bracket ticks at the
//! diagonals, a lit heart in the middle, and a short tick at the hotspot where a pointer's tip
//! would be — four cells left and seven up from the heart.

use std::f32::consts::{FRAC_PI_2, FRAC_PI_4, TAU};

use crate::Scene;
use crate::grid::Grid;

/// Ring radius in cells. The reticle is deliberately small: it is a pointer, not a body.
pub(crate) const RING: f32 = 4.6;
/// Bracket ticks sit just outside the ring, from 6.4 to 7.4 cells.
pub(crate) const BRACKET_FROM: f32 = 6.4;
pub(crate) const BRACKET_TO: f32 = 7.4;
pub(crate) const BRACKET_STEP: f32 = 0.5;
/// From the hotspot (a pointer's tip) to the heart: four cells left, seven up.
pub(crate) const TIP: (f32, f32) = (4.0, 7.0);
/// Segments round the ring, and how many of each sixteen are skipped to make the gaps.
pub(crate) const SEGMENTS: i32 = 64;
const QUADRANT: i32 = 16;
const SKIPPED: i32 = 3;
/// The gap is rotated a quarter-quadrant off the axis, so the ring's arcs read at the diagonals.
const GAP_PHASE: i32 = 4;

/// Whether segment `i` is drawn. Three of every sixteen are dropped, which turns one circle into
/// four arcs.
pub(crate) fn segment_lit(i: i32) -> bool {
    (i + GAP_PHASE).rem_euclid(QUADRANT) >= SKIPPED
}

pub(crate) fn draw(grid: &mut Grid, scene: &Scene) {
    // Idle at rest it holds still — the reference draws a still picture while it follows. It
    // only turns while it has something to do: thinking, talking, listening, or an act playing.
    let busy = scene.thinking || scene.talking || scene.listening || scene.tweaks.act;
    let spin = if busy {
        scene.t * if scene.thinking { 2.4 } else { 0.9 }
    } else {
        0.0
    };

    // The voice pushes the ring out a touch, and hype makes it breathe.
    let mut radius = RING;
    if scene.talking || scene.listening {
        radius += scene.level * 1.1;
    }
    if scene.tweaks.hype {
        radius += 0.8 * (scene.t * 6.5).sin().abs();
    }

    for segment in 0..SEGMENTS {
        if !segment_lit(segment) {
            continue;
        }
        let angle = segment as f32 / SEGMENTS as f32 * TAU + spin;
        put(grid, angle.cos() * radius, angle.sin() * radius, 3.0);
    }

    // Bracket ticks at the diagonals, counter-turning a little so the frame stays readable.
    for quadrant in 0..4 {
        let angle = quadrant as f32 * FRAC_PI_2 + FRAC_PI_4 - spin * 0.3;
        let mut reach = BRACKET_FROM;
        while reach <= BRACKET_TO + f32::EPSILON {
            put(grid, angle.cos() * reach, angle.sin() * reach, 2.0);
            reach += BRACKET_STEP;
        }
    }

    draw_heart(grid, scene);
    draw_arc(grid, scene);
    draw_hotspot(grid);

    if scene.thinking {
        let angle = scene.t * 5.0;
        put(grid, angle.cos() * radius, angle.sin() * radius, 4.0);
    }
}

/// A dot that closes to a line on a blink, dims to a single cell asleep, and grows four spikes
/// once the voice is loud.
fn draw_heart(grid: &mut Grid, scene: &Scene) {
    if scene.tweaks.sleepy {
        grid.put(0, 0, 2.0);
        return;
    }
    if scene.lid() < 0.35 {
        grid.put(-1, 0, 3.0);
        grid.put(0, 0, 4.0);
        grid.put(1, 0, 3.0);
        return;
    }
    grid.put(0, 0, 4.0);
    grid.put(1, 0, 3.0);
    grid.put(-1, 0, 3.0);
    grid.put(0, 1, 3.0);
    grid.put(0, -1, 3.0);
    if scene.talking && scene.level > 0.55 {
        for (dx, dy) in [(1, 1), (-1, -1), (1, -1), (-1, 1)] {
            grid.put(dx, dy, 2.0);
        }
    }
}

/// Happy: a short arc of light over the heart. It survives a blink and a sleep — the reference
/// draws it after the heart whichever shape the heart took.
fn draw_arc(grid: &mut Grid, scene: &Scene) {
    if !scene.tweaks.happy {
        return;
    }
    for i in -2i32..=2 {
        let lift = if i.abs() == 2 { 0 } else { 1 };
        grid.put(i, -2 - lift, 3.0);
    }
}

/// A bright tick from the hotspot toward the heart, so the reticle still reads as a pointer.
fn draw_hotspot(grid: &mut Grid) {
    let (dx, dy) = TIP;
    let length = (dx * dx + dy * dy).sqrt();
    for step in 0..3 {
        let along = step as f32;
        put(
            grid,
            -dx + dx / length * along,
            -dy + dy / length * along,
            if step == 0 { 4.0 } else { 3.0 },
        );
    }
}

fn put(grid: &mut Grid, x: f32, y: f32, level: f32) {
    grid.put(x.round() as i32, y.round() as i32, level);
}
