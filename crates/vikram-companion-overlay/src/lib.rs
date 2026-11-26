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
//! for a couple of seconds, a shutdown is tired. Nothing raises `speaking` or `listening` — those
//! need audio, and that is the voice phase's job. With no producer at all, or with a server that is
//! not running, the sphere idles and one line on stderr says why; no state is invented.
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
pub mod hypr;
pub mod instance;
pub mod layout;
pub mod mode;
pub mod panel;
pub mod pin;
pub mod presence;
pub mod spring;
pub mod stream;

#[cfg(target_os = "linux")]
pub mod surface;

use layout::Config;

/// The renderer's largest LED cell in whole four-pixel steps: 64 steps is a 256 px pitch, which is
/// the point past which a single cell outgrows the bubble's own type. Mirrored from
/// `crates/vikram-companion/src/lib.rs` so the sizing here cannot disagree with the drawing there.
const MAX_CELL_STEPS: f32 = 64.0;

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

/// The side of the square window, in logical pixels.
///
/// The result is rounded up to a side the renderer can actually draw (see [`renderable_side`]).
pub fn window_side(unit: f32, explicit: Option<u32>) -> u32 {
    let wanted = match explicit {
        Some(side) => side.max(args::MIN_SIZE),
        None => {
            let wanted = 2.0 * sphere_radius(unit) + 2.0 * args::WINDOW_PADDING;
            (wanted.ceil() as u32).max(args::MIN_SIZE)
        }
    };
    renderable_side(wanted, unit)
}

/// The renderer's LED pitch for a unit, mirroring `crates/vikram-companion/src/lib.rs` `cell_pixels`
/// including its clamp: the steps are bounded to 1..=64 there, so the pitch here is 4..=256.
fn cell_pixels(unit: f32) -> i32 {
    let steps = ((unit / 110.0 * 1.3) / 4.0)
        .round()
        .clamp(1.0, MAX_CELL_STEPS);
    4 * steps as i32
}

/// How many LED cells a `side`-pixel square holds, mirroring `Grid::cell_bounds`.
fn grid_columns(side: u32, unit: f32) -> i32 {
    let cell = cell_pixels(unit);
    let origin = (side / 2) as i32;
    let first = (-origin).div_euclid(cell);
    let last = (side as i32 - 1 - origin).div_euclid(cell);
    last - first + 1
}

/// Round `side` up until the renderer's bloom can composite the frame.
///
/// The bloom pass samples 4×4 cells and indexes `columns / STEP`, so a grid whose cell count is
/// not a multiple of four runs off the end of its texel row — `crates/vikram-companion/src/bloom.rs`
/// floors where its own doc comment says `ceil`. That is an upstream defect, not a rule of the
/// renderer; until it is fixed, the overlay asks for a size that does not trip it (at most a
/// handful of pixels wider than the sphere needs).
pub fn renderable_side(side: u32, unit: f32) -> u32 {
    let mut side = side.max(args::MIN_SIZE);
    let budget = 4 * cell_pixels(unit).max(4) as u32 + 4;
    for _ in 0..budget {
        if grid_columns(side, unit) % 4 == 0 {
            return side;
        }
        side += 1;
    }
    side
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
        assert!(side < 160, "the default window grew to {side}");
    }

    #[test]
    fn the_default_window_renders_without_tripping_the_bloom_pass() {
        let side = window_side(args::DEFAULT_UNIT, None);
        assert_eq!(grid_columns(side, args::DEFAULT_UNIT) % 4, 0);
        let frame = vikram_companion::render(
            &vikram_companion::CompanionState::default(),
            side,
            side,
            args::DEFAULT_UNIT,
        );
        assert_eq!(frame.pixels.len(), (side * side * 4) as usize);
    }

    #[test]
    fn every_rendered_size_is_a_multiple_of_four_cells() {
        for unit in [90.0, 180.0, 340.0, 700.0, 1500.0] {
            for wanted in [40, 97, 134, 220, 301, 640] {
                let side = renderable_side(wanted, unit);
                assert_eq!(
                    grid_columns(side, unit) % 4,
                    0,
                    "unit {unit} wanted {wanted} got {side}"
                );
                assert!(side >= wanted);
            }
        }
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
        assert!((300..304).contains(&side), "got {side}");
        assert_eq!(
            layout_for(args::DEFAULT_UNIT, Some(300)).window,
            side as f64
        );
    }

    #[test]
    fn a_tiny_explicit_size_is_lifted_to_the_floor() {
        assert!(window_side(args::DEFAULT_UNIT, Some(4)) >= args::MIN_SIZE);
    }
}
