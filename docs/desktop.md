# The native desktop window

`vikram desktop` opens the **same terminal interface** in a native window. There is no second UI:
a `vikram tui` child runs in a PTY, `rio-vt` turns its bytes into a grid, and `egui` draws that
grid. The TUI, web, and native surfaces share one store and one runtime.

## Build

The window is behind the `desktop` feature so headless builds do not pull the GPU/window stack:

```sh
cargo build -p vikram-cli --features desktop
```

The resulting `target/debug/vikram` (or `target/release/vikram`) still contains every other
command: `tui`, `web`, `chat`, `daemon`, and so on. One binary, one install.

A build without the feature still knows `vikram desktop` and says so instead of failing silently.

## Run

```sh
vikram desktop                 # continue the usual session
vikram desktop --fresh         # start a new session
vikram desktop --session <id>  # open a specific session
```

## How it works

```
vikram desktop
  └── PTY child: vikram tui
  └── rio-vt: parse bytes, grid, scrollback, selection, search
  └── egui: draw cells, route keys/mouse/paste back to the PTY
```

- The child runs with `TERM=xterm-256color`, `COLORTERM=truecolor`, `VIKRAM_DESKTOP=1`.
- `rio-vt` replies to the terminal queries the TUI sends (device attributes, reports), so the
  TUI is not left waiting.
- Closing the window stops the child.

## Landing screen

An untouched session opens on the landing screen, in the shape OpenCode uses: the Vikram mascot,
the VIKRAM wordmark, and a left-bar prompt with the current posture under it. The prompt is the
real input — typing keeps the screen up and shows the draft in the box; the first turn leaves it
for the transcript. The footer carries the working directory, the shortcuts, and the runtime
state.

The same screen appears in the TUI, the web terminal, and the native window, because all three
draw the same TUI.

## Session view

A session adds a details column on the right: context usage, MCP counts, token usage, and the
provider/model. The operator's messages carry the same left bar as the prompt, and the composer
keeps the posture and model on a line beneath the draft. A fresh home shows `unset` rather than
inventing a provider or model.

## Fonts

The window loads, in order:

1. a Nerd Font (`JetBrainsMonoNerdFont-Regular.ttf`) for the mono grid and icons;
2. Noto Sans Symbols and Noto Sans Symbols 2 for the status-bar glyphs (`☤`, `⏱`, `⏵`, `⌘`,
   `⧉`, `✳`, `✢`, and the like).

All are optional: without them the window falls back to egui's bundled fonts and some glyphs
render as boxes, exactly like a terminal without a Nerd Font.

## Current limits

- **Selection and copy** are not wired yet; paste follows the bracketed-paste mode.
- **IME / soft keyboard** is desktop-first; Android needs its own keyboard handling.
- **Tiling window managers** open the window as a normal tiled client. Resize or float it yourself;
  the TUI reflows.
- **Color emoji** are not loaded (egui does not render `NotoColorEmoji` bitmaps).
- **Input** is covered by unit tests (keys, SGR mouse, paste); end-to-end typing was not
  automated because synthetic input grabs the desktop launcher.
- **Android** uses the same core; the PTY and lifecycle work remains.

## Design

See `docs/plans/2026-12-03-desktop-native-app.md`.
