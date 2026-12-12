# The companion on the desktop

**Implemented** — the overlay renders, toggles, drags, pins and follows a live event feed today; what this doc must not claim is a presence session, liveness-aware behaviour inside the sphere, or proactive turns, none of which exist.
> Verified against `101895d` on 2026-11-27.

Two crates make the desktop presence: `crates/vikram-companion` draws the sphere into an in-memory
RGBA8 buffer (pure `std`, no GPU, no display, no `unsafe`), and `crates/vikram-companion-overlay`
puts that buffer on a transparent `wlr-layer-shell` surface at 60 fps and follows the runtime's
event feed. The implementation map is [`docs/design/companion.md`](design/companion.md); the
palette, dither and motion rules are [`docs/design/ui-language.md`](design/ui-language.md).

## What exists

| Piece | File |
|---|---|
| Sphere, reticle, moods, bubble, card, font, bloom | `crates/vikram-companion/src/` (`lib.rs`, `sphere.rs`, `cursor.rs`, `mood.rs`, `bubble.rs`, `card.rs`, `font.rs`, `bloom.rs`) |
| Layer surface, event loop, buffer upload | `crates/vikram-companion-overlay/src/surface.rs`, `buffer.rs` |
| Cursor/docked placement and the spring | `layout.rs`, `mode.rs`, `spring.rs` |
| Hyprland pointer source | `hypr.rs` |
| Link stream → mood and text | `bridge.rs`, `stream.rs`, `panel.rs` |
| Drag, pin, presence clock, single instance | `drag.rs`, `pin.rs`, `presence.rs`, `instance.rs` |
| Flags | `args.rs` (overlay), `crates/vikram-cli/src/companion.rs` (`vikram companion`) |
| TUI `/settings` row and process owner | `crates/vikram-cli/src/settings.rs` |
| TUI toggle | `Ctrl+J` (`crates/vikram-tui/src/input.rs:156`) |

## Requirements

A Wayland session on a compositor that implements `zwlr_layer_shell_v1` — wlroots compositors and
Hyprland both do. There is no X11 path and no fallback: without the global the overlay exits with an
error naming what is missing.

## Running it

`vikram companion` is the entry point: it runs the same surface **in-process** — no second binary to
find — and feeds it from that process's own runtime bus, projected event by event. Nothing else has
to be running: no link server, no port, no token, no URL. Add `--with-tui` and the terminal interface
runs beside the overlay on **one** shared runtime, so a turn started in either surface shows in the
other.

```
vikram companion [--mode docked|cursor] [--entrance materialize|crt|drop|none]
                 [--connect <ws-url>] [--reset-pin] [--with-tui] [--toggle]
                 [--unit N] [--size PX] [--exit-after-secs N]
```

| Flag | What it does |
|---|---|
| *(none)* | `docked` mode with the `materialize` entrance, fed from this process's own runtime bus. |
| `--mode docked\|cursor` | `docked` sits the sphere in a corner; `cursor` floats it beside the pointer on a spring. Set at launch. |
| `--entrance materialize\|crt\|drop\|none` | The entrance played on the first frame and on every wake. `none` is the static start. |
| `--connect <url>` | Follow an existing `vikram link serve` instead of this process's own bus. Refused together with `--with-tui`: the terminal would be on a different runtime than the sphere. |
| `--with-tui` | Run the terminal interface beside the overlay on one runtime and one event bus, so a turn in either surface shows in the other. |
| `--reset-pin` | Ignore and delete the saved pin, docking bottom-right. |
| `--toggle` | Show the companion, or take the one on screen away, and exit — for an external keybind. The TUI does not use it: `Ctrl+J` calls `settings::set_companion` in-process (`crates/vikram-cli/src/terminal.rs:173-188`). |
| `--unit N` | Renderer unit, which sets the sphere radius (default 340). |
| `--size PX` | Side of the square window, overriding the renderer's own sizing. |
| `--exit-after-secs N` | Stop after N seconds — a smoke run that proves the surface came up. |

The overlay **binary** (`vikram-companion-overlay`) is still runnable on its own, which is how you
work on the surface in isolation. The same command is built into `vikram` behind the hidden
`companion-overlay` subcommand, so a single-binary install needs no sibling file; when a
`vikram-companion-overlay` sits next to `vikram`, that one is used instead. The sphere is the part
kept on screen: the bubble/card panel may extend past the top or left edge and be clipped there, so
dragging the sphere to the far edge no longer stops it short. Its flags differ in two
places: it defaults to **`cursor`** mode,
and it alone accepts `--auto-hide`. `vikram companion` hard-codes `auto_hide: false`
(`crates/vikram-cli/src/companion.rs:482`), so the auto-hide described below is reachable only from
the standalone binary or from a host that passes it.

## Turning it on without a shell

`/settings` in the TUI is the hub. Its `companion` row cycles **off → docked → cursor → off**
(`crates/vikram-runtime/src/config.rs:192`) and does the whole job: it mints a link token, binds a
`vikram link serve` on an ephemeral loopback port against the runtime the terminal is already on,
and spawns the overlay (`vikram companion-overlay --mode <mode> --connect
ws://127.0.0.1:<port>/events`, or a sibling binary when present) with the token in the child's
environment only — never in the command line, never printed
(`crates/vikram-cli/src/settings.rs:782-860`). Turning it back to `off` stops that child and its
server. The choice is saved as `companion` in `config.json`, so the next `vikram` brings it back on
its own; a launch that cannot start it says why in one line and leaves the setting `off`.

