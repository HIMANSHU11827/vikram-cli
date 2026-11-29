# Termux / Android

> Verified against `101895d` on 2026-11-27. **Status:** Partial — the build and runtime paths below
> follow the code's `cfg` gates, but nothing in this pass was executed on an Android device or under
> Termux. Android is `target_os = "android"`, **not** `"linux"`, so every `cfg(target_os = "linux")`
> feature is absent: the companion overlay, the Linux desktop helpers, and the Linux sandbox.

Termux is a Linux userland on Android's Bionic libc. There is no Android-specific build step: the
`aarch64-linux-android` target produces the binary. Do **not** target musl — Android's loader
rejects it.

## Install prerequisites

```sh
pkg update
pkg install rust clang git
# Optional, for browser automation:
pkg install chromium
```

Rust 1.89+ is required (workspace `rust-version`). SQLite is bundled (`rusqlite/bundled`), so no
system `libsqlite3` is needed.

TLS is rustls + `ring` with Mozilla `webpki-roots` — no OpenSSL, and no platform verifier (which
would need a JVM Termux does not have).

## Build

```sh
git clone https://github.com/HIMANSHU11827/vikram-cli.git
cd vikram-cli
cargo build --release --locked -p vikram-cli
./target/release/vikram
```

Build **`-p vikram-cli`**, not the whole workspace. A bare `cargo build --release` at the repo root
builds all 23 workspace members, including the Wayland layer-shell companion overlay and the GPU
voice stack — slower on a phone and more likely to want system libraries the CLI itself does not
need. `vendor/wavo` is committed and must stay: `crates/vikram-voice` depends on it by path.

Cross-compiling on a PC with the Android NDK (`cargo build --release -p vikram-cli --target
aarch64-linux-android`) and copying the binary over is faster on low-end devices. Building on-device
works but needs patience on a phone with little RAM.

## First run

- `VIKRAM_HOME` defaults to `$HOME/.vikram` (`/data/data/com.termux/files/home/.vikram`); override
  with `export VIKRAM_HOME=/path/to/state`.
- Skills are discovered under `$VIKRAM_HOME/skills`.
- **Voice models are not in the repo** (`models/` is gitignored). The local ASR model
  (`whisper-base.en`, Q8_0, ~80 MB) downloads into `<VIKRAM_HOME>/models` on the first utterance, so
  the first `vikram voice listen` needs network once. TTS shells out to `piper` or `espeak-ng`;
  neither is in `pkg` by default, so expect the degraded voice until you install one.

## What works

- TUI, headless `chat`, all operator commands.
- Sessions, tickets, agents, hive, memory, skills, MCP client, journal.
- PTY sessions (default shell `sh`; Android exposes `/dev/ptmx`).
- File tools, shell tools, web fetch/search (network permitting).
- SQLite durable state (WAL).

## What does not work (by design)

- **Desktop automation** (`computer` module): needs X11/Wayland helpers (xdotool, scrot, grim) that
  Termux does not provide. `vikram computer status` reports it as unsupported.
- **The companion overlay**: `crates/vikram-companion-overlay` is a `cfg(target_os = "linux")`
  dependency, so it is not built on Android and `vikram companion` is absent.
- **OS-level sandbox**: `vikram-sandbox` detects Landlock on Android but ships no enforcing wrapper,
  so the mechanism degrades to pass-through and says so; the permission policy still gates
  everything.
- **No systemd**: `vikram cron` runs as a foreground/scheduled job; the service-manager integration
  reports unsupported rather than failing. `install.sh` is not useful here.
- **Browser automation** unless Chromium is installed via `pkg install chromium`.

## Notes

- `/tmp` may be limited; Termux sets `TMPDIR`, which `std::env::temp_dir()` honours.
- WAL journaling requires a same-host filesystem (fine on Termux internal storage; avoid shared or
  network mounts).
- Doctor hints use `pkg install …` on Android.
- Phone/desktop notifications are not implemented.
