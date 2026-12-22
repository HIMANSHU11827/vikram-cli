# Vikram companion — clean-room behaviour port

This directory records the behaviour contract for the companion redesign. It is an independent
Rust implementation: no source, art, font, sound, or copy from Roamies is copied into this
repository. Roamies is AGPL-3.0; Vikram is MIT/Apache-2.0. The study of Roamies is limited to
observable behaviour (motion, timing, layout, interaction and state transitions), re-expressed in
this repository's own design vocabulary, code and original assets.

## Boundary rules

- **Read for behaviour, never copy.** Inspect running behaviour or source only to understand what
  a user sees and when. Do not paste code, string literals, comments, palette tokens, look names,
  sprites, images, fonts, sounds or animations into Vikram.
- **Original names and assets.** Every look, palette, glyph, sound, icon and property name in
  Vikram is chosen here. Names such as Roamies' character looks are not reused.
- **Original drawing code.** The renderer stays the zero-dependency, palette-only CPU LED grid in
  `crates/vikram-companion` with `#![forbid(unsafe_code)]`. New effects are implemented as level
  space transforms, dither masks or grid geometry, not by importing external drawing code.
- **Additive by default.** Existing public APIs and the default `Look::Vikram` palette keep their
  output byte-identical unless a change is an explicit, tested redesign step.
- **Document evidence.** Each ported behaviour lands with tests that assert observable outcomes
  and a note in [`behaviour-spec.md`](behaviour-spec.md) mapping the behaviour to its contract.

## Plan

The port proceeds in phases; see [`behaviour-spec.md`](behaviour-spec.md) for the behaviour
inventory and acceptance rules.

| Phase | Scope | Status |
|-------|-------|--------|
| 0 | Clean-room policy, docs, frame snapshot harness | In progress |
| 1 | Look/palette model, size model, motion primitives, capsule/notch modes, panel look wiring | In progress |
| 2 | Reply stream, cards, ink, icons | Planned |
| 3 | Voice loop UX and push-to-talk surface | Planned |
| 4 | Policy and approval flows | Planned |
| 5 | Memory, skills and automation surfaces | Planned |
| 6 | Desktop panel, tray, settings integration | Planned |
| 7 | Platform fallbacks, packaging, performance | Planned |

## Related docs

- [`docs/companion.md`](../companion.md) — current desktop companion operating guide.
- [`docs/design/companion.md`](../design/companion.md) — implementation map.
- [`docs/design/ui-language.md`](../design/ui-language.md) — palette, dither and motion rules.
