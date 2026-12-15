//! Shared live viewport downsampling and `EventBus` streaming helpers.

use std::io::Cursor;
use vikram_kernel::{EventBus, EventMsg};

/// Standard terminal live viewport width in pixels.
pub const VIEWPORT_WIDTH: u16 = 32;

/// Standard terminal live viewport height in pixels.
pub const VIEWPORT_HEIGHT: u16 = 16;

/// Upper bound on decoded PNG buffer allocation (256 MiB) to guard against malformed headers.
const MAX_DECODED_PNG_BYTES: usize = 256 * 1024 * 1024;

/// Decodes `png_bytes` and resamples it into dense row-major 8-bit RGB bytes
/// (`target_w * target_h * 3` bytes) using box-averaged downsampling (or nearest
/// sampling when upsampling).
pub fn decode_png_to_viewport_rgb(
    png_bytes: &[u8],
    target_w: u16,
    target_h: u16,
) -> Result<Vec<u8>, String> {
    if target_w == 0 || target_h == 0 {
        return Err("target viewport dimensions must be non-zero".to_owned());
    }
    if png_bytes.is_empty() {
        return Err("PNG payload is empty".to_owned());
    }

    let mut decoder = png::Decoder::new(Cursor::new(png_bytes));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);

    let mut reader = decoder
        .read_info()
        .map_err(|err| format!("failed to read PNG header: {err}"))?;

    let buf_size = reader
        .output_buffer_size()
        .ok_or_else(|| "PNG frame size exceeds addressable memory".to_owned())?;
    if buf_size > MAX_DECODED_PNG_BYTES {
        return Err(format!(
            "decoded PNG size ({buf_size} bytes) exceeds {MAX_DECODED_PNG_BYTES} byte limit"
        ));
    }

    let mut buf = vec![0u8; buf_size];
    let info = reader
        .next_frame(&mut buf)
        .map_err(|err| format!("failed to decode PNG frame: {err}"))?;

    let src_w =
        usize::try_from(info.width).map_err(|_| "PNG width exceeds usize range".to_owned())?;
    let src_h =
        usize::try_from(info.height).map_err(|_| "PNG height exceeds usize range".to_owned())?;
    if src_w == 0 || src_h == 0 {
        return Err("PNG image has zero dimensions".to_owned());
    }

    let channels = match info.color_type {
        png::ColorType::Grayscale => 1usize,
        png::ColorType::GrayscaleAlpha => 2usize,
        png::ColorType::Rgb => 3usize,
        png::ColorType::Rgba => 4usize,
        png::ColorType::Indexed => {
            return Err("unsupported indexed PNG color type after EXPAND".to_owned());
        }
    };

    let needed = src_h
        .checked_sub(1)
        .and_then(|last_row| last_row.checked_mul(info.line_size))
        .and_then(|offset| offset.checked_add(src_w.checked_mul(channels)?))
        .ok_or_else(|| "PNG stride calculation overflow".to_owned())?;
    if buf.len() < needed {
        return Err(format!(
            "decoded PNG buffer shorter than expected ({} < {needed})",
            buf.len()
        ));
    }

    let dst_w = usize::from(target_w);
    let dst_h = usize::from(target_h);
    let mut rgb = Vec::with_capacity(dst_w * dst_h * 3);

    for dy in 0..dst_h {
        let y0 = (dy * src_h) / dst_h;
        let y1 = (((dy + 1) * src_h) / dst_h).max(y0 + 1).min(src_h);

        for dx in 0..dst_w {
            let x0 = (dx * src_w) / dst_w;
            let x1 = (((dx + 1) * src_w) / dst_w).max(x0 + 1).min(src_w);

            let mut sum_r = 0u64;
            let mut sum_g = 0u64;
            let mut sum_b = 0u64;
            let mut count = 0u64;

            for sy in y0..y1 {
                let row_start = sy * info.line_size;
                for sx in x0..x1 {
                    let px = row_start + sx * channels;
                    let (r, g, b) = match channels {
                        1 | 2 => (buf[px], buf[px], buf[px]),
                        3 | 4 => (buf[px], buf[px + 1], buf[px + 2]),
                        _ => unreachable!(),
                    };
                    sum_r += u64::from(r);
                    sum_g += u64::from(g);
                    sum_b += u64::from(b);
                    count += 1;
                }
            }

            let count = count.max(1);
            rgb.push((sum_r / count) as u8);
            rgb.push((sum_g / count) as u8);
            rgb.push((sum_b / count) as u8);
        }
    }

    Ok(rgb)
}

