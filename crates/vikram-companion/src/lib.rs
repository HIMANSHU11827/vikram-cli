//! A CPU renderer for the Vikram companion, the sphere that is the face of the desktop UI.
//!
//! Everything here is pure `std`: it draws into an in-memory RGBA8 buffer, so a test can assert
//! on pixels without a display, a GPU or a window. Both bodies share one LED grid: the
//! golden-spiral [`Form::Sphere`] and the HUD [`Form::Cursor`] reticle.
//!
//! # The drawing model
//!
//! A cell is `P = 4·round((unit / 110 · 1.3) / 4)` device pixels wide and holds one LED: the lit
//! dot is the cell's top-left `3P/4` square, leaving a `P/4` gap. Writes are brightest-wins, so
//! overlapping dots never darken each other, and a cell that no dot touched stays fully
//! transparent.
//!
//! Levels are palette indices, not free colours. A finished frame therefore contains only the
//! five [`PALETTE`] colours and transparent pixels. Bloom is applied in level space and
//! re-quantised, which is why a glow can deepen a gap to a darker teal but can never invent a
//! colour that is not in the palette.
//!
//! The reference also paints the panel behind the LED grid — every untouched cell in the dark
//! gap colour. A frame here leaves those cells transparent instead, so the same picture
//! composites over whatever the desktop is underneath; the caller's window decides the backing.
//!
//! # What drives the body
//!
//! [`CompanionState`] is the whole input. The reference reads a wider object — a pointer position
//! to look at, a squash spring from bounces, an act with its own clock — and this API has no
//! pointer, no locomotion and no performance script, so those terms are constant here: the
//! globe looks straight ahead (the look terms are zero), it is never squashed, and a mood stands
//! in for the act that would have produced it.

#![forbid(unsafe_code)]

mod bloom;
mod cursor;
mod emote;
mod entrance;
mod font;
mod grid;
mod mood;
mod sphere;

pub mod bubble;
pub mod card;

use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::path::Path;

pub use bubble::{BubbleSize, BubbleState, TailSide, bubble_size, render_bubble};
pub use card::{CardBody, CardRects, CardState, Rect, card_rects, render_card};
pub use mood::Mood;

use grid::Grid;

/// Device pixels per cell for the companion panels. The sphere derives its pitch from the caller's
/// UI unit and lands here at the typical desktop scale, so a panel and the sphere share an LED
/// size on screen.
pub const PANEL_CELL: u16 = 4;

/// The five LED levels, darkest first. Nothing else is ever written to a frame.
pub const PALETTE: [[u8; 3]; 5] = [
    [4, 16, 18],
    [14, 92, 96],
    [40, 196, 184],
    [120, 255, 226],
    [230, 255, 250],
];

/// Which body to draw.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Form {
    /// The golden-spiral point sphere: Vikram's full-size presence.
    Sphere,
    /// A HUD reticle: the small form used as a pointer.
    Cursor,
}

/// Scale of the body: the small form halves the sphere's radius.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Size {
    /// The full radius.
    Default,
    /// Half the radius. The dot set follows the radius: under nine cells the sphere draws 260
    /// points instead of 520, which is the small form at the typical desktop scale.
    Small,
}

/// How the sphere arrives on screen. Every variant ends on the same frame: at `entrance_t = 1`
/// the render is byte-identical to [`Entrance::None`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Entrance {
    /// No entrance: the settled body.
    #[default]
    None,
    /// Dots pop in from the heart outward, ordered by the Bayer dither.
    Materialize,
    /// A bright scanline sweeps top to bottom, revealing the cells behind it.
    Crt,
    /// The globe falls in, squashes on contact and settles.
    Drop,
}

impl Entrance {
    /// How long the entrance runs. The design language's entrance window is 180–320 ms; a 60 fps
    /// caller advances `entrance_t` by `16.7 / duration_ms` each sample.
    pub const fn duration_ms(self) -> u16 {
        match self {
            Entrance::None => 0,
            Entrance::Materialize => 260,
            Entrance::Crt => 240,
            Entrance::Drop => 280,
        }
    }
}

/// A small reaction glyph drawn above the sphere. The glyph is one 5×7 font character; brightness
/// carries the fade, so nothing leaves the palette.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Emote {
    /// No glyph.
    #[default]
    None,
    /// A question mark: "thinking about it".
    Ask,
    /// An asterisk: an idea.
    Idea,
    /// A dash: a note taken.
    Note,
    /// A tilde: music, or a hmm.
    Music,
    /// A cross: something went wrong.
    Error,
}

