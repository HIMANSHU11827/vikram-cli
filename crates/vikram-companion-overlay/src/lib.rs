//! The Vikram companion as a desktop presence: a transparent sphere on a layer-shell surface that takes input
//! on the sphere alone.
//!
//! # What this crate is
//!
//! `vikram-companion` draws the sphere into a CPU buffer and knows nothing about a display.
//! `vikram-companion-overlay` is the display: one `zwlr_layer_surface_v1` in the overlay layer,
//! `wl_shm`-backed, redrawn at 60 fps, with no window decorations and no keyboard focus.
//!
//! # The surface, exactly
//!
//! * Layer `Overlay`, namespace `vikram-companion`, exclusive zone `0`: nothing moves out of its way.
//! * Keyboard interactivity `None`; the input region is the sphere's own rect and nothing else, so
//!   a click anywhere else in the panel passes through to whatever is underneath.
//! * Buffer `WL_SHM_FORMAT_ARGB8888`, premultiplied, with the unlit pixels at alpha 0.
//! * Size: the composed panel, [`panel::PANEL_WIDTH`] × [`panel::PANEL_HEIGHT`] (or the sphere's
//!   own square when that is larger).
//! * Placement uses layer-shell margins, not a moving surface: layer-shell has no absolute
//!   position request, and margins are the one mechanism every wlroots compositor honours.
//!
//! # The one interactive part: the sphere
//!
//! The input region is [`drag::sphere_input`] — the sphere's disc plus a few pixels of grab margin,
//! clipped below the bubble's tail — and [`drag`] owns every rule that hangs off it: a left press
//! inside it starts a drag, motion carries the panel to the pointer with the margins recomputed
//! each frame, and the release pins the spot. A double click (two presses within
//! [`drag::DOUBLE_CLICK_MS`] and [`drag::DOUBLE_CLICK_SLOP`], no drag between them) drops the pin
//! and docks the sphere bottom-right again. The bubble, the card and the rest of the panel stay
//! click-through this round.//!
//! In cursor mode a drag switches the run to docked placement at the drop point — the sphere
//! stays where it was put instead of following the pointer again — and writes the same point to
//! the pin file, so the next `--mode docked` run starts there. `--reset-pin` ignores and deletes
//! that file; see [`pin`] for the format.
//!
//! ## Why the anchor is `TOP|LEFT` and not none
//!
//! The brief asked for no anchors, which is the correct way to say "I do not want to be attached
//! to an edge" — but a layer surface with no anchors cannot be positioned either: Hyprland lays an
//! unanchored surface out in the middle of the output and ignores both margins
//! (`src/render/Renderer.cpp`, `arrangeLayerArray`, v0.57.2: `box.x = bounds.x + ((bounds.width /
//! 2) - (box.width / 2))`, and the margin block below it only applies to an anchored edge). So the
//! surface anchors `TOP|LEFT` and carries the target position as `left`/`top` margins, which is
//! deterministic to the pixel and identical on every wlroots compositor. The sphere still floats
//! free: no edge follows it, because only one axis of each anchor pair is set and the margin is
//! recomputed every frame.
//!
//! # Where the pointer comes from
//!
//! Hyprland's IPC, in [`hypr`]: `mousemove` events on `.socket2.sock` when the compositor sends
//! them, a `cursorpos` command on `.socket.sock` at ~125 Hz otherwise. If neither answers, the
//! overlay says so once and docks to the bottom-right corner rather than pretending to follow a
//! pointer it cannot see.
//!
//! # Where the mood comes from
//!
//! [`surface::Source`] names two producers that end at the same handler. With `--connect`,
//! [`bridge`] follows the event stream `vikram link serve` already publishes on
//! `ws://127.0.0.1:7717/events`; with `Source::Channel`, `vikram companion` hands over the bus of
//! the runtime it booted, already projected, over a channel in this process — no port and no
//! token. Both map onto [`vikram_companion::CompanionState`]: a running turn or tool thinks, an
//! approval or a question is upset because the runtime is waiting on a person, an error is upset
//! for a couple of seconds, a shutdown is tired. `speaking` and `listening` are not the feed's to
//! say — a host that owns the audio in-process (`vikram companion`) feeds them through
//! [`voice::VoiceLevels`] on the [`surface::Spec`]; with no producer at all, or with a server
//! that is not running, the sphere idles and one line on stderr says why; no state is invented.
//!
//! # The panel
//!
//! The surface is no longer the sphere's own square. It is one 560 × 420 panel ([`panel`]) that
//! holds the sphere in its bottom-right corner, one speech bubble directly above it with its tail
//! nearest the sphere, and at most one card above the bubble. The sphere's corner is the anchor,
//! so both modes place the sphere where they always did; the rest of the panel floats up and to
//! the left of it and stays transparent. Only the sphere's rect takes input, so the panel can be
//! decorated without ever stealing a click from the window underneath.
//!
//! Assistant text streams into the bubble at the rate `docs/design/ui-language.md` §6 names —
//! 38 characters a second for speech, with punctuation pauses — and a plan event draws a bullet
//! card that the next plan replaces. [`stream`] owns that; it is pure, like [`bridge`].
//!
//! # When it is on screen
//!
//! [`presence`] owns the idle clock: after [`presence::IDLE_AFTER`] of quiet the sphere fades out
//! over [`presence::EXIT_DURATION`], and the host stops drawing frames. The layer surface stays
//! mapped and transparent — it is never unmapped or recreated — and the first event wakes it with
//! an entrance. A running turn or tool, an approval or a question, an upset that has not expired,
//! an open bubble, and a press on the sphere all count as busy or as activity, and wake it.
//!
//! `--entrance` chooses that entrance (`materialize`, `crt`, `drop`, or `none` for the static
//! start). The mode is fixed at launch: there is no signal handler that switches modes at
//! runtime, so a mode change that does happen (cursor mode degrading to docked because the
//! pointer is unavailable) is carried by the position spring, and the entrance is not replayed.
//!
//! # No compositor, no window
//!
//! There is no fallback renderer and no invisible success. If `zwlr_layer_shell_v1` is missing,
//! [`surface::run`] returns an error that names the missing global and points at the two
//! alternatives (gtk4-layer-shell, or an XWayland override-redirect window).