/// Persist full-resolution PNG frame atomically under the OS temp dir so the TUI can render
/// crisp Sixel/Kitty/iTerm2 graphics without bloating SQLite WAL event rows.
pub fn persist_live_viewport_png(session_id: &str, png_bytes: &[u8]) -> Option<String> {
    if png_bytes.is_empty() {
        return None;
    }
    let safe_sid: String = session_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let safe_sid = if safe_sid.is_empty() {
        "default".to_owned()
    } else {
        safe_sid
    };
    let dir = std::env::temp_dir();
    let target = dir.join(format!("vikram-live-viewport-{safe_sid}.png"));
    let tmp = dir.join(format!(
        "vikram-live-viewport-{safe_sid}.{}.tmp",
        std::process::id()
    ));

    #[cfg(unix)]
    let write_res = (|| -> std::io::Result<()> {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)?;
        f.write_all(png_bytes)?;
        f.flush()?;
        std::fs::rename(&tmp, &target)?;
        Ok(())
    })();

    #[cfg(not(unix))]
    let write_res = std::fs::write(&tmp, png_bytes).and_then(|()| std::fs::rename(&tmp, &target));

    match write_res {
        Ok(()) => Some(target.to_string_lossy().into_owned()),
        Err(err) => {
            let _ = std::fs::remove_file(&tmp);
            tracing::debug!(error = %err, "failed to persist full-res live viewport PNG");
            None
        }
    }
}

/// Best-effort downsamples `png_bytes` to `32x16` RGB and publishes
/// [`EventMsg::LiveViewportUpdated`] onto `bus` when present (also writing a full-res PNG file).
pub async fn publish_viewport_frame(
    bus: Option<&EventBus>,
    session_id: &str,
    kind: &str,
    title: &str,
    action: &str,
    png_bytes: &[u8],
) {
    let Some(bus) = bus else {
        return;
    };

    let sid = session_id.to_owned();
    let png = png_bytes.to_vec();
    let (image_path, rgb_res) = match tokio::task::spawn_blocking(move || {
        let image_path = persist_live_viewport_png(&sid, &png);
        let rgb_res = decode_png_to_viewport_rgb(&png, VIEWPORT_WIDTH, VIEWPORT_HEIGHT);
        (image_path, rgb_res)
    })
    .await
    {
        Ok(res) => res,
        Err(err) => {
            tracing::debug!(error = %err, kind, action, "viewport frame worker panicked");
            return;
        }
    };

    let rgb = match rgb_res {
        Ok(rgb) => rgb,
        Err(err) => {
            tracing::debug!(error = %err, kind, action, "skipping live viewport frame decode");
            return;
        }
    };

    if let Err(err) = bus
        .publish(
            session_id,
            0,
            EventMsg::LiveViewportUpdated {
                kind: kind.to_owned(),
                title: title.to_owned(),
                action: action.to_owned(),
                width: VIEWPORT_WIDTH,
                height: VIEWPORT_HEIGHT,
                rgb,
                image_path,
            },
        )
        .await
    {
        tracing::debug!(error = %err, kind, action, "failed to publish live viewport frame");
    }
}

