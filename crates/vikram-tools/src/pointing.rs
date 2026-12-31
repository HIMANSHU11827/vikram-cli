//! Screenshot coordinate mapping (`pixels` and `norm1000`) ported from Roamies (`sidecar/pointing.mjs`).

/// Coordinate space reported by a vision model.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PointScale {
    #[default]
    Pixels,
    /// Normalized 0..=1000 grid over the image (e.g. Qwen3-VL / Qwen3.5).
    Norm1000,
}

/// Mapping from screenshot coordinates to global screen points.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ShotMap {
    pub origin: [f64; 2],
    pub sx: f64,
    pub sy: f64,
    pub size: [u32; 2],
    pub scale: PointScale,
}

impl ShotMap {
    /// Builds a [`ShotMap`] from screen rect `[x, y, w, h]` and image pixel dimensions.
    pub fn new(rect: [f64; 4], img_w: u32, img_h: u32, scale: PointScale) -> Self {
        let [gw, gh] = match scale {
            PointScale::Norm1000 => [1000, 1000],
            PointScale::Pixels => [img_w.max(1), img_h.max(1)],
        };
        Self {
            origin: [rect[0], rect[1]],
            sx: rect[2] / gw as f64,
            sy: rect[3] / gh as f64,
            size: [gw, gh],
            scale,
        }
    }

    /// Converts `(x, y)` in screenshot/grid units into global screen coordinates.
    pub fn to_screen(self, x: f64, y: f64) -> [i64; 2] {
        [
            (self.origin[0] + x * self.sx).round() as i64,
            (self.origin[1] + y * self.sy).round() as i64,
        ]
    }
}

/// Checks whether a captured image's aspect ratio matches the target window/screen bounds.
pub fn shot_fits(rect: [f64; 4], img_w: u32, img_h: u32) -> bool {
    let (_, _, w, h) = (rect[0], rect[1], rect[2], rect[3]);
    if w <= 0.0 || h <= 0.0 || img_w == 0 || img_h == 0 {
        return false;
    }
    let rect_aspect = w / h;
    let img_aspect = img_w as f64 / img_h as f64;
    ((rect_aspect / img_aspect) - 1.0).abs() <= 0.02
}

/// Unit guidance appended to screenshot tool outputs.
pub fn shot_units(img_w: u32, img_h: u32, scale: PointScale, use_label: &str) -> String {
    match scale {
        PointScale::Norm1000 => format!(
            " ({img_w}×{img_h} px; for {use_label} give x, y on a 0–1000 grid over this image, not pixels: 0, 0 is its top left corner and 1000, 1000 its bottom right. Wherever a tool says screenshot pixels, use this grid, for w, h too)"
        ),
        PointScale::Pixels => {
            format!(" ({img_w}×{img_h} px; for {use_label} give x, y in this image's pixels)")
        }
    }
}

/// Snaps a roughly drawn rect to the best-overlapping UI control (`IoU > 0.35`, similar area).
pub fn snap_rect(rect: [f64; 4], controls: &[[f64; 4]]) -> Option<[f64; 4]> {
    let [x, y, w, h] = rect;
    let area = w * h;
    if area <= 0.0 {
        return None;
    }
    let mut best: Option<[f64; 4]> = None;
    let mut best_fit = 0.35_f64;
    for &b in controls {
        if b[2] <= 0.0 || b[3] <= 0.0 {
            continue;
        }
        let b_area = b[2] * b[3];
        let ratio = b_area / area;
        if !(0.4..=2.5).contains(&ratio) {
            continue;
        }
        let ix = ((x + w).min(b[0] + b[2]) - x.max(b[0])).max(0.0);
        let iy = ((y + h).min(b[1] + b[3]) - y.max(b[1])).max(0.0);
        let inter = ix * iy;
        let fit = inter / (area + b_area - inter);
        if fit > best_fit {
            best_fit = fit;
            best = Some(b);
        }
    }
    best
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn norm1000_maps_to_screen_points() {
        let m = ShotMap::new(
            [100.0, 200.0, 1920.0, 1080.0],
            1280,
            720,
            PointScale::Norm1000,
        );
        assert_eq!(m.to_screen(500.0, 500.0), [1060, 740]);
        assert!(shot_fits([0.0, 0.0, 1920.0, 1080.0], 1280, 720));
        assert!(!shot_fits([0.0, 0.0, 800.0, 800.0], 1280, 720));
    }

    #[test]
    fn snap_rect_picks_best_control_above_threshold() {
        let got = snap_rect(
            [10.0, 10.0, 100.0, 40.0],
            &[[12.0, 12.0, 96.0, 38.0], [300.0, 300.0, 80.0, 30.0]],
        );
        assert_eq!(got, Some([12.0, 12.0, 96.0, 38.0]));
    }
}
