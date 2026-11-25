//! Every GPU test is gated on [`Gpu::open`]: on a machine without Vulkan they
//! print a skip line and return, so CI never fails for lack of an adapter.

use super::{GpuError, linear_dispatch};

/// `None` when this machine has no usable adapter.
fn gpu() -> Option<super::Gpu> {
    match super::Gpu::open() {
        Ok(gpu) => Some(gpu),
        Err(GpuError::NoAdapter(reason)) => {
            eprintln!("skipping: no GPU adapter ({reason})");
            None
        }
        Err(error) => {
            eprintln!("skipping: GPU unavailable ({error})");
            None
        }
    }
}

fn solid(width: u32, height: u32, colour: [u8; 4]) -> Vec<u8> {
    colour
        .iter()
        .copied()
        .cycle()
        .take(width as usize * height as usize * 4)
        .collect()
}

fn pattern(width: u32, height: u32) -> Vec<u8> {
    let mut pixels = Vec::with_capacity(width as usize * height as usize * 4);
    for y in 0..height {
        for x in 0..width {
            pixels.push((x % 256) as u8);
            pixels.push((y % 256) as u8);
            pixels.push(((x * 3 + y * 7) % 256) as u8);
            pixels.push(255);
        }
    }
    pixels
}

fn assert_close(actual: f32, expected: f32) {
    assert!(
        (actual - expected).abs() < 1e-3,
        "expected {expected}, got {actual}"
    );
}

#[test]
fn identity_pass_round_trips_pixels() {
    let Some(mut gpu) = gpu() else { return };
    let source = pattern(32, 16);

    let out = gpu.to_rgba(&source, 32, 16).expect("identity pass");

    assert_eq!(out.len(), source.len());
    assert_eq!(out, source, "the compute pass changed the pixels");
    eprintln!("identity pass ran on {}", gpu.adapter_info());
}

#[test]
fn downscale_solid_colour_is_preserved() {
    let Some(mut gpu) = gpu() else { return };
    let colour = [17, 200, 3, 255];
    let source = solid(64, 48, colour);

    let scaled = gpu.downscale(&source, 64, 48, 4).expect("downscale");

    assert_eq!(scaled.width, 16);
    assert_eq!(scaled.height, 12);
    assert_eq!(scaled.rgba, solid(16, 12, colour));
}

#[test]
fn downscale_averages_each_block() {
    let Some(mut gpu) = gpu() else { return };

    // Four solid 2x2 quadrants; a 2x box filter must return each one intact.
    let quadrants = [
        [10, 20, 30, 255],
        [40, 50, 60, 255],
        [70, 80, 90, 255],
        [100, 110, 120, 255],
    ];
    let mut source = Vec::with_capacity(4 * 4 * 4);
    for y in 0..4 {
        for x in 0..4 {
            let quadrant = (y / 2) * 2 + (x / 2);
            source.extend_from_slice(&quadrants[quadrant as usize]);
        }
    }

    let scaled = gpu.downscale(&source, 4, 4, 2).expect("downscale");

    assert_eq!(scaled.width, 2);
    assert_eq!(scaled.height, 2);
    assert_eq!(scaled.rgba, quadrants.concat());
}

#[test]
fn tiles_cover_the_image_without_gaps() {
    let Some(mut gpu) = gpu() else { return };
    let (width, height, cols, rows) = (64, 48, 4, 2);
    let source = pattern(width, height);

    let tiles = gpu
        .tiles(&source, width, height, cols, rows)
        .expect("tiles");

    assert_eq!(tiles.len() as u32, cols * rows);
    let tile_width = width / cols;
    let tile_height = height / rows;

    let mut rebuilt = vec![0u8; source.len()];
    for (index, tile) in tiles.iter().enumerate() {
        assert_eq!(tile.width, tile_width);
        assert_eq!(tile.height, tile_height);
        let col = index as u32 % cols;
        let row = index as u32 / cols;
        let row_bytes = tile_width as usize * 4;
        for y in 0..tile.height {
            let target = ((row * tile_height + y) * width + col * tile_width) as usize * 4;
            let from = (y * tile_width) as usize * 4;
            rebuilt[target..target + row_bytes].copy_from_slice(&tile.rgba[from..from + row_bytes]);
        }
    }

    assert_eq!(rebuilt, source, "tiles did not reproduce the source image");
}

#[test]
fn resample_pcm_preserves_duration() {
    let Some(mut gpu) = gpu() else { return };
    let source: Vec<f32> = (0..22_050).map(|i| i as f32 / 22_050.0).collect();

    let out = gpu.resample_pcm(&source, 22_050, 16_000).expect("resample");

    let expected = source.len() as f64 * 16_000.0 / 22_050.0;
    assert!(
        (out.len() as f64 - expected).abs() <= 1.0,
        "expected about {expected} samples, got {}",
        out.len()
    );
    assert!(
        out.windows(2).all(|pair| pair[1] >= pair[0]),
        "a rising ramp came back non-monotonic"
    );
    assert_close(out[0], 0.0);
    assert!(out[out.len() - 1] < 1.0 && out[out.len() - 1] > 0.99);
}

#[test]
fn scale_boxes_maps_thousandths_to_pixels_at_1920x1080() {
    let Some(mut gpu) = gpu() else { return };
    // Mirage reports on a 0..1000 scale. At 1920x1080 one unit is 1.92 px wide
    // and 1.08 px tall, so 500 becomes 960 (960 * 2 = 1920) and 1000 becomes the frame edge.
    let boxes = [[500.0, 500.0, 1000.0, 1000.0], [0.0, 0.0, 250.0, 250.0]];

    let out = gpu.scale_boxes(&boxes, 1920, 1080).expect("scale_boxes");

    assert_eq!(out.len(), 2);
    assert_close(out[0][0], 960.0);
    assert_close(out[0][1], 540.0);
    assert_close(out[0][2], 1920.0);
    assert_close(out[0][3], 1080.0);
    assert_close(out[1][0], 0.0);
    assert_close(out[1][1], 0.0);
    assert_close(out[1][2], 480.0);
    assert_close(out[1][3], 270.0);
}

#[test]
fn dispatch_folds_large_ranges() {
    assert_eq!(linear_dispatch(1), (1, 1));
    assert_eq!(linear_dispatch(64), (1, 1));
    assert_eq!(linear_dispatch(65), (2, 1));
    let (x, y) = linear_dispatch(65_535 * 64 * 2);
    assert_eq!(x, 65_535);
    assert_eq!(y, 2);
}
