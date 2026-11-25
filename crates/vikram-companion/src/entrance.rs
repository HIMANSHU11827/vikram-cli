//! The sphere's entrance animations: how the body arrives on screen.
//!
//! These are masks and transforms applied to the finished sphere, not a second drawing pass, so
//! the settled frame is exactly the neutral render and every intermediate frame is a subset (or a
//! pure vertical transform) of it. Palette-only by construction: cells are cleared or overwritten
//! with another palette index, never blended.
//!
//! `entrance_t` is the caller's progress, 0 at the start and 1 when the entrance is over. At 1 this
//! module does nothing at all, which is what makes the end byte-identical to
//! [`Entrance::None`](crate::Entrance::None).
//! The durations in [`Entrance::duration_ms`](crate::Entrance::duration_ms) are the design
//! language's entrance window (180–320 ms): a caller ticking at 60 fps advances `entrance_t` by
//! `16.7 / duration_ms`, and each sample is visibly different from the last.

use crate::Scene;
use crate::clamp01;
use crate::grid::{Grid, bayer_threshold};

/// How much of a cell's reveal comes from its distance to the heart, the rest from the Bayer
/// threshold. The radial term orders the picture outward; the dither term breaks the wavefront
/// into dots so it reads as materialising rather than as a shrinking circle.
const MATERIALIZE_RADIAL: f32 = 0.75;
const MATERIALIZE_DITHER: f32 = 0.25;

/// The vertical scale on the way down, sampled from the critically damped landing: squash at
/// contact, one soft overshoot, one counter-bob, settled. Keys are fractions of the 280 ms drop.
const DROP_SCALE: [(f32, f32); 4] = [(0.0, 0.6), (0.35, 1.05), (0.65, 0.97), (1.0, 1.0)];
/// The fall itself, in radii above the resting centre. It reaches zero at the landing key.
const DROP_FALL: [(f32, f32); 3] = [(0.0, -1.0), (0.65, 0.0), (1.0, 0.0)];

pub(crate) fn apply(grid: &mut Grid, scene: &Scene) {
    let progress = clamp01(scene.entrance_t);
    if progress >= 1.0 {
        return;
    }
    match scene.entrance {
        crate::Entrance::None => {}
        crate::Entrance::Materialize => materialize(grid, scene, progress),
        crate::Entrance::Crt => crt(grid, scene, progress),
        crate::Entrance::Drop => drop(grid, scene, progress),
    }
}

/// Dots pop in from the heart outward: a cell is visible once its radial rank plus its dither
/// threshold falls under the progress. Nothing is visible at 0; everything is at 1 (which never
/// reaches this function).
fn materialize(grid: &mut Grid, scene: &Scene, progress: f32) {
    let reach = scene.radius * 1.5 + 4.0;
    let (first_x, first_y, columns, rows) = grid.cell_bounds();
    for y in first_y..first_y + rows {
        for x in first_x..first_x + columns {
            if grid.cell_level(x, y) == crate::grid::TRANSPARENT {
                continue;
            }
            let distance = ((x * x + y * y) as f32).sqrt();
            let reveal = MATERIALIZE_RADIAL * (distance / reach).clamp(0.0, 1.0)
                + MATERIALIZE_DITHER * bayer_threshold(x, y);
            if reveal > progress {
                grid.clear_cell(x, y);
            }
        }
    }
}

/// A bright scanline sweeps from the top of the body to the bottom, and the cells above it are
/// already there. The line itself is drawn at the top level on the cells that exist, so it reads
/// as the beam lighting the picture rather than as a bar floating on nothing.
fn crt(grid: &mut Grid, scene: &Scene, progress: f32) {
    let top = -scene.radius - 3.0;
    let bottom = scene.radius * 1.4 + 3.0;
    let sweep = (top + (bottom - top) * progress).round() as i32;
    let (first_x, first_y, columns, rows) = grid.cell_bounds();
    for y in first_y..first_y + rows {
        let below = y > sweep;
        for x in first_x..first_x + columns {
            if grid.cell_level(x, y) == crate::grid::TRANSPARENT {
                continue;
            }
            if below {
                grid.clear_cell(x, y);
            } else if y == sweep {
                grid.write_cell(x, y, 4.0);
            }
        }
    }
}

/// The globe falls in, squashes on contact and settles. A pure vertical scale about the resting
/// centre: the fall offset and the squash cancel in the body's height, so the measurement a test
/// makes is the scale itself.
fn drop(grid: &mut Grid, scene: &Scene, progress: f32) {
    let scale = keyframes(progress, &DROP_SCALE);
    let fall = keyframes(progress, &DROP_FALL);
    grid.stretch_y(scale, fall * (scene.radius + 2.0));
}

/// Smoothstep between keyed values. Before the first key and after the last the end value holds.
fn keyframes(progress: f32, keys: &[(f32, f32)]) -> f32 {
    let Some((_, first)) = keys.first() else {
        return 1.0;
    };
    let Some((_, last)) = keys.last() else {
        return *first;
    };
    for pair in keys.windows(2) {
        let (from_t, from_v) = pair[0];
        let (to_t, to_v) = pair[1];
        if progress <= to_t {
            let span = to_t - from_t;
            let local = if span.abs() < f32::EPSILON {
                1.0
            } else {
                ((progress - from_t) / span).clamp(0.0, 1.0)
            };
            let eased = local * local * (3.0 - 2.0 * local);
            return from_v + (to_v - from_v) * eased;
        }
    }
    *last
}
