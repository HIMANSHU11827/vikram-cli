# Voice-agent frameworks and lightweight speech models for Vikram

**Date:** 2026-12-27 · **Scope:** local-first Rust AI companion, CPU-only Linux/Windows + ARM64 Android at 4 GB RAM.
**Method:** read repo source and docs, Hugging Face model cards and file listings, upstream READMEs and licences; no on-device benchmarks were run for this report.

**Evidence labels used throughout:**
- **[V]** I verified this in source, a licence file, or a file listing.
- **[C]** Author/maintainer performance or quality claim; not independently reproduced here.
- **[E]** My estimate, clearly marked.

---

## 0. Bottom line

1. **Do not adopt any of the listed frameworks wholesale for Vikram.** They are either Python/server-first (pipecat, LiveKit Agents), licence-blocked (TEN), stale (vocode-core), cloud-bound (gradbot, rustvani STT, AmphionLive), or lack the Android path. The closest code to reuse is `vikram-voice` itself plus **vox** (`mrtozner/vox`), **rustvani**, **sonora**, and **kalino** as implementation references.
2. **The missing pieces in Vikram are not orchestration.** Vikram already has cpal capture/playback, wavo/Cactus ASR, streaming TTS chunks, an echo transcript guard, a barge gate, end-of-turn heuristics, and a stale-turn firewall. What is missing is **acoustic echo cancellation, a real VAD, and a learned turn detector** — plus a Hindi-capable path and an Android build.
3. **Recommended core additions:** **sonora** (pure-Rust WebRTC APM: AEC3 + NS + AGC2, BSD-3) → **Silero VAD 6.3** (MIT, 2.2 MB) → **Smart Turn v3.2** (BSD-2, 8.68 MB ONNX, 23 languages incl. Hindi) → keep existing **wavo / Cactus** ASR → **Piper** (or a licensed alternative) TTS. Evaluate **CueLight-Nano** (English-only, 1.5 MB int8) and **DuplexTurn-Nano** (echo-aware barge-in, 24 MB int8 ONNX, 14 languages incl. Hindi) as experimental P2.
4. **Android 4 GB recommendation:** cpal's Android backend + sonora-aec3, pure-Rust VAD/Smart Turn (rustvani proves the approach) or `ort`, Cactus `libcactus.a` (prebuilt Android arm64/armv7) or whisper.cpp for ASR, and a lightweight ONNX TTS. Do not ship wavo/wgpu, Python, or the external helper binaries on Android.

---

## 1. Frameworks

All GitHub metadata below is as observed on 2026-12-26/27; links go to the files I actually read.

