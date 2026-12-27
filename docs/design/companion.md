# The Vikram companion — the renderer and the desktop overlay

> **Historical / legacy path.** The shipping desktop companion is now the Roamies UI port hosted
> by `crates/vikram-overlay` (GTK + WebKit2GTK) with `ui/vikram-shim.js` + `ui/vikram-bridge.js`
> talking to gateway v2. The pure-Rust `vikram-companion-v2` / `vikram-companion-v2-overlay`
> renderer described below is kept but is no longer the default (`VIKRAM_COMPANION_V2=1`).
> See [`docs/companion/README.md`](../companion/README.md) and
> [`NOTICE-ROAMIES.md`](../../NOTICE-ROAMIES.md).

**Implemented** — both crates build, render and are tested (48 + 164 tests passing); the only things below that are not behaviour are the ink layer, keyboard interaction and reduced-motion, which are labelled as design.
> Verified against `101895d` on 2026-11-27.

Two crates implement this: `crates/vikram-companion` (the drawing) and
`crates/vikram-companion-overlay` (the display). The visual language itself — palette, dithering,
motion rules, what each mood changes — is [`ui-language.md`](ui-language.md). This file is the
implementation map: what exists, what it does, and what does not exist yet. Every claim below was
read from the source named beside it.

Both crates are committed workspace members (`Cargo.toml` `members`), so
`cargo test -p vikram-companion` and `cargo test -p vikram-companion-overlay` build them. (The
earlier version of this file said they were uncommitted; they are in `101895d`.)

## 1. The split

| Crate | Depends on | Knows about | Verified by |
|---|---|---|---|
| `vikram-companion` | nothing (zero dependencies) | pixels only | `cargo test -p vikram-companion` → **48 passed** |
| `vikram-companion-overlay` | `vikram-companion`, `smithay-client-toolkit` 0.20, `calloop` 0.14, `vikram-link`, `vikram-runtime`, `tungstenite` 0.28 | Wayland, Hyprland IPC, the link event stream | `cargo test -p vikram-companion-overlay` → **164 passed** |

The renderer has no display, no GPU, no `unsafe` (`#![forbid(unsafe_code)]`) and no state outside
the frame it is handed. That is why a test can assert on a pixel without a compositor, and why the
overlay can be the only crate that mentions Wayland.

## 2. What works: the renderer (`crates/vikram-companion`)

### 2.1 One function

```rust
pub fn render(state: &CompanionState, width: u32, height: u32, unit: f32) -> Frame
```

`Frame` is RGBA8; unlit pixels are transparent, lit pixels are opaque palette colours. A frame is a
pure function of `(state, width, height, unit)` — no clock is read inside, so the same state always
produces byte-identical pixels (`rendering_is_deterministic_for_a_fixed_state`).

`unit` is the caller's UI scale, 340 at a typical desktop. It sets both the sphere radius
(`clamp(unit × 0.15, 28, 140)`) and the LED pitch
(`P = 4 · round((unit / 110 · 1.3) / 4)`, floored at 4). At `unit = 340`, `P = 4`: a 3 px dot with
a 1 px gap. A larger unit scales the pitch in whole steps of 4, never fractionally
(`crates/vikram-companion/src/lib.rs`, `cell_pixels`).

### 2.2 The five colours and the brightest-wins rule

`PALETTE` is five RGB triples, darkest first (`#041012`, `#0E5C60`, `#28C4B8`, `#78FFE2`,
`#E6FFFA`). Every write to a cell is a level, and a higher level overwrites a lower one, so the
order of drawing primitives cannot change the frame. Bloom is computed in level space and
re-quantised, which is why a glow can deepen a gap but cannot introduce a colour outside the
palette. Tests `every_pixel_is_from_the_palette_or_transparent` and
`the_palette_is_the_reference_five_levels` enforce both rules (`tests.rs`).

### 2.3 Two bodies, one grid

