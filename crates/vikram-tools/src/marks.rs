//! Screen pen-mark classification ported from Roamies (`sidecar/marks.mjs`).
//!
//! Turns user pen strokes `[[x, y], ...]` drawn on the overlay into a natural-language
//! description (`circle`, `underline`, `line`, `scribble`, `dot`, `curve`) relative to
//! the captured screen rect `[rx, ry, rw, rh]`.

/// Recognized shape of a user pen stroke.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MarkShape {
    Dot,
    Circle,
    Scribble,
    Underline,
    Line,
    Curve,
}

fn dist(a: [f64; 2], b: [f64; 2]) -> f64 {
    (a[0] - b[0]).hypot(a[1] - b[1])
}

/// Classifies a single polyline stroke into a [`MarkShape`].
pub fn shape_of(pts: &[[f64; 2]]) -> Option<MarkShape> {
    if pts.is_empty() {
        return None;
    }
    let mut min_x = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    for &[x, y] in pts {
        min_x = min_x.min(x);
        max_x = max_x.max(x);
        min_y = min_y.min(y);
        max_y = max_y.max(y);
    }
    let w = max_x - min_x;
    let h = max_y - min_y;
    let diag = w.hypot(h);
    if diag < 12.0 {
        return Some(MarkShape::Dot);
    }
    let mut len = 0.0;
    let mut turns = 0usize;
    let mut prev_dir: Option<f64> = None;
    for i in 1..pts.len() {
        len += dist(pts[i - 1], pts[i]);
        let dx = pts[i][0] - pts[i - 1][0];
        if dx.abs() < 2.0 {
            continue;
        }
        let dir = dx.signum();
        if prev_dir.is_some_and(|p| p != dir) {
            turns += 1;
        }
        prev_dir = Some(dir);
    }
    let gap = dist(pts[0], pts[pts.len() - 1]);
    if turns >= 4 && len > 3.0 * diag {
        return Some(MarkShape::Scribble);
    }
    if gap < 0.35 * diag && len > 1.6 * diag {
        return Some(MarkShape::Circle);
    }
    if len < 1.2 * gap {
        return Some(if h < 0.3 * w {
            MarkShape::Underline
        } else {
            MarkShape::Line
        });
    }
    Some(MarkShape::Curve)
}

/// Returns a 3×3 region phrase (`"the top left"`, `"the middle"`, etc.) for `[x, y]` inside `rect`.
pub fn place_of(pt: [f64; 2], rect: [f64; 4]) -> String {
    let [rx, ry, rw, rh] = rect;
    let col_idx = if rw > 0.0 {
        (((pt[0] - rx) / rw) * 3.0).floor().clamp(0.0, 2.0) as usize
    } else {
        1
    };
    let row_idx = if rh > 0.0 {
        (((pt[1] - ry) / rh) * 3.0).floor().clamp(0.0, 2.0) as usize
    } else {
        1
    };
    let col = ["left", "", "right"][col_idx];
    let row = ["top", "", "bottom"][row_idx];
    let joined = [row, col]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    if joined.is_empty() {
        "the middle".to_owned()
    } else {
        format!("the {joined}")
    }
}

fn centre(pts: &[[f64; 2]]) -> [f64; 2] {
    let n = pts.len() as f64;
    let sx: f64 = pts.iter().map(|p| p[0]).sum();
    let sy: f64 = pts.iter().map(|p| p[1]).sum();
    [sx / n, sy / n]
}

/// Formats up to 8 pen strokes into a prompt sentence for the vision model.
pub fn describe_marks(strokes: &[Vec<[f64; 2]>], rect: [f64; 4]) -> String {
    let parts: Vec<String> = strokes
        .iter()
        .filter(|s| !s.is_empty())
        .take(8)
        .filter_map(|pts| {
            let shape = shape_of(pts)?;
            let where_ = place_of(centre(pts), rect);
            Some(match shape {
                MarkShape::Dot => format!("tapped {where_}"),
                MarkShape::Circle => format!("circled something at {where_}"),
                MarkShape::Scribble => format!("scribbled over something at {where_}"),
                MarkShape::Underline => format!("underlined something at {where_}"),
                MarkShape::Line => format!(
                    "drew a line from {} to {}",
                    place_of(pts[0], rect),
                    place_of(pts[pts.len() - 1], rect)
                ),
                MarkShape::Curve => format!("drew around {where_}"),
            })
        })
        .collect();
    if parts.is_empty() {
        return String::new();
    }
    let said = if parts.len() == 1 {
        parts[0].clone()
    } else {
        format!(
            "{}, then {}",
            parts[..parts.len() - 1].join(", "),
            parts[parts.len() - 1]
        )
    };
    format!("My pen marks are drawn on it in teal: I {said}. That's what I mean.")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_dot_underline_and_circle() {
        assert_eq!(
            shape_of(&[[10.0, 10.0], [12.0, 12.0]]),
            Some(MarkShape::Dot)
        );
        assert_eq!(
            shape_of(&[[0.0, 0.0], [100.0, 2.0], [200.0, 0.0]]),
            Some(MarkShape::Underline)
        );
        // Closed loop
        let circle: Vec<[f64; 2]> = (0..=24)
            .map(|i| {
                let a = (i as f64 / 24.0) * std::f64::consts::TAU;
                [100.0 + 40.0 * a.cos(), 100.0 + 40.0 * a.sin()]
            })
            .collect();
        assert_eq!(shape_of(&circle), Some(MarkShape::Circle));
        let desc = describe_marks(&[circle], [0.0, 0.0, 300.0, 300.0]);
        assert!(desc.contains("circled something at the middle"));
    }
}
