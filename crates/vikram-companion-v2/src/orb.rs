//! From-scratch LED-matrix 3D golden-spiral Orb, Bayer Blob, Cursor reticle, and Agent Minis.

use crate::theme::{BodyForm, Emote, Look, Mood};
use std::f32::consts::{PI, TAU};
use tiny_skia::{Color, Paint, Pixmap, Rect as SkiaRect, Transform};

/// Pose for a background agent's mini-avatar (`AgentHome`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MiniPose {
    Work,
    Wait,
    Done,
    Fail,
}

/// Draws the companion body centred at `(cx, cy)` with radius `r` into `pixmap`.
#[allow(clippy::too_many_arguments)]
pub fn draw_body(
    pixmap: &mut Pixmap,
    cx: f32,
    cy: f32,
    radius: f32,
    form: BodyForm,
    look: Look,
    mood: Mood,
    emote: Emote,
    t: f32,
    voice: f32,
    look_x: f32,
    look_y: f32,
) {
    let pal = look.palette();
    match form {
        BodyForm::Sphere => draw_sphere(
            pixmap, cx, cy, radius, &pal, mood, emote, t, voice, look_x, look_y,
        ),
        BodyForm::Blob => draw_blob(pixmap, cx, cy, radius, &pal, mood, t, voice),
        BodyForm::Cursor => draw_cursor(pixmap, cx, cy, radius, &pal, mood, t),
        BodyForm::Hologram => {
            draw_hologram(pixmap, cx, cy, radius, &pal, mood, t, voice, look_x, look_y)
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_sphere(
    pixmap: &mut Pixmap,
    cx: f32,
    cy: f32,
    radius: f32,
    pal: &[[u8; 3]; 5],
    mood: Mood,
    emote: Emote,
    t: f32,
    voice: f32,
    look_x: f32,
    look_y: f32,
) {
    let cell = (radius / 12.0).clamp(2.5, 5.0);
    let dot = cell * 0.78;

    let spin = match mood {
        Mood::Thinking => 1.8,
        Mood::Speaking => 0.9 + voice * 1.4,
        Mood::Upset => 2.4,
        Mood::Tired => 0.14,
        _ => 0.36,
    };
    let yaw = t * spin + look_x.clamp(-1.0, 1.0) * 0.5;
    let pitch = look_y.clamp(-1.0, 1.0) * 0.25
        + match mood {
            Mood::Upset => (t * 28.0).sin() * 0.12,
            _ => 0.0,
        };
    let (sy, cyaw) = yaw.sin_cos();
    let (sp, cp) = pitch.sin_cos();

    // Soft outer halo
    let mut halo = Paint::default();
    let hcol = pal[1];
    halo.set_color(Color::from_rgba8(hcol[0], hcol[1], hcol[2], 70));
    if let Some(path) = tiny_skia::PathBuilder::from_circle(cx, cy, radius * 1.15) {
        pixmap.fill_path(
            &path,
            &halo,
            tiny_skia::FillRule::Winding,
            Transform::identity(),
            None,
        );
    }

    // Golden-spiral Fibonacci points on unit sphere
    let n = 180usize;
    let golden_angle = PI * (3.0 - 5.0_f32.sqrt());
    let mut paint = Paint::default();
    paint.anti_alias = false;

    for i in 0..n {
        let y0 = 1.0 - (i as f32 / (n - 1) as f32) * 2.0;
        let r_xy = (1.0 - y0 * y0).max(0.0).sqrt();
        let theta = golden_angle * i as f32;
        let x0 = theta.cos() * r_xy;
        let z0 = theta.sin() * r_xy;

        // Rotate yaw (around Y) then pitch (around X)
        let x1 = x0 * cyaw + z0 * sy;
        let z1 = -x0 * sy + z0 * cyaw;
        let y2 = y0 * cp - z1 * sp;
        let z2 = y0 * sp + z1 * cp;

        if z2 < -0.25 {
            continue;
        }
        let depth = ((z2 + 0.25) / 1.25).clamp(0.0, 1.0);
        let ripple = 0.08 * (y2 * 5.0 - t * 3.5).sin();
        let level_f = (depth * 3.6 + voice * 0.9 + ripple).clamp(0.0, 4.0);
        let idx = (level_f.round() as usize).min(4);
        let rgb = pal[idx];
        let alpha = (110.0 + depth * 145.0).clamp(0.0, 255.0) as u8;
        paint.set_color(Color::from_rgba8(rgb[0], rgb[1], rgb[2], alpha));

        let px = ((cx + x1 * radius) / cell).round() * cell;
        let py = ((cy + y2 * radius) / cell).round() * cell;
        if let Some(rect) = SkiaRect::from_xywh(px - dot * 0.5, py - dot * 0.5, dot, dot) {
            pixmap.fill_rect(rect, &paint, Transform::identity(), None);
        }
    }

    // Glowing heart / core reactive to voice & mood
    let heart_r = radius
        * match mood {
            Mood::Tired => 0.14,
            Mood::Speaking => 0.22 + voice * 0.16,
            Mood::Thinking => 0.20 + 0.05 * (t * 6.0).sin(),
            _ => 0.18 + voice * 0.10,
        };
    let hx = cx + look_x.clamp(-1.0, 1.0) * radius * 0.16;
    let hy = cy + look_y.clamp(-1.0, 1.0) * radius * 0.14;
    let core = pal[4];
    paint.set_color(Color::from_rgba8(core[0], core[1], core[2], 235));
    if let Some(path) = tiny_skia::PathBuilder::from_circle(hx, hy, heart_r) {
        pixmap.fill_path(
            &path,
            &paint,
            tiny_skia::FillRule::Winding,
            Transform::identity(),
            None,
        );
    }

    // Emote spark above orb
    if emote != Emote::None {
        let e_rgb = match emote {
            Emote::Error => [248, 113, 113],
            Emote::Hype => [250, 204, 21],
            _ => pal[4],
        };
        paint.set_color(Color::from_rgba8(e_rgb[0], e_rgb[1], e_rgb[2], 240));
        if let Some(path) =
            tiny_skia::PathBuilder::from_circle(cx + radius * 0.72, cy - radius * 0.72, cell * 0.9)
        {
            pixmap.fill_path(
                &path,
                &paint,
                tiny_skia::FillRule::Winding,
                Transform::identity(),
                None,
            );
        }
    }
}

fn draw_blob(
    pixmap: &mut Pixmap,
    cx: f32,
    cy: f32,
    radius: f32,
    pal: &[[u8; 3]; 5],
    mood: Mood,
    t: f32,
    voice: f32,
) {
    let cell = (radius / 10.0).clamp(3.0, 5.0);
    let dot = cell * 0.8;
    let mut paint = Paint::default();
    let r_i = (radius * 1.2) as i32;
    let step = cell as i32;
    let wobble = 1.0 + voice * 0.18 + 0.05 * (t * 4.0).sin();

    for dy in (-r_i..=r_i).step_by(step.max(2) as usize) {
        for dx in (-r_i..=r_i).step_by(step.max(2) as usize) {
            let fx = dx as f32;
            let fy = dy as f32;
            let ang = fy.atan2(fx);
            let r_eff = radius * wobble * (1.0 + 0.08 * (ang * 3.0 + t * 2.5).sin());
            let d = fx.hypot(fy);
            if d > r_eff {
                continue;
            }
            let norm = 1.0 - (d / r_eff);
            let lvl = ((norm * 4.0) as usize).min(4);
            let rgb = pal[lvl];
            paint.set_color(Color::from_rgba8(rgb[0], rgb[1], rgb[2], 235));
            if let Some(rect) =
                SkiaRect::from_xywh(cx + fx - dot * 0.5, cy + fy - dot * 0.5, dot, dot)
            {
                pixmap.fill_rect(rect, &paint, Transform::identity(), None);
            }
        }
    }
    if mood == Mood::Thinking {
        let rgb = pal[4];
        paint.set_color(Color::from_rgba8(rgb[0], rgb[1], rgb[2], 240));
        if let Some(path) = tiny_skia::PathBuilder::from_circle(cx, cy, radius * 0.2) {
            pixmap.fill_path(
                &path,
                &paint,
                tiny_skia::FillRule::Winding,
                Transform::identity(),
                None,
            );
        }
    }
}

fn draw_cursor(
    pixmap: &mut Pixmap,
    cx: f32,
    cy: f32,
    radius: f32,
    pal: &[[u8; 3]; 5],
    mood: Mood,
    t: f32,
) {
    let mut paint = Paint::default();
    let rgb = pal[3];
    paint.set_color(Color::from_rgba8(rgb[0], rgb[1], rgb[2], 230));
    let mut stroke = tiny_skia::Stroke::default();
    stroke.width = 2.0;
    if let Some(path) = tiny_skia::PathBuilder::from_circle(cx, cy, radius * 0.55) {
        pixmap.stroke_path(&path, &paint, &stroke, Transform::identity(), None);
    }
    let spin = if mood == Mood::Thinking {
        t * 4.0
    } else {
        t * 0.8
    };
    for k in 0..4 {
        let a = spin + k as f32 * (TAU / 4.0);
        let px = cx + a.cos() * radius * 0.8;
        let py = cy + a.sin() * radius * 0.8;
        if let Some(path) = tiny_skia::PathBuilder::from_circle(px, py, 2.2) {
            pixmap.fill_path(
                &path,
                &paint,
                tiny_skia::FillRule::Winding,
                Transform::identity(),
                None,
            );
        }
    }
}

/// Draws a holographic character silhouette (`people.js` style) with scanlines and LED eyes.
#[allow(clippy::too_many_arguments)]
fn draw_hologram(
    pixmap: &mut Pixmap,
    cx: f32,
    cy: f32,
    radius: f32,
    pal: &[[u8; 3]; 5],
    mood: Mood,
    t: f32,
    voice: f32,
    look_x: f32,
    look_y: f32,
) {
    let bob = (t * 2.4).sin() * 2.0;
    let pulse = 1.0 + voice * 0.12;
    let hr = radius * 0.44 * pulse;
    let head_y = cy - radius * 0.16 + bob;

    // Outer holo ring
    let mut halo = Paint::default();
    halo.set_color(Color::from_rgba8(pal[2][0], pal[2][1], pal[2][2], 65));
    if let Some(path) = tiny_skia::PathBuilder::from_circle(cx, cy + bob, radius * 0.96) {
        pixmap.fill_path(
            &path,
            &halo,
            tiny_skia::FillRule::Winding,
            Transform::identity(),
            None,
        );
    }

    // Shoulders arc / capsule
    let mut body_paint = Paint::default();
    body_paint.set_color(Color::from_rgba8(pal[3][0], pal[3][1], pal[3][2], 195));
    if let Some(shoulders) = SkiaRect::from_xywh(
        cx - radius * 0.56,
        head_y + hr * 1.05,
        radius * 1.12,
        radius * 0.52,
    ) {
        let mut pb = tiny_skia::PathBuilder::new();
        pb.push_rect(shoulders);
        if let Some(path) = pb.finish() {
            pixmap.fill_path(
                &path,
                &body_paint,
                tiny_skia::FillRule::Winding,
                Transform::identity(),
                None,
            );
        }
    }

    // Head
    if let Some(path) = tiny_skia::PathBuilder::from_circle(cx, head_y, hr) {
        pixmap.fill_path(
            &path,
            &body_paint,
            tiny_skia::FillRule::Winding,
            Transform::identity(),
            None,
        );
    }

    // Hologram scanlines
    let mut scan = Paint::default();
    scan.anti_alias = false;
    scan.set_color(Color::from_rgba8(pal[0][0], pal[0][1], pal[0][2], 110));
    let phase = (t * 24.0) as i32 % 6;
    let mut y = (cy - radius) as i32 + phase;
    while y < (cy + radius) as i32 {
        if let Some(line) = SkiaRect::from_xywh(cx - radius * 0.65, y as f32, radius * 1.3, 1.5) {
            pixmap.fill_rect(line, &scan, Transform::identity(), None);
        }
        y += 6;
    }

    // Expressive eyes
    let eye_col = if mood == Mood::Upset {
        [248, 113, 113]
    } else {
        pal[4]
    };
    let mut ep = Paint::default();
    ep.anti_alias = false;
    ep.set_color(Color::from_rgba8(eye_col[0], eye_col[1], eye_col[2], 255));
    let dx = look_x.clamp(-1.0, 1.0) * 3.0;
    let dy = look_y.clamp(-1.0, 1.0) * 2.0;
    let blink = if ((t * 0.7).sin()) > 0.96 { 1.5 } else { 4.0 };
    for ex in [cx - hr * 0.36 + dx, cx + hr * 0.22 + dx] {
        if let Some(r) = SkiaRect::from_xywh(ex, head_y - 2.0 + dy, 4.0, blink) {
            pixmap.fill_rect(r, &ep, Transform::identity(), None);
        }
    }
}

/// Draws a compact background-agent mini-avatar (`Roamie.minis`) at `(cx, cy)`.
pub fn draw_mini(
    pixmap: &mut Pixmap,
    cx: f32,
    cy: f32,
    size: f32,
    look: Look,
    pose: MiniPose,
    t: f32,
) {
    let pal = look.palette();
    let mut paint = Paint::default();
    let r = size * 0.42;
    let body_rgb = match pose {
        MiniPose::Work => pal[3],
        MiniPose::Wait => [250, 204, 21],
        MiniPose::Done => pal[4],
        MiniPose::Fail => [248, 113, 113],
    };
    let bob = if pose == MiniPose::Work {
        (t * 6.0).sin() * 1.5
    } else {
        0.0
    };
    paint.set_color(Color::from_rgba8(
        body_rgb[0],
        body_rgb[1],
        body_rgb[2],
        235,
    ));
    if let Some(path) = tiny_skia::PathBuilder::from_circle(cx, cy + bob, r) {
        pixmap.fill_path(
            &path,
            &paint,
            tiny_skia::FillRule::Winding,
            Transform::identity(),
            None,
        );
    }
    // Two pixel eyes
    let eye = pal[0];
    paint.set_color(Color::from_rgba8(eye[0], eye[1], eye[2], 255));
    for ex in [cx - r * 0.35, cx + r * 0.15] {
        if let Some(rect) = SkiaRect::from_xywh(ex, cy + bob - r * 0.15, 2.0, 2.5) {
            pixmap.fill_rect(rect, &paint, Transform::identity(), None);
        }
    }
}
