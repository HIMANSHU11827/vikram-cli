# Voice Companion Architecture & Upgrade (2026-12)

Status: implemented incremental upgrades over the existing `crates/vikram-voice` +
`vikram-os` companion loop. Research comparison is in
[`RESEARCH_2026-12.md`](RESEARCH_2026-12.md); measured component timings are in
[`BENCHMARK_2026-12.md`](BENCHMARK_2026-12.md). Device latency/RAM benchmarks have **not**
been run on the i3/Android targets yet; only unit/integration tests and live desktop checks
are claimed below.

## Existing pipeline (audited)

`crates/vikram-voice` already provides cpal capture/playback, adaptive `NoiseEscapeVad`,
`DuplexController`/`BargeGate`, `EotPredictor`, echo/hallucination guards, resident Piper
TTS, streaming raw TTS (`speak_live_streaming`), `TtsChunker`, `TurnFirewall`, local
Cactus/wavo ASR and cloud/WebSpeech fallbacks, plus `realtime_session` scaffolding (not a
real transport). The companion loop (`crates/vikram-os/src/commands.rs`) ran
take-by-take: listen (`listen_tapped`) → dispatch LLM → sequential `speak_companion_chunk`.

Audit gaps addressed here:
- No mic monitoring during playback (barge-in impossible; `config.barge_in` unused).
- No live partial transcripts; `listen_live_tapped` existed but was unused.
- EOT was dead: the loop forced `max_hold_silence_ms`, so incomplete/"um" pauses always
  endpointed immediately.
- Companion sessions were treated as coding tasks: long conversational prompts classified
  `Complex` and the StopChain vetoed completion until `plan.update` ran (repeating greeting
  / "intent" loop). Already-poisoned session transcripts also re-sent persisted desktop
  screenshots to NVIDIA NIM, causing HTTP 503 content-safety failures.
- Default companion voice was not the JARVIS Piper model; no auto-download.

## Implemented in this pass

1. **Full-duplex barge-in monitor** — `crates/vikram-voice/src/barge_monitor.rs`
   (`BargeMonitor`, `BargeMonitorState`): opens the configured/default cpal input while TTS
   plays, computes 25 ms mono RMS, feeds `DuplexController::on_mic_rms_with_output` with
   playback output level, and cancels the active TTS token on sustained speech above the
   echo floor. Wired per spoken chunk in `speak_companion_chunk` (non-blocking start/stop);
   companion defaults enable `barge_in=true`.
2. **Turn interruption** — `RunOptions.cancel: Option<CancellationToken>`; the voice
   dispatch cancels the active LLM turn via `Op::Interrupt` on barge, clears pending TTS
   chunks, stops speaking further deltas, emits a voice `interrupted` state, and returns to
   listening within ~400 ms.
3. **Live partial transcripts** — `listen_companion_segment` uses
   `session.listen_live_tapped`, publishing
   `{kind:"voice", type:"partial", text}` ephemeral events; overlay bridge forwards them
   to the listening bubble / notch.
4. **Semantic EOT hold + continuation merging** — per-take EOT now evaluates at the
   normal silence threshold instead of forced max-hold. Trailing conjunctions, commas,
   ellipses, `um/uh/hmm/wait/actually/let me think/you know/...` hold; the next captured
   segment appends to the same pending utterance and merges before dispatch. Max-hold still
   bounds waiting when the user stops.
5. **Companion conversation intent exemption** — new `LoopHook::is_conversational`
   implemented by `CompanionContextHook` (`session_id == "companion"`); `classify_intent_for`
   removes coding plan/goal gates for complex/durable companion conversation turns, so
   greetings and normal long spoken requests stop naturally.