impl Emote {
    /// The 5×7 character that stands for this reaction.
    pub(crate) const fn glyph(self) -> &'static str {
        match self {
            Emote::None => " ",
            Emote::Ask => "?",
            Emote::Idea => "*",
            Emote::Note => "-",
            Emote::Music => "~",
            Emote::Error => "x",
        }
    }
}

/// One frame's worth of input. `t` is seconds since the animation started.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CompanionState {
    /// Seconds since the animation started. Drives spin, breath and the heartbeat.
    pub t: f32,
    pub form: Form,
    pub size: Size,
    pub mood: Mood,
    /// The voice's envelope, 0..1. Above zero the body is talking: the level becomes
    /// `0.3 + speaking·0.9`, so a talking sphere never drops below 0.3.
    pub speaking: f32,
    /// The microphone's envelope, 0..1. Above zero (and with nobody talking) the body listens.
    pub listening: f32,
    /// The thinking flag: spin 1.6 rad/s, level 0.25 and the ten-cell scan arc.
    pub thinking: bool,
    /// One frame with the lid fully shut, kept for callers that only have a flag. A non-zero
    /// [`CompanionState::blink_t`] takes precedence over it; with both at rest the lid is open.
    pub blink: bool,
    /// The lid's closure, 0 open → 1 shut: 0 means "use `blink`".
    pub blink_t: f32,
    /// Which entrance the sphere is playing. The cursor form ignores it: a pointer has no
    /// entrance.
    pub entrance: Entrance,
    /// Progress of the entrance, 0..1. At 1 (the default) the frame is the neutral one.
    pub entrance_t: f32,
    /// The reaction glyph above the sphere.
    pub emote: Emote,
    /// The glyph's fade, 0 invisible → 1 fully lit. Fade in over 90 ms, out over 150 ms.
    pub emote_t: f32,
    /// The value of `t` on the frame the mood changed. A caller that switches mood MUST stamp
    /// this (and set [`CompanionState::prev_mood`]) so the heart, scale and ripple blend instead of
    /// jumping. Left at its default, no blending happens.
    pub mood_changed_at: f32,
    /// The mood the stamped change came from.
    pub prev_mood: Mood,
    /// Freeze spin, ripple, breath and the thinking scan while keeping the palette, the heart's
    /// explicit blink and the mood's colour and shape. A plain `bool` defaulting to `false`, so a
    /// serializer that meets a state from before this field existed can leave it unset.
    pub reduced_motion: bool,
}

impl Default for CompanionState {
    fn default() -> Self {
        Self {
            t: 0.0,
            form: Form::Sphere,
            size: Size::Default,
            mood: Mood::Neutral,
            speaking: 0.0,
            listening: 0.0,
            thinking: false,
            blink: false,
            blink_t: 0.0,
            entrance: Entrance::None,
            entrance_t: 1.0,
            emote: Emote::None,
            emote_t: 0.0,
            mood_changed_at: f32::NEG_INFINITY,
            prev_mood: Mood::Neutral,
            reduced_motion: false,
        }
    }
}

/// An RGBA8 frame. Unlit pixels are transparent; lit pixels carry an opaque palette colour.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Frame {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
}

impl Frame {
    /// Write the frame as a binary PPM (P6), dropping alpha.
    ///
    /// A buffer that is not a whole number of RGBA pixels is written anyway: the bytes that are
    /// there become pixels and any short tail is black, so a mis-sized frame is a bad picture
    /// rather than a panic on `pixel[..3]`.
    pub fn save_ppm(&self, path: impl AsRef<Path>) -> io::Result<()> {
        let mut out = BufWriter::new(File::create(path)?);
        write!(out, "P6\n{} {}\n255\n", self.width, self.height)?;
        let wanted = (self.width as usize)
            .saturating_mul(self.height as usize)
            .saturating_mul(3);
        let mut rgb = Vec::with_capacity(wanted);
        for pixel in self.pixels.chunks(4) {
            match pixel.get(..3) {
                Some(rgb_bytes) => rgb.extend_from_slice(rgb_bytes),
                None => rgb.extend_from_slice(&[0, 0, 0]),
            }
        }
        rgb.resize(wanted, 0);
        out.write_all(&rgb)?;
        out.flush()
    }
}

