# Companion behaviour specification

> **Superseded for the shipping overlay.** The user chose direct copy of Roamies' UI/code/assets
> over the clean-room plan. The live desktop companion now runs the copied Roamies UI in
> `crates/vikram-overlay/ui` (AGPL-3.0, see [`README.md`](README.md) and `NOTICE-ROAMIES.md`),
> bridged to Vikram's gateway/tools via `ui/vikram-shim.js` + `ui/vikram-bridge.js`. This file
> remains as the legacy reference for the pure-Rust `vikram-companion-v2` renderer, which is no
> longer the default target (`VIKRAM_COMPANION_V2=1` only).

This is the clean-room contract for the companion redesign. It states what the companion does in
observable terms so it can be implemented and tested without copying another project's code or
assets.

## 1. Look model

A **look** selects one of five LED levels (darkest to brightest). Geometry, dither, motion and
bloom are independent of the look; only the RGB values of the five levels change.

- `Look::Vikram` is the default and preserves the original palette byte-for-byte:
  `[[4,16,18],[14,92,96],[40,196,184],[120,255,226],[230,255,250]]`.
- Seven additional original looks ship initially: `Ember`, `Tide`, `Orchid`, `Glacier`, `Solar`,
  `Rose`, `Cobalt`.
- Names parse case-insensitively with surrounding whitespace ignored.
- Every frame produced under a look contains only that look's five opaque colours plus fully
  transparent pixels. A look never changes alpha, geometry or timing.
- The renderer entry point reads the look from `CompanionState::look`. Bubble and card renderers
  expose palette-aware `_with` entry points; the original entry points delegate with
  `Look::Vikram`'s palette. Overlay panel composition takes the look explicitly, so bubble,
  card, ink and sphere are recoloured together without moving layout or hit rects.

Acceptance: default sphere and blob frames keep their recorded baseline digests; every look round
trips through its name; every look produces a visually distinct frame against the default and
against every other look; palette-only pixels hold for all looks.

## 2. Body and size model

- `Form` selects the drawn body: `Sphere`, `Blob` and `Cursor` (HUD reticle).
- `Size::Default` uses the full body scale; `Size::Small` halves the body without shrinking the
  frame or panel.
- A compact cursor body remains a HUD reticle with no emote, readout or entrance.
- The window/panel stays globe-sized regardless of body scale or look.

## 3. Motion primitives

- Motion is a pure function of elapsed seconds in `CompanionState`, clamped at rest (`t = 0` or
  settled entrance). No wall-clock reads inside the renderer.
- Shared primitives: spin, breath, ripple, bounce/squash, blink, mood blending and ordered-dither
  reveal.
- `reduced_motion` freezes spin, ripple, breath and the thinking scan while keeping palette, mood
  colour/shape, explicit blink and heart.
- Entrance durations stay in the 180–320 ms band; at `entrance_t = 1` every entrance frame is
  byte-identical to `Entrance::None`.

## 4. Overlay placement and limits

- The layer-shell surface is click-through outside its own input region.
- Existing modes: `Cursor` (floats beside pointer on a spring) and `Docked` (corner or pinned).
- Phase 1 adds top-centre `Capsule` and `Notch` presentations with dynamic input regions sized to
  the visible body and panel.
- `--look` selects the look for both standalone `vikram-companion-overlay` and `vikram companion`
  and is forwarded through `Spec`.

Acceptance: argument parsing accepts all look names case-insensitively, rejects unknown names
with the list of valid names, reports missing values, and defaults to `vikram`; dumped frames
honour the selected look.

## 5. Pending phases

The following behaviours are scoped for later phases and are not yet implemented:

- Reply stream cards, ink/annotation drawing and icon set.
- Voice loop states and microphone/speaker UX.
- Approval, policy and interruption flows.
- Memory, skill and automation surfaces.
- Desktop panel, tray and settings controls for every new axis.
- Platform fallbacks, packaging and performance budgets.
