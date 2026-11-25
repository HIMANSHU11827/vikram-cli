//! Transcribe a raw 16 kHz f32 clip through the real Cactus engine.
//!
//!   CACTUS_LIB_PATH=/tmp/opencode/cactus-engine/libcactus.so \
//!     cargo run -q -p vikram-cactus-sys --example transcribe -- \
//!       /tmp/opencode/models/whistle.cact /tmp/opencode/clip.f32

use std::ffi::CString;
use std::fs;
use std::os::raw::c_char;
use std::process::ExitCode;

use vikram_cactus_sys::{CACTUS_SPEECH, Engine};

const INITIAL_CAPACITY: i32 = 4096;
const MAX_CAPACITY: i32 = 1 << 20;

fn main() -> ExitCode {
    let mut args = std::env::args().skip(1);
    let (Some(weights), Some(pcm_path)) = (args.next(), args.next()) else {
        eprintln!("usage: transcribe <whistle.cact> <clip.f32>");
        return ExitCode::from(2);
    };

    let engine = match Engine::open(None) {
        Ok(engine) => engine,
        Err(err) => {
            eprintln!("no engine: {err}");
            return ExitCode::from(1);
        }
    };

    let archive = match fs::read(&weights) {
        Ok(bytes) => bytes,
        Err(err) => {
            eprintln!("cannot read {weights}: {err}");
            return ExitCode::from(1);
        }
    };
    println!("archive {} bytes", archive.len());

    let loaded = unsafe { (engine.load)(archive.as_ptr(), archive.len() as u64) };
    if loaded < 0 {
        return fail(&engine, "cactus_load");
    }

    let capabilities = unsafe { (engine.models)() };
    println!("capabilities = {capabilities}");
    if capabilities & CACTUS_SPEECH == 0 {
        eprintln!("archive loaded but carries no speech model");
        return ExitCode::from(1);
    }

    unsafe { (engine.set_threads)(4) };

    let pcm = match read_pcm(&pcm_path) {
        Ok(pcm) => pcm,
        Err(err) => {
            eprintln!("cannot read {pcm_path}: {err}");
            return ExitCode::from(1);
        }
    };
    println!(
        "{} samples ({:.2}s at 16 kHz)",
        pcm.len(),
        pcm.len() as f32 / 16_000.0
    );

    let language = CString::new("en").expect("literal language has no nul");

    let mut capacity = INITIAL_CAPACITY;
    loop {
        let mut out = vec![0u8; capacity as usize];
        let written = unsafe {
            (engine.transcribe)(
                pcm.as_ptr(),
                pcm.len() as i32,
                language.as_ptr(),
                std::ptr::null(),
                0,
                out.as_mut_ptr() as *mut c_char,
                capacity,
            )
        };

        if written >= 0 {
            let Some(end) = out.iter().position(|&b| b == 0) else {
                if capacity >= MAX_CAPACITY {
                    eprintln!("engine filled {capacity} bytes without terminating the string");
                    return ExitCode::from(1);
                }
                capacity *= 4;
                continue;
            };
            out.truncate(end);
            let body = String::from_utf8_lossy(&out).into_owned();
            println!("{written} tokens, {end} bytes");
            println!("{body}");
            if let Some(text) = between(&body, "\"text\":\"", "\",\"language\"") {
                println!("text: {text}");
            }
            return ExitCode::SUCCESS;
        }

        if capacity >= MAX_CAPACITY {
            return fail(&engine, "cactus_transcribe");
        }
        capacity *= 4;
    }
}

fn read_pcm(path: &str) -> std::io::Result<Vec<f32>> {
    let bytes = fs::read(path)?;
    Ok(bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|word| f32::from_le_bytes(*word))
        .collect())
}

fn between<'a>(body: &'a str, open: &str, close: &str) -> Option<&'a str> {
    let start = body.find(open)? + open.len();
    let rest = &body[start..];
    let end = rest.find(close)?;
    Some(&rest[..end])
}

fn fail(engine: &Engine, call: &str) -> ExitCode {
    let reason = engine.last_error_text();
    if reason.is_empty() {
        eprintln!("{call} failed");
    } else {
        eprintln!("{call} failed: {reason}");
    }
    ExitCode::from(1)
}