/// Render one frame at `width × height` device pixels. `unit` is the caller's UI scale
/// (340 is the typical desktop value) and drives both the sphere radius and the LED pitch.
pub fn render(state: &CompanionState, width: u32, height: u32, unit: f32) -> Frame {
    let unit = if unit.is_finite() && unit > 0.0 {
        unit
    } else {
        340.0
    };
    let cell = cell_pixels(unit);
    let mut grid = Grid::new(width, height, cell);
    let scene = Scene::new(state, unit, cell);

    match state.form {
        Form::Sphere => {
            sphere::draw(&mut grid, &scene);
            entrance::apply(&mut grid, &scene);
            emote::draw(&mut grid, &scene);
        }
        Form::Cursor => cursor::draw(&mut grid, &scene),
    }
    bloom::apply(&mut grid);
    grid.into_frame()
}

/// The most four-pixel steps one LED cell may take: 64 steps is a 256 px pitch, past which a single
/// cell is larger than a bubble's type and a frame is nothing but gaps.
pub const MAX_CELL_STEPS: f32 = 64.0;

/// The LED pitch: a multiple of four, so the 3-part dot and its 1-part gap stay square at every
/// scale the UI hands us. `unit / 110 · 1.3` is the wanted pixel size; rounding it to a whole
/// four keeps the subpixel grid aligned, and the step count is clamped to `1..=MAX_CELL_STEPS` so
/// the pitch is always `4..=256` however large a unit the caller asks for.
fn cell_pixels(unit: f32) -> i32 {
    let steps = ((unit / 110.0 * 1.3) / 4.0)
        .round()
        .clamp(1.0, MAX_CELL_STEPS);
    4 * steps as i32
}

/// Everything the two bodies read, precomputed once per frame so the formulas live in one place.
pub(crate) struct Scene {
    pub(crate) t: f32,
    /// The globe's radius in cells.
    pub(crate) radius: f32,
    pub(crate) spin: f32,
    pub(crate) pitch: f32,
    /// How deep the ripple runs: the voice level while talking or listening, 0.7 while hyped,
    /// 0.12 at rest.
    pub(crate) wavy: f32,
    /// Radians per second of the pole-to-pole ripple band: 9 while talking, 3 otherwise.
    pub(crate) ripple_speed: f32,
    /// The voice level `v`, 0..1.
    pub(crate) level: f32,
    pub(crate) thinking: bool,
    pub(crate) talking: bool,
    pub(crate) listening: bool,
    /// The lid's closure, 0 open → 1 shut, from `blink_t` or the `blink` flag.
    pub(crate) blink_t: f32,
    /// Breath amplitude: 3 % asleep, 1.5 % awake.
    pub(crate) breath: f32,
    pub(crate) entrance: Entrance,
    pub(crate) entrance_t: f32,
    pub(crate) emote: Emote,
    pub(crate) emote_t: f32,
    pub(crate) tweaks: mood::Tweaks,
}

