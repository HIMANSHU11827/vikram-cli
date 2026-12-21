//! Load the engine and report what it says about itself.
//!
//! `CACTUS_LIB_PATH=/path/to/libcactus.so cargo run -p vikram-cactus-sys --example probe`

fn main() {
    match vikram_cactus_sys::Engine::open(None) {
        Ok(engine) => {
            let capabilities = engine.capabilities();
            println!("loaded engine {}", vikram_cactus_sys::ENGINE_VERSION);
            println!("capabilities bitmask = {capabilities}");
            println!(
                "  text   = {}",
                capabilities & vikram_cactus_sys::CACTUS_TEXT != 0
            );
            println!(
                "  speech = {}",
                capabilities & vikram_cactus_sys::CACTUS_SPEECH != 0
            );
            println!(
                "  vision = {}",
                capabilities & vikram_cactus_sys::CACTUS_VISION != 0
            );
        }
        Err(error) => {
            eprintln!("{error}");
            std::process::exit(1);
        }
    }
}