/// Best-effort publishes [`EventMsg::LiveViewportClosed`] onto `bus` when present.
pub async fn publish_viewport_closed(bus: Option<&EventBus>, session_id: &str) {
    let Some(bus) = bus else {
        return;
    };
    if let Err(err) = bus
        .publish(session_id, 0, EventMsg::LiveViewportClosed)
        .await
    {
        tracing::debug!(error = %err, "failed to publish live viewport closed");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encode_synthetic_png(
        width: u32,
        height: u32,
        color_type: png::ColorType,
        pixels: &[u8],
    ) -> Vec<u8> {
        let mut out = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut out, width, height);
            encoder.set_color(color_type);
            encoder.set_depth(png::BitDepth::Eight);
            let mut writer = encoder.write_header().expect("PNG header");
            writer.write_image_data(pixels).expect("PNG image data");
        }
        out
    }

    #[test]
    fn decode_synthetic_8x8_rgba_png_to_32x16_viewport_rgb_preserves_colors() {
        let mut rgba = Vec::with_capacity(8 * 8 * 4);
        for y in 0..8 {
            for x in 0..8 {
                let pixel = match (x < 4, y < 4) {
                    (true, true) => [255, 0, 0, 255],       // top-left: red
                    (false, true) => [0, 255, 0, 255],      // top-right: green
                    (true, false) => [0, 0, 255, 255],      // bottom-left: blue
                    (false, false) => [240, 240, 240, 255], // bottom-right: light gray
                };
                rgba.extend_from_slice(&pixel);
            }
        }

        let png_bytes = encode_synthetic_png(8, 8, png::ColorType::Rgba, &rgba);
        let rgb = decode_png_to_viewport_rgb(&png_bytes, VIEWPORT_WIDTH, VIEWPORT_HEIGHT)
            .expect("decode should succeed");

        assert_eq!(
            rgb.len(),
            usize::from(VIEWPORT_WIDTH) * usize::from(VIEWPORT_HEIGHT) * 3
        );

        let pixel_at = |x: usize, y: usize| -> [u8; 3] {
            let idx = (y * usize::from(VIEWPORT_WIDTH) + x) * 3;
            [rgb[idx], rgb[idx + 1], rgb[idx + 2]]
        };

        assert_eq!(pixel_at(0, 0), [255, 0, 0]);
        assert_eq!(pixel_at(15, 7), [255, 0, 0]);
        assert_eq!(pixel_at(16, 0), [0, 255, 0]);
        assert_eq!(pixel_at(31, 7), [0, 255, 0]);
        assert_eq!(pixel_at(0, 8), [0, 0, 255]);
        assert_eq!(pixel_at(15, 15), [0, 0, 255]);
        assert_eq!(pixel_at(16, 8), [240, 240, 240]);
        assert_eq!(pixel_at(31, 15), [240, 240, 240]);
    }

    #[test]
    fn decode_grayscale_and_downsample_64x32_png_succeeds() {
        let gray = vec![128u8; 64 * 32];
        let png_bytes = encode_synthetic_png(64, 32, png::ColorType::Grayscale, &gray);
        let rgb = decode_png_to_viewport_rgb(&png_bytes, VIEWPORT_WIDTH, VIEWPORT_HEIGHT)
            .expect("grayscale downsample should succeed");

        assert_eq!(
            rgb.len(),
            usize::from(VIEWPORT_WIDTH) * usize::from(VIEWPORT_HEIGHT) * 3
        );
        assert!(rgb.iter().all(|&b| b == 128));
    }

    #[test]
    fn decode_rejects_invalid_inputs() {
        assert!(decode_png_to_viewport_rgb(b"not a png", 32, 16).is_err());
        assert!(decode_png_to_viewport_rgb(b"", 32, 16).is_err());
        let png_bytes = encode_synthetic_png(2, 2, png::ColorType::Rgb, &[1; 12]);
        assert!(decode_png_to_viewport_rgb(&png_bytes, 0, 16).is_err());
        assert!(decode_png_to_viewport_rgb(&png_bytes, 32, 0).is_err());
    }

    #[test]
    fn persist_live_viewport_png_writes_readable_full_res_file() {
        let png_bytes = encode_synthetic_png(4, 4, png::ColorType::Rgb, &[42; 4 * 4 * 3]);
        assert!(persist_live_viewport_png("ses/empty", &[]).is_none());
        let path_str = persist_live_viewport_png("tui:viewport/test", &png_bytes)
            .expect("should write full-res viewport png");
        let path = std::path::Path::new(&path_str);
        assert!(path.exists());
        assert_eq!(std::fs::read(path).expect("read png"), png_bytes);
        let _ = std::fs::remove_file(path);
    }
}
