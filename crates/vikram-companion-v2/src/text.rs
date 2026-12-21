//! Pure-Rust TrueType text rasterizer (`fontdue`) with word-wrapping and a built-in
//! deterministic fallback when no system TTF is available.

use std::process::Command;
use std::sync::OnceLock;
use tiny_skia::{Color, Paint, Pixmap, Rect as SkiaRect, Transform};

static SYSTEM_FONT: OnceLock<Option<fontdue::Font>> = OnceLock::new();

fn load_system_font() -> Option<fontdue::Font> {
    let mut candidates: Vec<String> = Vec::new();
    if let Ok(out) = Command::new("fc-match")
        .args(["-f", "%{file}", "monospace"])
        .output()
        && out.status.success()
    {
        let p = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        if !p.is_empty() {
            candidates.push(p);
        }
    }
    candidates.extend([
        "/usr/share/fonts/TTF/JetBrainsMono-Regular.ttf".to_owned(),
        "/usr/share/fonts/TTF/DejaVuSansMono.ttf".to_owned(),
        "/usr/share/fonts/noto/NotoSansMono-Regular.ttf".to_owned(),
        "/usr/share/fonts/superwhisper/SuperwhisperTUI.ttf".to_owned(),
    ]);
    for path in candidates {
        if let Ok(bytes) = std::fs::read(&path)
            && let Ok(font) =
                fontdue::Font::from_bytes(bytes, fontdue::FontSettings::default())
        {
            return Some(font);
        }
    }
    None
}

fn system_font() -> Option<&'static fontdue::Font> {
    SYSTEM_FONT.get_or_init(load_system_font).as_ref()
}

/// Wraps `text` into lines fitting within `max_px` at `px_size`.
pub fn wrap_lines(text: &str, px_size: f32, max_px: f32) -> Vec<String> {
    let approx_char_w = (px_size * 0.6).max(4.0);
    let max_cols = ((max_px / approx_char_w).floor() as usize).max(8);
    let mut lines = Vec::new();
    for raw_line in text.lines() {
        let trimmed = raw_line.trim_end();
        if trimmed.is_empty() {
            lines.push(String::new());
            continue;
        }
        let mut cur = String::new();
        for word in trimmed.split_whitespace() {
            if cur.is_empty() {
                if word.chars().count() > max_cols {
                    let mut chunk = String::new();
                    for ch in word.chars() {
                        chunk.push(ch);
                        if chunk.chars().count() >= max_cols {
                            lines.push(std::mem::take(&mut chunk));
                        }
                    }
                    cur = chunk;
                } else {
                    cur.push_str(word);
                }
            } else if cur.chars().count() + 1 + word.chars().count() <= max_cols {
                cur.push(' ');
                cur.push_str(word);
            } else {
                lines.push(std::mem::take(&mut cur));
                cur.push_str(word);
            }
        }
        if !cur.is_empty() {
            lines.push(cur);
        }
    }
    if lines.is_empty() {
        lines.push(String::new());
    }
    lines
}

/// Measures approximate `(width, height)` in pixels for `lines` at `px_size`.
pub fn measure_lines(lines: &[String], px_size: f32) -> (f32, f32) {
    let line_h = px_size * 1.35;
    if let Some(font) = system_font() {
        let mut max_w = 0.0_f32;
        for line in lines {
            let mut w = 0.0_f32;
            for ch in line.chars() {
                let (m, _) = font.rasterize(ch, px_size);
                w += m.advance_width;
            }
            max_w = max_w.max(w);
        }
        return (max_w.ceil(), (lines.len() as f32 * line_h).ceil());
    }
    let char_w = px_size * 0.6;
    let max_cols = lines.iter().map(|l| l.chars().count()).max().unwrap_or(0);
    (
        (max_cols as f32 * char_w).ceil(),
        (lines.len() as f32 * line_h).ceil(),
    )
}

/// Draws `text` at `(x, y)` (top-left baseline offset) in `rgba` onto `pixmap`.
pub fn draw_text(pixmap: &mut Pixmap, text: &str, x: f32, y: f32, px_size: f32, rgba: [u8; 4]) {
    if let Some(font) = system_font() {
        let mut cursor_x = x;
        let baseline_y = y + px_size * 0.85;
        let width_u32 = pixmap.width();
        let pw = width_u32 as i32;
        let ph = pixmap.height() as i32;
        let data = pixmap.data_mut();
        for ch in text.chars() {
            let (metrics, bitmap) = font.rasterize(ch, px_size);
            if metrics.width > 0 && metrics.height > 0 {
                let gx0 = cursor_x.round() as i32 + metrics.xmin;
                let gy0 = baseline_y.round() as i32 - metrics.height as i32 - metrics.ymin;
                for row in 0..metrics.height {
                    let py = gy0 + row as i32;
                    if py < 0 || py >= ph {
                        continue;
                    }
                    for col in 0..metrics.width {
                        let px = gx0 + col as i32;
                        if px < 0 || px >= pw {
                            continue;
                        }
                        let cov = bitmap[row * metrics.width + col] as f32 / 255.0;
                        if cov <= 0.01 {
                            continue;
                        }
                        let alpha = (rgba[3] as f32 / 255.0) * cov;
                        let idx = ((py as u32 * width_u32 + px as u32) * 4) as usize;
                        blend_premul(&mut data[idx..idx + 4], rgba[0], rgba[1], rgba[2], alpha);
                    }
                }
            }
            cursor_x += metrics.advance_width;
        }
        return;
    }

    // Deterministic vector block fallback if no TTF is present.
    let mut paint = Paint::default();
    paint.set_color(Color::from_rgba8(rgba[0], rgba[1], rgba[2], rgba[3]));
    let cw = (px_size * 0.5).max(3.0);
    let ch = (px_size * 0.72).max(4.0);
    let step = (px_size * 0.62).max(4.0);
    for (i, c) in text.chars().enumerate() {
        if c.is_whitespace() {
            continue;
        }
        if let Some(rect) = SkiaRect::from_xywh(x + i as f32 * step, y + 2.0, cw, ch) {
            pixmap.fill_rect(rect, &paint, Transform::identity(), None);
        }
    }
}

fn blend_premul(dst: &mut [u8], sr: u8, sg: u8, sb: u8, sa: f32) {
    let inv = 1.0 - sa;
    let sr_p = sr as f32 * sa;
    let sg_p = sg as f32 * sa;
    let sb_p = sb as f32 * sa;
    let dr = (sr_p + dst[0] as f32 * inv).round().clamp(0.0, 255.0) as u8;
    let dg = (sg_p + dst[1] as f32 * inv).round().clamp(0.0, 255.0) as u8;
    let db = (sb_p + dst[2] as f32 * inv).round().clamp(0.0, 255.0) as u8;
    let da = (sa * 255.0 + dst[3] as f32 * inv).round().clamp(0.0, 255.0) as u8;
    dst[0] = dr;
    dst[1] = dg;
    dst[2] = db;
    dst[3] = da;
}
