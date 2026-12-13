//! The point sphere: golden-spiral dots rotated into view, rippled, shaded and drawn as LEDs.
//!
//! The globe is not a mesh. It is 520 points (260 when the radius is under nine cells), each one
//! drawn as a single LED, so the sphere reads as a hologram made of lamps. Everything that moves
//! it — the yaw, the breath, the ripple, the tremor — moves the points, never a surface.

use std::sync::OnceLock;

use crate::Scene;
use crate::grid::Grid;

/// Points on the unit sphere for the full-size form.
pub(crate) const DOTS: usize = 520;
/// Points for the small form.
pub(crate) const DOTS_SMALL: usize = 260;
/// Below this radius in cells the sparse set is used: a small globe cannot resolve 520 dots.
pub(crate) const SMALL_DOT_GATE: f32 = 9.0;

/// The golden angle the spiral steps by, to five decimals — the reference's literal, so the
/// dots land on the same latitudes and longitudes.
const GOLDEN_ANGLE: f32 = 2.39996;

/// How far a point has to be behind the eye plane before it is drawn as a back-face dot.
const BACK_FACE: f32 = -0.15;

/// The yaw at rest, and the tilt that makes the globe look like a globe rather than a wheel.
pub(crate) const PITCH: f32 = -0.42;

static FULL: OnceLock<Vec<[f32; 3]>> = OnceLock::new();
static SMALL: OnceLock<Vec<[f32; 3]>> = OnceLock::new();

/// The sphere points, computed once per dot count. Deterministic: no time, no randomness.
pub(crate) fn points(small: bool) -> &'static [[f32; 3]] {
    if small {
        SMALL.get_or_init(|| golden_spiral(DOTS_SMALL))
    } else {
        FULL.get_or_init(|| golden_spiral(DOTS))
    }
}

/// Equal-area latitude rings, one golden-angle step of longitude per point. The poles are the
/// y axis: `y` is the latitude, `x` and `z` the equator.
fn golden_spiral(count: usize) -> Vec<[f32; 3]> {
    (0..count)
        .map(|i| {
            let y = 1.0 - (2.0 * (i as f32 + 0.5)) / count as f32;
            let ring = (1.0 - y * y).max(0.0).sqrt();
            let angle = i as f32 * GOLDEN_ANGLE;
            [ring * angle.cos(), y, ring * angle.sin()]
        })
        .collect()
}

pub(crate) fn draw(grid: &mut Grid, scene: &Scene) {
    draw_projector_pool(grid, scene);

    let dots = points(scene.radius < SMALL_DOT_GATE);
    let (sin_spin, cos_spin) = scene.yaw.sin_cos();
    let (sin_pitch, cos_pitch) = scene.pitch.sin_cos();
    let breath = 1.0 + scene.breath * (scene.t * 1.4).sin();
    let tremor = scene.tweaks.tremor * (scene.t * 48.0).sin();

    for point in dots {
        // The ripple runs over the surface in two parts: one band travelling pole to pole, one
        // wrapped around the equator. Only the second is fixed to the point, not the view.
        let band = (point[1] * 7.0 - scene.t * scene.ripple_speed).sin() * 0.5
            + (point[2].atan2(point[0]) * 5.0 + scene.t * 4.0).sin() * 0.5;
        // The voice bulges the dots outward along the band.
        let reach = scene.radius * breath * (1.0 + scene.wavy * 0.16 * band);

        let x = point[0] * cos_spin + point[2] * sin_spin;
        let z = -point[0] * sin_spin + point[2] * cos_spin;
        let y = point[1] * cos_pitch - z * sin_pitch;
        let z = point[1] * sin_pitch + z * cos_pitch;

        // Squash-and-stretch, the reference's bounce terms: a positive impulse stretches the
        // globe wide and short, a negative one tall and narrow.
        let px = x * reach * (1.0 + scene.squash * 0.05) + tremor;
        let py = y * reach * (1.0 - scene.squash * 0.04);

        // A point on the far side is only a hint of the globe: level 1, and only where the
        // ordered dither lets it through, so the back reads as a fine veil.
        if z < BACK_FACE {
            if dither_pass(px.floor() as i32, py.floor() as i32) {
                grid.put(px.round() as i32, py.round() as i32, 1.0);
            }
            continue;
        }

        // Lambert, lit from the top left and slightly toward the viewer, plus the ripple crest
        // and a bonus for the dots squaring up to the eye.
        let lambert = (-0.45 * x - 0.6 * y + 0.66 * z).clamp(0.0, 1.0);
        let level = 1.0
            + lambert * 1.6
            + band.max(0.0) * scene.wavy * 1.4
            + if z > 0.7 { 0.4 } else { 0.0 };
        // The globe's own dots stop one level short of the top: the brightest LED in the frame
        // belongs to the heart, never to the shell.
        grid.put(
            px.round() as i32,
            py.round() as i32,
            level.round().clamp(1.0, 3.0),
        );
    }

    draw_heart(grid, scene);
    if scene.thinking {
        draw_scan_arc(grid, scene);
    }
}

