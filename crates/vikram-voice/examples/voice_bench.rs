//! Reproducible voice-stack microbenchmarks (CPU only, no models required).
//!
//! Run with:
//!   cargo run --release -p vikram-voice --example voice_bench
//! Override iterations: VIKRAM_BENCH_ITERS=200000
//!
//! These measure per-operation CPU cost of the deterministic hot-path primitives
//! (EOT, VAD, barge gate, echo guard, stream splitters, DSP conditioning) on the
//! current machine. They are not end-to-end ASR/TTS/device latency measurements.

use std::hint::black_box;
use std::time::{Duration, Instant};
use vikram_voice::{
    AecConfig, AecProcessor, AudioSource, BargeGate, BargeMonitorState, Captioner, DuplexController,
    EotEagerness, EotPredictor, NoiseEscapeConfig, NoiseEscapeVad, Player, Recognizer, ReplyStream,
    SpeechSplitter, Synthesizer, TtsChunker, VoiceConfig, VoiceSession, CancelToken,
    condition_for_stt, is_tts_echo_default,
};

struct Workload {
    name: &'static str,
    per_op: &'static str,
    elapsed: Duration,
    iters: u64,
}

fn bench(name: &'static str, per_op: &'static str, iters: u64, mut f: impl FnMut()) -> Workload {
    // Warm up caches/branch predictors before timing.
    for _ in 0..(iters / 20).max(1) {
        f();
    }
    let start = Instant::now();
    for _ in 0..iters {
        f();
    }
    let elapsed = start.elapsed();
    Workload {
        name,
        per_op,
        elapsed,
        iters,
    }
}

fn report(workloads: &[Workload]) {
    println!(
        "Vikram voice micro-benchmarks — {} CPU thread(s), rustc {}",
        std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1),
        option_env!("RUSTC_VERSION").unwrap_or("current")
    );
    println!();
    println!("| workload | per-op | total | ns/op |");
    println!("|---|---|---:|---:|");
    for w in workloads {
        let ns_per = w.elapsed.as_nanos() as f64 / w.iters as f64;
        println!(
            "| {} | {} | {:?} | {:.1} |",
            w.name, w.per_op, w.elapsed, ns_per
        );
    }
    #[cfg(target_os = "linux")]
    if let Ok(status) = std::fs::read_to_string("/proc/self/status") {
        for line in status.lines() {
            if line.starts_with("VmHWM:") || line.starts_with("VmRSS:") {
                println!("\n{}", line);
            }
        }
    }
}

struct FakeSource {
    chunks: Vec<Vec<i16>>,
}

impl AudioSource for FakeSource {
    fn record(&mut self, _: u64) -> vikram_voice::Result<Vec<i16>> {
        Ok(self.chunks.concat())
    }

    fn record_streaming(
        &mut self,
        _: u64,
        cancel: &CancelToken,
        on_chunk: &mut dyn FnMut(&[i16]),
    ) -> vikram_voice::Result<Vec<i16>> {
        cancel.check()?;
        for chunk in &self.chunks {
            on_chunk(chunk);
        }
        Ok(self.chunks.concat())
    }
}

struct FakeRecognizer;

impl Recognizer for FakeRecognizer {
    fn transcribe(&mut self, _: &[i16]) -> vikram_voice::Result<Option<String>> {
        Ok(Some("what is the weather today".to_owned()))
    }
}

impl Captioner for FakeRecognizer {
    fn transcribe_partial(&mut self, pcm: &[i16]) -> vikram_voice::Result<String> {
        Ok(format!("partial caption {}", pcm.len()))
    }
}

struct FakeSynth;

impl Synthesizer for FakeSynth {
    fn synthesize(&self, text: &str) -> vikram_voice::Result<Vec<u8>> {
        Ok(vec![0u8; 44 + text.len()])
    }
}

struct FakePlayer;

impl Player for FakePlayer {
    fn play(&mut self, _: &[u8]) -> vikram_voice::Result<()> {
        Ok(())
    }
}

type BenchSession = VoiceSession<FakeSource, FakeRecognizer, FakeSynth, FakePlayer>;

fn synthetic_session() -> BenchSession {
    let mut pcm = vec![0i16; 3_200];
    for _ in 0..8 {
        pcm.extend((0..4_800).map(|i| ((i as f64 * 0.08).sin() * 16_000.0) as i16));
        pcm.extend(vec![0i16; 1_600]);
    }
    pcm.extend(vec![0i16; 3_200]);
    let chunks = pcm.chunks(160).map(<[i16]>::to_vec).collect();
    let config = VoiceConfig {
        enabled: true,
        stt_enabled: true,
        tts_enabled: true,
        ..Default::default()
    };
    VoiceSession::with_parts(
        config,
        FakeSource { chunks },
        FakeRecognizer,
        FakeSynth,
        FakePlayer,
    )
}