- `Form::Sphere` — a golden-spiral point sphere: 520 dots, or 260 once the radius in cells falls
  under nine — which is what `Size::Small` (half radius) produces at a typical unit.
- `Form::Cursor` — the HUD reticle: a 4.6-cell ring of 64 segments (three of every sixteen
  skipped, turning the circle into four arcs), four bracket ticks at the diagonals, a centre
  heart four cells left and seven up from the hotspot, voice spikes and a thinking chaser.

`CompanionState` is the whole input: `t`, `form`, `size`, `mood`, `speaking`, `listening`, `thinking`,
`blink`. There is no pointer and no locomotion in the renderer, by design: the look terms are zero,
the globe is never squashed, and a mood stands in for the act that would have produced one
(`lib.rs` module docs).

Derived per frame (`Scene::new`):

| Input | What it sets |
|---|---|
| `speaking > 0` | level `clamp(0.3 + 0.9·speaking)`, ripple 9 rad/s |
| `listening > 0` (and not speaking) | level = the mic envelope, ripple 3 rad/s |
| `thinking` (or mood `Thinking`) | spin 1.6 rad/s, level 0.25, ten-cell scan arc |
| mood `Hype` | spin 3 rad/s, wavy 0.7 |
| mood `Sleepy` | spin 0.1 rad/s, breath ±3 % |
| mood `Dizzy` | pitch wobble, not a faster spin |
| `blink` | the heart flattens to one bright line |
| idle | spin 0.32 rad/s, level `0.12 + 0.05·sin(1.4t)` |

`Mood` has ten values (`Neutral`, `Happy`, `Upset`, `Dizzy`, `Thinking`, `Sad`, `Tired`, `Sleepy`,
`Shout`, `Hype`); `mood.rs` resolves each into flags (`hype`, `sleepy`, `wobble`, …) once per frame.
A mood never adds a colour; it only changes motion, level and the heart.

### 2.4 Panels: bubbles and cards

`bubble.rs` and `card.rs` are part of the renderer; the overlay composites them into one 560 × 420
panel (`crates/vikram-companion-overlay/src/panel.rs`), described in §3.4.

- `render_bubble(&BubbleState, max_width_cells) -> Frame` — dotted outline, 5×7 font text, a
  three-dot tail, an equalizer driven by `state.level`, and `visible_chars` as the typing head, so
  the caller streams the text.
- `render_card(&CardState) -> Frame` — dotted border with corner brackets, dithered fill, a title
  bar, and a body of `CardBody::{Bullets, Stats, Timeline, Text}`; `card_rects()` returns the close
  and footer rectangles for a host to hit-test.

## 3. What works: the overlay (`crates/vikram-companion-overlay`)

### 3.1 The surface, exactly

One `zwlr_layer_surface_v1` (`surface.rs`):

| Property | Value | Why |
|---|---|---|
| Layer | `Overlay`, namespace `vikram-companion` | above normal windows; `hyprctl layers` shows it |
| Anchor | `TOP \| LEFT` | a layer surface with no anchor cannot be positioned: wlroots centres it and ignores margins |
| Position | layer-shell margins `top`/`left`, recomputed each frame | there is no absolute-position request in layer-shell |
| Size | the 560 × 420 panel (`panel.rs`), or the sphere's square when that is larger | holds the sphere plus one bubble and one card; see §3.4 |
| Exclusive zone | `0` | nothing moves out of the way |
| Keyboard interactivity | `None` | it never takes a keystroke |
| Input region | the sphere's **grab disc** (radius + 6 px, top 12 px clipped) | dragging needs a target; everything outside it, panels included, is click-through (`drag.rs`, `surface.rs:518`) |
| Buffer | `WL_SHM_FORMAT_ARGB8888`, premultiplied, 3 buffers | `buffer.rs` premultiplies so transparent pixels carry no colour |
| Frame timer | 16,667 µs (60 fps) | a fixed deadline schedule, so a slow frame does not add to the next interval |

