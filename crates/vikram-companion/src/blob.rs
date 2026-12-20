//! The Roamie-style metaball companion: a Bayer-dithered shaded blob with blinking eyes and a
//! voice-reactive mouth/core inside the `unit` cell grid.

use crate::Scene;
use crate::grid::{Grid, bayer_threshold};
use crate::sphere::draw_scan_arc;

/// The metaball threshold: points with field >= 1.0 are inside the body.
const THRESHOLD: f32 = 1.0;

pub(crate) fn draw(grid: &mut Grid, scene: &Scene) {
    draw_projector_pool(grid, scene);

    let r = scene.radius.max(2.0);
    let breath = 1.0 + scene.breath * (scene.t * 1.4).sin();
    let tremor = scene.tweaks.tremor * (scene.t * 48.0).sin();

    // Squash-and-stretch: positive squash widens x and shortens y.
    let rx = (r * breath * (1.0 + scene.squash * 0.14)).max(1.5);
    let ry = (r * breath * (1.0 - scene.squash * 0.12)).max(1.5);

    // Subtle organic lobe sway for the two lower-cheek metaball lobes.
    let sway = (scene.t * 1.7).sin() * 0.04;
    let pulse = scene.wavy * 0.05 * (scene.t * 4.0).sin();

    let lobes: [(f32, f32, f32); 3] = [
        (0.0, -0.04, 0.72 + pulse),
        (-0.34 + sway, 0.24, 0.34),
        (0.34 - sway, 0.24, 0.34),
    ];

    let bound_x = (rx * 1.25).ceil() as i32;
    let bound_y = (ry * 1.25).ceil() as i32;

    for y in -bound_y..=bound_y {
        let ny = y as f32 / ry;
        for x in -bound_x..=bound_x {
            let nx = (x as f32 - tremor) / rx;

            let mut field = 0.0f32;
            for &(cx, cy, weight) in &lobes {
                let dx = nx - cx;
                let dy = ny - cy;
                field += weight / (dx * dx + dy * dy + 0.08);
            }

            // Soft rim falloff so the silhouette dithers smoothly with the 4x4 Bayer matrix.
            if field < THRESHOLD * 0.85 {
                continue;
            }
            let rim = ((field - THRESHOLD * 0.85) / (THRESHOLD * 0.35)).clamp(0.0, 1.0);
            let thresh = bayer_threshold(x, y);
            if rim < 1.0 && rim <= thresh {
                continue;
            }

            // Approximate surface normal from normalized coordinates and field depth.
            let dist_norm = (THRESHOLD / field.max(THRESHOLD)).sqrt().clamp(0.0, 1.0);
            let nz = (1.0 - dist_norm * dist_norm).max(0.0).sqrt();
            let lambert = (-0.45 * nx - 0.6 * ny + 0.66 * nz).clamp(0.0, 1.0);

            // Map shading into palette levels 1..=3 using ordered Bayer dithering; level 4 is
            // reserved for the eyes and voice-reactive core.
            let shade = 1.0 + lambert * 2.0 + if nz > 0.75 { 0.35 } else { 0.0 };
            let base = shade.floor();
            let frac = shade - base;
            let dithered = if frac > thresh { base + 1.0 } else { base };
            grid.put(x, y, dithered.clamp(1.0, 3.0));
        }
    }

    draw_eyes(grid, scene, rx, ry, tremor);
    draw_mouth(grid, scene, rx, ry, tremor);

    if scene.thinking {
        draw_scan_arc(grid, scene);
    }
}

/// Dithered projector pool on the floor under the blob.
fn draw_projector_pool(grid: &mut Grid, scene: &Scene) {
    let centre_y = scene.radius * 1.2;
    let half_width = scene.radius * 0.75;
    let reach = half_width.ceil() as i32;
    for row in -1..=1 {
        for column in -reach..=reach {
            let u =
                1.0 - ((column as f32 / half_width).powi(2) + (row as f32 / 1.4).powi(2)).sqrt();
            if u <= 0.0 {
                continue;
            }
            let cell_y = (centre_y + row as f32).round() as i32;
            if u * 0.9 > bayer_threshold(column, cell_y) {
                grid.put(column, cell_y, if u > 0.5 { 2.0 } else { 1.0 });
            }
        }
    }
}

/// Blinking eyes that track `look_x` / `look_y` and close when blinking or sleepy.
fn draw_eyes(grid: &mut Grid, scene: &Scene, rx: f32, ry: f32, tremor: f32) {
    let cx = scene.look_x * rx * 0.18 + tremor;
    let cy = -ry * 0.14 + scene.look_y * ry * 0.16;
    let sep = (rx * 0.32).max(2.0);

    let eye_rx = (rx * 0.11).round().max(1.0) as i32;
    let lid = if scene.tweaks.wide {
        1.25
    } else if scene.tweaks.sleepy {
        0.0
    } else {
        scene.lid()
    };
    let eye_ry = ((eye_rx as f32) * 1.2 * lid).round() as i32;

    for side in [-1.0f32, 1.0f32] {
        let ex = (cx + side * sep).round() as i32;
        let ey = cy.round() as i32;
        if eye_ry <= 0 {
            for dx in -eye_rx..=eye_rx {
                grid.put(ex + dx, ey, 4.0);
            }
        } else {
            let wf = eye_rx as f32 + 0.4;
            let hf = eye_ry as f32 + 0.4;
            for dy in -eye_ry..=eye_ry {
                for dx in -eye_rx..=eye_rx {
                    let d = ((dx as f32 / wf).powi(2) + (dy as f32 / hf).powi(2)).sqrt();
                    if d <= 1.0 {
                        grid.put(ex + dx, ey + dy, 4.0);
                    }
                }
            }
        }
    }
}

/// Voice-reactive mouth/core below the eyes.
fn draw_mouth(grid: &mut Grid, scene: &Scene, rx: f32, ry: f32, tremor: f32) {
    let mx = (scene.look_x * rx * 0.14 + tremor).round() as i32;
    let my = (ry * 0.24 + scene.look_y * ry * 0.08).round() as i32;

    if scene.talking || scene.level > 0.25 {
        let mw = (rx * (0.14 + 0.08 * scene.level)).round().max(1.0) as i32;
        let mh = (ry * (0.06 + 0.10 * scene.level)).round().max(1.0) as i32;
        let wf = mw as f32 + 0.4;
        let hf = mh as f32 + 0.4;
        for dy in -mh..=mh {
            for dx in -mw..=mw {
                let d = ((dx as f32 / wf).powi(2) + (dy as f32 / hf).powi(2)).sqrt();
                if d <= 1.0 {
                    // Bright rim around a slightly darker inner core when open wide.
                    let level = if d < 0.45 && mh >= 2 { 2.0 } else { 4.0 };
                    grid.write_cell(mx + dx, my + dy, level);
                }
            }
        }
    } else if scene.listening {
        for dx in -1..=1 {
            grid.put(mx + dx, my, 4.0);
        }
    } else {
        grid.put(mx - 1, my, 3.0);
        grid.put(mx, my, 4.0);
        grid.put(mx + 1, my, 3.0);
    }
}