6. **Default JARVIS Piper voice** — `crates/vikram-voice/src/piper_default.rs` downloads
   `vishalrao8/piper-jarvis-high` (`en_GB-jarvis-high.onnx` + `.onnx.json`, MIT) into
   `<vikram home>/models/piper/` on first companion voice start (and `voice listen`), then
   sets `voice.json.tts_voice` to it. Verified on this machine: 60.6 MB download and Piper
   synthesis succeeded (`piper status 0`). Companion startup also retries transient
   provider failures with backoff (2/4/8/16/30 s).
7. **Screenshot persistence root cause** — `vikram-loop` now strips `ChatMessage.images`
   from loaded/persisted/at-rest transcripts and keeps them only for the active turn
   (`transcript_without_images`), recovering the polluted `companion` session and
   preventing NIM 503 image-safety failures on later turns.
8. **Barge pre-roll + prefixed listening** — `BargeMonitor` keeps a bounded ~1.2 s in-memory
   microphone ring and snapshots it at barge trigger; `take_pre_roll()` resamples it to the
   session rate, and `VoiceSession::listen_live_tapped_with_prefix(prefix, ...)` prepends it
   to the next capture/partial captions/final transcription. The companion carries the
   interrupted audio from the speaking turn into the next listen instead of dropping the
   first words.
9. **Voice readiness in gateway status** — `GET /v2/voice/status` now merges a snapshot from
   `VoiceConfig` + `vikram_voice::probe` (`enabled`, `ready`, `stt_enabled`, `tts_enabled`,
   `wake_enabled`, `wake_word`, `barge_in`, `tts_provider`, `tts_voice`) with live
   `muted`/`live` flags.
10. **Adaptive turn-taking eagerness** — `VoiceConfig.eot_eagerness` (`patient`, `balanced`
    default, `responsive`) selects `EotEagerness` thresholds: patient waits ~1.05 s normal /
    2.2 s max hold, balanced 650 ms / 1.4 s, responsive 380 ms / 0.9 s. Wired into the
    companion EOT predictor and validated in config.
11. **Turn-level barge monitor (audible playback only)** — the companion runs one AEC barge
    monitor from prompt generation through playback. Barge-in is deliberately restricted to
    audible assistant output (`output_rms >= 0.01` in `DuplexPhase::Speaking`) with a stricter
    companion gate (`0.02` RMS, 350 ms sustain, echo-aware margin), cancelling the TTS token
    and the LLM turn via `Op::Interrupt` while preserving pre-roll. Thinking-phase and
    synthesis-gap interruptions are suppressed because ambient noise/trailing user speech
    was cancelling turns before any audio played; this can be revisited once the local
    echo/VAD model path is validated on real hardware.
12. **Desktop Hermes voice wiring** — `/api/config` and `/api/audio/voice-live/status` now
    derive STT/voice readiness from gateway `/v2/voice/status` instead of hardcoded
    `stt.enabled=false` / `{ok:false}`; `/api/audio/voice-config` returns an honest relay-mode
    config with real TTS availability. Full gateway audio relay/WebSocket PCM endpoints are
    still not implemented.
13. **Secondary overlay v2 events** — `vikram-companion-v2-overlay` state now consumes
    `voice` state/partial/final/level and `live` events, updating mood and transcript text.
14. **Benchmark harness** — `crates/vikram-voice/examples/voice_bench.rs` measures the
    deterministic hot-path primitives; results and machine context are in
    `BENCHMARK_2026-12.md`.
15. **Real acoustic echo cancellation (sonora AEC3)** — added `sonora 0.3.0` (BSD-3-Clause).
    `AecProcessor` processes 10 ms mono frames with EAC3 (optional NS/AGC flags), and
    `CpalPlayer` publishes played mono render frames into a bounded `RenderReference`.
    The companion attaches the sink to its `VoiceSession`; the turn-level
    `BargeMonitor::start_with_aec` drains the render reference, runs microphone frames
    through AEC3 before BargeGate RMS and pre-roll storage, and falls back to raw levels if
    AEC cannot start. Tests synthesize echo and verify >50% echo RMS reduction with user
    speech retained, plus barge gate suppression of echo-only audio.