`window_side` runs the renderer's own arithmetic: at `unit = 340` the sphere radius is 51, the
window wants 134 px, and `renderable_side` rounds it to **138** so the grid's cell count is a
multiple of four. **`bloom.rs` now ceils** (`(columns + 3) / 4`), so the multiple-of-four rule is no
longer required — the overlay still applies it, which is harmless.

### 3.2 Two modes

`--mode cursor` (overlay default) or `--mode docked` (`mode.rs`).

- **Cursor** — the window is centred `radius + 22 px` to the left or right of the pointer. The side
  is remembered (`SideMemory`, starts `Right`) and only flips when the window would leave the
  output. Position is smoothed by a critically damped spring (ω = 9 rad/s, about a third of a
  second to settle, `spring.rs`); the compositor sees the result as a new margin every frame.
- **Docked** — bottom-right corner, 24 px in from both edges, no pointer needed.

If the pointer cannot be read, cursor mode **falls back to docked** and writes one line to stderr
saying why (`log_degrade_once`, `CURSOR_GRACE = 750 ms`). It never fakes a pointer position.

The pointer comes from Hyprland IPC (`hypr.rs`): `mousemove` on `.socket2.sock` when events arrive,
otherwise a `cursorpos` command on `.socket.sock` polled at 8 ms (~125 Hz). 25 consecutive failed
polls, or a 250 ms reply timeout, end in `Availability::Unavailable(reason)`.

### 3.3 Where the mood comes from

With `--connect [URL]`, `bridge.rs` opens the event stream `vikram link serve` publishes
(default `ws://127.0.0.1:7717/events`, token from `VIKRAM_LINK_TOKEN` or in the URL). It decodes
one `vikram_link::wire::WireEvent` per text frame and maps it:

| Event | Face |
|---|---|
| user message, stream started/delta, thinking delta, tool started, tool finished ok, approval resolved | thinking |
| tool finished with an error, `Error` | upset for 2.5 s |
| turn finished `Failed` / `Cancelled` | upset for 2.5 s |
| approval requested, user question | upset, held until answered |
| shutdown | tired, held |
| anything else | unchanged |

Reconnects back off 0.5 s → 1 → 2 → 4 → 8 → 15 s cap, six attempts, then it stops and says so
(`Backoff`). `speaking` and `listening` are always zero here: the stream says what the runtime is
doing, never what it sounds like, and a sphere that mouths words with no audio would be a lie
(`bridge.rs` module docs).

Without `--connect`, `vikram companion` feeds the same projection from its own runtime bus through
`Source::Channel` — no socket, no token, no reconnect. With no feed at all, the sphere idles and one
line on stderr explains the absence. No state is invented.

### 3.4 The bubble and the card (`panel.rs`, `stream.rs`)

One panel, one stack: the sphere in the panel's bottom-right corner, the speech bubble directly
above it with `TailSide::Bottom`, and at most one card above the bubble. The panel is **560 × 420**
logical pixels — the measured default stack: a 134 px sphere frame, a two-row bubble whose tail
reaches 12 px into the sphere's own 16 px padding, an 8 px gap and a three-bullet card
(160 + 8 + 128 + 134 − 12 = 418). Nothing is clipped: a card that does not fit is not drawn, and a
larger sphere shrinks the bubble's row budget first. The panel hangs off the sphere's bottom-right
corner, so docked mode puts the sphere exactly where it always was; the rest floats up and to the
left and stays transparent. The input region is the sphere's own grab rect — a disc of the sphere's
radius plus a 6 px margin, clipped 12 px at the top so the bubble tail stays click-through — and
every other pixel of the panel, panels included, still falls through (`drag.rs`). A press inside it
starts a drag, a drop writes the pin, a double-click re-docks; the bubble and card hit rects are
exposed and nothing acts on them yet.

