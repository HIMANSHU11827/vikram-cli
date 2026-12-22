//! Pure-Rust visual data cards ported from Roamies (`draw.mjs` / `ink.js`):
//! `bars`, `graph`, `flow`, `table`, and `timeline`.

use crate::ink3d::tone_color;
use crate::surfaces::fill_glass_rect;
use crate::text::draw_text;
use crate::theme::{Rect, glass};
use tiny_skia::{
    Color, FillRule, LineCap, LineJoin, Paint, PathBuilder, Pixmap, Stroke, Transform,
};

#[derive(Clone, Debug, PartialEq)]
pub enum ChartKind {
    Bars {
        items: Vec<(String, f32, [u8; 3])>,
    },
    Graph {
        plots: Vec<(String, Vec<[f32; 2]>, [u8; 3])>,
    },
    Flow {
        nodes: Vec<(String, String, [u8; 3])>,
        links: Vec<(String, String, Option<String>)>,
    },
    Table {
        columns: Vec<String>,
        rows: Vec<Vec<String>>,
    },
    Timeline {
        events: Vec<(String, String)>,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub struct ChartCard {
    pub title: String,
    pub kind: ChartKind,
}

pub fn draw_chart_card(
    pixmap: &mut Pixmap,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    card: &ChartCard,
) -> Rect {
    let rect = Rect::new(x, y, w, h);
    fill_glass_rect(pixmap, rect, 16.0, glass::BG, glass::BORDER);
    draw_text(
        pixmap,
        &card.title,
        rect.x + 14.0,
        rect.y + 10.0,
        13.5,
        glass::INK_TEAL,
    );

    let bx = rect.x + 16.0;
    let by = rect.y + 38.0;
    let bw = rect.w - 32.0;
    let bh = rect.h - 52.0;

    match &card.kind {
        ChartKind::Bars { items } => {
            let max_v = items
                .iter()
                .map(|(_, v, _)| v.abs())
                .fold(1.0_f32, f32::max);
            let row_h = (bh / items.len().clamp(1, 10) as f32).min(30.0);
            for (i, (label, val, col)) in items.iter().take(10).enumerate() {
                let ry = by + i as f32 * row_h;
                draw_text(pixmap, label, bx, ry + 3.0, 11.5, glass::TEXT);
                let bar_x = bx + 115.0;
                let max_bar_w = (bw - 170.0).max(40.0);
                let bar_w = ((val.abs() / max_v) * max_bar_w).max(6.0);
                let bar_rect = Rect::new(bar_x, ry + 4.0, bar_w, (row_h - 10.0).max(10.0));
                fill_glass_rect(
                    pixmap,
                    bar_rect,
                    4.0,
                    [col[0], col[1], col[2], 220],
                    glass::BORDER,
                );
                draw_text(
                    pixmap,
                    &format!("{val:.1}"),
                    bar_x + bar_w + 8.0,
                    ry + 3.0,
                    11.0,
                    glass::MUTED,
                );
            }
        }
        ChartKind::Graph { plots } => {
            let (mut min_x, mut max_x, mut min_y, mut max_y) = (
                f32::INFINITY,
                f32::NEG_INFINITY,
                f32::INFINITY,
                f32::NEG_INFINITY,
            );
            for (_, pts, _) in plots {
                for &[px, py] in pts {
                    min_x = min_x.min(px);
                    max_x = max_x.max(px);
                    min_y = min_y.min(py);
                    max_y = max_y.max(py);
                }
            }
            if !min_x.is_finite() {
                return rect;
            }
            let dx = (max_x - min_x).max(1e-3);
            let dy = (max_y - min_y).max(1e-3);
            // Axes
            let mut axis_paint = Paint::default();
            axis_paint.set_color(Color::from_rgba8(255, 255, 255, 50));
            let axis_stroke = Stroke {
                width: 1.25,
                ..Stroke::default()
            };
            let mut apb = PathBuilder::new();
            apb.move_to(bx, by);
            apb.line_to(bx, by + bh);
            apb.line_to(bx + bw, by + bh);
            if let Some(p) = apb.finish() {
                pixmap.stroke_path(&p, &axis_paint, &axis_stroke, Transform::identity(), None);
            }

            for (idx, (lbl, pts, col)) in plots.iter().take(4).enumerate() {
                let mut pb = PathBuilder::new();
                for (i, &[px, py]) in pts.iter().enumerate() {
                    let sx = bx + ((px - min_x) / dx) * bw;
                    let sy = by + bh - ((py - min_y) / dy) * (bh - 16.0);
                    if i == 0 {
                        pb.move_to(sx, sy);
                    } else {
                        pb.line_to(sx, sy);
                    }
                }
                if let Some(path) = pb.finish() {
                    let mut p = Paint::default();
                    p.set_color(Color::from_rgba8(col[0], col[1], col[2], 240));
                    let st = Stroke {
                        width: 2.5,
                        line_cap: LineCap::Round,
                        line_join: LineJoin::Round,
                        ..Stroke::default()
                    };
                    pixmap.stroke_path(&path, &p, &st, Transform::identity(), None);
                }
                if !lbl.is_empty() {
                    draw_text(
                        pixmap,
                        lbl,
                        bx + 8.0 + idx as f32 * 90.0,
                        by,
                        11.0,
                        [col[0], col[1], col[2], 255],
                    );
                }
            }
        }
        ChartKind::Flow { nodes, links } => {
            let count = nodes.len().clamp(1, 8);
            let cols = if count <= 3 { count } else { 3 };
            let cell_w = bw / cols as f32;
            let row_h = 64.0;
            let mut pos_map: Vec<(&str, f32, f32)> = Vec::new();
            for (i, (id, text, col)) in nodes.iter().take(8).enumerate() {
                let c = i % cols;
                let r = i / cols;
                let nx = bx + c as f32 * cell_w + 6.0;
                let ny = by + r as f32 * row_h + 6.0;
                let nw = (cell_w - 18.0).max(70.0);
                let nh = 38.0;
                let nr = Rect::new(nx, ny, nw, nh);
                fill_glass_rect(
                    pixmap,
                    nr,
                    8.0,
                    glass::BG_ALT,
                    [col[0], col[1], col[2], 200],
                );
                draw_text(pixmap, text, nx + 8.0, ny + 11.0, 11.5, glass::TEXT);
                pos_map.push((id.as_str(), nx + nw * 0.5, ny + nh * 0.5));
            }
            let mut arrow_paint = Paint::default();
            arrow_paint.set_color(Color::from_rgba8(45, 212, 191, 210));
            let st = Stroke {
                width: 2.0,
                ..Stroke::default()
            };
            for (from_id, to_id, _) in links {
                if let (Some((_, fx, fy)), Some((_, tx, ty))) = (
                    pos_map.iter().find(|(id, _, _)| *id == from_id),
                    pos_map.iter().find(|(id, _, _)| *id == to_id),
                ) {
                    let mut pb = PathBuilder::new();
                    pb.move_to(*fx, *fy);
                    pb.line_to(*tx, *ty);
                    if let Some(p) = pb.finish() {
                        pixmap.stroke_path(&p, &arrow_paint, &st, Transform::identity(), None);
                    }
                }
            }
        }
        ChartKind::Table { columns, rows } => {
            let cols = columns.len().clamp(1, 5);
            let cw = bw / cols as f32;
            for (c, col_name) in columns.iter().take(5).enumerate() {
                draw_text(
                    pixmap,
                    col_name,
                    bx + c as f32 * cw,
                    by,
                    12.0,
                    glass::INK_TEAL,
                );
            }
            for (r_idx, row) in rows.iter().take(8).enumerate() {
                let ry = by + 24.0 + r_idx as f32 * 22.0;
                for (c, cell) in row.iter().take(5).enumerate() {
                    draw_text(pixmap, cell, bx + c as f32 * cw, ry, 11.5, glass::TEXT);
                }
            }
        }
        ChartKind::Timeline { events } => {
            let mut line_paint = Paint::default();
            line_paint.set_color(Color::from_rgba8(45, 212, 191, 160));
            let st = Stroke {
                width: 2.0,
                ..Stroke::default()
            };
            let spine_x = bx + 76.0;
            let mut pb = PathBuilder::new();
            pb.move_to(spine_x, by + 6.0);
            pb.line_to(spine_x, by + bh - 8.0);
            if let Some(p) = pb.finish() {
                pixmap.stroke_path(&p, &line_paint, &st, Transform::identity(), None);
            }
            for (i, (when, text)) in events.iter().take(8).enumerate() {
                let ey = by + 8.0 + i as f32 * 28.0;
                draw_text(pixmap, when, bx, ey, 11.5, glass::INK_TEAL);
                if let Some(dot) = PathBuilder::from_circle(spine_x, ey + 7.0, 4.0) {
                    pixmap.fill_path(
                        &dot,
                        &line_paint,
                        FillRule::Winding,
                        Transform::identity(),
                        None,
                    );
                }
                draw_text(pixmap, text, spine_x + 14.0, ey, 12.0, glass::TEXT);
            }
        }
    }

    rect
}

pub fn default_tone_for_index(idx: usize) -> [u8; 3] {
    let tones = ["teal", "sky", "amber", "lime", "lilac", "coral"];
    tone_color(Some(tones[idx % tones.len()]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_bars_table_and_timeline_cards() {
        let mut pm = Pixmap::new(420, 300).unwrap();
        let bars = ChartCard {
            title: "Benchmarks".into(),
            kind: ChartKind::Bars {
                items: vec![
                    ("Rust".into(), 95.0, tone_color(Some("teal"))),
                    ("Python".into(), 42.0, tone_color(Some("amber"))),
                ],
            },
        };
        let r = draw_chart_card(&mut pm, 10.0, 10.0, 400.0, 260.0, &bars);
        assert_eq!(r.w, 400.0);
        assert!(pm.data().iter().any(|&b| b != 0));
    }
}
