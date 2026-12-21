//! Proves tool-call routing through the C ABI with needle3.cact.
//!
//!     CACTUS_LIB_PATH=... cargo run -p vikram-cactus-sys --example complete -- \
//!         /tmp/opencode/models/needle3.cact "what is the weather in Berlin"

use std::path::Path;
use std::process::ExitCode;

use vikram_cactus_sys::{CACTUS_TEXT, Engine};

const INITIAL_CAPACITY: i32 = 8 * 1024;
const MAX_CAPACITY: i32 = 1 << 22;

const TOOLS: &str = r#"[
  {
    "type": "function",
    "function": {
      "name": "get_weather",
      "description": "Current weather for a city.",
      "parameters": {
        "type": "object",
        "properties": {"city": {"type": "string", "description": "City name"}},
        "required": ["city"]
      }
    }
  },
  {
    "type": "function",
    "function": {
      "name": "read_file",
      "description": "Read a text file from disk.",
      "parameters": {
        "type": "object",
        "properties": {"path": {"type": "string"}},
        "required": ["path"]
      }
    }
  }
]"#;

fn terminated(buf: &[u8]) -> Option<String> {
    let end = buf.iter().position(|byte| *byte == 0)?;
    Some(String::from_utf8_lossy(&buf[..end]).into_owned())
}

fn fail(engine: &Engine, call: &str) -> ExitCode {
    let reason = engine.last_error_text();
    eprintln!("{call} failed: {reason}");
    ExitCode::FAILURE
}

fn main() -> ExitCode {
    let mut args = std::env::args().skip(1);
    let (Some(weights), Some(input)) = (args.next(), args.next()) else {
        eprintln!("usage: complete <needle3.cact> <input text>");
        return ExitCode::from(2);
    };

    let engine = match Engine::open(None) {
        Ok(engine) => engine,
        Err(err) => {
            eprintln!("{err}");
            return ExitCode::FAILURE;
        }
    };

    let archive = match std::fs::read(Path::new(&weights)) {
        Ok(bytes) => bytes,
        Err(err) => {
            eprintln!("could not read {weights}: {err}");
            return ExitCode::FAILURE;
        }
    };
    println!("archive {} bytes", archive.len());

    let loaded = unsafe { (engine.load)(archive.as_ptr(), archive.len() as u64) };
    if loaded < 0 {
        return fail(&engine, "cactus_load");
    }
    let capabilities = engine.capabilities();
    println!("capabilities = {capabilities}");
    if capabilities & CACTUS_TEXT == 0 {
        eprintln!("no text capability: the loaded archive is not a text model");
        return ExitCode::FAILURE;
    }

    let system = c"you are a tool router: pick the right function and fill its arguments";
    let tools = std::ffi::CString::new(TOOLS).expect("tools JSON has no NUL");
    let index = c"";
    let initialised = unsafe {
        (engine.init)(
            system.as_ptr(),
            tools.as_ptr(),
            if index.to_bytes().is_empty() {
                std::ptr::null()
            } else {
                index.as_ptr()
            },
        )
    };
    if initialised < 0 {
        return fail(&engine, "cactus_init");
    }

    unsafe { (engine.set_threads)(4) };

    let prompt = match std::ffi::CString::new(input.clone()) {
        Ok(prompt) => prompt,
        Err(_) => {
            eprintln!("input contains a NUL byte");
            return ExitCode::FAILURE;
        }
    };

    let mut capacity = INITIAL_CAPACITY;
    loop {
        let mut out = vec![0u8; capacity as usize];
        let tokens = unsafe {
            (engine.complete)(
                prompt.as_ptr(),
                std::ptr::null(),
                0,
                256,
                out.as_mut_ptr().cast::<std::ffi::c_char>(),
                capacity,
            )
        };
        if tokens < 0 {
            return fail(&engine, "cactus_complete");
        }
        match terminated(&out) {
            Some(body) => {
                println!("{tokens} tokens, {} bytes", body.len());
                println!("{body}");
                return ExitCode::SUCCESS;
            }
            None if capacity >= MAX_CAPACITY => {
                eprintln!("output never terminated within {capacity} bytes");
                return ExitCode::FAILURE;
            }
            None => capacity *= 4,
        }
    }
}