The stream maps to the panel (`pipeline: bridge.rs` for the face, `stream.rs` for the words):

| Event | Panel |
|---|---|
| `StreamDelta` | appended to the bubble's text; the typing head advances at 38 chars/s |
| `MessageCommitted` (assistant) | folded in — not repeated when the deltas already showed it |
| `PlanUpdated` | a `PLAN {done}/{total}` card of the first three steps (`+N more` when cut) |
| `TurnFinished`, `Shutdown` | the card clears at once; the bubble holds for 1.2 s, then closes |

The equalizer is flat (`level = 0.0`) because no audio is decoded anywhere in this build; a moving
bar would be a voice meter with nothing behind it. `StreamThinkingDelta` is not drawn: the bubble
is the answer, not the reasoning.

### 3.5 Dragging, pinning and the presence clock (`drag.rs`, `pin.rs`, `presence.rs`)

The input region is computed once per configure and per move: the sphere's frame inside the panel,
the disc of radius + 6 px, the top 12 px clipped away so the bubble tail stays click-through. A left
press inside it wakes the presence and starts a `Grab`; motion moves the panel one-to-one against
the current box, clamped so the whole panel stays on the output; a release after more than 3 px
writes the pin and a press that never moves writes nothing. Two presses within 400 ms and 6 px with
no drag between them are a double-click: the sphere re-docks bottom-right and the pin file is
deleted. Right button, and every pixel outside the grab rect, are ignored.

The pin is `$VIKRAM_HOME/companion/pin.json` (`{"version":1,"x":…,"y":…}`, the sphere centre in
logical pixels, written atomically). A missing, corrupt, non-finite or newer-version file is read as
"no pin": the sphere docks bottom-right rather than guessing. A pin that lands off the current
output is pulled back so the panel fits. `--reset-pin` deletes the file and ignores it for that run.
A pin wins over the mode: `docked` honours it, and `--mode cursor` starts unpinned but switches to the
pin on the first drag. A legacy `jarvis/pin.json` from before the rename is migrated on read.

`presence.rs` is the overlay's rendering clock — not the daemon's liveness. It is pure (no clock, no
Wayland) and owns every timer: `IDLE_AFTER` 1500 ms (read only when auto-hide was asked for),
`EXIT_DURATION` 200 ms, `BOUNCE_DURATION` 240 ms / 6 px, `DIM_DURATION` 120 ms / depth 0.45. Busy —
thinking, an approval or a question, an unexpired upset hold, an open bubble — pins the idle clock at
zero, so the sphere never fades mid-turn. Hiding uploads one blank frame and keeps the surface
mapped, so nothing flickers and the compositor does not relayout; any event or a press wakes it and
replays the entrance. A mode switch is carried by the position spring and does not replay it.

### 3.6 Command line

The overlay binary takes **nine** flags, hand-parsed (`args.rs`): `--mode cursor|docked`,
`--connect [URL]`, `--entrance materialize|crt|drop|none`, `--reset-pin`, `--exit-after-secs N`,
`--size PX`, `--unit U`, `--auto-hide`, plus `-h/--help`. `--size` has a floor of 32 px and a ceiling
of 4096; `--unit` runs 64–2000. A run prints one summary line on exit: frames, fps, dropped frames,
window rect, output name, cursor availability and whether the sphere is pinned. Neither the token
nor a full URL is ever printed: the query string is stripped before a URL reaches stderr
(`redact_url`).

`vikram companion` (the in-process entry point) takes a subset — `--mode`, `--entrance`,
`--reset-pin`, `--connect`, `--exit-after-secs`, `--unit`, `--size`, `--with-tui`, `--toggle` — and
always runs with `auto_hide: false` (`crates/vikram-cli/src/companion.rs:482`).

### 3.7 What it refuses to do

