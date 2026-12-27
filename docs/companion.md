# The companion on the desktop

> **Current state (Roamies UI port):** `vikram companion` launches `crates/vikram-overlay`, which
> now hosts the copied Roamies UI (all 8 looks, animations, ink, cards, voice energy) in
> WebKit2GTK, bridged to Vikram's gateway/tools by `crates/vikram-overlay/ui/vikram-bridge.js`
> (see `docs/companion/README.md` and `NOTICE-ROAMIES.md`). The guide below documents the earlier
> companion generation/crates and is kept for history; `vikram-companion-v2`
> (`VIKRAM_COMPANION_V2=1`) is legacy.

**Implemented** — the overlay renders, toggles, drags, pins and follows a live event feed today, and
`vikram companion`'s ears, speaker and composer all resolve turns into the durable presence session
(the same binding the TUI, gateway DMs and event-driven daemon jobs use). What it still must not
claim: liveness-aware behaviour inside the sphere (the overlay's idle clock is a rendering timer,
not the daemon's awake/dozing/asleep state), or live proactive speech — a daemon-originated turn
lands in the presence session's journal, but its events are not on the companion's own bus, so the
sphere does not reliably animate or speak it as it happens.
> Verified against the working tree on 2026-12-13 (post-`a3aca5e`, with the JARVIS-behaviour slice
> described below).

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
                 [--unit N] [--size PX] [--form sphere|cursor] [--small]
                 [--exit-after-secs N]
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
| `--form sphere\|cursor` | The body drawn in the frame: the globe, or the small HUD reticle. Placement (`--mode`) is separate. The reticle draws no emote, readout or entrance. |
| `--small` | Draw the body at half size. Not the window `--size`. |
| `--output NAME_OR_INDEX` | Draw on this monitor (name like `HDMI-A-1`, or 0-based index), chosen at startup and followed across hot-plug while that output exists. Unset: the compositor picks. |
| `--tray` | Put a system tray icon up (Show/Hide sphere, Quit). Best effort: no StatusNotifier host, no tray, same run. Not in `--with-tui`. |
| `--exit-after-secs N` | Stop after N seconds — a smoke run that proves the surface came up. |

Keybinds (Hyprland examples; any compositor binder works the same way):

```ini
bind = SUPER, C, exec, vikram companion --toggle   # show the idle sphere, or take it away
bind = SUPER, V, exec, vikram companion --talk     # arm one addressed utterance (needs a running ears companion)
bind = SUPER SHIFT, C, exec, vikram companion      # launch the full companion (ears + speaker)
```

`--talk` toggles push-to-talk in the already-running companion over a local socket
(`$VIKRAM_HOME/companion/talk.sock`); with no companion listening it says so and exits nonzero.
`--toggle` draws the docked sphere detached with no feed of its own (idle animation only) or
takes down whichever sphere is on screen, whoever started it.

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

Two companion rows sit beside it: **companion form** (sphere/cursor reticle) and **companion
small** (on/off). They persist the same way and are passed to the spawned overlay as `--form` /
`--small`; flipping either while a sphere is on screen respawns it live with the new body (on an
attached runtime there is no local handle to respawn through, so it applies at the next launch).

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
- **Ask about area** — arms drawing: drag on the panel to circle a region (ink shows as you draw;
  a tap cancels), release sends that exact rectangle through `grim -g` as an image turn asking
  what is in it. Also only when `grim` is on `PATH`.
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
- **Reactions.** Moods change the sphere's motion, level and heart as events stream in — they never
  change the palette. The bridge projection (`bridge.rs`) is: streaming/tool work is *thinking*;
  a **completed** turn celebrates briefly (the hype act: fast spin, deep ripple, bigger heart); a
  failed, refused, budget-spent or cancelled turn is briefly upset; a truncated answer is briefly
  tired; an approval or question holds upset until a human answers (a second block while the first
  is still held shouts — wide-eyed, still held); a withdrawn stream is dizzy for a moment; thirty
  seconds of stream quiet falls sleepy. Reaction glyphs are reserved for the moments that earn them
  (approval/question `?` held until answered, celebration `*`, error `x`, tired `-`); ordinary
  thinking/streaming carries no glyph. For big moments, a HUD readout panel above the globe (heart,
  alarm, clock) opens, scans and times itself out after 2.8 s (`readout.rs` in the renderer).
- **Voice-driven globe.** The sphere ripples with *real* audio now, not a raised flag: playback RMS
  from the cpal player (through a smoothing pump with a floor during synthesis, and a synthesised
  wobble on the raw-PCM path that reports no level) moves `speaking`, and the ears' per-chunk RMS
  moves `listening`. The globe also *looks at the pointer* — yaw, pitch and heart offset follow the
  compositor's cursor against the sphere's centre — and a mood change earns a squash-and-stretch
  impulse that settles over a couple of seconds. While a turn thinks with nothing said yet, the
  bubble carries cycling thought dots until the first streamed characters replace them.
- **Wake word (opt-in).** With `wake_enabled` on in the voice config, the ears submit only an
  utterance that starts with the wake phrase (`wake_word`, default `vikram`, optionally after a
  hey/hi/okay) — or the one take after a bare wake phrase, which arms a single addressed reply.
  A wake phrase heard in a live partial caption mid-take latches the take as addressed even if
  the finished transcript drops the greeting. Off by default: the ears keep their always-on
  behaviour until the operator opts in. Matching is whole-word; speech heard over the sphere's
  own voice never reaches the gate. After a spoken reply that ends with a question, the ears
  stay addressed for a 60-second follow-up window, so the answer needs no wake phrase.
- **Act sounds.** Short synthesized tones ride the speaker: a rising chime when a turn completes,
  a low buzz on errors and failed tools, a soft ping when an approval waits — rate-limited to one
  per 1.5 s, through the same playback path (and ears gate) as speech.
- **Headroom for the HUD stack.** The automatic sphere frame leaves room above the globe for the
  emote glyph and readout panel (`sphere_headroom` in the overlay crate — per side, because the
  globe is centred in its frame), and the bubble anchors to the measured top of the whole stack
  rather than the frame's top edge, so the bubble rests on the readout when one is open.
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
  microphone and speaker: live playback RMS drives the globe's ripple and the bubble's equalizer,
  and the ears' chunk RMS drives its listening level, so the menu can offer Stop turn & speech. A
  `--connect` run and the standalone `vikram-companion-overlay` binary take no audio and draw a
  flat equalizer. The companion speaker sentence-streams each committed reply (the first sentence
  is audible while the rest synthesizes), like the TUI's speaker.
- **A restored sphere brings its voice.** The sphere the TUI started last session comes back on
  the next launch (the overlay is a sight-only process), and the terminal now claims its voice
  worker on that restore, exactly as `Ctrl+J` or `/companion on` does — listening and speaking
  are on without a second `/voice`. Turning the companion off still releases only a worker it
  claimed; a `/voice` session the operator started stays.
- **No liveness coupling.** The sphere does not know whether the daemon is awake, dozing or asleep.
  The overlay has its own idle clock (`presence.rs`), which is a rendering timer, not the daemon's
  presence state.
- **Proactive turns, partially live.** Event-driven daemon agent jobs that resolve to the presence
  session now run through the local hub when one is reachable (hub not disabled), so a hub-attached
  or in-process companion animates and speaks them as they happen; a job's model pin rides that
  one turn only (never the hub's standing model). Clock jobs and runs with no hub stay
  journal-only, exactly as before. Approvals during a hub-run proactive turn are refused and
  questions auto-answered unattended, as on the transient path — the operator's surface may glimpse
  the prompt for the milliseconds until the deny lands.
- **No flee.** Clicking the sphere drags/pins it by design, so it does not dart away from clicks
  the way the reference's buddy does.
- **Drawn instructions are single-stroke.** The agent's `draw` tool leaves ordered marks (with an
  optional bubble caption) on the overlay until its turn ends — enough to point at the thing being
  discussed. With `wait_for_click`, a draw step blocks (30 s) until you click near its marks and
  returns where you clicked, so steps can sequence off your click; that needs the companion
  controller in the tool's process (`vikram companion`/`--with-tui`), and clicks only reach the
  surface inside its panel — marks drawn off-panel cannot be clicked.
- **Push-to-talk is a command, not a chord.** `vikram companion --talk` toggles one-shot
  addressed listening in the running companion over a local socket
  (`$VIKRAM_HOME/companion/talk.sock`) — bind a compositor key to it. There is no global key
  watching: on Wayland apps cannot snoop chords, and the toggle needs no such permission. It
  exists only where ears run (`vikram companion` standalone/attached), not in `--with-tui`.

## Design intent (not behaviour)

- The sphere is a presence, not an assistant surface: no text entry, no buttons, no menu. (The
  proximity menu and composer above are the deliberate, narrow exceptions: answering the runtime
  and typing one line, nothing more.)
- Moods stand in for the act that would have produced them, because the renderer has no locomotion
  and no act clock. The pointer half of that gap is closed — the look terms are real — and the
  bounce arrives as one caller-owned squash impulse, but there is still no performance script.
- The panel hangs off the sphere's bottom-right corner so docked mode puts the sphere exactly where
  it always was.

## Verifying it

```sh
cargo test -p vikram-companion           # 66 tests at the time of writing, no display needed
cargo test -p vikram-companion-overlay   # 235 tests at the time of writing, mostly pure
cargo run -p vikram-companion-overlay -- --mode docked --exit-after-secs 3
```

The tests do not need a compositor: placement, the spring, the event projection, the streaming
clock, the panel composition and the buffer packing are pure functions. `surface.rs` has no unit
tests; the surface itself is exercised by running the binary, which is why `--exit-after-secs`
exists.
