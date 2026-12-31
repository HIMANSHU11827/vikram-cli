# OpenUltron parity upgrade (December 2026)

Source-level comparison of `codeWithNitish01/OpenUltron`
(`~/Work/OpenUltron`) against vikram-cli, and the changes landed in response.

OpenUltron is a derivative of Stanford's OpenJarvis: a Python 3.11 backend
(~197k LOC), a 17-crate Rust PyO3 extension, a React/Tauri desktop HUD, and a
Tauri + Kotlin Android app. Its consumer strengths are voice wake/voice-ID,
Pilot computer-use, phone pairing, and a polished orb/HUD. Vikram is stronger in
the Rust kernel, DSP/duplex voice stack, scheduler, policy/approvals, and
memory graph.

## What was upgraded in vikram

### Voice (`crates/vikram-voice`)
- **Acoustic wake word** (`src/wake.rs`): energy-gated burst detector, lazy
  `whisper-tiny.en` burst decode via wavo, fuzzy phrase matcher (`vikram`,
  `vikramm`, `vikramj`, `vikrum`, `vi kram`, optional greeting; rejects
  `vikramesh`). Live companion loop uses it with transcript-wake fallback;
  echo is never a wake source. Knobs: `wake_acoustic`, `wake_model`.
- **Speaker ID** (`src/voice_id.rs`): WeSpeaker ResNet34 (tract-onnx, pinned
  SHA-256 download), Kaldi 80-band fbank, 256-d embedding, cosine threshold
  0.30 (`VIKRAM_VOICE_ID_THRESHOLD`), 0.8 s speech gate, persisted enrollment,
  fail-open only when unconfigured/missing model. Knobs: `voice_id_enabled`,
  `voice_id_threshold`, `voice_id_model`, `voice_id_enrollment`.
- **STT**: `asr_engine = faster_whisper` via persistent Python helper
  (`scripts/faster_whisper_helper.py`), alongside existing wavo and Cactus.
- **TTS**: Cartesia REST provider (`tts_provider=cartesia`, model default
  `sonic-3`) and Kokoro local helper (`tts_provider=kokoro`,
  `scripts/kokoro_helper.py`), alongside piper/espeak and existing cloud TTS.
- Readiness/status reports `wake`, `voice_id`, and new engine state honestly.

### Computer-use / Pilot (`crates/vikram-tools`)
- **AT-SPI2 element perception**: `computer.elements` returns numbered
  accessible elements (role/name/bounds), capped and truncated for the model,
  with a cached snapshot; `computer.click` accepts `element_id` so clicks can
  target named controls with a staleness check. Degrades with a clear error
  when no AT-SPI bus is present.
- **Pilot session** (`src/pilot.rs`): bounded step budget (default 20),
  repeated-action stall detection (3 repeats), verified-change finish gate,
  stop/status, bounded redacted audit ring. Tools: `computer.pilot`
  (`start`/`status`/`finish`/`stop`) and `computer.control`
  (`pause`/`resume`/`status`).
- **Safety wiring**: risky click labels require `confirm_risky=true` and show
  the label + active window in the approval preview (desktop and browser);
  password/OTP/card/banking window contexts refused for typing; `CalmClickGuard`
  wait before clicks; `TakeControlGuard` pause enforced on every mutating tool;
  redacted desktop action audit (cap 200).
- **Gateway preemption**: the gateway computer guide route accepts
  `action: "take_control" | "resume_control"` and reports `paused` +
  `preempt_reason` so UI/TUI/hotkeys can stop and resume Pilot.

### Companion / orb / HUD (`crates/vikram-companion*`, `vikram-overlay`)
- **Companion v2 is the default renderer** (`vikram companion`), with v1
  fallback when its binary is missing. Flags: `--renderer v1|v2`, `--v1`,
  `--v2` (precedence CLI > `VIKRAM_COMPANION_RENDERER` > `VIKRAM_COMPANION_V2`
  > default v2).
- Unified look aliases: v1 looks (`classic`, `jarvis`, `glayos`, `ultren`,
  `anime`, `sarah`, `adrian`, `rita`) and `--form companion` work in v2.
- `CompanionRuntime` (`crates/vikram-companion/src/runtime.rs`) persists
  identity/onboarding, bounded notifications, and skill learning, and is wired
  to kernel/reminder events and flush at shutdown.
- v2 overlay: active 33 ms / idle 100 ms pacing, skips unchanged frame
  uploads; orb renders distinct Listening and Happy moods.

### Agent loop + instant commands
- **Instant grammar** (`crates/vikram-tools/src/instant.rs`): time/date,
  volume up/down/mute/absolute, play/pause/resume/next/previous track, lock
  screen, exact `stop`/`stop listening`; strict rejection of compound,
  ambiguous, injection, and out-of-range phrases. Deterministic dispatch
  helpers return a reply or execute with explicit missing-helper errors.
- **Loop guards** (`crates/vikram-runtime/src/turn/mod.rs`): `StallGuard`
  nudges repeated identical/failed tool rounds at 3 and aborts honestly at 10
  (polling tools exempt); conservative claimed-done veto after failed
  mutations; multilingual/Hinglish completion detection and a reply-language
  directive in `PREAMBLE`.

## Verification
- `cargo test -p vikram-tools` (lib + integration)
- `cargo test -p vikram-voice`
- `cargo test -p vikram-companion -p vikram-companion-v2 -p vikram-companion-v2-overlay`
- `cargo test -p vikram-runtime --lib turn::tests`
- `cargo test -p vikram-os --test cli_e2e`
- `cargo check -p vikram-os`

## Still missing / known limits
- No Android client or phone QR/Tailscale pairing yet (vikram-link has the
  stronger token/tier/audit server but no client).
- No personal-data connectors (Gmail/Calendar/weather/RSS) and no
  teach-by-demonstration recorder.
- Speaker-ID enrollment requires the new `vikram voice enroll` CLI; it needs a
  mic and the voice-ID model download to exercise live.
- `faster_whisper` / `kokoro` Python helper packages are optional and honestly
  report missing when not installed.
- Live AT-SPI element perception and Wayland overlay runs are untested in
  headless CI; unit tests cover the logic.
