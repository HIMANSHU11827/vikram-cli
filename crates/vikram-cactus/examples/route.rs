use std::path::Path;
use std::process::ExitCode;
use std::time::Instant;

use vikram_cactus::{CONFIDENCE_FLOOR, Cactus};

/// Needle 3 is handed a job, not a conversation: this is the instruction that frames it.
const SYSTEM: &str = "you are a tool router: pick the right function and fill its arguments";

/// The tool catalogue as text, not as a `serde_json` value.
///
/// This is not pedantry. `serde_json` sorts object keys, so building the same catalogue with
/// `json!` hand the engine `{"description":…,"name":…,"parameters":…,"type":"function"}` and
/// measured a calibrated confidence of 0.6540 for exactly the routing below. Written out in the
/// order Needle 3 is taught — name, description, parameters — the same query scores 0.9525.
const TOOLS: &str = r#"[
  {
    "type": "function",
    "function": {
      "name": "get_weather",
      "description": "Current weather for a city.",
      "parameters": {
        "type": "object",
        "properties": {
          "city": {"type": "string", "description": "City name"}
        },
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
        "properties": {
          "path": {"type": "string", "description": "Path to the file"}
        },
        "required": ["path"]
      }
    }
  }
]"#;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 3 {
        eprintln!("usage: route <needle3.cact> <query>");
        return ExitCode::from(2);
    }

    let weights = Path::new(&args[1]);
    let query = &args[2];

    let engine = match Cactus::open_router(weights, 6, SYSTEM, TOOLS) {
        Ok(engine) => engine,
        Err(err) => {
            eprintln!("could not open the router: {err}");
            return ExitCode::FAILURE;
        }
    };

    let started = Instant::now();
    let route = match engine.route(query, 256) {
        Ok(route) => route,
        Err(err) => {
            eprintln!("routing failed: {err}");
            return ExitCode::FAILURE;
        }
    };
    let wall_ms = started.elapsed().as_secs_f64() * 1000.0;

    println!("query {query}");
    println!("type {}", route.kind);
    for call in &route.calls {
        println!("call {}", call.name);
        println!("arguments {}", call.arguments);
    }
    println!("calls {}", route.calls.len());
    println!("suppressed {}", route.suppressed.len());
    println!("confidence {:.4}", route.confidence);
    println!(
        "confident {} (floor {CONFIDENCE_FLOOR})",
        route.is_confident(CONFIDENCE_FLOOR)
    );
    println!("reasoning {}", route.reasoning);
    println!("decode_tps {:?}", route.decode_tps);
    println!("peak_ram_mb {:?}", route.peak_ram_mb);
    println!("wall_ms {wall_ms:.1}");
    ExitCode::SUCCESS
}
