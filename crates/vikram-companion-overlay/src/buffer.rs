//! Turning a rendered [`Frame`] into the bytes a `wl_shm` buffer wants.
//!
//! The layer surface is advertised as `WL_SHM_FORMAT_ARGB8888`, which is a little-endian
//! `0xAARRGGBB` word and **premultiplied**. The renderer hands out straight (non-premultiplied)
//! RGBA8 in which a pixel is either fully opaque or fully transparent, so premultiplying zeroes
//! the colour of every transparent pixel — which is what makes the desktop behind the window
//! show through instead of a black square.

use vikram_companion::Frame;

/// Bytes per pixel in an `ARGB8888` buffer.
pub const BYTES_PER_PIXEL: usize = 4;

/// The minimum stride for a `width`-pixel row.
pub fn stride_for(width: u32) -> usize {
    width as usize * BYTES_PER_PIXEL
}

/// The buffer upload failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BufferError {
    /// The row stride is too short to hold a whole row.
    ShortStride { width: u32, stride: usize },
    /// The destination cannot hold the whole frame.
    ShortCanvas { needed: usize, got: usize },
}

impl std::fmt::Display for BufferError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BufferError::ShortStride { width, stride } => write!(
                f,
                "a {width}-pixel row needs at least {} bytes of stride, got {stride}",
                stride_for(*width)
            ),
            BufferError::ShortCanvas { needed, got } => write!(
                f,
                "the shm buffer is {got} bytes but the frame needs {needed}"
            ),
        }
    }
}

impl std::error::Error for BufferError {}

/// One premultiplied ARGB8888 pixel, in memory order (blue, green, red, alpha).
pub fn pixel(red: u8, green: u8, blue: u8, alpha: u8) -> [u8; 4] {
    let scale = |channel: u8| ((channel as u16 * alpha as u16 + 127) / 255) as u8;
    [scale(blue), scale(green), scale(red), alpha]
}

/// Copy `frame` into `canvas`, zeroing the padding at the end of each row.
pub fn write(frame: &Frame, canvas: &mut [u8], stride: usize) -> Result<(), BufferError> {
    write_at(frame, canvas, stride, 1.0)
}

/// Copy `frame` into `canvas` at `intensity` (0..1), the brightness the panel is drawn with.
///
/// `intensity` scales the whole premultiplied word, alpha included. The surface is transparent,
/// so there is no backdrop to dim the colour against: a panel at half intensity is a panel at
/// half opacity, which is exactly what the exit fade and the failure dim need.
pub fn write_at(
    frame: &Frame,
    canvas: &mut [u8],
    stride: usize,
    intensity: f32,
) -> Result<(), BufferError> {
    let row = stride_for(frame.width);
    if stride < row {
        return Err(BufferError::ShortStride {
            width: frame.width,
            stride,
        });
    }
    let needed = stride * frame.height as usize;
    if canvas.len() < needed {
        return Err(BufferError::ShortCanvas {
            needed,
            got: canvas.len(),
        });
    }
    let intensity = if intensity.is_finite() {
        intensity.clamp(0.0, 1.0)
    } else {
        1.0
    };

    for y in 0..frame.height as usize {
        let source = y * row;
        let target = y * stride;
        for x in 0..frame.width as usize {
            let at = source + x * BYTES_PER_PIXEL;
            let Some(source_pixel) = frame.pixels.get(at..at + BYTES_PER_PIXEL) else {
                continue;
            };
            let bytes = pixel(
                scale(source_pixel[0], intensity),
                scale(source_pixel[1], intensity),
                scale(source_pixel[2], intensity),
                scale(source_pixel[3], intensity),
            );
            canvas[target + x * BYTES_PER_PIXEL..target + x * BYTES_PER_PIXEL + 4]
                .copy_from_slice(&bytes);
        }
        canvas[target + row..target + stride].fill(0);
    }
    Ok(())
}

/// One straight channel, scaled by `intensity` and rounded rather than floored.
fn scale(channel: u8, intensity: f32) -> u8 {
    ((f32::from(channel) * intensity).round() as i32).clamp(0, 255) as u8
}

