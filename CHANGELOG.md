# Changelog

All notable changes to VIKRAM are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project
adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.2.0] - 2026-11-25

### Added

- **Desktop companion, two crates.** `crates/vikram-companion` is a CPU renderer for the companion
  sphere: pure `std`, no GPU, no display, `#![forbid(unsafe_code)]`, drawing into an in-memory RGBA8
  buffer. Its 48 pixel-level tests carry the reference geometry — the five-level palette, the
  golden-spiral point counts, the 3×3 dot with its one-subpixel gap — so the picture is asserted
  against the reference cell for cell rather than eyeballed. It covers the three entrances
  (`materialize`, `crt`, `drop`) plus `none`, blink, the reaction glyphs, the bubble's pop-in and
  voice-tail wiggle, the card's slide-in, ten moods (`Neutral`, `Happy`, `Upset`, `Dizzy`,
  `Thinking`, `Sad`, `Tired`, `Sleepy`, `Shout`, `Hype`) and the blend between two of them.
- **Wayland layer-shell presence.** `crates/vikram-companion-overlay` puts the sphere on a
  transparent `wlr-layer-shell` surface at 60 fps, with 158 tests that need no compositor. Two
  modes: `cursor` follows the pointer, `docked` pins to an output corner. The sphere can be dragged
  and the pinned position persists to `$VIKRAM_HOME/companion/pin.json`; a double click re-docks it.
  The presence auto-hides after 1.5 s idle when `--auto-hide` is passed (off by default: an idle sphere stays put) and returns on the next event, bounces on a successful
  tool and dims for 120 ms on a failed or cancelled turn. The `.wl_region` input region is the
  sphere's rect alone, so a click anywhere else falls through to the window underneath.
- **Settings hub in the TUI.** `/settings` is now one list of every feature that can be turned on,
  off or changed — interface, voice, runtime and the companion — each row showing the value in force
  and writing through one shared `settings::apply_setting`, so `vikram config set` and the panel can
  never disagree. The companion row cycles `off → docked → cursor` and starts or stops the sphere from
  inside the terminal: it binds a link server on an ephemeral loopback port against the running
  runtime and spawns the overlay with the token in the child's environment only. Direct commands
  (`/voice`, `vikram companion`, `vikram config set …`) keep working as the short path to the same
  state.
- **A live feed for the companion.** `vikram link serve` streams the runtime's events over a
  WebSocket as typed `WireEvent`s, one projection per runtime event (`crates/vikram-link/src/wire.rs`).
  The runtime carries 35 event variants; the overlay follows the feed with `--connect [URL]`
  (default `ws://127.0.0.1:7717/events`).
- **Independent voice directions.** `stt_enabled` and `tts_enabled` are separate switches, persisted
  with `vikram voice config set stt_enabled|tts_enabled on|off`, so one direction can be muted
  without disarming the other.
- **Media control.** `media.play`, `media.stop` and `media.status` drive a local player from a
  search query or an http(s) link — a query is resolved with `yt-dlp` and played with `mpv`, the
  player runs in its own process group. All three are policy-gated (`ActionKind::Execute`,
  `crates/vikram-runtime/src/tools/core.rs`).
- **Compose before refusing.** The turn prompt now tells the model to compose the tools it already
  has before refusing a task (`crates/vikram-runtime/src/turn.rs`).
- **Model routing and a judge.** A turn resolves its model per agent and session (`routed_model`,
  `crates/vikram-runtime/src/turn.rs`); `cross_check` asks a judge drawn from the model in force to
  score the two answers, and degrades to "no verdict" rather than inventing one when the judge
  fails or times out.
- **Workers resume as turns.** A worker that hit its turn budget is kept, and on boot the runtime
  re-launches the partial workers it left mid-turn as running turns instead of leaving them as
  idle rows (`resume_partial_turn`, `crates/vikram-runtime/src/orchestrator.rs`).
- **Documentation for the companion.** `docs/design/companion.md` is the implementation map — what
  each crate does, what it refuses to do, and what the design language describes but the code does
  not yet do. `docs/design/ui-language.md` is the normative palette, dither, motion and component
  language behind it.

### Fixed

- The companion no longer prints its link token. Every URL that reaches stderr or the on-screen face
  goes through `redact_url` (`crates/vikram-companion-overlay/src/bridge.rs`), which keeps the route
  and drops the query, so `?token=vlink_…` never appears in a log.
- An answer no longer costs the whole answer per frame: the streaming buffer keeps a 2,000-character
  tail and the bubble window walks back from the end, so a million-character reply renders the
  visible window only. The typing head is a byte offset rather than a recount, and nothing is
  computed while the presence is hidden.
- The companion's numeric flags are bounded: `--size` refuses anything past 4096 px, `--unit` is
  `64..=2000` with the LED pitch clamped to 4–256 px, and `--exit-after-secs` returns an error
  instead of panicking on an overflow.
- A closed or refused feed stops claiming to be live: the face clears its link state and the bubble
  with it, and the note is printed once rather than on every reconnect. The reconnect backoff only
  resets after a session that lasted 30 s, so an accepting-then-closing server no longer logs
  forever.
- Pointer tracking retries with backoff instead of disabling itself for the process lifetime after
  25 failed queries, and layer-surface margins are only sent to the compositor when the position
  actually moves.

### Changed

- **The companion reads the runtime bus directly.** `vikram companion` and `vikram companion --with-tui`
  hand the overlay a channel subscribed to this process's own `RuntimeEvent` stream
  (`Source::Channel`), so the default path mints no token, opens no port and starts no link server.
  The terminal keeps the main thread under `--with-tui` because it owns screen setup and restore;
  one runtime serves both surfaces, so a turn in either shows in the other. `--connect` still follows
  a `vikram link serve` stream (`Source::Link`) and is refused together with `--with-tui`.
- The file-integrity watch is now driven by `evolution.integrity_watch`, a list of absolute paths
  whose SHA-256 the MAPEK loop re-hashes every pass; a changed hash, or a path that became or
  stopped being readable, is reported once per crossing, and an unreadable path is reported as
  unreadable rather than clean (`crates/vikram-runtime/src/runtime.rs`).

## [0.1.0]

- Initial pre-release tree.
