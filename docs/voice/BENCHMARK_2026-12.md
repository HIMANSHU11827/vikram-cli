# Voice micro-benchmark report (2026-12)

**Machine:** Intel Core i3-1315U (8 logical CPU threads, 6 cores), 15 GiB RAM, Linux 7.3.10-6-omarchy.
**Toolchain:** rustc 1.100.1, release profile.
**Command:** `VIKRAM_BENCH_ITERS=50000 cargo run --release -p vikram-voice --example voice_bench`
**Note:** the AEC row uses `sonora 0.3.0` default AEC3 configuration added in 2026-12.
**Scope:** deterministic CPU cost of hot-path voice primitives only. No microphone/speaker,
no ASR/TTS model inference, no Android/Windows runs. Treat these as component measurements,
not end-to-end conversation latency.

## Measured results

| workload | per-op unit | total for 50k (or noted) | ns/op |
|---|---|---:|---:|
| EOT endpoint (complete question) | 1 evaluation | 4.48 ms | 89.6 |
| EOT hold (hesitation filler) | 1 evaluation | 2.20 ms | 43.9 |
| NoiseEscape VAD frame | 20 ms frame | 0.316 ms | 6.3 |
| Barge gate decision (echo-aware) | 1 mic RMS frame | 2.33 ms | 46.6 |
| DuplexController mic check | 1 mic frame (20k iters) | 0.930 ms | 46.5 |
| BargeMonitorState gate state | 1 mic frame (20k iters) | 1.30 ms | 65.1 |
| TTS echo guard | 1 transcript check | 559.4 ms | 11,187.3 (≈11.2 µs) |
| ReplyStream (emote/dedup) | 4 tokens (12.5k iters) | 22.8 ms | 1,822.3 |
| SpeechSplitter | sentence chunk (25k iters) | 68.5 ms | 2,738.7 |
| TTS chunker | 4 tokens (12.5k iters) | 14.4 ms | 1,150.3 |
| **sonora AEC3 frame (render+capture)** | 10 ms @ 16 kHz (20k iters) | 1.573 s | **78,673.3 (≈78.7 µs)** (rerun 79.5 µs) |
| STT conditioning (1 s @ 16 kHz) | 16k-sample take (5k iters) | 913.0 ms | 182,595.4 (≈0.18 ms) |
| synthetic VoiceSession listen+captions | 1 take (300 iters) | 625.6 ms | ~2.09 ms/take |
| synthetic VoiceSession streaming speak | 1 short reply (300 iters) | 244.2 ms | ~0.81 ms/reply |

The synthetic VoiceSession rows use fake source/recognizer/synth/player — they measure
library/thread/channel overhead only, **not** microphone, ASR, Piper, or speaker latency.
The benchmark process itself reported **VmHWM ≈ 4.1–4.9 MiB** across runs. AEC3 is ~0.79% of a 10 ms
budget on one i3-1315U core (measured; not the author-reported M4 Max figure). The table
is a second run after adding AEC; earlier run numbers were within normal run-to-run noise. This excludes model weights,
audio buffers, cpal streams, and the rest of the companion; it only bounds the primitive
harness overhead (no model loaded).

## Local Piper JARVIS synthesis (observed)

Manual verification on the same machine with the downloaded MIT voice
`en_GB-jarvis-high.onnx` (1 sentence, cold process per run):

- Model load: `0.609 s`
- Inference: `0.406 s`
- Generated audio duration: `2.368 s`
- Real-time factor: `0.171`

This is a cold CLI process (model reloaded); the companion's resident Piper worker keeps
one `--json-input` process alive across utterances to avoid the reload per sentence.
Not a resident-worker benchmark; that remains to be measured against end-to-end first-audio
latency.

## What is still unmeasured

- end-to-end microphone VAD/capture latency, STT latency, first-audio latency, full-duplex
  barge-to-stop latency, false-interruption rate on real speakers/room noise;
- continuous idle CPU/RAM of the full companion with models resident;
- Android ARM64 (4 GB RAM) and Windows 11 targets;
- AEC/double-talk performance (not yet integrated).

## Reproduce

```bash
VIKRAM_BENCH_ITERS=50000 cargo run --release -p vikram-voice --example voice_bench
```

The harness source is `crates/vikram-voice/examples/voice_bench.rs`; it uses only synthetic
inputs and public `vikram-voice` APIs.
