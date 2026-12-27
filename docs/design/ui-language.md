# Vikram UI design language — the companion core

> **Historical / legacy path.** The shipping companion overlay now renders the copied Roamies UI
> (AGPL-3.0) in `crates/vikram-overlay/ui`; this document describes the earlier pure-Rust
> `vikram-companion-v2` design language. See [`docs/companion/README.md`](../companion/README.md).

**Partial** — the palette, grid, dither, bloom, mood and sphere/reticle rules are implemented and tested in `crates/vikram-companion`; the ink layer, reduced-motion handling, keyboard summon and bubble/card placement precedence are specified here and do not exist in code.
> Verified against `101895d` on 2026-11-27.

Any UI that belongs to Vikram (the desktop companion overlay, future panels, TUI accents, web
surfaces) uses this language. Reference implementation: `crates/vikram-companion` (renderer) and
`crates/vikram-companion-overlay` (live overlay). What those crates actually implement — and what in
this document is still only specified — is listed in [`companion.md`](companion.md).

## 1. Why this language

The honest framing first: there is no single "best" UI style, and this document does not claim
one. It claims something narrower and checkable — this language is the best fit for *this*
product, because it is built to be a low-attention desktop companion that must stay legible at a
glance, cheap enough to render every frame on a CPU, deterministic enough to test, and honest
about what it is doing.

The principles below are not invented. Each one is a rule the industry already converged on,
expressed in a palette of five teal inks and a grid of dots:

| Principle | Where it comes from | How this language expresses it |
|---|---|---|
| Motion must be purposeful, optional, interruptible, and never make the user wait | Apple HIG — Motion | Springs, no blocking animations, reduced-motion freezes decoration but keeps state colour |
| Springs parameterise motion better than curves; damping = 1 means no bounce | Material 3 Motion, WWDC23 "Animate with springs" | Every positional move is a critically damped spring (ω = 9), not an eased tween |
| React instantly, always interruptible, move naturally, behave predictably | BBC GEL motion principles | Cursor tracking at ~125 Hz; every state is recomputed per frame from `t`, so interruption is free |
| Bounce belongs to position and scale, never to opacity or colour | Kinomo, motion principles for AI agents | No fades anywhere; brightness changes are instant palette steps |
| Motion intensity should be coupled to cognitive state — "alive, not an app" | VAF AgentAvatar spec | Thinking spins ×5 with a scanning arc; speaking ripples with real audio level; sleeping nearly stops |
| Ordered dithering is a visual vocabulary, not a fallback | "Dithered" spec; Atkinson on the 1984 Macintosh; Plotcaster | 4×4 Bayer everywhere translucency is needed; density is the only dimmer |
| Pixel grids, whole-number scaling, no anti-aliasing, mono type at native size | Retro/pixel-art UI guidance (Empire UI, 8-bit reference sets) | K = 4 px cells, 3×3 dots with a 1 px gap, 5×7 hand-drawn font, integer scale only |

What this buys us, concretely: a frame is a pure function of state (`render(&CompanionState, w, h,
unit)`), so every animation is deterministic and testable; the renderer has zero dependencies and
no `unsafe`; and the whole look survives being shrunk to a 138 px window.

## 2. Palette

Exactly five levels. Nothing else, ever.

| Level | RGB | Hex | Role |
|---|---|---|---|
| 0 | 4, 16, 18 | `#041012` | Deep ink — unlit cell body on opaque surfaces |
| 1 | 14, 92, 96 | `#0E5C60` | Shadowed dots, back face, dithered fill |
| 2 | 40, 196, 184 | `#28C4B8` | Core teal — body, borders, labels |
| 3 | 120, 255, 226 | `#78FFE2` | Lit dots, highlights, active text |
| 4 | 230, 255, 250 | `#E6FFFA` | Max — heart, cursor hotspot, brightest points |

Rules:

- Palette-only. Tests enforce it: `every_pixel_is_from_the_palette_or_transparent` and
  `the_palette_is_the_reference_five_levels`.
- No gradients. Tone changes happen by changing a cell's level or by dithering between two
  adjacent levels — never by blending.
- Transparency exists only as a hole (premultiplied ARGB with zero alpha). Translucent *surfaces*
  are dithered, not alpha-blended (see §4).
- Text uses levels 3–4 on level 0/1 fills; levels 1–2 are never used for text on dark fill.

## 3. Grid and pixels

- **Cell**: `K = 4` device pixels at the typical desktop unit (`unit = 340`). The general pitch is
  `P = 4 × max(1, round((unit / 110 × 1.3) / 4))`, so a larger unit buys a bigger dot in whole
  steps of four. A cell draws a 3×3 dot with a 1 px gap at `K = 4` (`3P/4` lit, `P/4` gap, so an
  8 px cell is a 6 px dot with a 2 px gap).
