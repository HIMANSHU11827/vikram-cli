//! Compute kernels, kept inline as WGSL.
//!
//! wgpu compiles these at runtime, so the crate needs no build script and ships
//! no loose shader files. Each kernel is its own module because every operation
//! binds a different resource set; one shared module would need unique binding
//! numbers per operation and hide which bindings belong where.
//!
//! Colour data travels as packed `u32` (R in the low byte, then G, B, A) which
//! keeps the box filter in integer math. `crates/vikram-gpu` documents why that
//! packing assumes a little-endian host.

/// Identity pass: sample an `rgba8unorm` texture, write packed pixels.
pub(crate) const IDENTITY: &str = r#"
@group(0) @binding(0) var src: texture_2d<f32>;
@group(0) @binding(1) var<storage, read_write> dst: array<u32>;

@compute @workgroup_size(8, 8, 1)
fn main(@builtin(global_invocation_id) gid: vec3<u32>) {
    let dims = textureDimensions(src);
    if (gid.x >= dims.x || gid.y >= dims.y) {
        return;
    }
    let texel = textureLoad(src, vec2<i32>(i32(gid.x), i32(gid.y)), 0);
    let r = u32(round(clamp(texel.r, 0.0, 1.0) * 255.0));
    let g = u32(round(clamp(texel.g, 0.0, 1.0) * 255.0));
    let b = u32(round(clamp(texel.b, 0.0, 1.0) * 255.0));
    let a = u32(round(clamp(texel.a, 0.0, 1.0) * 255.0));
    dst[gid.y * dims.x + gid.x] = r | (g << 8u) | (b << 16u) | (a << 24u);
}
"#;

/// Box-filter downscale by an integer factor.
pub(crate) const DOWNSCALE: &str = r#"
struct Params {
    src_w: u32,
    src_h: u32,
    scale: u32,
    _pad: u32,
};

@group(0) @binding(0) var<storage, read> src: array<u32>;
@group(0) @binding(1) var<storage, read_write> dst: array<u32>;
@group(0) @binding(2) var<uniform> params: Params;

@compute @workgroup_size(8, 8, 1)
fn main(@builtin(global_invocation_id) gid: vec3<u32>) {
    let dw = params.src_w / params.scale;
    let dh = params.src_h / params.scale;
    if (gid.x >= dw || gid.y >= dh) {
        return;
    }

    let n = params.scale * params.scale;
    var acc = vec4<u32>(0u, 0u, 0u, 0u);
    for (var y = 0u; y < params.scale; y = y + 1u) {
        for (var x = 0u; x < params.scale; x = x + 1u) {
            let sx = gid.x * params.scale + x;
            let sy = gid.y * params.scale + y;
            let px = src[sy * params.src_w + sx];
            acc = acc + vec4<u32>(
                px & 255u,
                (px >> 8u) & 255u,
                (px >> 16u) & 255u,
                (px >> 24u) & 255u,
            );
        }
    }

    let r = acc.x / n;
    let g = acc.y / n;
    let b = acc.z / n;
    let a = acc.w / n;
    dst[gid.y * dw + gid.x] = r | (g << 8u) | (b << 16u) | (a << 24u);
}
"#;

/// Split into `cols * rows` equal tiles, written one after another.
pub(crate) const TILES: &str = r#"
struct Params {
    src_w: u32,
    src_h: u32,
    cols: u32,
    rows: u32,
    tile_w: u32,
    tile_h: u32,
    _pad0: u32,
    _pad1: u32,
};

@group(0) @binding(0) var<storage, read> src: array<u32>;
@group(0) @binding(1) var<storage, read_write> dst: array<u32>;
@group(0) @binding(2) var<uniform> params: Params;

@compute @workgroup_size(64, 1, 1)
fn main(@builtin(global_invocation_id) gid: vec3<u32>) {
    let tile_len = params.tile_w * params.tile_h;
    let total = tile_len * params.cols * params.rows;
    let i = gid.x + gid.y * 4194240u;
    if (i >= total) {
        return;
    }

    let tile = i / tile_len;
    let local = i % tile_len;
    let lx = local % params.tile_w;
    let ly = local / params.tile_w;
    let col = tile % params.cols;
    let row = tile / params.cols;
    let sx = col * params.tile_w + lx;
    let sy = row * params.tile_h + ly;
    dst[i] = src[sy * params.src_w + sx];
}
"#;

/// Linear-interpolation resample, e.g. 22.05 kHz capture to the 16 kHz that
/// `cactus_transcribe` expects.
pub(crate) const RESAMPLE: &str = r#"
struct Params {
    src_len: u32,
    dst_len: u32,
    from_hz: u32,
    to_hz: u32,
};

@group(0) @binding(0) var<storage, read> src: array<f32>;
@group(0) @binding(1) var<storage, read_write> dst: array<f32>;
@group(0) @binding(2) var<uniform> params: Params;

@compute @workgroup_size(64, 1, 1)
fn main(@builtin(global_invocation_id) gid: vec3<u32>) {
    let i = gid.x + gid.y * 4194240u;
    if (i >= params.dst_len) {
        return;
    }

    let step = f32(params.from_hz) / f32(params.to_hz);
    let pos = f32(i) * step;
    let i0 = u32(floor(pos));
    let frac = pos - f32(i0);
    let last = params.src_len - 1u;
    let a = src[min(i0, last)];
    let b = src[min(i0 + 1u, last)];
    dst[i] = a + (b - a) * frac;
}
"#;

/// Mirage emits boxes on a 0..1000 scale; this lifts them to pixels.
pub(crate) const BOXES: &str = r#"
struct Params {
    width: u32,
    height: u32,
    _pad0: u32,
    _pad1: u32,
};

@group(0) @binding(0) var<storage, read> src: array<vec4<f32>>;
@group(0) @binding(1) var<storage, read_write> dst: array<vec4<f32>>;
@group(0) @binding(2) var<uniform> params: Params;

@compute @workgroup_size(64, 1, 1)
fn main(@builtin(global_invocation_id) gid: vec3<u32>) {
    let i = gid.x + gid.y * 4194240u;
    if (i >= arrayLength(&src)) {
        return;
    }

    let scale = vec4<f32>(
        f32(params.width) / 1000.0,
        f32(params.height) / 1000.0,
        f32(params.width) / 1000.0,
        f32(params.height) / 1000.0,
    );
    dst[i] = src[i] * scale;
}
"#;