#![forbid(unsafe_code)]

pub mod args;
pub mod bridge;
pub mod buffer;
pub mod drag;
pub mod gateway_v2;
pub mod hypr;
pub mod instance;
pub mod layout;
pub mod mode;
pub mod panel;
pub mod pin;
pub mod presence;
pub mod spring;
pub mod stream;
pub mod voice;

#[cfg(target_os = "linux")]
pub mod surface;

#[cfg(target_os = "linux")]
mod run;
#[cfg(target_os = "linux")]
pub use run::run;

/// The renderer's body form, look and scale, re-exported for [`surface::Spec`] builders: a host
/// describing a surface names the drawn body without depending on the renderer crate
/// directly (the way `vikram-cli` depends only on this overlay crate).
pub use vikram_companion::{Form, Look, Size};

use layout::Config;

/// The renderer's sphere radius for a UI `unit`.
///
/// This mirrors `crates/vikram-companion/src/lib.rs` (`(unit * 0.15).clamp(28.0, 140.0)`), which is
/// where the sphere's radius is decided; the window has to be sized from the same number or the
/// sphere would be clipped or lost in padding.
pub fn sphere_radius(unit: f32) -> f64 {
    let unit = if unit.is_finite() && unit > 0.0 {
        unit
    } else {
        args::DEFAULT_UNIT
    };
    (unit as f64 * 0.15).clamp(28.0, 140.0)
}

/// Renderer cells above the globe's top that the HUD stack (emote glyph, readout panel)
/// reaches: the readout's panel top sits twenty cells above the globe's top from the centre,
/// brackets included, and the emote's glyph seventeen; twenty-two leaves a cell or two of
/// slop for the radius rounding. Cells at the drawing's own pitch, not a pixel guess, so the
/// headroom grows with the unit exactly like the drawing it has to hold.
pub const HUD_HEADROOM_CELLS: f64 = 22.0;

/// Extra logical pixels *per side* the automatic window leaves for the HUD stack, past the
/// plain [`args::WINDOW_PADDING`] that surrounds every side. Per side, because the globe is
/// centred in its frame: a single lump added to the side would land only half of it above
/// the centre, which is how the readout's brackets used to slice off at the frame's top row
/// while the arithmetic looked right on paper. Mirrors the renderer's LED pitch
/// (`4 · round((unit / 110 · 1.3) / 4)`, clamped like its own) — the same kind of deliberate
/// mirror as [`sphere_radius`], and for the same reason: the window must be sized from the
/// drawing's numbers or the HUD is clipped by the frame it was drawn into, which is exactly
/// how the emote used to vanish in the overlay while rendering fine in tests.
pub fn sphere_headroom(unit: f32) -> f64 {
    let cell_px = sphere_cell_px(unit);
    (HUD_HEADROOM_CELLS * cell_px - args::WINDOW_PADDING).max(0.0)
}

/// The renderer's LED pitch in logical pixels for a UI `unit` (`4 · round((unit / 110 ·
/// 1.3) / 4)`, clamped like its own): the mirror [`sphere_headroom`] sizes the frame
/// from, extracted so reticle placement can seat the hotspot in the same cells the
/// renderer drew it in.
pub fn sphere_cell_px(unit: f32) -> f64 {
    let unit = if unit.is_finite() && unit > 0.0 {
        unit
    } else {
        args::DEFAULT_UNIT
    };
    let steps = ((f64::from(unit) / 110.0 * 1.3) / 4.0)
        .round()
        .clamp(1.0, 64.0);
    4.0 * steps
}