- **Brightest wins**: when two primitives write the same cell, the higher level survives. Order of
  drawing never changes the outcome — that is what makes the renderer testable.
- **Whole-number scale only**: `cell_pixels = 4 × max(1, round((unit / 110 × 1.3) / 4))`. Never a
  fractional dot size; if a frame must shrink, the dot count drops (520 → 260 for the small form),
  not the dot resolution.
- **Sphere geometry**: golden spiral, `GOLDEN_ANGLE = 2.39996`, 520 dots default / 260 small,
  `rad < 9` for the sparse form. Radius `R = clamp(unit × 0.15, 28, 140) × (small ? 0.5 : 1)`.
- **Font**: 5×7 cell glyphs, hand-written (`font.rs`), monospace by construction. No system fonts,
  no scaling of glyph bitmaps by non-integers.

## 4. Dither and translucency

- **4×4 Bayer**, threshold `bayer[y % 4][x % 4] / 16`. Ordered dithering only — it is stable
  under motion; error diffusion would shimmer frame to frame.
- **Translucency = dither over transparent**, never backdrop blur or glassmorphism. A 50 % surface
  is a checkerboard of level 1 cells; 25 % and 75 % are the only intermediate steps (2–3 steps
  between neighbours is the practical maximum).
- **Bloom is quantised**: computed at quarter cell-grid resolution, added at 0.55, then
  re-quantised to a palette level. It may only light a gap where the surrounding 4×4-cell
  neighbourhood is at least 91 % saturated — it can add brightness, never invent structure.
- **The one honest tension**: the "Dithered" spec forbids glow and glassmorphism. This design
  keeps a glow, but only as palette-quantised, gate-limited bloom, and its "glass" is dithered
  fill, not blur. If the glow ever needs a gradient to look right, it is wrong.

## 5. Motion

Every animation is a function of elapsed time and state; there is no stateful animation engine to
get stuck in. That is what makes interruption free and reduced-motion trivial.

**Position.** Follow moves on a critically damped spring, `ω = 9 rad/s` (about a third of a
second to settle; `crates/vikram-companion-overlay/src/spring.rs`), offsets `±(R + 22)`. The side
the sphere sits on is kept until the screen edge forces a flip. Docked mode pins to the
bottom-right corner of the focused output and does not track.

**States** (all rates in rad/s unless noted):

| State | What moves | In code? |
|---|---|---|
| Idle | spin 0.32; breath ±1.5 % at 1.4; heartbeat 0.12 + 0.05·sin(1.4t) | yes |
| Listening | level = heard envelope; ripple like speaking but driven by the mic | renderer only — nothing feeds it |
| Thinking | spin ×5 (1.6); 10-cell scanning arc orbiting at 3.2·t, two cells outside the surface; heart capped at 0.25 | yes |
| Speaking | level = clamp(0.3 + 0.9·v) from real audio RMS; ripple frequency 9; radius bulge 1 + wavy·0.16·band; brightness + max(0, band)·wavy·1.4 | renderer only — nothing feeds it |
| Sleepy | spin 0.1; breath ±3 %; heart shrinks to 10 % | yes |

**Moods** modify the above — happy sparkle, upset tremor, dizzy wobble on the pitch axis, hype
spin 3 with wavy 0.7 and heart ×1.25, sad/tired heart ×0.75, shout tremor, blink closes the heart
to a bright line. A mood never changes the palette and never adds a third animation layer.

**Rules:**

- Interruptible always: a new state is applied on the next frame, no transition queue.
- Never block: no animation gates input, a tool call, or speech.
- Reduced motion: freeze spin, ripple and breath; keep state colour and the heart. *(Specified; the
  renderer does not read an OS reduced-motion setting today — motion is always on.)*
- Bounce only on position and scale (damping 1 by default; a soft overshoot is allowed for drops
  and flings, never for opacity or colour).
- Micro-feedback lands in 50–150 ms; entrances (materialise / CRT / drop) may take longer but
  stay cancellable.

## 6. Components

**Sphere** — the character. Forms: `Sphere` (default), `Sphere(Small)` (half radius, 260 dots),
`Cursor` (reticle). Shading is Lambert (`−0.45x − 0.6y + 0.66z`) with level
`1 + lam·1.6 + crest + (z > 0.7 ? 0.4)`, clamped to 1–3; back-facing dots (`z < −0.15`) are
dithered to level 1 at exactly half density.

**Cursor reticle** — ring at 4.6 cells (bulges +1.1 with voice, more when hyped), 64 segments with
three gaps in every sixteen, four corner brackets at 6.4→7.4 cells, a heart at the centre (a line
when the lid is closed), cross spikes above voice 0.55, a sparkle arc when happy, and a chaser dot
while thinking. The hotspot sits at `(cx − 4, cy − 7)` cells — the arrow tip.