fn main() {
    let iters: u64 = std::env::var("VIKRAM_BENCH_ITERS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(100_000)
        .max(100);

    let mut workloads = Vec::new();

    // EOT decision: fast path and held/hesitant phrase.
    let eot = EotPredictor::with_eagerness(EotEagerness::Balanced);
    workloads.push(bench(
        "eot endpoint (complete question)",
        "1 evaluation",
        iters,
        || {
            black_box(eot.evaluate(
                black_box("Can you find a better speech recognition model?"),
                1200,
                650,
            ));
        },
    ));
    workloads.push(bench(
        "eot hold (hesitation filler)",
        "1 evaluation",
        iters,
        || {
            black_box(eot.evaluate(black_box("I want to build an AI... umm"), 900, 650));
        },
    ));

    // Adaptive VAD frame (20 ms @ 16 kHz = 320 samples, normalized RMS input).
    let mut vad = NoiseEscapeVad::new(NoiseEscapeConfig::laptop());
    let mut frame = 0u64;
    workloads.push(bench(
        "noise-escape VAD frame",
        "20 ms frame",
        iters,
        || {
            frame = frame.wrapping_add(1);
            let rms = if frame % 20 < 10 { 0.08 } else { 0.005 };
            black_box(vad.feed_rms(rms, 20));
        },
    ));

    // Barge gate decision with playback echo floor.
    let mut gate = BargeGate::new(0.1, Duration::from_millis(150));
    let mut tick = 0u64;
    workloads.push(bench(
        "barge gate decision",
        "1 mic RMS frame",
        iters,
        || {
            tick = tick.wrapping_add(1);
            let t = Instant::now() + Duration::from_millis(tick % 1000);
            black_box(gate.feed_with_output(0.02, 0.5, t));
        },
    ));

    // Full DuplexController barge check (includes gate + mutex-free state update path).
    let mut duplex = DuplexController::new(BargeGate::new(0.1, Duration::from_millis(150)));
    let token = duplex.start_speaking();
    let mut dtick = 0u64;
    workloads.push(bench(
        "duplex controller mic check",
        "1 mic frame",
        iters.min(20_000),
        || {
            dtick = dtick.wrapping_add(1);
            let t = Instant::now() + Duration::from_millis(dtick % 1000);
            black_box(duplex.on_mic_rms_with_output(0.01, 0.5, t));
        },
    ));
    let _ = token;

    // BargeMonitorState pure gate path.
    let controller = std::sync::Arc::new(std::sync::Mutex::new(
        DuplexController::new(BargeGate::new(0.1, Duration::from_millis(150))),
    ));
    let _spk = controller.lock().unwrap().start_speaking();
    let mut state = BargeMonitorState::new(controller, CancelToken::new(), || {});
    let mut mtick = 0u64;
    workloads.push(bench(
        "barge monitor gate state",
        "1 mic frame",
        iters.min(20_000),
        || {
            mtick = mtick.wrapping_add(1);
            let t = Instant::now() + Duration::from_millis(mtick % 1000);
            black_box(state.feed(0.01, 0.5, t));
        },
    ));

    // Echo guard on a transcript vs the spoken reply.
    workloads.push(bench(
        "tts echo guard",
        "1 transcript check",
        iters,
        || {
            black_box(is_tts_echo_default(
                black_box("tell me about the weather tomorrow"),
                black_box("Tell me about the weather tomorrow morning."),
            ));
        },
    ));

    // Streaming text splitters.
    let tokens = [
        "Here ", "is ", "what ", "I ", "found. ", "The ", "first ", "result ", "looks ",
        "useful, ", "and ", "the ", "second ", "needs ", "a ", "closer ", "look! ",
    ];
    workloads.push(bench(
        "reply stream (emote/dedup)",
        "4 tokens",
        iters / 4,
        || {
            let mut stream = ReplyStream::new();
            for chunk in tokens.chunks(4) {
                for part in chunk {
                    black_box(stream.push(black_box(part)));
                }
            }
            black_box(stream.flush());
        },
    ));
    workloads.push(bench(
        "speech splitter",
        "sentence chunk",
        iters / 2,
        || {
            let mut splitter = SpeechSplitter::new();
            for part in tokens {
                black_box(splitter.push(black_box(part)));
            }
            black_box(splitter.flush());
        },
    ));
    workloads.push(bench(
        "TTS chunker",
        "4 tokens",
        iters / 4,
        || {
            let mut chunker = TtsChunker::new();
            for part in tokens {
                black_box(chunker.push_delta(black_box(part)));
            }
            black_box(chunker.flush());
        },
    ));

    // Sonora AEC3 capture+render 10 ms frame (16 kHz mono), with echo cancellation enabled.
    if let Ok(mut aec) = AecProcessor::with_config(16_000, 16_000, AecConfig::default()) {
        let frame: Vec<f32> = (0..160)
            .map(|i| (i as f32 * 0.08).sin() * 0.25)
            .collect();
        workloads.push(bench(
            "sonora AEC3 frame (render+capture)",
            "10 ms @ 16 kHz",
            iters.min(20_000),
            || {
                aec.push_render(black_box(&frame));
                black_box(aec.process_capture(black_box(&frame)));
            },
        ));
    }

    // DSP conditioning of a 1-second 16 kHz take (in-place, so measure one pass over a copy).
    let mut pcm = vec![0i16; 16_000];
    for (i, sample) in pcm.iter_mut().enumerate() {
        *sample = ((i as f32 * 0.04).sin() * 9_000.0) as i16;
    }
    workloads.push(bench(
        "STT conditioning (1 s @ 16 kHz)",
        "16k-sample take",
        iters.min(5_000),
        || {
            let mut take = pcm.clone();
            condition_for_stt(&mut take, 16_000, true);
            black_box(take.len());
        },
    ));

    // Synthetic end-to-end library path: capture streaming -> partial captions ->
    // final transcript -> streaming TTS worker (fake engines; no model or device time).
    let e2e_iters = iters.min(300);
    workloads.push(bench(
        "synthetic VoiceSession listen+captions",
        "1 take",
        e2e_iters,
        || {
            let mut session = synthetic_session();
            let _ = black_box(session.listen_live(|_| {}));
        },
    ));
    workloads.push(bench(
        "synthetic VoiceSession streaming speak",
        "1 short reply",
        e2e_iters,
        || {
            let mut session = synthetic_session();
            let mut first = true;
            let _ = black_box(session.speak_live_streaming(|| {
                if first {
                    first = false;
                    Some("Hello there.".to_owned())
                } else {
                    None
                }
            }));
        },
    ));

    report(&workloads);
}
