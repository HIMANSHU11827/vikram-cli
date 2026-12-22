//! Pure-Rust 3D lit mesh renderer ported from Roamies (`showcase/roamies/ink3d.js`).
//!
//! Supports `Sphere`, `Torus`, `Cylinder`, `Cone`, and `Box` primitives with
//! `Spin`, `Orbit`, `Slide`, and `Pulse` animations, Lambertian + rim lighting,
//! perspective projection, and painter's-algorithm depth sorting onto `tiny_skia::Pixmap`.

use crate::surfaces::fill_glass_rect;
use crate::text::draw_text;
use crate::theme::{Rect, glass};
use std::f32::consts::{PI, TAU};
use tiny_skia::{Color, FillRule, Paint, PathBuilder, Pixmap, Transform};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shape3D {
    Sphere,
    Torus,
    Cylinder,
    Cone,
    Box,
}

impl Shape3D {
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "sphere" => Some(Self::Sphere),
            "torus" | "ring" => Some(Self::Torus),
            "cylinder" => Some(Self::Cylinder),
            "cone" => Some(Self::Cone),
            "box" | "cube" => Some(Self::Box),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MotionKind {
    Spin,
    Orbit,
    Slide,
    Pulse,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Motion3D {
    pub kind: MotionKind,
    pub axis: char,
    pub secs: f32,
    pub to: [f32; 3],
    pub around: [f32; 3],
}

#[derive(Clone, Debug, PartialEq)]
pub struct Part3D {
    pub shape: Shape3D,
    pub at: [f32; 3],
    pub size: [f32; 3],
    pub rot_deg: [f32; 3],
    pub color: [u8; 3],
    pub glass: bool,
    pub label: Option<String>,
    pub motion: Option<Motion3D>,
}

pub fn tone_color(tone: Option<&str>) -> [u8; 3] {
    match tone.unwrap_or("teal").trim().to_ascii_lowercase().as_str() {
        "white" => [238, 242, 247],
        "sky" => [56, 189, 248],
        "lime" => [163, 230, 53],
        "amber" => [251, 191, 36],
        "lilac" => [192, 132, 252],
        "coral" | "red" => [248, 113, 113],
        _ => [45, 212, 191],
    }
}

struct Tri {
    p: [[f32; 3]; 3],
    n: [f32; 3],
    color: [u8; 3],
    glass: bool,
    depth: f32,
}

fn rot_x(v: [f32; 3], a: f32) -> [f32; 3] {
    let (s, c) = a.sin_cos();
    [v[0], v[1] * c - v[2] * s, v[1] * s + v[2] * c]
}

fn rot_y(v: [f32; 3], a: f32) -> [f32; 3] {
    let (s, c) = a.sin_cos();
    [v[0] * c + v[2] * s, v[1], -v[0] * s + v[2] * c]
}

fn rot_z(v: [f32; 3], a: f32) -> [f32; 3] {
    let (s, c) = a.sin_cos();
    [v[0] * c - v[1] * s, v[0] * s + v[1] * c, v[2]]
}

fn rot_axis(v: [f32; 3], axis: char, a: f32) -> [f32; 3] {
    match axis {
        'x' | 'X' => rot_x(v, a),
        'z' | 'Z' => rot_z(v, a),
        _ => rot_y(v, a),
    }
}

fn normalize(v: [f32; 3]) -> [f32; 3] {
    let l = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt().max(1e-5);
    [v[0] / l, v[1] / l, v[2] / l]
}

fn gen_mesh(shape: Shape3D) -> Vec<([f32; 3], [f32; 3], [f32; 3])> {
    let mut tris = Vec::new();
    match shape {
        Shape3D::Sphere => {
            let (nu, nv) = (16, 10);
            let pt = |u: f32, v: f32| -> [f32; 3] {
                let t = u * TAU;
                let f = v * PI;
                [
                    0.5 * f.sin() * t.cos(),
                    0.5 * f.cos(),
                    0.5 * f.sin() * t.sin(),
                ]
            };
            for i in 0..nu {
                for j in 0..nv {
                    let (u0, u1) = (i as f32 / nu as f32, (i + 1) as f32 / nu as f32);
                    let (v0, v1) = (j as f32 / nv as f32, (j + 1) as f32 / nv as f32);
                    let (p00, p10, p11, p01) = (pt(u0, v0), pt(u1, v0), pt(u1, v1), pt(u0, v1));
                    tris.push((p00, p10, p11));
                    tris.push((p00, p11, p01));
                }
            }
        }
        Shape3D::Torus => {
            let (nu, nv) = (20, 10);
            let pt = |u: f32, v: f32| -> [f32; 3] {
                let t = u * TAU;
                let f = v * TAU;
                let (r0, r) = (0.36, 0.14);
                let (ct, st) = (t.cos(), t.sin());
                let (cf, sf) = (f.cos(), f.sin());
                [(r0 + r * cf) * ct, r * sf, (r0 + r * cf) * st]
            };
            for i in 0..nu {
                for j in 0..nv {
                    let (u0, u1) = (i as f32 / nu as f32, (i + 1) as f32 / nu as f32);
                    let (v0, v1) = (j as f32 / nv as f32, (j + 1) as f32 / nv as f32);
                    let (p00, p10, p11, p01) = (pt(u0, v0), pt(u1, v0), pt(u1, v1), pt(u0, v1));
                    tris.push((p00, p10, p11));
                    tris.push((p00, p11, p01));
                }
            }
        }
        Shape3D::Cylinder | Shape3D::Cone => {
            let n = 18;
            let top_r = if shape == Shape3D::Cone { 0.0 } else { 0.5 };
            for i in 0..n {
                let a0 = i as f32 / n as f32 * TAU;
                let a1 = (i + 1) as f32 / n as f32 * TAU;
                let b0 = [0.5 * a0.cos(), -0.5, 0.5 * a0.sin()];
                let b1 = [0.5 * a1.cos(), -0.5, 0.5 * a1.sin()];
                let t0 = [top_r * a0.cos(), 0.5, top_r * a0.sin()];
                let t1 = [top_r * a1.cos(), 0.5, top_r * a1.sin()];
                tris.push((b0, b1, t1));
                if top_r > 0.0 {
                    tris.push((b0, t1, t0));
                    tris.push(([0.0, 0.5, 0.0], t0, t1));
                }
                tris.push(([0.0, -0.5, 0.0], b1, b0));
            }
        }
        Shape3D::Box => {
            let corners = [
                [-0.5, -0.5, -0.5],
                [0.5, -0.5, -0.5],
                [0.5, 0.5, -0.5],
                [-0.5, 0.5, -0.5],
                [-0.5, -0.5, 0.5],
                [0.5, -0.5, 0.5],
                [0.5, 0.5, 0.5],
                [-0.5, 0.5, 0.5],
            ];
            let faces = [
                [0, 1, 2, 3],
                [5, 4, 7, 6],
                [4, 0, 3, 7],
                [1, 5, 6, 2],
                [3, 2, 6, 7],
                [4, 5, 1, 0],
            ];
            for [a, b, c, d] in faces {
                tris.push((corners[a], corners[b], corners[c]));
                tris.push((corners[a], corners[c], corners[d]));
            }
        }
    }
    tris
}

/// Renders a list of 3D parts inside a frosted dark glass 3D card at `(x, y, w, h)`.
pub fn draw_3d_card(
    pixmap: &mut Pixmap,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    title: Option<&str>,
    parts: &[Part3D],
    t: f32,
) -> Rect {
    let rect = Rect::new(x, y, w, h);
    fill_glass_rect(pixmap, rect, 16.0, glass::BG, glass::BORDER);
    if let Some(title) = title {
        let short_title: String = if title.chars().count() > 36 {
            format!("{}...", title.chars().take(33).collect::<String>())
        } else {
            title.to_owned()
        };
        draw_text(
            pixmap,
            &short_title,
            rect.x + 14.0,
            rect.y + 10.0,
            13.0,
            glass::INK_TEAL,
        );
    }

    let cx = rect.x + rect.w * 0.5;
    let cy = rect.y + rect.h * 0.50;
    let cam_yaw = 0.45 + t * 0.25;
    let cam_pitch = -0.32;
    let light = normalize([-0.45, 0.75, 0.55]);

    let mut all_tris: Vec<Tri> = Vec::new();
    let mut legend_items: Vec<([u8; 3], &str)> = Vec::new();
    let mut max_extent: f32 = 0.6;

    for part in parts.iter().take(32) {
        let mut at = part.at;
        let mut size = part.size;
        let mut extra_rot: Option<(char, f32)> = None;
        if let Some(mo) = &part.motion {
            let ph = (t / mo.secs.clamp(0.3, 60.0)) * TAU;
            match mo.kind {
                MotionKind::Spin => extra_rot = Some((mo.axis, ph)),
                MotionKind::Orbit => {
                    let rel = [
                        at[0] - mo.around[0],
                        at[1] - mo.around[1],
                        at[2] - mo.around[2],
                    ];
                    let r = rot_axis(rel, mo.axis, ph);
                    at = [
                        r[0] + mo.around[0],
                        r[1] + mo.around[1],
                        r[2] + mo.around[2],
                    ];
                    extra_rot = Some((mo.axis, ph));
                }
                MotionKind::Slide => {
                    let k = (1.0 - ph.cos()) * 0.5;
                    at = [
                        at[0] + (mo.to[0] - at[0]) * k,
                        at[1] + (mo.to[1] - at[1]) * k,
                        at[2] + (mo.to[2] - at[2]) * k,
                    ];
                }
                MotionKind::Pulse => {
                    let s = 1.0 + 0.14 * ph.sin();
                    size = [size[0] * s, size[1] * s, size[2] * s];
                }
            }
        }

        let xform = |v: [f32; 3]| -> [f32; 3] {
            let mut p = [v[0] * size[0], v[1] * size[1], v[2] * size[2]];
            p = rot_x(p, part.rot_deg[0].to_radians());
            p = rot_y(p, part.rot_deg[1].to_radians());
            p = rot_z(p, part.rot_deg[2].to_radians());
            if let Some((ax, ang)) = extra_rot {
                p = rot_axis(p, ax, ang);
            }
            p = [p[0] + at[0], p[1] + at[1], p[2] + at[2]];
            p = rot_y(p, cam_yaw);
            p = rot_x(p, cam_pitch);
            p
        };

        if let Some(lbl) = part.label.as_deref()
            && !lbl.trim().is_empty()
            && legend_items.len() < 4
        {
            legend_items.push((part.color, lbl.trim()));
        }

        for (v0, v1, v2) in gen_mesh(part.shape) {
            let p0 = xform(v0);
            let p1 = xform(v1);
            let p2 = xform(v2);
            for p in [p0, p1, p2] {
                max_extent = max_extent.max(p[0].abs()).max(p[1].abs());
            }
            let e1 = [p1[0] - p0[0], p1[1] - p0[1], p1[2] - p0[2]];
            let e2 = [p2[0] - p0[0], p2[1] - p0[1], p2[2] - p0[2]];
            let n = normalize([
                e1[1] * e2[2] - e1[2] * e2[1],
                e1[2] * e2[0] - e1[0] * e2[2],
                e1[0] * e2[1] - e1[1] * e2[0],
            ]);
            if !part.glass && n[2] < 0.0 {
                continue;
            }
            let depth = (p0[2] + p1[2] + p2[2]) / 3.0;
            all_tris.push(Tri {
                p: [p0, p1, p2],
                n,
                color: part.color,
                glass: part.glass,
                depth,
            });
        }
    }

    all_tris.sort_by(|a, b| a.depth.total_cmp(&b.depth));
    let scale = ((rect.w.min(rect.h) * 0.34) / max_extent).min(rect.w.min(rect.h) * 0.44);

    let mut paint = Paint::default();
    for tri in all_tris {
        let lam = (tri.n[0] * light[0] + tri.n[1] * light[1] + tri.n[2] * light[2]).max(0.0);
        let rim = (1.0 - tri.n[2].abs()).clamp(0.0, 1.0).powf(2.0);
        let lit = 0.25 + 0.75 * lam;
        let r = ((tri.color[0] as f32 * lit + 60.0 * rim).min(255.0)) as u8;
        let g = ((tri.color[1] as f32 * lit + 70.0 * rim).min(255.0)) as u8;
        let b = ((tri.color[2] as f32 * lit + 70.0 * rim).min(255.0)) as u8;
        let alpha = if tri.glass {
            (70.0 + 110.0 * rim) as u8
        } else {
            245
        };
        paint.set_color(Color::from_rgba8(r, g, b, alpha));

        let mut pb = PathBuilder::new();
        for (i, v) in tri.p.iter().enumerate() {
            let persp = 2.6 / (2.6 - (v[2] / max_extent.max(1.0))).max(0.5);
            let sx = (cx + v[0] * scale * persp).clamp(rect.x + 8.0, rect.x + rect.w - 8.0);
            let sy = (cy - v[1] * scale * persp).clamp(rect.y + 34.0, rect.y + rect.h - 28.0);
            if i == 0 {
                pb.move_to(sx, sy);
            } else {
                pb.line_to(sx, sy);
            }
        }
        pb.close();
        if let Some(path) = pb.finish() {
            pixmap.fill_path(
                &path,
                &paint,
                FillRule::Winding,
                Transform::identity(),
                None,
            );
        }
    }

    if !legend_items.is_empty() {
        let mut lx = rect.x + 14.0;
        let ly = rect.y + rect.h - 22.0;
        for (col, lbl) in legend_items {
            let short: String = if lbl.chars().count() > 16 {
                format!("{}...", lbl.chars().take(13).collect::<String>())
            } else {
                lbl.to_owned()
            };
            let sw_rect = Rect::new(lx, ly + 3.0, 8.0, 8.0);
            fill_glass_rect(
                pixmap,
                sw_rect,
                2.0,
                [col[0], col[1], col[2], 240],
                glass::BORDER,
            );
            draw_text(pixmap, &short, lx + 12.0, ly, 10.5, glass::TEXT);
            lx += (short.len() as f32 * 6.5 + 22.0).max(60.0);
            if lx > rect.x + rect.w - 60.0 {
                break;
            }
        }
    }

    rect
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_animated_3d_primitives() {
        let mut pm = Pixmap::new(360, 300).unwrap();
        let parts = vec![
            Part3D {
                shape: Shape3D::Sphere,
                at: [0.0, 0.0, 0.0],
                size: [0.6, 0.6, 0.6],
                rot_deg: [0.0, 0.0, 0.0],
                color: [18, 22, 28],
                glass: false,
                label: Some("Horizon".into()),
                motion: None,
            },
            Part3D {
                shape: Shape3D::Torus,
                at: [0.0, 0.0, 0.0],
                size: [1.3, 1.3, 1.3],
                rot_deg: [20.0, 0.0, 0.0],
                color: tone_color(Some("amber")),
                glass: true,
                label: None,
                motion: Some(Motion3D {
                    kind: MotionKind::Spin,
                    axis: 'y',
                    secs: 4.0,
                    to: [0.0; 3],
                    around: [0.0; 3],
                }),
            },
        ];
        let rect = draw_3d_card(
            &mut pm,
            10.0,
            10.0,
            340.0,
            280.0,
            Some("Black Hole 3D"),
            &parts,
            1.2,
        );
        assert_eq!(rect.w, 340.0);
        assert!(pm.data().iter().any(|&b| b != 0));
    }
}