There is no silent success path. No `zwlr_layer_shell_v1` is an error naming the missing global and
the two alternatives (gtk4-layer-shell, or an XWayland override-redirect window). Without a
compositor at all the error is `no Wayland compositor: …`, carrying `WAYLAND_DISPLAY` and
`XDG_RUNTIME_DIR` in the message. A compositor that never configures the surface or never reports
output geometry fails after 2 s instead of running forever with a blank window. On a non-Linux host
the binary says so and exits non-zero.

## 4. Design only

These are specified in `ui-language.md` or intended, and are **not** in this tree. Listed here so the
next reader does not assume they exist:

| Subject | Reality in this tree |
|---|---|
| Click-through "except where an interactive rect is open" | the input region is the sphere's grab rect only; the bubble and card hit rects exist but nothing consumes them |
| Reduced motion: freeze spin, ripple and breath | no reduced-motion setting is read; the renderer always animates from `t` |
| Ink and pen — drawn marks, closed loops pulse, open lines fade | no ink module; `bubble.rs` and `card.rs` are the only panel primitives |
| Keyboard summon, Esc unwind, mute | the overlay takes no keyboard input |
| Liveness-aware sphere (awake/dozing/asleep) | not connected: the daemon's liveness and the overlay's idle clock are unrelated |

Two numbers in `ui-language.md` were corrected against the code: the follow spring is **ω = 9 rad/s**
(`spring.rs`), not 90, and the mode is a `--mode` flag on the overlay, not a `ui.mode` config key
(the config key is `companion`, holding `off`/`docked`/`cursor`).

## 5. Running and verifying

```
cargo test -p vikram-companion           # 48 tests, ~0.5 s, no display needed
cargo test -p vikram-companion-overlay   # 164 tests, mostly pure: args, layout, spring, bridge, stream, panel, buffer, presence, drag, pin
cargo run -p vikram-companion-overlay -- --mode docked --exit-after-secs 3
cargo run -p vikram-companion-overlay -- --connect --exit-after-secs 10
```

The overlay's tests do not need a compositor: placement, the spring, the event projection, the
streaming clock, the panel composition and the buffer packing are all pure functions. The surface
itself (`surface.rs`) has no unit tests; it is exercised by running the binary on a wlroots
compositor, which is why `--exit-after-secs` exists.

## 6. Evidence map

| Claim | Read from |
|---|---|
| drawing model, pitch, palette, `Scene` | `crates/vikram-companion/src/lib.rs` |
| golden spiral, shading, heart, scan arc | `crates/vikram-companion/src/sphere.rs` |
| reticle geometry | `crates/vikram-companion/src/cursor.rs` |
| bloom quantisation | `crates/vikram-companion/src/bloom.rs` |
| mood → flags | `crates/vikram-companion/src/mood.rs` |
| bubble / card frames | `crates/vikram-companion/src/bubble.rs`, `card.rs` |
| 48 renderer tests | `crates/vikram-companion/src/tests.rs` |
| surface properties, input region, margin placement, failure paths | `crates/vikram-companion-overlay/src/surface.rs` |
| cursor/docked placement, side memory | `crates/vikram-companion-overlay/src/layout.rs` |
| spring | `crates/vikram-companion-overlay/src/spring.rs` |
| Hyprland pointer source | `crates/vikram-companion-overlay/src/hypr.rs` |
| event → mood projection | `crates/vikram-companion-overlay/src/bridge.rs` |
| event → bubble text and plan card, the 38 chars/s clock | `crates/vikram-companion-overlay/src/stream.rs` |
| panel composition, bounds, hit rects | `crates/vikram-companion-overlay/src/panel.rs` |
| ARGB8888 premultiplication | `crates/vikram-companion-overlay/src/buffer.rs` |
| flags and usage text | `crates/vikram-companion-overlay/src/args.rs` |
| window sizing and the multiple-of-four rounding | `crates/vikram-companion-overlay/src/lib.rs` |
| single instance and pid record | `crates/vikram-companion-overlay/src/instance.rs` |