The same state is reachable from the CLI, which is what scripts should use:

```sh
vikram config set companion docked     # or cursor, or off
```

`vikram companion` (with or without `--with-tui`) remains the direct path when you want the overlay
as the foreground process rather than a child of the TUI.

## Proximity menu and typing

`vikram companion` is not only a display. Its ears and voice use the local stack; provision it once
with `vikram voice setup` (Cactus when installed, otherwise Whisper, plus Piper). Bring the pointer near the sphere and a small card
appears above it with two rows:

- **Type a message** — opens the composer as a speech bubble above the sphere. Type, `Enter` sends
  the line to the presence session, `Esc` closes it and gives the keyboard back to your app.
- **Look at screen** — captures the current screen once with `grim` and sends it with "tell me what
  you see". Nothing is written to disk, and the row only appears when `grim` is on `PATH`.
- **Stop turn** — cancels the turn currently running in that session.

While the runtime is blocked on an approval, the card becomes **Allow** / **Deny** / **Stop turn**
with the verb in its title (`allow fs.write?`). Answering from the sphere is the same decision the
TUI would send, and the card disappears when the runtime reports it resolved — whichever surface
answered it. Approvals queue oldest first, and the bubble shows that oldest one whole: the verb,
the resource it would touch, and the runtime's reason, in place of the running caption until it is
answered.

A click on the bubble is the way into the full interface. It asks Hyprland for the window running
the terminal this overlay was started from and focuses the nearest ancestor (the terminal, not the
shell inside the overlay) so the same session continues there. With no terminal window to focus it
opens the web interface when the host passed `--web-url` (see `vikram companion --help`), and only
then spawns a new terminal.

The menu hides again 1.5 s after the pointer leaves, and the sphere stays click-through everywhere
except the sphere and the menu rows. On compositors without a global pointer query (anything other
than Hyprland today), a single click on the sphere opens the same menu.

This control path exists only where the runtime lives in the same process: `vikram companion` and
`vikram companion --with-tui`. A `--connect` run and the standalone `vikram-companion-overlay`
binary follow somebody else's feed, so they are read-only and show no menu.

## What works end to end

- **Two modes.** `cursor` follows the pointer through Hyprland IPC on a critically damped spring;
  `docked` sits in a corner. If the pointer cannot be read, cursor mode falls back to docked and says
  why on stderr.
- **A pin that persists.** Drag the sphere to reposition it; the centre is written to
  `$VIKRAM_HOME/companion/pin.json` and restored next launch. Double-click re-docks it.
- **One sphere per home.** A pid record at `$VIKRAM_HOME/companion/pid` (checked against
  `/proc/<pid>` and the process command line) stops a second overlay from drawing a second sphere
  (`instance.rs`).
- **Auto-hide (opt-in, standalone binary).** With `--auto-hide`, 1.5 s with nothing happening fades
  the presence out; the next event brings it back. The surface stays mapped and transparent, so
  nothing flickers.
- **Reactions.** A successful tool bounces the sphere; a failed or cancelled turn dims the panel for
  120 ms. Moods change the sphere's motion, level and heart as events stream in — they never change
  the palette.
- **Click-through except the interactive parts.** The `.wl_region` input region is the sphere's
  grab disc (its radius plus a 6 px margin, the top 12 px clipped so the bubble tail stays
  click-through) plus, while they are drawn, the menu rows, the bubble and the card's close cross.
  Every other pixel of the panel falls through, so the card never blocks the window beneath it.

## What is partial, and where it stops

- **Keyboard is the composer only.** The overlay takes typed text while the composer is open;
  there is no global shortcut, and Esc closes the composer rather than unwinding a turn (Stop turn
  does that). Clicks act on the sphere, the menu rows, the bubble and the card's close cross.
- **Scripts beyond the face's ranges draw blank.** The bubble's bitmap face covers printable
  ASCII, Latin-1 Supplement, Latin Extended-A, Greek, Cyrillic and Hebrew. CJK, Devanagari, emoji
  and other scripts render as spaces rather than tofu; a glyph table for them would be far larger
  than the panel's budget.
- **Audio needs `vikram companion`.** The voice envelopes are fed by that command, which owns the
  microphone and speaker, so the equalizer moves and the menu can offer Stop turn & speech. A
  `--connect` run and the standalone `vikram-companion-overlay` binary take no audio and draw a
  flat equalizer.
- **No liveness coupling.** The sphere does not know whether the daemon is awake, dozing or asleep.
  The overlay has its own idle clock (`presence.rs`), which is a rendering timer, not the daemon's
  presence state.
- **No proactive turns.** Nothing makes the sphere speak unasked; it only animates events the
  runtime emits.

## Design intent (not behaviour)

- The sphere is a presence, not an assistant surface: no text entry, no buttons, no menu.
- Moods stand in for the act that would have produced them, because the renderer has no locomotion
  and no pointer.
- The panel hangs off the sphere's bottom-right corner so docked mode puts the sphere exactly where
  it always was.

## Verifying it

```sh
cargo test -p vikram-companion           # 48 tests, no display needed — verified passing
cargo test -p vikram-companion-overlay   # 164 tests, mostly pure — verified passing
cargo run -p vikram-companion-overlay -- --mode docked --exit-after-secs 3
```

The tests do not need a compositor: placement, the spring, the event projection, the streaming
clock, the panel composition and the buffer packing are pure functions. `surface.rs` has no unit
tests; the surface itself is exercised by running the binary, which is why `--exit-after-secs`
exists.