#[cfg(test)]
mod tests {
    use super::*;
    use vikram_companion::{CompanionState, Form, Size};

    fn state() -> CompanionState {
        CompanionState {
            t: 1.25,
            form: Form::Sphere,
            size: Size::Default,
            ..CompanionState::default()
        }
    }

    #[test]
    fn a_rendered_frame_is_transparent_at_the_corners() {
        let width = crate::window_side(340.0, None);
        let height = width;
        let frame = vikram_companion::render(&state(), width, height, 340.0);
        let stride = stride_for(width);
        let mut canvas = vec![0xff; stride * height as usize];
        write(&frame, &mut canvas, stride).expect("the canvas is exactly one frame");

        let corners = [
            (0, 0),
            (width as usize - 1, 0),
            (0, height as usize - 1),
            (width as usize - 1, height as usize - 1),
        ];
        for (x, y) in corners {
            let at = y * stride + x * BYTES_PER_PIXEL;
            assert_eq!(
                &canvas[at..at + 4],
                &[0, 0, 0, 0],
                "corner {x},{y} must be fully transparent"
            );
        }

        let lit = frame.pixels.chunks(4).filter(|pixel| pixel[3] > 0).count();
        assert!(lit > 100, "the sphere lit only {lit} pixels");
    }

    #[test]
    fn an_opaque_pixel_keeps_its_palette_colour() {
        assert_eq!(pixel(40, 196, 184, 255), [184, 196, 40, 255]);
    }

    #[test]
    fn a_transparent_pixel_is_written_as_four_zero_bytes() {
        assert_eq!(pixel(40, 196, 184, 0), [0, 0, 0, 0]);
    }

    #[test]
    fn a_half_transparent_pixel_is_premultiplied() {
        let bytes = pixel(200, 100, 50, 128);
        assert_eq!(bytes, [25, 50, 100, 128]);
    }

    #[test]
    fn the_row_padding_is_zeroed() {
        let frame = Frame {
            width: 2,
            height: 1,
            pixels: vec![1, 2, 3, 255, 4, 5, 6, 255],
        };
        let stride = stride_for(2) + 4;
        let mut canvas = vec![0xaa; stride];
        write(&frame, &mut canvas, stride).expect("row fits");
        assert_eq!(&canvas[8..], &[0, 0, 0, 0]);
        assert_eq!(&canvas[..4], &[3, 2, 1, 255]);
    }

    #[test]
    fn a_short_canvas_is_refused_with_the_sizes() {
        let frame = Frame {
            width: 2,
            height: 2,
            pixels: vec![0; 16],
        };
        let error = write(&frame, &mut [0u8; 8], stride_for(2)).unwrap_err();
        assert_eq!(error, BufferError::ShortCanvas { needed: 16, got: 8 });
        assert!(error.to_string().contains("needs 16"));
    }

    #[test]
    fn a_short_stride_is_refused_before_writing() {
        let frame = Frame {
            width: 4,
            height: 1,
            pixels: vec![0; 16],
        };
        let error = write(&frame, &mut [0u8; 64], 4).unwrap_err();
        assert_eq!(
            error,
            BufferError::ShortStride {
                width: 4,
                stride: 4
            }
        );
    }

    #[test]
    fn a_half_intensity_halves_every_channel_of_the_premultiplied_word() {
        let frame = Frame {
            width: 1,
            height: 1,
            pixels: vec![200, 100, 40, 255],
        };
        let mut canvas = [0u8; 4];
        write_at(&frame, &mut canvas, 4, 0.5).expect("one pixel fits");
        // (200, 100, 40, 255) at half is (100, 50, 20, 128), premultiplied to B,G,R,A.
        assert_eq!(canvas, [10, 25, 50, 128]);

        write_at(&frame, &mut canvas, 4, 0.0).expect("zero is a colour, not an error");
        assert_eq!(canvas, [0, 0, 0, 0]);

        write_at(&frame, &mut canvas, 4, f32::NAN).expect("four bytes");
        assert_eq!(
            canvas,
            [40, 100, 200, 255],
            "a broken intensity is full brightness, never a black frame"
        );
    }
}
