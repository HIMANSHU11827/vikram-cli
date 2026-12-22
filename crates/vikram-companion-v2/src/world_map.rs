//! Pure-Rust Natural Earth 110m world & country map renderer ported from
//! Roamies (`world.js` + `countries.mjs` + `ink.js`).

use crate::ink3d::tone_color;
use crate::surfaces::fill_glass_rect;
use crate::text::draw_text;
use crate::theme::{Rect, glass};
use serde::Deserialize;
use std::sync::OnceLock;
use tiny_skia::{
    Color, FillRule, LineCap, LineJoin, Paint, PathBuilder, Pixmap, Stroke, Transform,
};

#[derive(Clone, Debug, Deserialize)]
struct CountryRaw {
    n: String,
    c: String,
    b: [f32; 4],
    at: [f32; 2],
    a: Vec<String>,
    rings: Vec<Vec<i32>>,
}

#[derive(Clone, Debug)]
pub struct CountryOutline {
    pub name: String,
    pub continent: String,
    pub bbox: [f32; 4],
    pub label_at: [f32; 2],
    pub aliases: Vec<String>,
    pub polygons: Vec<Vec<[f32; 2]>>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct MapHighlight {
    pub name: String,
    pub label: Option<String>,
    pub tone: [u8; 3],
}

static COUNTRIES: OnceLock<Vec<CountryOutline>> = OnceLock::new();

pub fn world_countries() -> &'static [CountryOutline] {
    COUNTRIES
        .get_or_init(|| {
            let raw: Vec<CountryRaw> =
                serde_json::from_str(include_str!("../data/world_countries.json"))
                    .unwrap_or_default();
            raw.into_iter()
                .map(|c| {
                    let polygons = c
                        .rings
                        .into_iter()
                        .filter_map(|ring| {
                            if ring.len() < 4 {
                                return None;
                            }
                            let mut pts = Vec::with_capacity(ring.len() / 2);
                            let mut x = ring[0];
                            let mut y = ring[1];
                            pts.push([x as f32 / 50.0, y as f32 / 50.0]);
                            for pair in ring[2..].chunks_exact(2) {
                                x += pair[0];
                                y += pair[1];
                                pts.push([x as f32 / 50.0, y as f32 / 50.0]);
                            }
                            Some(pts)
                        })
                        .collect();
                    CountryOutline {
                        name: c.n,
                        continent: c.c,
                        bbox: c.b,
                        label_at: c.at,
                        aliases: c.a,
                        polygons,
                    }
                })
                .collect()
        })
        .as_slice()
}

pub fn find_country(query: &str) -> Option<&'static CountryOutline> {
    let q = query
        .trim()
        .to_ascii_lowercase()
        .replace(['.', '-', '_'], " ");
    let q = q.split_whitespace().collect::<Vec<_>>().join(" ");
    if q.is_empty() {
        return None;
    }
    world_countries()
        .iter()
        .find(|c| c.name.to_ascii_lowercase() == q || c.aliases.iter().any(|a| a == &q))
}