/// The side of the square window, in logical pixels.
pub fn window_side(unit: f32, explicit: Option<u32>) -> u32 {
    match explicit {
        Some(side) => side.max(args::MIN_SIZE),
        None => {
            let wanted = 2.0 * sphere_radius(unit)
                + 2.0 * args::WINDOW_PADDING
                + 2.0 * sphere_headroom(unit);
            (wanted.ceil() as u32).max(args::MIN_SIZE)
        }
    }
}

/// The overlay's layout settings for a given unit and optional explicit window side.
pub fn layout_for(unit: f32, explicit: Option<u32>) -> Config {
    Config {
        window: window_side(unit, explicit) as f64,
        ..Config::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_window_holds_the_sphere_with_padding() {
        let radius = sphere_radius(args::DEFAULT_UNIT);
        let side = window_side(args::DEFAULT_UNIT, None);
        assert_eq!(radius, 51.0);
        assert!(side as f64 >= 2.0 * radius + 2.0 * args::WINDOW_PADDING);
    }

    #[test]
    fn the_window_leaves_headroom_above_the_globe_for_the_hud() {
        // The readout panel tops out twenty renderer cells above the globe's top (radius +
        // 20 cells from centre, brackets included; measured 132 px above centre at the
        // default unit). The globe is *centred* in its frame, so headroom added to the side
        // lands half above the centre and half below it: each side needs 22*4 - 16 = 72 px
        // past the plain padding for the top to clear. (A first cut added the whole 64 px to
        // the side, putting only 32 px above the centre, and the smoke frames showed the
        // readout's brackets sliced off at row 0.)
        assert_eq!(sphere_headroom(args::DEFAULT_UNIT), 72.0);
        assert_eq!(window_side(args::DEFAULT_UNIT, None), 278);
        assert_eq!(
            window_side(args::DEFAULT_UNIT, Some(300)),
            300,
            "an explicit size still wins; a cramped frame clips the HUD honestly"
        );

        // And the drawing proves it: a readout at the default size lights rows below the
        // frame's top edge — nothing touches row 0.
        let side = window_side(args::DEFAULT_UNIT, None);
        let frame = vikram_companion::render(
            &vikram_companion::CompanionState {
                readout: vikram_companion::Readout::Heart,
                readout_age: 0.3,
                t: 1.0,
                ..Default::default()
            },
            side,
            side,
            args::DEFAULT_UNIT,
        );
        let topmost = (0..side)
            .find(|&y| {
                frame.pixels[(y * side * 4) as usize..((y + 1) * side * 4) as usize]
                    .iter()
                    .any(|&b| b != 0)
            })
            .expect("the readout is drawn");
        assert!(
            topmost > 4,
            "the readout's top sits inside the frame at row {topmost}"
        );
    }

    #[test]
    fn the_default_window_renders_a_full_frame() {
        let side = window_side(args::DEFAULT_UNIT, None);
        let frame = vikram_companion::render(
            &vikram_companion::CompanionState::default(),
            side,
            side,
            args::DEFAULT_UNIT,
        );
        assert_eq!(frame.pixels.len(), (side * side * 4) as usize);
    }

    #[test]
    fn the_radius_is_clamped_at_both_ends() {
        assert_eq!(sphere_radius(1.0), 28.0);
        assert_eq!(sphere_radius(10_000.0), 140.0);
        assert_eq!(sphere_radius(f32::NAN), 51.0);
    }

    #[test]
    fn an_explicit_size_overrides_the_renderer_sizing() {
        let side = window_side(args::DEFAULT_UNIT, Some(300));
        assert_eq!(side, 300, "got {side}");
        assert_eq!(
            layout_for(args::DEFAULT_UNIT, Some(300)).window,
            side as f64
        );
    }

    #[test]
    fn a_tiny_explicit_size_is_lifted_to_the_floor() {
        assert!(window_side(args::DEFAULT_UNIT, Some(4)) >= args::MIN_SIZE);
    }

    #[test]
    fn the_sphere_cell_pitch_mirrors_the_renderer_led_pitch() {
        assert_eq!(sphere_cell_px(args::DEFAULT_UNIT), 4.0);
        assert_eq!(sphere_cell_px(1.0), 4.0, "one four-pixel step is the floor");
        assert_eq!(
            sphere_cell_px(10_000_000.0),
            256.0,
            "64 steps is the ceiling"
        );
        assert_eq!(
            sphere_cell_px(f32::NAN),
            sphere_cell_px(args::DEFAULT_UNIT),
            "a non-finite unit reads as the default, like the renderer"
        );
    }
}