16. **Lookahead streaming TTS** — companion dispatch now owns a streaming speaker worker
    feeding `VoiceSession::speak_live_streaming` from a channel. Sentence chunks from
    `ReplyStream`/`SpeechSplitter` are sent as they arrive; synthesis of sentence N+1 runs
    ahead of playback of sentence N (bounded lookahead inside the session), with cancel on
    barge/mute, AskUser pause/restart, level publishing, and session recovery on all paths.
17. **Gateway + desktop audio relay** — gateway-v2 serves `POST /v2/audio/speak`
    (local Piper synthesis, returns a WAV data URL), `POST /v2/audio/transcribe` (base64
    WAV via hound; WebM/Opus via local ffmpeg when installed, mono 16k s16le), and
    `POST /v2/audio/stt-lease|tts-lease`. Desktop Hermes `/api/config`,
    `/api/audio/voice-live/status`, `/api/audio/voice-config` mirror gateway voice
    readiness instead of static stubs; its proxy forwards `/api/audio/speak` and
    `/api/audio/transcribe` to the gateway endpoints.
18. **Desktop WebSocket PCM relay** — Hermes accepts WebSocket upgrades for
    `/api/audio/speak-stream` (text deltas → sentence splits → Piper → `start` frame,
    raw s16le mono binary PCM, `end`/`fallback` frames) and `/api/audio/transcribe-stream`
    (sample-rate frame → binary s16le PCM → throttled partial transcript frames →
    `eos` → local recognizer final/error frame). Added pure helper tests for sentence
    splitting, resampling and WAV mono decode.
19. **Voice CLI settings & models** — `vikram voice config list|get|set` manages `voice.json`
    keys (including `eot_eagerness`, `barge_in`, `wake_enabled`, ASR/TTS engine/model,
    language) with JSON parsing, validation, and persistence. `vikram voice model pull|list`
    downloads/lists wavo hub ASR models; `whisper-base` was pulled and verified in the local
    cache (81 MB, 99 languages), selectable with `asr_engine wavo`, `cactus_enabled off`,
    `asr_model whisper-base`, `asr_language hi`. Companion default Piper installation now
    leaves an existing custom voice untouched and skips forcing an English JARVIS voice when
    `tts_language` is non-English, so a Hindi Piper voice can be selected with `tts_voice`.
20. **Desktop voice-live honesty** — Hermes `POST /api/audio/voice-live/session` now returns
    an explicit `{ok:false, detail:...}` (and `/release` returns ok) so the desktop UI falls
    back to the working chained local path instead of proxying to a missing route.
21. **Interruptible greetings/announcements** — startup greeting replies and queued
    reminders/announcements now speak through `speak_companion_notice_watched`, which runs
    the same AEC barge monitor as a turn, cancels playback on user speech, and forwards
    pre-roll audio to the next listen. Previously these spoke with the mic closed.
22. **Handoff pre-roll** — even without a barge, the AEC-cleaned monitor pre-roll tail is
    checked for sustained voiced energy (`preroll_tail_has_speech`) and forwarded as prefix
    to the next listen, so speech starting just as TTS/greeting/announcement ends is not
    lost in the capture reopen handoff.
23. **Per-turn event isolation** — fixed-session turns (startup greeting / typed ask-bar /
    voice) can overlap in the coordinator queue. Both `run_app_prompt_into` and companion
    voice dispatch now ignore bus events on that session until the exact own `UserPrompt`
    event appears, so a queued voice turn no longer treats a startup-greeting turn's
    TextDeltas as its own reply (which had started premature TTS/barge and cancelled the
    real turn with 0 tokens).
24. **Barge only on audible playback + capture retry** — barge-in is restricted to
    `Speaking` with `output_rms >= 0.01` (thinking/synthesis gaps never cancel turns), and a
    stricter echo-aware gate (`0.02`, 350 ms sustain) is used. Dead/frozen input-stream
    errors now log throttled and retry with a fresh stream every 700 ms instead of exiting
    the voice loop, so startup greetings/listening survive transient device wake-up faults.
