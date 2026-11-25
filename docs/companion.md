# The companion on the desktop

Two crates make the desktop presence: `crates/vikram-companion` draws the sphere into an in-memory
RGBA8 buffer (pure `std`, no GPU, no display, no `unsafe`), and `crates/vikram-companion-overlay`
puts that buffer on a transparent `wlr-layer-shell` surface at 60 fps and follows the runtime's
event feed. The implementation map is [`docs/design/companion.md`](design/companion.md); the
palette, dither and motion rules are [`docs/design/ui-language.md`](design/ui-language.md).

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

## Where the events come from

| Command | Runtime | Threads | Feed into the sphere |
|---|---|---|---|
| `vikram` | one, in `terminal::run` | main = TUI | — |
| `vikram companion` | one, booted for this command | main = overlay, worker = runtime | `Source::Channel` — the runtime's own bus |
| `vikram companion --with-tui` | **one**, shared with the terminal | main = TUI, worker = overlay | `Source::Channel` — the same bus |
| `vikram companion --connect <url>` | one, wherever the feed's owner runs it | main = overlay | `Source::Link` — a `vikram link serve` stream |

In `--with-tui` the terminal keeps the main thread because it owns the screen (setup and restore);
the overlay runs on a worker thread and neither surface has its own bus to fall out of step with the
other. Both `Source` arms end at the same calloop channel and the same handler, so moods, bubbles,
reactions and a closed feed behave identically whichever one was chosen; `Source::Link` adds a socket,
backoff and the `VIKRAM_LINK_TOKEN` query, `Source::Channel` adds none of that.

The overlay binary is still runnable on its own, which is how you work on the surface in isolation:

```
vikram companion [--mode docked|cursor] [--entrance materialize|crt|drop|none]
                 [--connect <ws-url>] [--reset-pin] [--with-tui]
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
| `--exit-after-secs N` | Stop after N seconds — a smoke run that proves the surface came up. |

The bare binary defaults to `cursor` mode and, with no `--connect`, only idles: it follows a feed
when one is given and draws nothing live otherwise.

## Turning it on without a shell

`/settings` in the TUI is the hub. Its `companion` row cycles **off → docked → cursor → off** and
does the whole job: it mints a link token, binds a `vikram link serve` on an ephemeral loopback port
against the runtime the terminal is already on, and spawns `vikram-companion-overlay --mode <mode>
--connect ws://127.0.0.1:<port>/events` with the token in the child's environment only — never in the
command line, never printed. Turning it back to `off` stops that child and its server. The choice is
saved as `companion` in `config.json`, so the next `vikram` brings it back on its own; a launch that
cannot start it says why in one line and leaves the setting `off`.

The same state is reachable from the CLI, which is what scripts should use:

```sh
vikram config set companion docked     # or cursor, or off
```

`vikram companion` (with or without `--with-tui`) remains the direct path when you want the overlay
as the foreground process rather than a child of the TUI.

## What you get

- **Two modes.** `cursor` follows the pointer on a spring; `docked` sits in a corner.
- **A pin that persists.** Drag the sphere to reposition it; the centre is written to
  `$VIKRAM_HOME/companion/pin.json` and restored next launch. Double-click re-docks it.
- **Auto-hide (opt-in).** With `--auto-hide`, 1.5 s with nothing happening fades the presence out; the next event brings
  it back. The surface stays mapped and transparent, so nothing flickers.
- **Reactions.** A successful tool bounces the sphere; a failed or cancelled turn dims the panel for
  120 ms. Moods colour the sphere and drive the bubble and card text as events stream in.
- **Click-through.** The `.wl_region` input region is the sphere's rect alone, so a click anywhere
  else lands on the window underneath.

## Verifying it

```sh
cargo test -p vikram-companion           # 48 tests, no display needed
cargo test -p vikram-companion-overlay   # 158 tests, mostly pure
cargo run -p vikram-companion-overlay -- --mode docked --exit-after-secs 3
```

The tests do not need a compositor: placement, the spring, the event projection, the streaming
clock, the panel composition and the buffer packing are pure functions. The surface itself is
exercised by running the binary, which is why `--exit-after-secs` exists.
