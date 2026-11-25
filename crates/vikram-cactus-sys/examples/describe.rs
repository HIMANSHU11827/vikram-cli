//! Describe a raw RGB image with Mirage through the Cactus C ABI.
//!
//! Usage: describe <mirage.cact> <image.rgb> <width> <height>

use std::path::Path;

use vikram_cactus_sys::{CACTUS_VISION, Engine};

const INITIAL_CAPACITY: i32 = 8192;
const MAX_CAPACITY: i32 = 1 << 22;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() != 5 {
        eprintln!("usage: describe <mirage.cact> <image.rgb> <width> <height>");
        std::process::exit(2);
    }

    let weights = Path::new(&args[1]);
    let rgb_path = Path::new(&args[2]);
    let width: i32 = args[3]
        .parse()
        .unwrap_or_else(|_| fail(&format!("bad width: {}", args[3])));
    let height: i32 = args[4]
        .parse()
        .unwrap_or_else(|_| fail(&format!("bad height: {}", args[4])));

    let engine = Engine::open(None).unwrap_or_else(|err| fail(&err.to_string()));

    let archive = std::fs::read(weights)
        .unwrap_or_else(|err| fail(&format!("could not read {}: {err}", weights.display())));
    println!("archive {} bytes", archive.len());

    let loaded = unsafe { (engine.load)(archive.as_ptr(), archive.len() as u64) };
    if loaded < 0 {
        fail(&engine.last_error_text());
    }

    let caps = engine.capabilities();
    println!("capabilities = {caps}");
    if caps & CACTUS_VISION == 0 {
        fail("mirage loaded but the vision bit is not set");
    }

    let rgb = std::fs::read(rgb_path)
        .unwrap_or_else(|err| fail(&format!("could not read {}: {err}", rgb_path.display())));
    let expected = (width as i64) * (height as i64) * 3;
    if rgb.len() as i64 != expected {
        fail(&format!("expected {expected} RGB bytes, got {}", rgb.len()));
    }

    let options = std::ffi::CString::new("{}").unwrap();
    let language = std::ffi::CString::new("en").unwrap();

    let mut capacity = INITIAL_CAPACITY;
    loop {
        let mut buffer = vec![0u8; capacity as usize];
        let written = unsafe {
            (engine.describe)(
                rgb.as_ptr(),
                width,
                height,
                options.as_ptr(),
                language.as_ptr(),
                std::ptr::null(),
                buffer.as_mut_ptr() as *mut std::ffi::c_char,
                capacity,
            )
        };
        if written < 0 {
            fail(&engine.last_error_text());
        }
        if let Some(text) = terminated(&buffer) {
            println!("{written} tokens, {} bytes", text.len());
            println!("{text}");
            return;
        }
        capacity *= 4;
        if capacity > MAX_CAPACITY {
            fail("output buffer overflowed");
        }
    }
}

fn terminated(buffer: &[u8]) -> Option<String> {
    let end = buffer.iter().position(|byte| *byte == 0)?;
    Some(String::from_utf8_lossy(&buffer[..end]).to_string())
}

fn fail(message: &str) -> ! {
    eprintln!("error: {message}");
    std::process::exit(1);
}