25. **Companion startup history cleanup + memory greeting filter** — `sanitize_companion_transcript`
    removes stored `[Companion startup ...]` prompt/greeting pairs, strips salutations/emote
    tags from older assistant replies, and drops pure greeting replies on load and after
    each turn. In memory, `is_greeting_memory_line` / `strip_greeting_memory_lines` keep
    assistant greeting chatter out of `format_memory_prefix`, SessionResume facts, and future
    dreamer consolidation (`MEMORY.md` / session notes), closing the remaining source of
    "Good morning, sir. …" repetition.

## Tests / verification

- `cargo test -p vikram-voice`: 349 pass (AEC, barge pre-roll, prefixed listening, EOT eagerness/continuation, JARVIS Piper default).
- `cargo test -p vikram-loop --lib`: 148 pass, including screenshot persistence and
  conversational intent tests.
- `cargo test -p vikram-os --lib`: 156 pass (including streaming speaker tests).
- `node --test crates/vikram-overlay/ui/vikram-bridge.test.mjs`: 12 pass (partial/live voice
  forwarding, error humanizing, Agent Home filtering, draw/plan/reminder mapping).
- `cargo test -p vikram-desktop --bin vikram-desktop audio_relay_tests`: 3 pass (streamed
  sentence splitting, WAV decode/mono mix, resampling); desktop `cargo check` clean.
- `cargo test -p vikram-os --bin vikram voice_subcommands_parse`: pass (voice config CLI).
- Live desktop checks: floating Roamies settings panel opens/closes without killing the
  overlay; auto-downloaded JARVIS voice synthesizes; startup greeting renders once
  ("Good evening, sir. I am online and standing by. How may I be of service?") with no
  stop vetoes after fixing image persistence + intent gate.

## Known limitations / next steps

- Microphone capture still uses per-turn device open/close in the VoiceSession capture
  path (monitor covers greetings/announcements/thinking/playback, and handoff pre-roll now
  preserves speech across the transition). One unified persistent device stream shared
  between listen capture and the barge monitor remains the next architectural step.
- AEC3/NS/AGC are applied on the full-duplex barge monitor path (speaker rendering + mic
  monitor/pre-roll). Outside that path there is only the post-hoc transcript echo guard.
- Desktop HTTP + WebSocket chained voice relay (including partial transcribe frames and
  ffmpeg non-WAV decoding) is wired; `voice-live/session` deliberately returns an explicit
  unsupported response so the UI uses chained mode. A real GPT-Live/WebRTC cloud session and
  actual browser/Tauri end-to-end execution of the desktop voice flow remain
  unimplemented/unverified.
- Hindi ASR is available via wavo's multilingual `whisper-base` (downloaded/verified);
  Cactus Whistle remains English-focused. Hindi TTS requires installing a Hindi Piper voice
  (or explicitly opting into an espeak-ng fallback) and setting `tts_voice`/`tts_language`,
  because no permissively licensed Hindi Piper voice is bundled. Piper engine is GPL-3;
  JARVIS voice repo is MIT.
- Component microbenchmarks on the local i3-1315U CPU are in `BENCHMARK_2026-12.md`;
  end-to-end microphone/ASR/TTS/barge latency, Android ARM64, and Windows targets remain
  unmeasured. Smart Turn/Silero VAD and continuous-capture upgrades are still future work.

## Reproduce

```bash
cargo test -p vikram-voice
cargo test -p vikram-loop --lib
cargo test -p vikram-os --lib
node --test crates/vikram-overlay/ui/vikram-bridge.test.mjs
cargo build -p vikram-os -p vikram-overlay
./target/debug/vikram voice status    # shows voice config/model readiness
./target/debug/vikram companion        # downloads JARVIS Piper voice on first run if missing
```
