# Native desktop app — design and plan

Status: superseded. The eframe/rio-vt window was removed; the real surfaces are the
terminal (`vikram`), the browser (`vikram web`), and the companion overlay
(`vikram companion`). This document is kept as history.

## Goal

Ship Vikram as one binary (`vikram`) that can run as:

- the existing TUI (`vikram`, `vikram tui`),
- the existing web terminal (`vikram web`),
- a native desktop window (`vikram desktop`),
- the existing headless/daemon commands.

All three surfaces render the same UI — the TUI — and share the same store, sessions,
runtime, providers, tools, and accounts.

## Decisions

- **One binary.** `vikram desktop` is a subcommand, not a second executable or sidecar.
  This matches the existing `vikram companion` model.
- **Engine: `rio-vt` 0.5**, `default-features = false`. We keep our own PTY layer
  (`portable-pty`). `rio-vt` supplies the VT state machine, grid, scrollback, selection,
  search, and damage tracking; it draws nothing.
- **Launch model: PTY child.** `vikram desktop` spawns `vikram tui` in a PTY, exactly as
  `vikram web` does. The TUI stays the single UI; no second layout to maintain.
- **Renderer, first pass: `egui`/`eframe`.** It gets a working window fastest and handles
  fonts and input. The engine sits behind a small adapter so the renderer can be replaced
  with a custom `winit` + `wgpu` front end without touching the PTY or engine.
- **Feature gate.** The desktop window is behind a `desktop` cargo feature so headless
  builds (`vikram web`, daemons, CI) do not pull GPU/window dependencies.
  `cargo build --no-default-features` stays lean; the shipped desktop build enables it.
- **Android** uses the same core. `rio-vt` compiles for `aarch64-linux-android`
  (upstream PR #1996). PTY, soft keyboard, and lifecycle are the remaining work; a thin
  client over `vikram-link` is the fallback.

## Architecture

```
                    ┌──────────────────────────────────┐
                    │  vikram-tui (ratatui + crossterm)│
                    └────────────────┬─────────────────┘
                                     │ ANSI bytes / input bytes
                    ┌────────────────▼─────────────────┐
                    │  PTY (portable-pty)              │
                    └────────────────┬─────────────────┘
                                     │
        ┌────────────────────────────┼────────────────────────────┐
        │                            │                            │
   ┌────▼─────┐              ┌───────▼───────┐            ┌───────▼────────┐
   │   TUI    │              │     Web       │            │    Desktop     │
   │ terminal │              │   xterm.js    │            │ rio-vt + egui  │
   └──────────┘              └───────────────┘            └────────────────┘
```

## Crate layout

`crates/vikram-desktop` (library; no binary of its own):

| Module | Responsibility |
| --- | --- |
| `term.rs` | `rio-vt` terminal: feed bytes, resize, cursor, snapshot cells and styles |
| `input.rs` | Encode keys, mouse, paste into terminal input bytes |
| `pty.rs` | Spawn/read/write/resize the PTY child |
| `session.rs` | PTY + terminal together; pump output, send input |
| `window.rs` | Native window and renderer (milestone 2, `desktop` feature) |

`vikram-cli` gains a `Desktop` subcommand that builds the `CommandBuilder` (same env and
`VIKRAM_HOME` handling as `vikram web`) and calls the desktop crate.

## Milestones

- [x] **M1 — headless core.** `term`, `input`, `pty`, `session`; unit tests for ANSI
      parsing, resize, cursor, and input encoding. No window.
- [x] **M2 — native window.** `egui`/`eframe` window rendering the live TUI, keyboard,
      mouse, scrollback, resize, font fallback. Verified on Wayland: the window shows the
      session tabs, transcript, composer, and status bar with the same glyphs as the web.
- [x] **M3 — one binary.** `vikram desktop` subcommand behind the `desktop` feature. The
      feature-enabled binary contains TUI, web, chat, daemon, and desktop.
- [ ] **M4 — native shell.** Title, icon, single instance, tray, fullscreen, window state.
- [ ] **M5 — packaging.** Linux `.deb` + AppImage; macOS `.app` + dmg; launcher entry.
- [ ] **M6 — Android.** PTY + window glue; same core.
- [ ] **M7 — selection and clipboard.** Mouse selection, copy, and the usual shortcuts.
- [ ] **M8 — IME and soft keyboard.** Text input beyond key events.

## Testing

- `cargo test -p vikram-desktop` — parser, resize, cursor, input encoding.
- `cargo test --workspace` must stay green (core only; no window deps).
- Honest limits: a PTY test spawns a real process and is Unix-only.

## Risks

- **`rio-vt` is young.** Pin `0.5.32`; keep the engine behind `term.rs`.
- **Renderer cost.** `egui` is the fast path; custom `wgpu` is the long-term option.
- **Android PTY** is the hard part, not the engine.
- **Feature-gated desktop** keeps headless builds and CI light.

## Non-goals

- A second GUI with its own screens. The TUI remains the only UI.
- Live session mirroring between surfaces. Each surface runs its own TUI process and
  shares the store, as `vikram web` already does.
