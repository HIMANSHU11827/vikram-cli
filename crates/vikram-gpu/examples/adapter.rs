//! Prints the adapter this process selects and runs one real compute pass.
//!
//! `cargo run -p vikram-gpu --example adapter`

fn main() -> Result<(), Box<dyn std::error::Error>> {
    match vikram_gpu::Gpu::open() {
        Ok(mut gpu) => {
            println!("adapter: {}", gpu.adapter_info());
            let pixels = [255u8, 0, 128, 255].repeat(8 * 8);
            let out = gpu.to_rgba(&pixels, 8, 8)?;
            println!(
                "identity pass returned {} bytes, first pixel {:?}",
                out.len(),
                &out[..4]
            );
            let scaled = gpu.downscale(&pixels, 8, 8, 2)?;
            println!(
                "downscale 8x8 by 2 -> {}x{} ({} bytes)",
                scaled.width,
                scaled.height,
                scaled.rgba.len()
            );
        }
        Err(error) => println!("no GPU adapter: {error}"),
    }
    Ok(())
}
