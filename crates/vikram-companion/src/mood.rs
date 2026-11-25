//! Mood is a lookup table of the reference's expression triggers, not a state machine.
//!
//! In Roamies the sphere reads a single `st` object whose flags come from the agent layer: the
//! mode (`talk` / `listen` / `think`), the act playing (`hype`, `upset`, …) and the voice's
//! feeling (`sad`, `shout`, …). Our public API folds those into [`Mood`] plus the speaking,
//! listening, thinking and blink fields, so each variant here names exactly which reference flag
//! it stands in for. Every field is a value the reference uses literally; nothing is invented.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mood {
    /// No act and no feeling: spin 0.32 rad/s, the idle ripple 0.12, a heart of `0.17 + v·0.07`.
    Neutral,
    /// `face.happy > 0.5`. The globe ignores it; only the cursor form draws its sparkle arc.
    Happy,
    /// The upset act (and the `angry` feeling). A tremor of `sin(48t)·0.35` cells.
    Upset,
    /// `face.dizzy > 0.5`. No spin change: the pitch wobbles `±0.3 rad` at `9 rad/s`.
    Dizzy,
    /// `mode: 'think'`, the same as the [`CompanionState::thinking`](crate::CompanionState::thinking)
    /// flag: level 0.25, spin 1.6 rad/s, the 10-cell scan arc.
    Thinking,
    /// The `sad` feeling: the heart shrinks to 0.75 of its radius.
    Sad,
    /// The `tired` feeling: the heart shrinks to 0.75, like [`Mood::Sad`].
    Tired,
    /// `sleepy > 0.5`: spin 0.1 rad/s, breath `±3 %`, heart `0.1 · radius`.
    Sleepy,
    /// The `shout` feeling, which sets `face.set('surprised')`: the lid is forced open and the
    /// heart is 1.25× taller (`wide`), with the angry tremor.
    Shout,
    /// The hype act: spin 3 rad/s, ripple 0.7, heart 1.25×, cursor ring pulse.
    Hype,
}

/// The reference flags a mood switches on, resolved once per frame.
pub(crate) struct Tweaks {
    /// The hype act: faster spin, a fixed 0.7 ripple, a bigger heart, a pulsing reticle.
    pub(crate) hype: bool,
    /// `sleepy > 0.5`: a slower spin, a deeper breath and a heart that dims to a dot.
    pub(crate) sleepy: bool,
    /// `wide > 0.5` (a surprised face): the heart grows taller and the lid opens.
    pub(crate) wide: bool,
    /// The cursor form's sparkle arc.
    pub(crate) happy: bool,
    /// An act is playing (upset or hype): the reticle turns even in silence, as a mood without a
    /// clock never tells us when the act's tremor phase ends.
    pub(crate) act: bool,
    /// Cell offset added to every point, `sin(48t) · tremor`.
    pub(crate) tremor: f32,
    /// Radians added to the pitch, `sin(9t) · wobble`.
    pub(crate) wobble: f32,
    /// The heart's radius as a fraction of the globe's: 0.17 awake, 0.1 asleep.
    pub(crate) heart_base: f32,
    /// How much the voice adds to that fraction: 0.07 awake, 0 asleep.
    pub(crate) heart_voice: f32,
    /// The heart's size multiplier: 1.25 hyped, 0.75 sad or tired, 1 otherwise.
    pub(crate) heart_scale: f32,
    /// Breath amplitude: 3 % asleep, 1.5 % awake.
    pub(crate) breath: f32,
    /// The idle ripple depth: 0.7 hyped, 0.12 otherwise.
    pub(crate) wavy: f32,
}

/// A mood change's numeric parameters, interpolated over the 120 ms window. The discrete accents —
/// the wide lid, the sparkle, the clockwork spin — switch with the target mood, because they are
/// state, not a position; the heart, its scale, the breath and the ripple are what blend.
pub(crate) fn blend(from: Tweaks, to: Tweaks, k: f32) -> Tweaks {
    let k = crate::clamp01(k);
    let lerp = |a: f32, b: f32| a + (b - a) * k;
    Tweaks {
        tremor: lerp(from.tremor, to.tremor),
        wobble: lerp(from.wobble, to.wobble),
        heart_base: lerp(from.heart_base, to.heart_base),
        heart_voice: lerp(from.heart_voice, to.heart_voice),
        heart_scale: lerp(from.heart_scale, to.heart_scale),
        breath: lerp(from.breath, to.breath),
        wavy: lerp(from.wavy, to.wavy),
        ..to
    }
}

fn base() -> Tweaks {
    Tweaks {
        hype: false,
        sleepy: false,
        wide: false,
        happy: false,
        act: false,
        tremor: 0.0,
        wobble: 0.0,
        heart_base: 0.17,
        heart_voice: 0.07,
        heart_scale: 1.0,
        breath: 0.015,
        wavy: 0.12,
    }
}

pub(crate) fn tweaks(mood: Mood) -> Tweaks {
    match mood {
        Mood::Neutral | Mood::Thinking => base(),
        Mood::Happy => Tweaks {
            happy: true,
            ..base()
        },
        Mood::Upset => Tweaks {
            act: true,
            tremor: 0.35,
            ..base()
        },
        Mood::Dizzy => Tweaks {
            wobble: 0.3,
            ..base()
        },
        Mood::Sad | Mood::Tired => Tweaks {
            heart_scale: 0.75,
            ..base()
        },
        Mood::Sleepy => Tweaks {
            sleepy: true,
            heart_base: 0.1,
            heart_voice: 0.0,
            breath: 0.03,
            ..base()
        },
        Mood::Shout => Tweaks {
            wide: true,
            tremor: 0.35,
            ..base()
        },
        Mood::Hype => Tweaks {
            hype: true,
            act: true,
            heart_scale: 1.25,
            wavy: 0.7,
            ..base()
        },
    }
}