impl Scene {
    pub(crate) fn new(state: &CompanionState, unit: f32, cell: i32) -> Self {
        let t = state.t;
        // A stamped mood change blends from the previous mood's parameters over 120 ms; without a
        // stamp the target mood's values stand, which is the pre-animation behaviour.
        let target = mood::tweaks(state.mood);
        let blend = mood_blend(t, state.mood_changed_at);
        let tweaks = if blend >= 1.0 {
            target
        } else {
            mood::blend(mood::tweaks(state.prev_mood), target, blend)
        };
        let thinking = state.thinking || state.mood == Mood::Thinking;
        let talking = state.speaking > 0.0;
        let listening = !talking && state.listening > 0.0;
        // Reduced motion freezes the animation clock, not the state: mood, voice, blink and
        // entrance are read exactly as before, but every term that would move with time sees
        // `t = 0`. Mood blending still uses the caller's real `t`, so a stamped change keeps the
        // same starting point it would have had at full motion.
        let animation_t = if state.reduced_motion { 0.0 } else { t };

        // The voice level: the real envelope while talking, the heard level while listening, a
        // flat 0.25 while thinking and a slow breath otherwise.
        let level = if talking {
            (0.3 + state.speaking * 0.9).clamp(0.0, 1.0)
        } else if listening {
            clamp01(state.listening)
        } else if thinking {
            0.25
        } else {
            0.12 + 0.05 * (animation_t * 1.4).sin()
        };

        // Spin: slow at rest, 1.6 thinking, 3 while hyped, all but stopped asleep.
        let rate = if thinking {
            1.6
        } else if tweaks.hype {
            3.0
        } else if tweaks.sleepy {
            0.1
        } else {
            0.32
        };

        let wavy = if state.reduced_motion {
            0.0
        } else if talking || listening {
            level
        } else {
            tweaks.wavy
        };

        // A continuous closure beats the flag when the caller supplies one; the flag is the old
        // one-frame shutter and stays a full close.
        let blink_t = if state.blink_t > 0.0 {
            clamp01(state.blink_t)
        } else if state.blink {
            1.0
        } else {
            0.0
        };

        let radius = (unit * 0.15).clamp(28.0, 140.0)
            * if state.size == Size::Small { 0.5 } else { 1.0 }
            / cell as f32;

        // Dizzy is a wobble in the pitch, not a faster spin.
        let pitch = if tweaks.wobble == 0.0 || state.reduced_motion {
            sphere::PITCH
        } else {
            sphere::PITCH + (animation_t * 9.0).sin() * tweaks.wobble
        };

        Self {
            t: animation_t,
            radius,
            spin: if state.reduced_motion {
                0.0
            } else {
                rate * animation_t
            },
            pitch,
            wavy,
            ripple_speed: if talking { 9.0 } else { 3.0 },
            level,
            thinking,
            talking,
            listening,
            blink_t,
            breath: if state.reduced_motion {
                0.0
            } else {
                tweaks.breath
            },
            entrance: state.entrance,
            entrance_t: state.entrance_t,
            emote: state.emote,
            emote_t: state.emote_t,
            tweaks,
        }
    }

    /// How far the lid is open, 0 shut → 1 wide open. `blink_t` is a closure amount, so the middle
    /// of a blink is a half-shut heart rather than a second shape.
    pub(crate) fn lid(&self) -> f32 {
        (1.0 - self.blink_t).clamp(0.0, 1.0)
    }
}

/// The blend factor for a mood change stamped at `changed_at`: 0 before the stamp, 1 once the
/// 120 ms window is over. A default stamp of negative infinity means "never blend".
fn mood_blend(t: f32, changed_at: f32) -> f32 {
    let elapsed = t - changed_at;
    if !elapsed.is_finite() || elapsed >= MOOD_BLEND_SECONDS {
        return 1.0;
    }
    if elapsed <= 0.0 {
        return 0.0;
    }
    let local = (elapsed / MOOD_BLEND_SECONDS).clamp(0.0, 1.0);
    1.0 - (1.0 - local).powi(3)
}

/// The mood transition window: 120 ms of eased blend.
const MOOD_BLEND_SECONDS: f32 = 0.120;

pub(crate) fn clamp01(value: f32) -> f32 {
    if value.is_finite() {
        value.clamp(0.0, 1.0)
    } else {
        0.0
    }
}

#[cfg(test)]
mod lib_tests {
    use super::*;

    #[test]
    fn a_frame_whose_buffer_is_not_whole_pixels_still_saves() {
        let path =
            std::env::temp_dir().join(format!("vikram-ppm-{}-short.ppm", std::process::id()));
        // Two pixels' worth of buffer with one stray byte: `pixel[..3]` on the last chunk would
        // have panicked here.
        let frame = Frame {
            width: 2,
            height: 1,
            pixels: vec![1, 2, 3, 4, 5, 6],
        };
        frame
            .save_ppm(&path)
            .expect("a short buffer is a bad picture, not a panic");
        let saved = std::fs::read(&path).expect("the file was written");
        let _ = std::fs::remove_file(&path);

        assert_eq!(&saved[..11], b"P6\n2 1\n255\n");
        assert_eq!(
            &saved[11..],
            &[1, 2, 3, 0, 0, 0],
            "one whole pixel, then black for the short tail"
        );
    }

    #[test]
    fn the_led_pitch_is_bounded_at_both_ends() {
        assert_eq!(cell_pixels(1.0), 4, "one step is the floor");
        assert_eq!(cell_pixels(10_000_000.0), 256, "64 steps is the ceiling");
        for unit in [1.0, 64.0, 340.0, 2_000.0, 1e30] {
            let cell = cell_pixels(unit);
            assert!(
                (4..=256).contains(&cell) && cell % 4 == 0,
                "unit {unit} wants a {cell} px cell, and a cell is 4·steps"
            );
        }
    }
}

#[cfg(test)]
mod tests;