| Project | Stack / licence | Activity (stars, last push) | Verified full-duplex / barge-in / turn-taking | Local speech support | Fit for Vikram |
|---|---|---|---|---|---|
| [pipecat-ai/pipecat](https://github.com/pipecat-ai/pipecat) | Python; **BSD-2-Clause** | 18.2k; pushed 2026-12-26 | [V] Frame pipeline; separate `turns/` start/stop/mute strategies (`UserTurnProcessor`); `InterruptionFrame` drains interruptible output audio in [base_output.py](https://github.com/pipecat-ai/pipecat/blob/main/src/pipecat/transports/base_output.py#L793); bundled [Silero VAD](https://github.com/pipecat-ai/pipecat/blob/main/src/pipecat/audio/vad/data/silero_vad.onnx) (2.33 MB) and [Smart Turn v3.2 ONNX](https://github.com/pipecat-ai/pipecat/blob/main/src/pipecat/audio/turn/smart_turn/local_smart_turn_v3.py) (8.68 MB); local transport is [PyAudio](https://github.com/pipecat-ai/pipecat/blob/main/src/pipecat/transports/local/audio.py); RNNoise filter optional; AEC only via paid filters (Krisp/AICoustics) | Best-in-class architecture reference, but Python, PyAudio, GIL, no Android story. **Borrow design, do not embed.** |
| [livekit/agents](https://github.com/livekit/agents) | Python; **Apache-2.0** | 16.1k; 2026-12-26 | [V] `AgentSession` has explicit interruption options (`min_interruption_duration`, false-interruption recovery, `aec_warmup_duration` disabling interruption until client WebRTC AEC converges) in [agent_session.py](https://github.com/livekit/agents/blob/main/livekit-agents/livekit/agents/voice/agent_session.py); turn-detector plugin is deprecated and replaced by `livekit.agents.inference.TurnDetector`, with a [cloud→local transport](https://github.com/livekit/agents/blob/main/livekit-agents/livekit/agents/inference/eot/transports.py) and `livekit.local_inference`; requires LiveKit server/WebRTC in normal mode (console mode is local testing only) | Strong interruption/AEC-warmup semantics. Turn model uses [LiveKit Model License](https://huggingface.co/livekit/turn-detector/blob/main/LICENSE), not Apache. Server+Python+Android client stack ≠ local single binary. **Reference only.** |
| [TEN-framework/ten-framework](https://github.com/TEN-framework/ten-framework) | C++ core with Python/Go bindings; **Apache-2.0 + additional conditions** | 11.3k; 2026-12-25 | [V] Real-time RTC/WebSocket agent examples, VAD and turn-detection extensions. **Licence blocker:** [LICENSE](https://github.com/TEN-framework/ten-framework/blob/main/LICENSE) forbids hosting on end-user devices including mobile, and forbids competing with Agora; same restriction on [ten-vad](https://github.com/TEN-framework/ten-vad/blob/main/LICENSE) and [ten-turn-detection](https://github.com/TEN-framework/ten-turn-detection/blob/main/LICENSE) | Rich cloud/edge ecosystem, Android builds for TEN-VAD, but **legal terms disqualify it for Vikram**. |
| [vocodedev/vocode-core](https://github.com/vocodedev/vocode-core) | Python; **MIT** | 3.8k; last push 2024-11-15 | [V] Transcript-driven `InterruptibleEvent` interruption in [streaming_conversation.py](https://github.com/vocodedev/vocode-core/blob/main/vocode/streaming/streaming_conversation.py); no AEC; whisper.cpp transcriber exists via ctypes | Cloud-first provider catalogue; 2 years stale. **Do not use.** |
| [gradium-ai/gradbot](https://github.com/gradium-ai/gradbot) | Rust core + Python bindings; **MIT/Apache-2.0** (repo licence file both) | 172; 2026-11-16 | [V] Rust multiplexer handles concurrent STT/LLM/TTS and interruption via turn index; `user_interrupted` atomic flag in [multiplex.rs](https://github.com/gradium-ai/gradbot/blob/main/gradbot_lib/src/multiplex.rs); TTS audio `interrupted` flag for fade-out | [V] STT/TTS require `GRADIUM_API_KEY` ([speech_to_text.rs](https://github.com/gradium-ai/gradbot/blob/main/gradbot_lib/src/speech_to_text.rs)); Ollama allowed for LLM; 5 languages (en/fr/de/es/pt), no Hindi; 172★ | Good Rust multiplexer/state-machine reference; **not local speech, no Hindi**. |
| [mrtozner/vox](https://github.com/mrtozner/vox) | Rust; source **MIT/Apache-2.0**, release binaries **GPL-3.0** because of espeak-ng | 61; 2026-11-23; v0.8.0 | [V] “Live Talk” full-duplex with barge-in: gated mic while playback, ~400 ms ring buffer replayed after cancel, 250 ms minimum voiced speech, per-turn generation firewall, transcript echo/hallucination guards ([live_talk.rs](https://github.com/mrtozner/vox/blob/main/src/server/live_talk.rs)). **No AEC** — mic is gated while speaking | [V] Silero VAD v5.1 via `ort` ([silero.rs](https://github.com/mrtozner/vox/blob/main/src/vad/silero.rs)); Whisper via whisper-rs; Sherpa-ONNX optional; Kokoro/Piper/Qwen3/Pocket/Chatterbox TTS; speaker ID; Linux x86_64/aarch64, macOS arm64, Windows x86_64 ([README](https://github.com/mrtozner/vox#readme)); no Android listed | **Closest local-first Rust runtime.** Reuse ring-buffer/replay, gated-mic fallback, heard-sentences accounting. Its lack of AEC is exactly Vikram's gap. |
| [Allenmylath/rustvani](https://github.com/Allenmylath/rustvani) | Rust; **BSD-2-Clause** | 38; 2026-11-03; 0.4.0-dev.27 prerelease | [V] Pipecat-style frame pipeline; turn gate and barge-in merge logic ([turn_gate.rs](https://github.com/Allenmylath/rustvani/blob/main/src/services/stt/core/turn_gate.rs)); pure-Rust **Silero VAD** (`SileroVadNative`, 1.24 MB weights embedded) and pure-Rust **Smart Turn** (`smart_turn_weights.bin.gz`, 7.5 MB, Whisper features + engine) ([src/turn](https://github.com/Allenmylath/rustvani/tree/main/src/turn)); RNNoise `nnnoiseless` + denoiser front end | [V] STT features are cloud only (Sarvam, Deepgram, 60db, Gnani); Piper TTS optional; WebRTC transport optional; no local ASR; prerelease | **Most reusable Rust code for VAD/Smart Turn and turn-gate semantics**, BSD-2. Not a local ASR solution. |
| [AmphionTeam/AmphionLive](https://github.com/AmphionTeam/AmphionLive) | Python/Node harness + Rust audio engine; **Apache-2.0** | 522; 2026-12-26 | [V] End-to-end full-duplex speech-to-speech models (AmphionLive-1.0 0.6B/1.7B/4B/9B) at 80 ms frames; listens while speaking; tool delegation; model serving via SGLang-Omni/Trio; MLX for Apple Silicon | [V] 0.6B listed “GPU only, unverified”; 1.7B needs ~15.2 GiB NVIDIA VRAM, 9B ~28.4 GiB; MLX 4-bit 3.2–7.1 GB; not CPU 4 GB | Research preview; useful full-duplex/harness ideas, **not deployable on Vikram targets**. |
| [rittim/DuplexTurn](https://github.com/rittim/DuplexTurn) | Python + ONNX; **Apache-2.0** (code and weights) | 0★, created ~2026-12-23; commit 2026-12-22; v2.3.0 | [V] Audio-native streaming turn/echo model: actions `WAIT/PREFILL/COMMIT/CANCEL_PREFILL/BACKCHANNEL/BARGE_IN`; takes **both user and agent audio**, Echo-JEPA predicts echo and distinguishes real interruption; [nano.py](https://github.com/rittim/DuplexTurn/blob/main/duplexturn/nano.py) uses ONNX Runtime CPU, 40 ms ticks, stateful KV cache | [V] Nano: 21.05 MB EoU / 24.44 MB duplex int8 ONNX on HF; 14 languages incl. Hindi and English; CPU 4 threads [C] 1.30–1.73 ms/tick; author-written benchmarks in [MODEL_CARD.md](https://github.com/rittim/DuplexTurn/blob/main/MODEL_CARD.md) with disclosed methodology caveats | **High-upside experimental model**, not yet independently verified; brand-new. Use as a barge-in/EOT *feature*, not yet the sole gate. |
| [RightNowAI/duplex-v0](https://huggingface.co/RightNowAI/duplex-v0) | HF model + Python serving; **Apache-2.0** | GitHub repo 404; HF model exists | [V] Full-duplex speech reasoning on Step-Audio R1.1: 240 ms silence judge token, silent speculative reply, interruption after 240 ms; optional streaming encoder (38.7 M params, 155 MB) + turn controller (89 M, 356 MB) | [V] English only; requires Step-Audio R1.1 and vLLM GPU serving; checkpoints on GPU | Research/GPU only. **Not a CPU/4 GB option.** |
| [pipecat-ai/smart-turn](https://github.com/pipecat-ai/smart-turn) | Python training/inference; **BSD-2-Clause** | 1.7k; 2026-11-09 | [V] Model: Whisper-Tiny backbone + linear head, ~8 M params; CPU int8 ONNX 8.68 MB, GPU fp32 32.4 MB; 23 languages incl. Hindi and English; audio-native; run at VAD pauses over up to 8 s of audio | [C] Runs “in as little as 10 ms on some CPUs”; Pipecat docs quote ~65 ms on a standard 1× cloud instance; no independent test here | **Primary EOT choice** for Vikram: small, permissive, Hindi+English, ONNX. |
| [sshah03/CueLight](https://github.com/sshah03/CueLight) | Python (PyTorch) + ONNX export; **Apache-2.0** | 17★; 2026-10-15; v0.1.0 | [V] Always-listening per-20 ms turn detector; Nano 0.5 M params, 1.9 MB safetensors / 1.5 MB int8 ONNX step model in [docs/models](https://github.com/sshah03/CueLight/tree/main/docs/models); Base 88 M, 336 MB; output `p_end` every 20 ms; works audio-only | [C] Nano 0.5 ms per 20 ms on M4 Pro 1 thread; claims match Smart Turn accuracy and beat it on eot-bench; **English only**; only Nano exported to ONNX; comparison authored by project | Good always-on English option; **not Hindi**, so secondary to Smart Turn for Vikram. |
| [dignifiedquire/sonora](https://github.com/dignifiedquire/sonora) | Rust; **BSD-3-Clause** | 108★; 2026-12-19; v0.3.0 | [V] Pure-Rust port of WebRTC Audio Processing (M145 + 15 later fixes up to M156): AEC3, noise suppression, AGC2 with RNN VAD, high-pass filter; crates `sonora-aec3`, `sonora-ns`, `sonora-agc2`, SIMD SSE2/AVX2/NEON; CI builds Android armv7/aarch64/x86_64/i686; C API (`sonora-ffi`) | [V] Full pipeline ≈4.2 µs per 10 ms 16 kHz mono frame on M4 Max (author benchmark; C++ 4.0 µs) [C]; deviations in [PARITY.md](https://github.com/dignifiedquire/sonora/blob/main/PARITY.md): neural residual echo estimator deliberately skipped, PostFilter missing, some stereo deviations; port is AI-assisted; MSRV 1.91 | **Primary AEC choice.** Pure Rust, no C++ toolchain, Android CI, BSD-3. Watch MSRV bump and parity gaps. |

### Other relevant local-first projects found

- **[anycua/kalino](https://github.com/anycua/kalino)** — Rust, Apache-2.0, 140★, v0.2.1 (2026-12-26). Desktop voice agent; `crates/voice` runs **Qwen3-ASR-0.6B int8 ONNX (987 MB of model files)**, **Silero VAD 6.3**, **Smart Turn v3.2**, and **sonora-aec3** entirely in Rust ([models.json](https://github.com/anycua/kalino/blob/main/crates/voice/models.json), [listen.rs](https://github.com/anycua/kalino/blob/main/crates/voice/src/listen.rs), [echo.rs](https://github.com/anycua/kalino/blob/main/crates/voice/src/echo.rs)). [V] Linux x86_64/arm64, Windows x64, macOS; [V] no Android listed. **Proof the architecture works in Rust**; its ASR is too heavy for 4 GB Android.
- **[AreevAI/flowcat](https://github.com/AreevAI/flowcat)** — Rust, Apache-2.0, 139★, pre-1.0. Pipecat-compatible frame runtime for self-hosted/air-gapped call agents; claims local connectors (Whisper, Kokoro/Piper/XTTS, Ollama); server/telephony oriented, not a client/Android stack. [V] README.
- **[alkove-ai/alkove](https://github.com/alkove-ai/alkove)** — Rust engine, Apache-2.0 code and weights, 126★, v0.6.4. On-device VAD/turn (`Cue`, 1.3 MB), wake-word (`Spot`, 0.55 MB + 0.34 MB/language, 11 languages), voice isolation (`Focus`, 2.3 MB), voiceprints (`Timbre`, 0.97 MB); Android SDK, WASM, Pipecat/LiveKit plugins. [V] README/model table. Good future wake-word/voice-isolation option; no STT/TTS.
- **[ArifiLabs/llama-voice.cpp](https://github.com/ArifiLabs/llama-voice.cpp)** — C++20/ggml, 20★, local full-duplex and BT echo cancellation; **non-OSI MITNC-1.0 licence** and 16 GB+ machine for duplex mode. Not usable as-is.

---

## 2. Models

### 2.1 Speech-to-text

| Model | Licence | Size / params | CPU feasibility | Streaming | Languages | Verdict |
|---|---|---|---|---|---|---|
| **Cactus Whistle** ([HF](https://huggingface.co/Cactus-Compute/whistle), [blog](https://cactuscompute.com/blog/whistle)) | Apache-2.0 | [V] `whistle.cact` 16.9 MB; full checkpoint 220 MB; engine libraries ~1.4–2.8 MB per platform | [V] C++ CPU engine with prebuilt Linux/Android arm64/armv7/Windows/macOS binaries ([Cactus-Compute/cactus](https://huggingface.co/Cactus-Compute/cactus)); [C] first token 11 ms, 6 threads used by Vikram docs | [V] Batch/whole clip: non-causal encoder, up to 30 s then windowed; word timestamps, keyword bias, 80 ms embeddings | **7 languages: en, de, fr, es, it, nl, pl — no Hindi** ([HF card](https://huggingface.co/Cactus-Compute/whistle)) | Excellent tiny English/European ASR, already wired in Vikram. **Not the Hindi answer.** |
| **Cactus Whisper** ([base](https://huggingface.co/Cactus-Compute/whisper-base), [small](https://huggingface.co/Cactus-Compute/whisper-small)) | Apache-2.0 (upstream Whisper) | [V] small int4 180 MB / int8 281 MB; base int4 76 MB / int8 99 MB; small is 244 M params, multilingual | [V] same Cactus engine family and prebuilt Android libs; per-model runtime support must be tested with Vikram's pinned `libcactus` 4.1.4 (models exist in catalogue, plugin contract currently only has Whistle/Mirage/Needle3) | Batch like Whisper; not streaming | [V] multilingual Whisper (99 languages, includes Hindi/English) per model card; language detection | **Most promising Android Hindi+English path if Cactus plugin/FFI is extended**; cheaper than ORT/Qwen3-ASR. |
| **whisper.cpp** ([repo](https://github.com/ggml-org/whisper.cpp)) | MIT | [V] tiny q5 32.2 MB, tiny q8 43.5 MB; base q5 59.7 MB, base q8 81.8 MB; small q5 190 MB, q8 264 MB; multilingual and `.en` variants ([HF listing](https://huggingface.co/ggerganov/whisper.cpp)) | [V] plain C/C++, NEON/AVX, CPU-only supported, Android example, zero runtime allocation; [E] base q5 is the realistic Hindi/English phone model; small is borderline on low-end ARM | Batch; `whisper-stream` uses sliding windows, no true streaming | Whisper multilingual (99 languages incl. Hindi + English); `.en` variants English only | **Solid conservative Android fallback**, mature MIT, no ONNX runtime. Slower than Cactus/Sherpa for streaming. |
| **Sherpa-ONNX** ([repo](https://github.com/k2-fsa/sherpa-onnx)) | Apache-2.0 | [V] streaming zipformer-en int8: encoder 71.1 MB + decoder 1.3 MB + joiner 1.0 MB ≈73.4 MB (fp32 encoder 262 MB); SenseVoice int8 239 MB; broad model zoo | [V] ONNX Runtime; official Android arm64/armv7/x86, Windows, Linux; Rust bindings exist (community `sherpa-rs`); also VAD, KWS, speaker ID, TTS, diarization | [V] Streaming Zipformer/paraformer and non-streaming models; true incremental decoding | [V] first-party model zoo is zh/en/zh-en/ja/ko/yue + European Parakeet; **no first-party Hindi streaming model found**; Whisper exported models work and third-party IndicConformer exists | Great Android/streaming runtime if you choose an English/Indic model; for Hindi check model quality beyond the zoo. |
| **wavo (existing in Vikram)** ([vendor/wavo](file:///home/himanshu/Work/vikram-cli/vendor/wavo)) | MIT | [V] Whisper small ~0.56 GB RAM, turbo 0.89 GB; Parakeet/GigaAM/Moonshine | [V] pure Rust, wgpu GPU with CPU fallback; [C] 30 s Russian with whisper-small takes 18 s on two N100 cores (0.6× real time); no Android support listed | Batch (partial captions by re-running windows) | Whisper 100 langs; Parakeet 25 European; GigaAM Russian; no Hindi-specific small model | Keep on desktop; **avoid on Android** (wgpu/CPU memory and no target claim). |

### 2.2 VAD and turn-taking

| Model | Licence | Size / params | CPU / streaming | Languages | Verdict |
|---|---|---|---|---|---|
| **Silero VAD 6.3** ([repo](https://github.com/snakers4/silero-vad)) | MIT | [V] ONNX 2,204,103 bytes; v6.3 released 2026-11-23; Kalino pins the same 2.2 MB file | [V] ONNX Runtime or pure Rust; [C] <1 ms per 30+ ms chunk on one CPU thread; 8/16 kHz; stateful 512-sample (32 ms) windows | language-agnostic | **Primary VAD.** Tiny, permissive, proven on Android. |
| **WebRTC VAD** (inside WebRTC APM / `webrtc-audio-processing`) | BSD-3 | [V] small C component; no model file | [V] 10/20/30 ms frames, modes 0–3; negligible CPU; noisy/low-SNR accuracy much worse than Silero | language-agnostic | Keep only as a cheap pre-gate or if no ONNX; do not rely on it for barge-in. |
| **TEN VAD** ([repo](https://github.com/TEN-framework/ten-vad)) | Apache-2.0 **+ conditions: no end-user/mobile hosting, no Agora-competing deployment** | 2.16 MB JIT / 2.2 MB ONNX; C/WASM/Android builds | [C] better latency and lower RTF than Silero in its own benchmark | language-agnostic | Technically attractive, **licence blocks it** for Vikram. |
| **Smart Turn v3.2** | BSD-2 | [V] 8.68 MB int8 ONNX, 32.41 MB fp32 GPU; ~8 M params, Whisper-Tiny backbone | [V] ONNX Runtime; run at pauses; up to 8 s input; [C] 10–65 ms typical | **23 languages incl. Hindi, English, Marathi, Bengali** ([README](https://github.com/pipecat-ai/smart-turn)) | **Primary EOT.** Best balance of size, licence, languages. |
| **CueLight-Nano** | Apache-2.0 | [V] 0.5 M; 1.9 MB safetensors, 1.5 MB int8 ONNX, 2.86 MB fp32 ONNX; Base 88 M/336 MB | [V] per-20 ms streaming ONNX state model; [C] 0.5 ms per 20 ms on M4 Pro; ~2.5% of one core | **English only** (Base English; docs say no other languages planned) | Good always-on English option / phone; **not Hindi**. |
| **DuplexTurn-Nano v2** | Apache-2.0 (code + weights) | [V] 21.05 MB EoU / 24.44 MB duplex int8 ONNX; ~23.9 M params; echo module 3.28 M | [V] ONNX Runtime CPU, 40 ms ticks, KV-cached; [C] 1.30–1.73 ms per tick at 4 threads | **14 languages incl. Hindi, English** (ar, de, en, es, fr, hi, id, it, ja, ko, nl, pt, tr, zh) | **Highest-upside experimental barge-in/turn model**; echo-aware, outputs WAIT/PREFILL/COMMIT/BARGE_IN/BACKCHANNEL; brand-new and self-benchmarked. |
| **RightNow duplex-v0 controller** | Apache-2.0 | 38.7 M streaming encoder (155 MB) + 89 M turn controller (356 MB) | GPU pipeline with Step-Audio R1.1 | English | Not CPU; skip. |

### 2.3 TTS

| Model | Licence | Size / params | CPU / streaming | Languages | Verdict |
|---|---|---|---|---|---|
| **Piper** ([piper1-gpl](https://github.com/OHF-Voice/piper1-gpl)) | **GPL-3.0** engine (espeak-ng embedded); voice files in [rhasspy/piper-voices](https://huggingface.co/rhasspy/piper-voices) repo MIT metadata but per-voice dataset licences | [V] medium ONNX voices ≈63.2 MB each (`en_US-lessac-medium`, `hi_IN-pratham/priyamvada/rohan-medium`); low 16 kHz ~63 MB | [V] ONNX Runtime CPU, `--output-raw` streaming; [E] widely deployed on Raspberry Pi-class CPUs, no target-device measurement here; already Vikram's TTS | ~30 languages; **Hindi voices exist but:** `pratham` & `priyamvada` model cards cite **CC BY-NC-SA 4.0**, `rohan` cites IITM dataset licence — check commercial use | **Primary TTS for continuity and speed**; GPL only if linked/embedded (Vikram currently shells out; Android embedding changes obligations). Hindi voice licence is a real issue. |
| **Kokoro-82M** ([HF](https://huggingface.co/hexgrad/Kokoro-82M), [ONNX](https://huggingface.co/onnx-community/Kokoro-82M-v1.0-ONNX)) | Apache-2.0 weights; reference G2P uses espeak-ng for Hindi | [V] 82 M, 327 MB `.pth`; ONNX fp32 325 MB, fp16 163 MB, `model_quantized` 92 MB, `model_q8f16` 86 MB | [V] CPU ONNX feasible desktop; [E] heavier than Piper on 4 GB phone, not built for streaming, sentence chunking needed; Hindi G2P uses espeak-ng `hi` | 8 languages, 54 voices; **4 Hindi voices** (`hf_alpha`, `hf_beta`, `hm_omega`, `hm_psi`), but VOICES.md grades them C and says training audio is minutes — weak | Better English quality than Piper; Apache weights; **Hindi voices are low-data and G2P pulls in espeak-ng**. Evaluate, don't assume. |
| **Kitten TTS Nano 0.8 / 0.1** ([HF](https://huggingface.co/KittenML/kitten-tts-nano-0.8-fp32)) | Apache-2.0 | [V] 15 M; 56.8 MB fp32; ONNX int8 23.8 MB for 0.1 | [C] CPU ONNX, 15–80 M family | English only | Ultra-light English fallback; not Hindi. |
| **Supertonic-3** ([HF](https://huggingface.co/Supertone/supertonic-3)) | **OpenRAIL** (not OSI) | [V] ONNX split files: text encoder 36 MB + vector estimator 257 MB + vocoder 101 MB ≈400 MB | CPU ONNX claimed; too large for 4 GB phone alongside LLM | 31 languages incl. **Hindi**, English | Interesting multilingual ONNX TTS but OpenRAIL licence and ~400 MB; not primary. |

### 2.4 Audio processing / AEC

| Option | Licence | Size | Verified capability | CPU | Target |
|---|---|---|---|---|---|
| **sonora** (`sonora-aec3`, `sonora-ns`, `sonora-agc2`) | BSD-3 | Rust crates, no model weights | [V] full WebRTC APM port: AEC3 + NS + AGC2 + HPF; Android CI; pure Rust, SIMD; `PARITY.md` documents gaps (no neural residual echo, no PostFilter, deviations) | [C] 4.2 µs per 10 ms 16 kHz frame full pipeline on M4 Max; [E] still negligible on ARM | **Primary.** Can use AEC3 alone (as Kalino does) to avoid NS attenuating user speech; needs render-reference PCM from player. |
| **tonarino/webrtc-audio-processing** | BSD-3 (bindings) / WebRTC C++ | C++ toolchain needed | [V] wrapper around WebRTC APM C++ | similar; requires cmake/C++ and per-platform builds | Fallback if sonora gap hurts; heavier build. |
| **WebRTC VAD** | BSD-3 | tiny C | [V] energy/spectral heuristic, no model | negligible | Pre-filter only. |

---

## 3. What Vikram already has (verified in tree)

This is the baseline the recommendation must fit (read from `Work/vikram-cli` on 2026-12-27):

- **Crate:** `crates/vikram-voice` (24 modules, ~17k lines). cpal 0.18 with `pipewire` feature, hound, vendored **wavo 0.9.0** (MIT; wgpu + CPU), `ureq` cloud seams. No ONNX Runtime, no AEC dependency. [`Cargo.toml`](file:///home/himanshu/Work/vikram-cli/crates/vikram-voice/Cargo.toml)
- **Capture/player:** `capture.rs` uses cpal, falls back to `parecord`/`arecord`; `player.rs` cpal or `paplay`/`aplay` with cancel; streaming raw PCM path exists (`speak_live_streaming` in `session.rs:1942`), with `TtsChunker` sentence chunks (`duplex.rs`) and `TurnFirewall` stale-turn generations (`cancel.rs`; `session.rs:1536,1549,1976,1987`).
- **VAD:** energy-only RMS gate (`vad.rs`); `BargeGate` with output-level-aware threshold (`vad.rs:40-100`), `NoiseEscapeVad` energy state machine (`vad.rs:418`). No model VAD.
- **Turn taking:** `EotPredictor` (pause + lexical cues; `eot.rs:22-48`), no learned model.
- **Echo handling:** `echo.rs` transcript-similarity guard and Whisper silence hallucination filter; no acoustic echo cancellation.
- **ASR:** `wavo` default; Cactus plugin path; `asr_engine` enum. **Config observation:** `~/.vikram/voice.json` currently has `asr_engine: "cactus"`, `cactus_enabled: true`, `asr_language: "en"`, but `asr_model` points to `whisper-small.en-Q8_0.gguf`. In source, `CactusSpeechEngine::from_config` ignores `asr_model` and resolves `whistle.cact` (`engines.rs:76-100`); `effective_asr_engine` returns Cactus (`asr.rs:264-281`). So the running local ASR is **Whistle (7 languages, no Hindi)**, not the Whisper GGUF shown in config. This is worth fixing/clarifying before Hindi work.
- **TTS:** Piper helper when voice configured, else espeak-ng; current `voice.json` uses `en_US-lessac-medium.onnx` via `~/.vikram/tools/piper/piper-wrapper`; raw streaming supported. GPL-3 Piper helper is a separate executable, not linked.
- **Duplex state:** `barge_in: false` in `voice.json`; even when enabled, current capture path is per-utterance (`record_streaming` opens a stream per take); there is no simultaneous capture-while-playback path with an AEC reference. Thus full-duplex barge-in is **not** currently wired end-to-end, despite the barge primitives existing.
- **Android:** `cpal 0.18.2` has `cfg(target_os = "android")` dependencies (Android audio backend), but wavo has no Android support claim, the Cactus integration is an external JSON-RPC plugin binary (x86_64 ELF on this machine), and there is no Android voice build. Android is net-new work.

---

## 4. Recommended stack and architecture for Vikram

### 4.1 Target dataflow

```
mic (cpal / Android AAudio)
   │  16 kHz mono + pre-roll ring (~300–500 ms)
   ▼
sonora AudioProcessing  ←──── render reference: PCM actually sent to speakers
  AEC3 (always) + optional NS/AGC2; two outputs:
    voice  = mic − predicted echo      → ASR
    judged = NS/AGC2-cleaned signal    → VAD / turn model
   ▼
Silero VAD 6.3 (32 ms stateful ONNX, or pure-Rust port)
   │ speech start/stop + 250 ms barge persistence
   ▼
Smart Turn v3.2 at pauses (8.68 MB, 23 langs)  ──► EOT COMMIT
   └─ optional CueLight-Nano (EN) or DuplexTurn-Nano (echo-aware, 14 langs)
   ▼
ASR: wavo/Cactus on desktop; Cactus Whisper int4 or whisper.cpp on Android
   ▼
Vikram loop ──► sentence stream ──► TtsChunker ──► Piper/Kokoro/ONNX TTS
                                              │
                                              └─► player + reference ring + output RMS
barge-in: judged/voice speech sustained 200–250 ms OR DuplexTurn BARGE_IN
          → cancel TTS + LLM stream, advance TurnFirewall
          → replay pre-roll ring into ASR
          → drop any result from an older generation
```

### 4.2 Reuse vs new work

| Stage | Reuse now | Add / change |
|---|---|---|
| Capture/playback | `capture.rs`/`player.rs` cpal paths, helper fallbacks, `cancel.rs`, raw streaming `speak_live_streaming` | Run capture and playback concurrently in one session; keep a fixed ring of played PCM as AEC render reference; on Android use cpal Android backend (verify latency/AAudio) instead of `parecord` |
| AEC | none | `sonora` 0.3 full pipeline on desktop; `sonora-aec3` only on low-end Android (pattern from Kalino `crates/voice/src/echo.rs`: separate “voice” signal for ASR from “judged” signal for VAD) |
| VAD | energy gate + BargeGate (`vad.rs`) | Silero 6.3 ONNX via `ort`, or rustvani `SileroVadNative` (1.24 MB embedded) if avoiding ORT; keep energy gate as no-model fallback and as pre-gate |
| Turn/EOT | `EotPredictor` (`eot.rs`), `TtsChunker` (`duplex.rs`) | Smart Turn v3.2 ONNX at pauses; optionally CueLight-Nano (English) or DuplexTurn-Nano (P2). Keep lexical/pause fallback when model absent (“degrade honestly”) |
| Barge-in | `BargeGate`, `TurnFirewall`, echo transcript guard, ring replay pattern from vox | Feed AEC-cleaned signal to barge gate; use output RMS only as fallback when AEC unavailable; replay pre-roll on cancel and re-transcribe; never cancel accepted work |
| ASR | wavo 0.9 (desktop), Cactus plugin (Whistle) | Fix the Cactus vs GGUF config ambiguity; add a **Cactus Whisper-base/small int4** path or in-process `libcactus` C ABI for Android; retain wavo/whisper.cpp on desktop. Hindi needs a multilingual model — Whistle cannot do it |
| TTS | Piper helper, espeak-ng fallback, raw PCM streaming | Desktop: Piper en_US-lessac; Hindi options need a licence decision (Piper `hi_IN-rohan` IITM vs `pratham` CC BY-NC-SA; Kokoro Apache-2 but weak Hindi data; Supertonic OpenRAIL ~400 MB). Keep external process on desktop to avoid linking GPL |
| Android | none | Pure Rust or ONNX Android build; avoid Python, wgpu/wavo, external x86_64 plugin binaries |

### 4.3 Phased plan

**P0 — desktop full-duplex correctness (1–2 weeks):**
1. Add `sonora` feature (note MSRV rises from 1.89 → 1.91; current toolchain is 1.100, CI must be updated). Wire `AudioProcessing` into the voice session with render-reference chunks from the player. Start with `sonora-aec3` only; optionally enable NS/AGC2 after measuring.
2. Add `Silero VAD` (`ort` 2.0.0-rc.*, ONNX 2.2 MB) behind a `VadBackend` trait; keep `NoiseEscapeVad`/`BargeGate` as fallback.
3. Add `SmartTurn` v3.2 ONNX at pauses (8.68 MB), 16 kHz mono, 8 s window, zero-padded front as model requires.
4. Enable `barge_in` end-to-end: keep capture open while speaking, AEC-clean it, feed VAD; on speech ≥250 ms cancel playback + LLM, advance firewall, replay pre-roll. Existing echo transcript guard stays as a second line of defence.
5. Acceptance gates on target machine: false barge-in ≤1 in 20 pauses; true barge-in ≥90% at 300 ms; EOT extra wait ≤0.9 s; idle CPU ≤3% one core; RAM ≤150 MB for voice stack; ASR unchanged on clean audio.

**P1 — Android 4 GB:**
1. Replace wavo with one of: **Cactus Whisper-base int4 (76 MB)** via in-process `libcactus.a` (needs new FFI crate/contract; prebuilt android-arm64/armv7 exist), or **whisper.cpp base q5 (59.7 MB)** (Android example).
2. Use **Silero VAD** (2.2 MB) + **Smart Turn v3.2 CPU ONNX** (8.68 MB) via `ort` with a bundled ONNX Runtime Android AAR, **or** port rustvani's pure-Rust VAD + Smart Turn to avoid ORT. Budget: models ~150 MB, runtime ~200–300 MB, leaving room for LLM.
3. TTS: decide licence first. If shipping closed-source Android, GPL Piper/espeak is a problem; evaluate `sherpa-onnx` VITS/Piper-format TTS runtime (Apache-2 code) plus a voice whose model card permits use, or Kokoro Apache-2 (92 MB quantized, weak Hindi voices), or Supertonic (huge/OpenRAIL). Do not embed `piper1-gpl` without accepting GPL-3.
4. Keep the same `VoiceSession`/turn firewall; only swap capture backend and model runtimes. Do not fork the state machine.

**P2 — experimental upgrades (only after P0/P1 measurements):**
- **DuplexTurn-Nano**: run `duplexturn_nano_v21_duplex_int8.onnx` (24.4 MB) on CPU with agent audio reference; use only as an additional BARGE_IN/backchannel signal or gating vote, not the sole interrupter. Re-run its eot-bench/AEC tests independently; its repo is days old.
- **CueLight-Nano**: English-only 1.5 MB int8; compare latency/accuracy against Smart Turn; useful if always-on 20 ms detection is needed on phone.
- **Alkove**: wake word / voice isolation for Android/Linux optional; Apache-2 code+weights.
- **Kokoro**: A/B against Piper on desktop for English quality; only after Hindi/licence decision.

### 4.4 Target budgets (estimates, to be measured)

| Resource | Desktop Linux/Windows target | Android 4 GB target |
|---|---|---|
| Always-on audio + sonora AEC3 | <1% one core | <2% one core [E] |
| Silero VAD + Smart Turn | ~2–5% one core while listening [E] | ~5–10% [E] |
| ASR model RAM/disk | wavo/Cactus 200–900 MB depending model | ≤150 MB model + ~200 MB runtime [E] |
| TTS | Piper ~63 MB model, ~100–200 MB runtime | ~63 MB model + ~100 MB runtime [E] |
| Voice stack total (excl. LLM) | ~300–900 MB | ≤~450–600 MB [E] |

---

## 5. Licence and maintenance traps

- **TEN / TEN-VAD / TEN-turn-detection:** Apache + additional terms prohibiting end-user-device hosting (incl. mobile) and competing with Agora. Hard no for a local packagable companion.
- **LiveKit turn detector model:** LiveKit Model License (plugin Apache, model not); cannot freely redistribute for non-LiveKit use. Do not vendor the model into Vikram.
- **Piper:** `piper1-gpl` is GPL-3.0 and embeds espeak-ng. Vikram currently invokes it as an external helper (workspace licence MIT/Apache). Embedding into an Android binary triggers GPL obligations; keep it a separate process or pick an Apache-2 runtime + appropriately licensed voice.
- **Piper Hindi voices:** `hi_IN-pratham` and `hi_IN-priyamvada` cards cite CC BY-NC-SA 4.0 dataset; `hi_IN-rohan` cites IITM licence. Check before commercial use. `en_US-lessac` card cites the Blizzard licence, not a blanket MIT.
- **Kokoro:** weights Apache-2.0, but Hindi G2P uses espeak-ng and its Hindi voices are grade C / minutes of training data. Good English option, doubtful Hindi.
- **Supertonic-3:** OpenRAIL (use restrictions), ~400 MB; **Kitten:** Apache-2 but English only.
- **AmphionLive / RightNow duplex-v0:** Apache-2 code/weights but effectively GPU-only (15–32 GiB or Step-Audio R1.1 + vLLM); not deployable on CPU/Android.
- **Sonora:** BSD-3, but MSRV 1.91 > Vikram's current 1.89; `PARITY.md` documents missing neural residual echo and deviations. Treat as BSD-3 code with a documented compatibility gap.
- **Cactus:** engine and Whistle/Whisper/silero models Apache-2.0; prebuilt Android libs exist. Existing Vikram plugin contract only exposes `Whistle | Mirage | Needle3`, and the plugin is a separate binary; extending to Whisper/Silero means new FFI/plugin work.
- **Vocode:** stale since Nov 2024; branch may be abandoned.
- **DuplexTurn/CueLight:** very new/low-star, author-run benchmarks, no independent reproduction; treat as experiments, pin revisions and verify locally.

---

## 6. Key source links

**Frameworks**
- https://github.com/pipecat-ai/pipecat · https://github.com/pipecat-ai/pipecat/blob/main/src/pipecat/turns/user_turn_processor.py
- https://github.com/livekit/agents · https://github.com/livekit/agents/blob/main/livekit-agents/livekit/agents/voice/agent_session.py
- https://github.com/TEN-framework/ten-framework/blob/main/LICENSE · https://github.com/TEN-framework/ten-vad/blob/main/LICENSE
- https://github.com/vocodedev/vocode-core/blob/main/vocode/streaming/streaming_conversation.py
- https://github.com/gradium-ai/gradbot/blob/main/gradbot_lib/src/multiplex.rs
- https://github.com/mrtozner/vox/blob/main/src/server/live_talk.rs · https://github.com/mrtozner/vox/blob/main/src/vad/silero.rs
- https://github.com/Allenmylath/rustvani/tree/main/src/turn · https://github.com/Allenmylath/rustvani/blob/main/src/vad/silero_native.rs
- https://github.com/AmphionTeam/AmphionLive · https://huggingface.co/AmphionLive/AmphionLive-1.0-0.6B
- https://github.com/rittim/DuplexTurn · https://github.com/rittim/DuplexTurn/blob/main/MODEL_CARD.md
- https://huggingface.co/RightNowAI/duplex-v0
- https://github.com/pipecat-ai/smart-turn · https://huggingface.co/pipecat-ai/smart-turn-v3
- https://github.com/sshah03/CueLight/tree/main/docs/models
- https://github.com/dignifiedquire/sonora · https://github.com/dignifiedquire/sonora/blob/main/PARITY.md
- https://github.com/anycua/kalino/tree/main/crates/voice · https://github.com/AreevAI/flowcat · https://github.com/alkove-ai/alkove

**Models**
- https://huggingface.co/Cactus-Compute/whistle · https://cactuscompute.com/blog/whistle · https://huggingface.co/Cactus-Compute/whisper-small · https://huggingface.co/Cactus-Compute/cactus
- https://github.com/ggml-org/whisper.cpp · https://huggingface.co/ggerganov/whisper.cpp
- https://github.com/k2-fsa/sherpa-onnx · https://huggingface.co/csukuangfj/sherpa-onnx-streaming-zipformer-en-2023-06-26
- https://github.com/snakers4/silero-vad · https://huggingface.co/istupakov/silero-vad-onnx
- https://github.com/tonarino/webrtc-audio-processing · https://github.com/TEN-framework/ten-vad
- https://github.com/OHF-Voice/piper1-gpl · https://huggingface.co/rhasspy/piper-voices
- https://huggingface.co/hexgrad/Kokoro-82M · https://huggingface.co/onnx-community/Kokoro-82M-v1.0-ONNX · https://github.com/hexgrad/misaki
- https://huggingface.co/KittenML/kitten-tts-nano-0.8-fp32 · https://huggingface.co/Supertone/supertonic-3
- https://github.com/snakers4/silero-vad/wiki/Version-history-and-Available-Models
