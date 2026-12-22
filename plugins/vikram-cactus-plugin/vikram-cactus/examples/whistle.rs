use std::fs;
use std::path::Path;
use std::process::ExitCode;
use std::time::Instant;

use vikram_cactus::Cactus;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 4 {
        eprintln!("usage: whistle <whistle.cact> <clip.f32> <threads>");
        return ExitCode::from(2);
    }

    let weights = Path::new(&args[1]);
    let threads: usize = match args[3].parse() {
        Ok(n) => n,
        Err(_) => {
            eprintln!("threads must be a number: {}", args[3]);
            return ExitCode::from(2);
        }
    };

    let raw = match fs::read(&args[2]) {
        Ok(bytes) => bytes,
        Err(err) => {
            eprintln!("could not read {}: {err}", args[2]);
            return ExitCode::FAILURE;
        }
    };
    let pcm: Vec<f32> = raw
        .as_chunks::<4>()
        .0
        .iter()
        .map(|word| f32::from_le_bytes(*word))
        .collect();

    let engine = match Cactus::open(weights, threads) {
        Ok(engine) => engine,
        Err(err) => {
            eprintln!("could not open the engine: {err}");
            return ExitCode::FAILURE;
        }
    };

    let started = Instant::now();
    let transcript = match engine.transcribe(&pcm, Some("en")) {
        Ok(transcript) => transcript,
        Err(err) => {
            eprintln!("transcription failed: {err}");
            return ExitCode::FAILURE;
        }
    };
    let wall_ms = started.elapsed().as_secs_f64() * 1000.0;

    println!("threads {threads}");
    println!("audio {:.2}s", pcm.len() as f32 / 16_000.0);
    println!("text {}", transcript.text);
    println!("language {:?}", transcript.language);
    println!("ttft_ms {:?}", transcript.ttft_ms);
    println!("decode_tps {:?}", transcript.decode_tps);
    println!("wall_ms {wall_ms:.1}");
    ExitCode::SUCCESS
}