/// A faint ellipse of light on the floor under the hologram: the projector's pool. It is drawn
/// through the same dither as the back face, so it reads as scattered light rather than a disc.
fn draw_projector_pool(grid: &mut Grid, scene: &Scene) {
    let centre_y = scene.radius * 1.3;
    let half_width = scene.radius * 0.75;
    let reach = half_width.ceil() as i32;
    for row in -1..=1 {
        for column in -reach..=reach {
            let u =
                1.0 - ((column as f32 / half_width).powi(2) + (row as f32 / 1.4).powi(2)).sqrt();
            if u <= 0.0 {
                continue;
            }
            let cell_x = column;
            let cell_y = (centre_y + row as f32).round() as i32;
            if u * 0.9 > threshold(cell_x, cell_y) {
                grid.put(cell_x, cell_y, if u > 0.5 { 2.0 } else { 1.0 });
            }
        }
    }
}

/// The lit core. Three rings — brightest in the middle, a rim of level 2 — drawn as a disc
/// squashed by the lid. A blink flattens it to one bright line, so the eye shuts rather than
/// vanishing.
pub(crate) fn heart_shape(scene: &Scene) -> (i32, i32) {
    let tweaks = &scene.tweaks;
    // The base radius, the voice's share and the mood's scale all arrive pre-blended, so a mood
    // change moves the heart instead of swapping it.
    let radius = tweaks.heart_base + scene.level * tweaks.heart_voice;
    let across = (scene.radius * radius * tweaks.heart_scale)
        .round()
        .max(1.0) as i32;
    // A surprised face opens the lid wide (and forces it open), so the heart grows taller
    // instead of being clipped by the blink.
    let tall = if tweaks.wide {
        (across as f32 * 1.25).round()
    } else {
        (across as f32 * scene.lid()).round()
    };
    (across, tall.max(0.0) as i32)
}

fn draw_heart(grid: &mut Grid, scene: &Scene) {
    let (radius, tall) = heart_shape(scene);
    let wide = radius as f32 + 0.5;
    let high = tall as f32 + 0.5;
    // The heart sits where the globe looks: the reference offsets it by `0.18` of the radius
    // across and `0.14` down the look, so a turned globe carries its core with it.
    let hx = (scene.look_x * scene.radius * 0.18).round() as i32;
    let hy = (scene.look_y * scene.radius * 0.14).round() as i32;
    for y in -radius - 1..=radius + 1 {
        for x in -radius - 1..=radius + 1 {
            let distance = ((x as f32 / wide).powi(2) + (y as f32 / high).powi(2)).sqrt();
            if distance > 1.35 {
                continue;
            }
            let level = if distance < 0.55 {
                4.0
            } else if distance < 1.0 {
                3.0
            } else {
                2.0
            };
            grid.put(x + hx, y + hy, level);
        }
    }
    if tall == 0 {
        for x in -radius..=radius {
            grid.put(x + hx, hy, 4.0);
        }
    }
}

/// Ten cells trailing a circle just outside the globe: the scan of a mind at work.
pub(crate) fn draw_scan_arc(grid: &mut Grid, scene: &Scene) {
    let orbit = scene.radius + 2.0;
    for step in 0..10 {
        let angle = scene.t * 3.2 - step as f32 * 0.07;
        let level = if step < 3 {
            4.0
        } else if step < 6 {
            3.0
        } else {
            2.0
        };
        grid.put(
            (angle.cos() * orbit).round() as i32,
            (angle.sin() * orbit * 0.96).round() as i32,
            level,
        );
    }
}

/// The ordered-dither threshold of a cell, in 0..1.
fn threshold(x: i32, y: i32) -> f32 {
    crate::grid::bayer_threshold(x, y)
}

/// Half the cells pass, so half the back-facing dots are drawn.
pub(crate) fn dither_pass(x: i32, y: i32) -> bool {
    threshold(x, y) < 0.5
}