pub fn draw_world_map_card(
    pixmap: &mut Pixmap,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    title: &str,
    highlights: &[MapHighlight],
) -> Rect {
    let rect = Rect::new(x, y, w, h);
    fill_glass_rect(pixmap, rect, 16.0, glass::BG, glass::BORDER);
    draw_text(
        pixmap,
        title,
        rect.x + 14.0,
        rect.y + 10.0,
        13.5,
        glass::INK_TEAL,
    );

    let bx = rect.x + 14.0;
    let by = rect.y + 38.0;
    let bw = rect.w - 28.0;
    let bh = rect.h - 52.0;

    // Resolve highlighted countries and compute zoom viewport (or full world).
    let mut matched: Vec<(&CountryOutline, &MapHighlight)> = Vec::new();
    for hl in highlights {
        if let Some(c) = find_country(&hl.name) {
            matched.push((c, hl));
        }
    }

    let (min_lon, min_lat, max_lon, max_lat) = if matched.is_empty() || matched.len() > 6 {
        (-180.0_f32, -60.0_f32, 180.0_f32, 84.0_f32)
    } else {
        let mut w0 = f32::INFINITY;
        let mut s0 = f32::INFINITY;
        let mut e0 = f32::NEG_INFINITY;
        let mut n0 = f32::NEG_INFINITY;
        for (c, _) in &matched {
            w0 = w0.min(c.bbox[0]);
            s0 = s0.min(c.bbox[1]);
            e0 = e0.max(c.bbox[2]);
            n0 = n0.max(c.bbox[3]);
        }
        let pad_lon = ((e0 - w0) * 0.35).max(16.0);
        let pad_lat = ((n0 - s0) * 0.35).max(12.0);
        (
            (w0 - pad_lon).max(-180.0),
            (s0 - pad_lat).max(-65.0),
            (e0 + pad_lon).min(180.0),
            (n0 + pad_lat).min(85.0),
        )
    };

    let lon_span = (max_lon - min_lon).max(1.0);
    let lat_span = (max_lat - min_lat).max(1.0);
    let scale = (bw / lon_span).min(bh / lat_span);
    let map_w = lon_span * scale;
    let map_h = lat_span * scale;
    let ox = bx + (bw - map_w) * 0.5;
    let oy = by + (bh - map_h) * 0.5;
    let proj = |lon: f32, lat: f32| -> (f32, f32) {
        let px = ox + (lon - min_lon) * scale;
        let py = oy + (max_lat - lat) * scale;
        (px, py)
    };

    // Base outlines for all countries in viewport.
    let mut base_fill = Paint::default();
    base_fill.set_color(Color::from_rgba8(255, 255, 255, 16));
    let mut base_stroke = Paint::default();
    base_stroke.set_color(Color::from_rgba8(255, 255, 255, 52));
    base_stroke.anti_alias = true;
    let stroke = Stroke {
        width: 1.0,
        line_cap: LineCap::Round,
        line_join: LineJoin::Round,
        ..Default::default()
    };

    for country in world_countries() {
        if country.bbox[2] < min_lon
            || country.bbox[0] > max_lon
            || country.bbox[3] < min_lat
            || country.bbox[1] > max_lat
        {
            continue;
        }
        let hl = matched.iter().find(|(c, _)| c.name == country.name);
        let mut pb = PathBuilder::new();
        for poly in &country.polygons {
            if let Some(first) = poly.first() {
                let (px, py) = proj(first[0], first[1]);
                pb.move_to(px, py);
                for pt in &poly[1..] {
                    let (nx, ny) = proj(pt[0], pt[1]);
                    pb.line_to(nx, ny);
                }
                pb.close();
            }
        }
        if let Some(path) = pb.finish() {
            if let Some((_, h_item)) = hl {
                let mut hf = Paint::default();
                hf.set_color(Color::from_rgba8(
                    h_item.tone[0],
                    h_item.tone[1],
                    h_item.tone[2],
                    140,
                ));
                pixmap.fill_path(&path, &hf, FillRule::Winding, Transform::identity(), None);
                let mut hs = Paint::default();
                hs.set_color(Color::from_rgba8(
                    h_item.tone[0],
                    h_item.tone[1],
                    h_item.tone[2],
                    245,
                ));
                hs.anti_alias = true;
                pixmap.stroke_path(
                    &path,
                    &hs,
                    &Stroke {
                        width: 1.6,
                        ..stroke.clone()
                    },
                    Transform::identity(),
                    None,
                );
            } else {
                pixmap.fill_path(
                    &path,
                    &base_fill,
                    FillRule::Winding,
                    Transform::identity(),
                    None,
                );
                pixmap.stroke_path(&path, &base_stroke, &stroke, Transform::identity(), None);
            }
        }
    }

    for (country, h_item) in &matched {
        let (lx, ly) = proj(country.label_at[0], country.label_at[1]);
        let txt = h_item.label.as_deref().unwrap_or(&country.name);
        let col = [h_item.tone[0], h_item.tone[1], h_item.tone[2], 255];
        draw_text(
            pixmap,
            txt,
            (lx - 24.0).clamp(bx, bx + bw - 80.0),
            (ly - 8.0).clamp(by, by + bh - 16.0),
            11.0,
            col,
        );
    }

    if matched.is_empty() {
        let fallback_col = tone_color(Some("teal"));
        draw_text(
            pixmap,
            "World Map",
            bx + 4.0,
            by + bh - 16.0,
            10.5,
            [fallback_col[0], fallback_col[1], fallback_col[2], 200],
        );
    }

    rect
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loads_world_countries_and_renders_highlight_map() {
        assert!(world_countries().len() >= 170);
        assert!(find_country("India").is_some());
        assert!(find_country("usa").is_some());
        let mut pixmap = Pixmap::new(500, 340).unwrap();
        let rect = draw_world_map_card(
            &mut pixmap,
            20.0,
            20.0,
            460.0,
            300.0,
            "World Map",
            &[MapHighlight {
                name: "India".into(),
                label: Some("India".into()),
                tone: tone_color(Some("teal")),
            }],
        );
        assert_eq!(rect.w, 460.0);
        assert!(pixmap.data().iter().any(|&b| b != 0));
    }
}