**Bubble** — dotted border, 5×7 font, a three-dot tail pointing at the sphere, an equalizer driven
by the same level as the sphere, and letter-by-letter streaming (38 chars/s speech, 75 thought;
punctuation pauses). It never covers the sphere. Implemented in `crates/vikram-companion/src/bubble.rs`
and composited by the overlay's `panel.rs`.

**Card** — dotted pixel-rounded border with corner brackets, Bayer-dithered fill, a title bar with
two glyph squares, the title and a close glyph. Bodies: bullets, stats, timeline, text. Optional
footer pill ("Clear all · 3"). The close and footer rects are returned with the frame so the host
can hit-test them; drawn UI stays declarative and testable. Implemented in `card.rs`, composited by
`panel.rs`; no host consumes the hit rects yet.

**Ink and pen** *(specified, not implemented)* — drawn marks use the same palette; pen strokes are
2.8 px with a dark edge and a level-2 glow, closed loops pulse, open lines fade. Screen marks fade;
cards persist until closed or the window moves. No ink module exists in `crates/vikram-companion`
today.

**Placement** *(the overlay's stack only; the general rules below are still specified)* — one
panel holds the sphere in its bottom-right corner, the bubble directly above it with its tail at
the bottom edge, and at most one card above the bubble (`crates/vikram-companion-overlay/src/panel.rs`).
Bubble precedence right → left → below → above, card avoidance of ink and other cards, and the
flee radius are not implemented: there is no ink layer and only one card. Esc unwinds nothing yet —
the overlay takes no keyboard input.

## 7. Presence and modes

- `--mode cursor | docked` on `vikram-companion-overlay` (there is no `ui.mode` config key; the
  config key is `companion`, holding `off`/`docked`/`cursor`). Cursor follows the pointer on
  Hyprland, through its IPC socket; docked pins a corner and needs no tracking, so it works on any
  wlroots compositor. There is no macOS, Windows or X11 overlay client in the tree — the overlay is
  a Wayland layer-shell surface.
- On Wayland without cursor access, the overlay docks and says so in one honest line — it never
  pretends to follow.
- Auto-presence *(implemented behind `--auto-hide`, opt-in and standalone-binary only)*: hide after
  1.5 s idle, return on summon. The overlay's `presence.rs` runs a 200 ms fade, keeps the surface
  mapped and blank, and wakes on the next event. The 4.5 s "user is mid-thought" grace is **not**
  implemented. `vikram companion` hard-codes `auto_hide: false`, so the default is a sphere that
  draws until the process exits.
- Click-through is the default *except* the sphere's grab disc: the input region is that disc
  (radius + 6 px, top 12 px clipped), so a drag can start and every other click falls through
  (`drag.rs`, `surface.rs:518`). The panel records the bubble's body and the card's close cross as
  hit rects, but nothing consumes them; a host that makes them live must widen the region to those
  rects and nothing more.

## 8. Voice and audio coupling

- The sphere's speaking level is the audio RMS, mapped `clamp(0.3 + 0.9·v)`; the equalizer reads
  the same number. No synthetic motion when nothing is playing — a silent sphere is idle, not
  "pretending to talk". *(The renderer is ready for this; no caller feeds it yet — the overlay
  leaves `speaking` and `listening` at zero, so the bubble's equalizer draws its one-cell floor.
  `--connect`'s event stream drives the mood, the bubble text and the plan card, none of which is
  audio.)*
- Speech and drawing share a clock: drawing beats are released on the voice timeline, so ink
  appears as it is described. *(Specified; no drawing/ink layer exists yet.)*
- `stt_enabled` / `tts_enabled` are the switches in `voice.json` (`crates/vikram-voice/src/lib.rs`;
  `/settings` rows `stt` and `tts`); when a side is off, the companion refuses with an honest note
  and stays silent/silent-reading rather than faking either.

## 9. Accessibility

- Reduced motion: decoration off, state colour on. *(Specified; not implemented — see §5.)*
- Every interactive element has a hit rect; nothing requires precise pointer aim. *(Specified; the
  only interactive element today is the sphere's drag disc.)*
- Text at levels 3–4 on level 0/1 fill; minimum 5×7 glyphs at 1× cell scale (never sub-pixel).
- Keyboard summon, Esc unwind, and a mute that is reachable without the pointer. *(Specified; the
  overlay takes no keyboard input and has no summon/mute control.)*
- No timing traps: a bubble can be dismissed at any time, a card never auto-closes while hovered.
  *(Specified; neither is interactive yet.)*

## 10. Honesty

- No fake states. No liveness that is not observed, no "speaking" without audio, no "connected"
  without a socket.
- Failures are a single stderr line in plain words, then the last honest state.
- Every implemented invariant above is a test: palette-only, transparent corners, brightest-wins,
  exact reference geometry, deterministic frames. The rules marked "specified" are not tested
  because they are not built.

## 11. Implementation map

| Concern | Where |
|---|---|
| Palette, scene, `render`, sizes | `crates/vikram-companion/src/lib.rs` |
| Cell grid, brightest-wins, dot pattern | `grid.rs` |
| Golden spiral, shading, back face, heart, arc | `sphere.rs` |
| Cursor reticle | `cursor.rs` |
| Mood triggers | `mood.rs` |
| Quantised bloom | `bloom.rs` |
| Bubble + 5×7 font | `bubble.rs`, `font.rs` |
| Cards, bodies, hit rects | `card.rs` |
| Panel stack: sphere + bubble + one card, bounds, hit rects | `crates/vikram-companion-overlay/src/panel.rs` |
| Streamed text clock, plan → card | `crates/vikram-companion-overlay/src/stream.rs` |
| Overlay window, input region, cursor pump | `crates/vikram-companion-overlay/` |
| Live event stream (`WireEvent`) | `crates/vikram-link/src/wire.rs` |

## 12. Do / Don't

| Do | Don't |
|---|---|
| Use the five palette levels | Add a sixth colour, a gradient, or a shadow |
| Dither to show translucency | Use backdrop blur or glassmorphism |
| Whole-number scale, integer alignment | Fractional scaling, anti-aliased glyphs |
| Springs for position, instant steps for colour | Eased fades, opacity transitions |
| Couple motion to state and audio | Ambient idle noise that means nothing |
| Fail with one honest line | Fabricate a state to look alive |

## 13. Sources

Verified by search/fetch on 2026-11-25, grouped by what they contributed:

- Apple HIG — Motion: purpose, options, reduced motion, cancellation.
  `developer.apple.com/design/human-interface-guidelines/motion`
- Material 3 — Motion and springs: spatial vs effects tokens; damping 1 = no bounce.
  `m3.material.io/styles/motion/overview/how-it-works`
- WWDC23 — "Animate with springs": duration/bounce parameterisation, under/critical/overdamped.
  `developer.apple.com/videos/play/wwdc2023/10158`
- BBC GEL — Motion design principles: react <10 ms, interruptible, natural, predictable.
  `bbc.co.uk/gel/features/motion-design-principles-connect`
- Atlassian Design — Motion: human/clarity/accessible/performant; 50–150 ms micro-interactions.
  `atlassian.design/foundations/motion`
- Kinomo — Motion design principles for AI agents: bounce on position/scale only; damping ratios.
  `kinomo.app/blog/motion-design-principles-for-ai-agents`
- VAF AgentAvatar spec: idle/waiting/thinking/talking states; motion coupled to cognitive state.
  `github.com/Veyllo-Labs/VAF/blob/main/docs/web-ui/AgentAvatar.md`
- "Dithered" design spec: ordered dithering, Bayer thresholds, no soft shadows/glassmorphism.
  `aestheta.ai/dithered/docs`
- Beyondloom — dithering on the 1984 Macintosh (Atkinson, Monaco 9 pt): dither as vocabulary.
  `beyondloom.com/blog/dither.html`
- Plotcaster — Bayer 4×4 sweet spot, 2–3 steps, never dither a moving sprite at 1×.
  `plotcaster.com/learn/dithering-pixel-art`
- Pixel Parmesan — fill vs transitional dithering, edge definition.
  `pixelparmesan.com/blog/dithering-for-pixel-artists`
- Empire UI — retro UI: pixel grids, no anti-aliasing, native-size bitmap fonts.
  `empire-ui.com/blog/retro-ui-design`
- 8-bit design reference: 8×8 grid, monospace, box-drawing borders, hard cuts.
  `chrislemke.github.io/website_designs/examples/8-Bit.html`
- Codrops "Efecto" (2026-01-04) — real-time ASCII/dither shaders.
  `tympanus.net/codrops/2026/01/04/efecto-building-real-time-ascii-and-dithering-effects-with-webgl-shaders/`

Inferred, not sourced: the claim that this specific five-level teal palette is optimal. It is a
choice, validated by the reference implementation and by the readability tests in this repo — not
a published standard.

## 14. Open questions

1. **Glow vs no-glow.** We keep a quantised bloom. If a future platform cannot reproduce it
   faithfully at small sizes, the design should drop it rather than approximate it with a
   gradient.
2. **Dithering a moving field.** Pixel-art guidance says never dither a moving sprite; here the
   dot field *is* the form. The rule that survives is: never dither a *translation* — a moving
   card must not shimmer. Any moving object gets flat levels, not dither.
3. **Reduced-motion default.** Should the companion ship still by default, or animate until the OS
   says otherwise? There is no OS check today and no still mode: the renderer always animates.
   Choose one before claiming accessibility.
