//! Pixel-level behaviour. Every test names a consequence a viewer would notice, and every
//! number in an assertion is the reference's number, not a measurement of whatever we happened
//! to render.

use crate::cursor::{BRACKET_FROM, BRACKET_TO, RING, SEGMENTS, TIP, segment_lit};
use crate::sphere::{DOTS, DOTS_SMALL, SMALL_DOT_GATE, dither_pass, heart_shape, points};
use crate::{
    CompanionState, Emote, Entrance, Form, Frame, Look, Mood, PALETTE, READOUT_DUR, Readout, Scene,
    Size, render,
};

const W: u32 = 480;
const H: u32 = 480;
const UNIT: f32 = 340.0;
/// The LED pitch at `UNIT`: `4 · round((340 / 110 · 1.3) / 4)`.
const CELL: i32 = 4;
/// `clamp(unit · 0.15, 28, 140) / cell`: the globe's radius in cells, 51 px / 4.
const RADIUS: f32 = 12.75;

fn frame_of(state: &CompanionState) -> Frame {
    render(state, W, H, UNIT)
}

fn scene_of(state: &CompanionState) -> Scene {
    Scene::new(state, UNIT, CELL)
}

/// The palette index a pixel carries, or `None` when it is transparent.
fn level_at(frame: &Frame, x: u32, y: u32) -> Option<u8> {
    let offset = ((y * frame.width + x) * 4) as usize;
    let pixel = &frame.pixels[offset..offset + 4];
    if pixel[3] == 0 {
        return None;
    }
    PALETTE
        .iter()
        .position(|entry| entry[..] == pixel[..3])
        .map(|index| index as u8)
}

/// The level of a cell, read from the middle of its dot.
fn cell_of(frame: &Frame, x: i32, y: i32) -> Option<u8> {
    let px = frame.width as i32 / 2 + x * CELL + CELL / 2;
    let py = frame.height as i32 / 2 + y * CELL + CELL / 2;
    if px < 0 || py < 0 || px >= frame.width as i32 || py >= frame.height as i32 {
        return None;
    }
    level_at(frame, px as u32, py as u32)
}

/// Cells whose dot is lit at `at_least` or brighter.
fn lit_cells(frame: &Frame, at_least: u8) -> usize {
    let half_w = frame.width as i32 / CELL / 2;
    let half_h = frame.height as i32 / CELL / 2;
    let mut count = 0;
    for y in -half_h..half_h {
        for x in -half_w..half_w {
            if cell_of(frame, x, y).is_some_and(|level| level >= at_least) {
                count += 1;
            }
        }
    }
    count
}

/// Mean palette level of the lit pixels whose distance from the centre is inside `from..to`,
/// measured in cells.
fn mean_level_in(frame: &Frame, from: f32, to: f32) -> f32 {
    let cell = CELL as f32;
    let mut total = 0.0;
    let mut count = 0.0;
    for px in 0..frame.width {
        for py in 0..frame.height {
            let dx = (px as f32 - frame.width as f32 / 2.0) / cell;
            let dy = (py as f32 - frame.height as f32 / 2.0) / cell;
            let distance = (dx * dx + dy * dy).sqrt();
            if distance < from || distance > to {
                continue;
            }
            if let Some(level) = level_at(frame, px, py) {
                total += level as f32;
                count += 1.0;
            }
        }
    }
    if count == 0.0 { 0.0 } else { total / count }
}

/// Pixels whose colour differs between two frames.
fn changed_pixels(left: &Frame, right: &Frame) -> usize {
    left.pixels
        .chunks(4)
        .zip(right.pixels.chunks(4))
        .filter(|(a, b)| a != b)
        .count()
}

fn bounding_box(frame: &Frame, at_least: u8) -> (u32, u32, u32, u32) {
    let mut left = u32::MAX;
    let mut top = u32::MAX;
    let mut right = 0;
    let mut bottom = 0;
    for y in 0..frame.height {
        for x in 0..frame.width {
            if level_at(frame, x, y).is_some_and(|level| level >= at_least) {
                left = left.min(x);
                top = top.min(y);
                right = right.max(x);
                bottom = bottom.max(y);
            }
        }
    }
    if left > right {
        return (0, 0, 0, 0);
    }
    (left, top, right - left + 1, bottom - top + 1)
}

/// The cell row carrying the most top-level LEDs. A CRT sweep line is a whole row of them, so it
/// beats the heart's five cells and names itself.
fn brightest_row(frame: &Frame) -> i32 {
    let half_w = frame.width as i32 / CELL / 2;
    let half_h = frame.height as i32 / CELL / 2;
    let mut best = (0usize, 0i32);
    for y in -half_h..half_h {
        let mut count = 0;
        for x in -half_w..half_w {
            if cell_of(frame, x, y) == Some(4) {
                count += 1;
            }
        }
        if count > best.0 {
            best = (count, y);
        }
    }
    best.1
}

/// Lit cells inside a band of cell rows, inclusive.
fn lit_in_rows(frame: &Frame, top: i32, bottom: i32, at_least: u8) -> usize {
    let half_w = frame.width as i32 / CELL / 2;
    let mut count = 0;
    for y in top..=bottom {
        for x in -half_w..half_w {
            if cell_of(frame, x, y).is_some_and(|level| level >= at_least) {
                count += 1;
            }
        }
    }
    count
}

#[test]
fn the_palette_is_the_reference_five_levels() {
    // The sidekick's `pal`: five teals, darkest first. Level 0 is the gap colour, never a dot.
    assert_eq!(
        PALETTE,
        [
            [4, 16, 18],
            [14, 92, 96],
            [40, 196, 184],
            [120, 255, 226],
            [230, 255, 250],
        ],
        "the palette is the reference's five levels, in order"
    );
}

#[test]
fn the_spiral_has_the_reference_point_counts() {
    assert_eq!(DOTS, 520, "the full globe is 520 points");
    assert_eq!(DOTS_SMALL, 260, "the sparse globe is 260 points");
    for (count, sphere) in [(DOTS, points(false)), (DOTS_SMALL, points(true))] {
        assert_eq!(sphere.len(), count);
        for point in sphere {
            let length = (point[0] * point[0] + point[1] * point[1] + point[2] * point[2]).sqrt();
            assert!(
                (length - 1.0).abs() < 1e-4,
                "every spiral point sits on the unit sphere, saw radius {length}"
            );
        }
    }
    // The gate is the radius in cells, not a size flag: under nine cells the sparse set is used.
    let full = scene_of(&CompanionState {
        t: 0.0,
        ..Default::default()
    });
    let small = scene_of(&CompanionState {
        t: 0.0,
        size: Size::Small,
        ..Default::default()
    });
    assert!(
        (full.radius - RADIUS).abs() < 1e-4,
        "the globe's radius is 51 px / 4, saw {} cells",
        full.radius
    );
    assert!(
        (small.radius - RADIUS / 2.0).abs() < 1e-6,
        "the small form halves the radius: {} cells",
        small.radius
    );
    assert!(
        full.radius >= SMALL_DOT_GATE && small.radius < SMALL_DOT_GATE,
        "at the desktop scale the small form is the one under the gate: {} and {} cells",
        full.radius,
        small.radius
    );
}

#[test]
fn a_sphere_draws_its_dots_as_lit_cells() {
    // 520 points on a 12.75-cell globe overlap heavily: the near hemisphere is mostly solid and
    // the far hemisphere only shows through the dither, so the distinct lit cells are fewer than
    // the dots but of the same order. The point is that every dot lands inside the disc.
    let state = CompanionState {
        t: 0.0,
        ..Default::default()
    };
    let frame = frame_of(&state);
    let lit = lit_cells(&frame, 1);
    assert!(
        (DOTS / 2..=DOTS + 96).contains(&lit),
        "520 dots land in at most one cell each, plus the heart's 49 and the pool's few: saw {lit}"
    );
    // Every dot lands inside the disc: the picture is at most one radius wide and never reaches
    // above the globe. (Below it, the projector's pool extends the bounding box — that is the
    // next test.)
    let (_, top, wide, _) = bounding_box(&frame, 1);
    let reach = (2.0 * RADIUS * CELL as f32 * 1.06) as u32;
    assert!(
        wide <= reach,
        "the globe is at most two radii wide: {wide} px inside {reach}"
    );
    let above = H / 2 - top;
    assert!(
        above <= reach / 2,
        "nothing reaches above the globe: {above} px over a {RADIUS}-cell radius"
    );
}

#[test]
fn every_pixel_is_from_the_palette_or_transparent() {
    let state = CompanionState {
        t: 3.25,
        mood: Mood::Hype,
        speaking: 0.7,
        ..Default::default()
    };
    let frame = frame_of(&state);
    for y in 0..frame.height {
        for x in 0..frame.width {
            let offset = ((y * frame.width + x) * 4) as usize;
            let pixel = &frame.pixels[offset..offset + 4];
            let transparent = pixel[3] == 0 && pixel[..3] == [0, 0, 0];
            let in_palette = pixel[3] == 255 && PALETTE.iter().any(|entry| entry[..] == pixel[..3]);
            assert!(
                transparent || in_palette,
                "pixel ({x}, {y}) is {pixel:?}, which is neither transparent nor a palette colour"
            );
        }
    }
}

#[test]
fn a_cell_is_a_three_by_three_dot_with_a_one_subpixel_gap() {
    let frame = frame_of(&CompanionState {
        t: 0.0,
        form: Form::Cursor,
        ..Default::default()
    });
    let cx = frame.width as i32 / 2;
    let cy = frame.height as i32 / 2;
    // The heart's centre cell: its 3×3 dot is lit…
    for (dx, dy) in [(0, 0), (2, 0), (0, 2), (2, 2)] {
        assert_eq!(
            level_at(&frame, (cx + dx) as u32, (cy + dy) as u32),
            Some(4),
            "the dot covers its cell's top-left 3×3 subpixels, ({dx}, {dy}) is missing"
        );
    }
    // …and the right and bottom subpixel rows are the gap.
    for (dx, dy) in [(3, 0), (0, 3), (3, 3)] {
        assert_eq!(
            level_at(&frame, (cx + dx) as u32, (cy + dy) as u32),
            None,
            "the cell's fourth subpixel row is gap, ({dx}, {dy}) is lit"
        );
    }
}

#[test]
fn the_heart_is_the_brightest_thing_in_the_frame() {
    let state = CompanionState {
        t: 1.0,
        ..Default::default()
    };
    let frame = frame_of(&state);
    let (radius, tall) = heart_shape(&scene_of(&state));
    assert_eq!((radius, tall), (2, 2), "the idle heart is 2 cells across");
    assert_eq!(
        cell_of(&frame, 0, 0),
        Some(4),
        "the heart's core is the top level"
    );
    let core = mean_level_in(&frame, 0.0, RADIUS * 0.35);
    let rim = mean_level_in(&frame, RADIUS * 0.78, RADIUS * 1.02);
    assert!(
        core > rim + 0.6,
        "the lit heart should outshine the limb: core {core:.2}, rim {rim:.2}"
    );
    // The globe itself never reaches the top level; that is the heart's alone.
    for y in -RADIUS as i32..=RADIUS as i32 {
        for x in -RADIUS as i32..=RADIUS as i32 {
            if (x as f32).hypot(y as f32) < 4.0 {
                continue;
            }
            assert_ne!(
                cell_of(&frame, x, y),
                Some(4),
                "cell ({x}, {y}) is a shell dot at the heart's own level"
            );
        }
    }
}

#[test]
fn the_heart_follows_the_look() {
    fn heart_centroid_x(state: &CompanionState) -> f32 {
        let frame = frame_of(state);
        let half = (frame.width as i32 / CELL) / 2;
        let (mut total, mut count) = (0i32, 0i32);
        for y in -half..half {
            for x in -half..half {
                if cell_of(&frame, x, y) == Some(4) {
                    total += x;
                    count += 1;
                }
            }
        }
        assert!(count > 0, "the heart must be drawn");
        total as f32 / count as f32
    }
    let right = CompanionState {
        t: 1.0,
        look_x: 1.0,
        ..Default::default()
    };
    let left = CompanionState {
        t: 1.0,
        look_x: -1.0,
        ..Default::default()
    };
    let centred = CompanionState {
        t: 1.0,
        ..Default::default()
    };
    assert!(
        heart_centroid_x(&right) > 1.0,
        "looking right moves the heart right of centre"
    );
    assert!(
        heart_centroid_x(&left) < -1.0,
        "looking left moves the heart left of centre"
    );
    assert!(
        heart_centroid_x(&centred).abs() < 0.5,
        "no look keeps the heart centred"
    );
}

#[test]
fn the_globe_turns_toward_the_look() {
    let right = CompanionState {
        t: 1.0,
        look_x: 1.0,
        look_y: 1.0,
        ..Default::default()
    };
    let left = CompanionState {
        t: 1.0,
        look_x: -1.0,
        look_y: -1.0,
        ..Default::default()
    };
    let differing = changed_pixels(&frame_of(&right), &frame_of(&left));
    assert!(
        differing > 100,
        "opposite looks turn the globe to a visibly different frame ({differing} pixels)"
    );
}

#[test]
fn squash_widens_and_shortens_the_globe() {
    let plain = CompanionState {
        t: 1.0,
        ..Default::default()
    };
    let wide = CompanionState {
        t: 1.0,
        squash: 1.0,
        ..Default::default()
    };
    let tall = CompanionState {
        t: 1.0,
        squash: -1.0,
        ..Default::default()
    };
    // bounding_box reports (left, top, width, height).
    let (_, _, pw, ph) = bounding_box(&frame_of(&plain), 1);
    let (_, _, ww, wh) = bounding_box(&frame_of(&wide), 1);
    let (_, _, tw, th) = bounding_box(&frame_of(&tall), 1);
    assert!(
        ww > pw,
        "a positive squash stretches the globe wider: plain {pw}, squashed {ww}"
    );
    assert!(
        wh < ph,
        "a positive squash shortens the globe: plain {ph}, squashed {wh}"
    );
    assert!(
        tw < pw,
        "a negative squash narrows the globe again: plain {pw}, squashed {tw}"
    );
    // Against the wide globe rather than the plain one: the projector pool under the globe
    // is not squashed, so it pins the plain frame's bottom row and ties the heights there.
    assert!(
        th > wh,
        "a negative squash stretches it taller than a positive one: wide {wh}, tall {th}"
    );
}

#[test]
fn spin_rates_are_the_references() {
    use crate::spin_rate;
    assert_eq!(spin_rate(Mood::Neutral, false), 0.32, "rest");
    assert_eq!(spin_rate(Mood::Neutral, true), 1.6, "thinking by flag");
    assert_eq!(spin_rate(Mood::Thinking, false), 1.6, "thinking by mood");
    assert_eq!(spin_rate(Mood::Hype, false), 3.0, "hype whirls");
    assert_eq!(spin_rate(Mood::Sleepy, false), 0.1, "asleep all but stops");
    assert_eq!(
        spin_rate(Mood::Hype, true),
        1.6,
        "thinking outranks hype, as the frame computation always did"
    );
}

#[test]
fn accumulated_spin_turns_without_snapping() {
    // The reference accumulates yaw (`spin += rate * dt`), so switching mode changes the
    // speed, never the angle. A caller who accumulates passes spin_yaw; the angle is then
    // the caller's, whatever the clock says.
    let early = CompanionState {
        t: 10.0,
        accumulate_spin: true,
        spin_yaw: 1.0,
        ..Default::default()
    };
    let later = CompanionState {
        t: 10.0,
        accumulate_spin: true,
        spin_yaw: 2.0,
        ..Default::default()
    };
    let differing = changed_pixels(&frame_of(&early), &frame_of(&later));
    assert!(
        differing > 100,
        "different accumulated yaw draws a turned globe at the same t ({differing} pixels)"
    );
    // And the accumulated angle does not move with t alone: same yaw, later clock, still
    // differs only by the other t-driven terms (breath/ripple), which is the caller's clock
    // to advance when it chooses.
    let same_yaw_later = CompanionState {
        t: 100.0,
        accumulate_spin: true,
        spin_yaw: 1.0,
        ..Default::default()
    };
    assert_eq!(
        scene_of(&same_yaw_later).yaw,
        1.0,
        "yaw is the accumulated angle, not rate*t"
    );
}

#[test]
fn the_small_form_is_half_the_radius_and_uses_the_sparse_dots() {
    let full = CompanionState {
        t: 0.0,
        size: Size::Default,
        ..Default::default()
    };
    let small = CompanionState {
        size: Size::Small,
        ..full
    };
    let full_frame = frame_of(&full);
    let small_frame = frame_of(&small);
    let (_, _, full_wide, full_high) = bounding_box(&full_frame, 2);
    let (_, _, small_wide, small_high) = bounding_box(&small_frame, 2);
    let wide_ratio = small_wide as f32 / full_wide as f32;
    let high_ratio = small_high as f32 / full_high as f32;
    // A half-cell of quantisation on a 12.75-cell radius is already 4 % of the ratio, so the
    // tolerance is wider than it was: the radius itself is exact (asserted above).
    assert!(
        (wide_ratio - 0.5).abs() < 0.06 && (high_ratio - 0.5).abs() < 0.06,
        "the small form is half the radius: width ratio {wide_ratio:.3}, height ratio {high_ratio:.3} \
         (full {full_wide}×{full_high}, small {small_wide}×{small_high})"
    );
    let small_lit = lit_cells(&small_frame, 1);
    let full_lit = lit_cells(&full_frame, 1);
    assert!(
        small_lit <= DOTS_SMALL && full_lit > small_lit,
        "the small form has {DOTS_SMALL} dots to the full form's {DOTS}: saw {small_lit} and \
         {full_lit} lit cells"
    );
}

#[test]
fn speaking_raises_the_brightness_of_the_sphere() {
    let quiet = CompanionState {
        t: 1.7,
        ..Default::default()
    };
    let loud = CompanionState {
        speaking: 0.8,
        ..quiet
    };
    let quiet_total: u32 = {
        let frame = frame_of(&quiet);
        (0..frame.height)
            .flat_map(|y| (0..frame.width).map(move |x| (x, y)))
            .filter_map(|(x, y)| level_at(&frame, x, y))
            .map(u32::from)
            .sum()
    };
    let loud_total: u32 = {
        let frame = frame_of(&loud);
        (0..frame.height)
            .flat_map(|y| (0..frame.width).map(move |x| (x, y)))
            .filter_map(|(x, y)| level_at(&frame, x, y))
            .map(u32::from)
            .sum()
    };
    assert!(
        loud_total > quiet_total + quiet_total / 10,
        "speaking lifts the whole sphere: quiet total {quiet_total}, speaking total {loud_total}"
    );
}

#[test]
fn the_voice_level_is_the_reference_mapping() {
    let rest = scene_of(&CompanionState {
        t: 0.0,
        ..Default::default()
    });
    assert!(
        (rest.level - 0.12).abs() < 1e-6,
        "at rest the level is the slow breath, 0.12 at t = 0, saw {}",
        rest.level
    );

    let talking = scene_of(&CompanionState {
        t: 0.0,
        speaking: 0.5,
        ..Default::default()
    });
    assert!(
        (talking.level - 0.75).abs() < 1e-6,
        "talking maps the envelope to 0.3 + v·0.9 = 0.75, saw {}",
        talking.level
    );
    let hush = scene_of(&CompanionState {
        t: 0.0,
        speaking: 1e-6,
        ..Default::default()
    });
    assert!(
        (hush.level - 0.3).abs() < 1e-3,
        "a talking sphere never drops below the 0.3 floor, saw {}",
        hush.level
    );
    assert!(
        (hush.wavy - hush.level).abs() < 1e-6,
        "the ripple amplitude is the voice level while talking"
    );
    assert_eq!(hush.ripple_speed, 9.0, "talking speeds the ripple to 9");

    let listening = scene_of(&CompanionState {
        t: 0.0,
        listening: 0.4,
        ..Default::default()
    });
    assert!(
        (listening.level - 0.4).abs() < 1e-6,
        "listening uses the heard level as it is, saw {}",
        listening.level
    );
    assert_eq!(
        listening.ripple_speed, 3.0,
        "listening keeps the resting ripple speed"
    );

    let thinking = scene_of(&CompanionState {
        t: 0.0,
        thinking: true,
        ..Default::default()
    });
    assert_eq!(thinking.level, 0.25, "thinking holds the level at 0.25");
}

#[test]
fn the_spin_rates_are_the_reference_rates() {
    let spin_at = |state: &CompanionState| scene_of(state).yaw;
    let base = CompanionState {
        t: 2.0,
        ..Default::default()
    };
    assert!(
        (spin_at(&base) - 0.64).abs() < 1e-5,
        "idle turns 0.32 rad/s"
    );
    assert!(
        (spin_at(&CompanionState {
            thinking: true,
            ..base
        }) - 3.2)
            .abs()
            < 1e-5,
        "thinking turns 1.6 rad/s, five times the idle rate"
    );
    assert!(
        (spin_at(&CompanionState {
            mood: Mood::Hype,
            ..base
        }) - 6.0)
            .abs()
            < 1e-5,
        "hype turns 3 rad/s"
    );
    assert!(
        (spin_at(&CompanionState {
            mood: Mood::Sleepy,
            ..base
        }) - 0.2)
            .abs()
            < 1e-5,
        "a sleeping globe turns 0.1 rad/s"
    );
    // Dizzy is a wobble, not a faster spin: the pitch swings ±0.3 rad at 9 rad/s.
    let dizzy = scene_of(&CompanionState {
        t: 0.5,
        mood: Mood::Dizzy,
        ..base
    });
    assert!(
        (dizzy.yaw - 0.16).abs() < 1e-5,
        "dizzy keeps the idle spin, saw {}",
        dizzy.yaw
    );
    let expected = -0.42 + (9.0f32 * 0.5).sin() * 0.3;
    assert!(
        (dizzy.pitch - expected).abs() < 1e-5,
        "dizzy pitches to {expected}, saw {}",
        dizzy.pitch
    );
}

#[test]
fn thinking_spins_faster_than_idle() {
    // Deterministic measurement: render the same state 40 ms apart and count the pixels whose
    // colour changed. Idle turns 0.32 rad/s, so 40 ms moves a dot by well under a cell; thinking
    // turns five times as fast and rewrites most of the sphere, and also sweeps the scan arc.
    let step = 0.04;
    let idle_before = CompanionState {
        t: 2.0,
        ..Default::default()
    };
    let idle_after = CompanionState {
        t: 2.0 + step,
        ..idle_before
    };
    let thinking_before = CompanionState {
        thinking: true,
        ..idle_before
    };
    let thinking_after = CompanionState {
        t: 2.0 + step,
        ..thinking_before
    };
    let idle_changed = changed_pixels(&frame_of(&idle_before), &frame_of(&idle_after));
    let thinking_changed = changed_pixels(&frame_of(&thinking_before), &frame_of(&thinking_after));
    assert!(
        thinking_changed > idle_changed * 2,
        "thinking should churn the frame: idle changed {idle_changed} pixels in 40 ms, thinking \
         changed {thinking_changed}"
    );
}

#[test]
fn the_scan_arc_orbits_two_cells_out() {
    // Ten cells trail a 3.2 rad/s sweep two cells outside the globe, the leading three at the top
    // level. At t = 0 the first cell sits exactly on the +x axis.
    let thinking = CompanionState {
        t: 0.0,
        thinking: true,
        ..Default::default()
    };
    let idle = CompanionState {
        t: 0.0,
        ..Default::default()
    };
    let lit = cell_of(&frame_of(&thinking), 15, 0);
    assert_eq!(
        lit,
        Some(4),
        "the arc's head is two cells outside the globe, at cell ({}, 0)",
        RADIUS + 2.0
    );
    let quiet = cell_of(&frame_of(&idle), 15, 0);
    assert!(
        quiet.is_none_or(|level| level < 4),
        "an idle globe draws no arc at that cell, saw {quiet:?}"
    );
}

#[test]
fn the_bloom_fills_a_hole_in_a_saturated_core() {
    // The glow is a quarter-resolution copy of the *cell* grid added at 0.55. A hole inside an
    // otherwise solid top-level block is the one place a transparent cell can carry it: its
    // 4×4-cell texel averages 15/16, so the glow (0.516) passes the one-level gate.
    let mut grid = crate::grid::Grid::new(192, 192, CELL);
    for y in 4..20 {
        for x in 4..20 {
            if (x, y) != (12, 12) {
                grid.put(x, y, 4.0);
            }
        }
    }
    assert_eq!(grid.cell_level(12, 12), crate::grid::TRANSPARENT);
    crate::bloom::apply(&mut grid);
    assert_eq!(
        grid.cell_level(12, 12),
        1,
        "the glow lights the hole at the darkest teal"
    );
    assert_eq!(
        grid.cell_level(20, 20),
        crate::grid::TRANSPARENT,
        "a corner four cells past the block stays clear"
    );
    assert_eq!(
        grid.cell_level(8, 8),
        4,
        "a lit core cell is not dimmed by its own glow"
    );
}

#[test]
fn an_odd_sized_frame_renders_without_indexing_past_its_cells() {
    // Regression: the bloom's texel count floored `columns / 4` while the composite indexed
    // `(columns - 1) / 4`, so a frame whose cell count was not a multiple of four (134 px at
    // unit 340 is 33 cells) indexed past the end of its own buffer.
    let state = crate::CompanionState {
        t: 1.25,
        ..crate::CompanionState::default()
    };
    for (width, height) in [(134, 134), (138, 138), (131, 137), (150, 134)] {
        let frame = crate::render(&state, width, height, 340.0);
        assert_eq!(frame.width, width);
        assert_eq!(frame.height, height);
        assert_eq!(frame.pixels.len(), (width * height * 4) as usize);
        let lit = frame
            .pixels
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|pixel| pixel[3] != 0)
            .count();
        assert!(lit > 0, "the sphere still draws at {width}x{height}");
    }
}

#[test]
fn the_back_face_is_dithered_to_exactly_half() {
    let mut passed = 0;
    for y in 0..4 {
        for x in 0..4 {
            if dither_pass(x, y) {
                passed += 1;
            }
        }
    }
    assert_eq!(passed, 8, "eight of the sixteen dither cells clear 0.5");
}

#[test]
fn the_projector_pool_lights_the_floor_under_the_globe() {
    // The pool is an ellipse 1.3 radii below the body, three cells tall and 1.5 radii wide,
    // gated by the same dither as the back face.
    let sphere = frame_of(&CompanionState {
        t: 0.0,
        ..Default::default()
    });
    let pool_row = (RADIUS * 1.3).round() as i32;
    let mut lit = 0;
    for y in pool_row - 1..=pool_row + 1 {
        for x in -3..=3 {
            if cell_of(&sphere, x, y).is_some() {
                lit += 1;
            }
        }
    }
    assert!(
        lit >= 4,
        "the projector leaves a pool of light under the globe, saw {lit} lit cells on the floor band"
    );
    let reticle = frame_of(&CompanionState {
        t: 0.0,
        form: Form::Cursor,
        ..Default::default()
    });
    let mut below = 0;
    for y in 6..20 {
        for x in -8..=8 {
            if cell_of(&reticle, x, y).is_some() {
                below += 1;
            }
        }
    }
    assert_eq!(
        below, 0,
        "the reticle is a pointer and casts no pool, saw {below} lit cells below it"
    );
}

#[test]
fn the_cursor_form_draws_a_ring_not_a_sphere() {
    let state = CompanionState {
        t: 0.0,
        form: Form::Cursor,
        ..Default::default()
    };
    let frame = frame_of(&state);
    let mut interior = 0;
    let mut annulus = 0;
    for y in 0..frame.height {
        for x in 0..frame.width {
            if !level_at(&frame, x, y).is_some_and(|level| level >= 2) {
                continue;
            }
            let dx = (x as f32 - frame.width as f32 / 2.0) / CELL as f32;
            let dy = (y as f32 - frame.height as f32 / 2.0) / CELL as f32;
            let distance = (dx * dx + dy * dy).sqrt();
            if distance < 2.5 {
                interior += 1;
            } else if (RING - 0.6..RING + 0.6).contains(&distance) {
                annulus += 1;
            }
        }
    }
    assert!(
        annulus > interior * 3 && annulus > 60,
        "the reticle is a ring at {RING} cells: {annulus} bright pixels in the annulus, {interior} \
         in the interior"
    );
}

#[test]
fn the_ring_keeps_three_gaps_in_every_sixteen_segments() {
    let lit = (0..SEGMENTS).filter(|i| segment_lit(*i)).count();
    assert_eq!(
        lit,
        SEGMENTS as usize - 12,
        "four gaps of three leave 52 of 64 segments"
    );
    for quadrant in 0..4 {
        let gaps: Vec<i32> = (0..16)
            .map(|i| quadrant * 16 + i)
            .filter(|i| !segment_lit(*i))
            .collect();
        assert_eq!(
            gaps,
            vec![quadrant * 16 + 12, quadrant * 16 + 13, quadrant * 16 + 14],
            "each quadrant drops the three segments just past the diagonal"
        );
    }
}

#[test]
fn the_cursor_brackets_and_hotspot_sit_where_the_reference_puts_them() {
    let frame = frame_of(&CompanionState {
        t: 0.0,
        form: Form::Cursor,
        ..Default::default()
    });
    // Four bracket ticks from 6.4 to 7.4 cells out, on the diagonals.
    assert_eq!(BRACKET_FROM, 6.4);
    assert_eq!(BRACKET_TO, 7.4);
    assert_eq!(cell_of(&frame, 5, 5), Some(2), "the first bracket cell");
    // The hotspot is the pointer's tip, four cells left and seven up, with a three-cell tick
    // running back toward the heart: brightest at the tip.
    assert_eq!(TIP, (4.0, 7.0));
    assert_eq!(cell_of(&frame, -4, -7), Some(4), "the hotspot itself");
    assert_eq!(cell_of(&frame, -4, -6), Some(3), "one step along the tick");
    assert_eq!(cell_of(&frame, -3, -5), Some(3), "two steps along the tick");
}

#[test]
fn the_cursor_heart_grows_spikes_only_above_the_voice_threshold() {
    let quiet = CompanionState {
        t: 0.8,
        form: Form::Cursor,
        speaking: 0.2,
        ..Default::default()
    };
    let loud = CompanionState {
        speaking: 0.4,
        ..quiet
    };
    assert!(
        (scene_of(&loud).level - 0.66).abs() < 1e-6,
        "0.4 of voice is a 0.66 level, above the 0.55 spike threshold"
    );
    assert_eq!(
        cell_of(&frame_of(&quiet), 1, 1),
        None,
        "at 0.48 of level the heart has no diagonal spike"
    );
    assert_eq!(
        cell_of(&frame_of(&loud), 1, 1),
        Some(2),
        "past 0.55 the talk spikes appear on the diagonals"
    );
}

#[test]
fn the_cursor_sparkles_when_happy_and_holds_still_at_rest() {
    let happy = CompanionState {
        t: 0.8,
        form: Form::Cursor,
        mood: Mood::Happy,
        ..Default::default()
    };
    let neutral = CompanionState {
        mood: Mood::Neutral,
        ..happy
    };
    let happy_frame = frame_of(&happy);
    for (x, y) in [(0, -3), (-1, -3), (1, -3), (-2, -2), (2, -2)] {
        assert_eq!(
            cell_of(&happy_frame, x, y),
            Some(3),
            "the happy arc lights cell ({x}, {y})"
        );
    }
    assert!(
        cell_of(&frame_of(&neutral), 0, -3).is_none(),
        "a neutral reticle draws no arc"
    );
    // At rest the reticle does not turn: two moments are the same picture.
    let later = CompanionState { t: 2.4, ..neutral };
    assert_eq!(
        frame_of(&neutral),
        frame_of(&later),
        "an idle reticle holds still"
    );
    let thinking = CompanionState {
        t: 2.4,
        thinking: true,
        ..neutral
    };
    let thinking_before = CompanionState {
        thinking: true,
        ..neutral
    };
    assert_ne!(
        frame_of(&thinking_before),
        frame_of(&thinking),
        "a thinking reticle turns and chases a dot"
    );
    // An act turns it too, even in silence.
    let upset = CompanionState {
        t: 0.8,
        form: Form::Cursor,
        mood: Mood::Upset,
        ..Default::default()
    };
    let upset_later = CompanionState { t: 2.4, ..upset };
    assert_ne!(
        frame_of(&upset),
        frame_of(&upset_later),
        "an upset reticle turns while its act plays"
    );
}

#[test]
fn a_blink_closes_the_heart_to_a_line() {
    let open = CompanionState {
        t: 1.0,
        ..Default::default()
    };
    let shut = CompanionState {
        blink: true,
        ..open
    };
    let (radius, tall) = heart_shape(&scene_of(&shut));
    assert_eq!(tall, 0, "a blink flattens the heart's height to nothing");
    assert_eq!(radius, 2, "the line stays as wide as the open heart");

    let open_frame = frame_of(&open);
    let shut_frame = frame_of(&shut);
    let centre_open = cell_of(&open_frame, 0, 0).unwrap_or(0);
    let centre_shut = cell_of(&shut_frame, 0, 0).unwrap_or(0);
    assert!(
        centre_open >= 3,
        "an open heart is the brightest thing in the frame, saw level {centre_open}"
    );
    assert_eq!(
        centre_shut, 4,
        "the blink line is drawn at the top level, not dimmed away"
    );
    // The line runs two cells either side of the centre and stops there.
    for x in [-2, -1, 0, 1, 2] {
        assert_eq!(
            cell_of(&shut_frame, x, 0),
            Some(4),
            "the shutter is a line through cell ({x}, 0)"
        );
    }
    // The line ends at the heart's radius; the flattened disc's level-2 rim reaches one cell
    // further and no more.
    assert_eq!(
        cell_of(&shut_frame, 3, 0),
        Some(2),
        "the shut disc's rim, not the bright line"
    );
    assert_ne!(
        cell_of(&shut_frame, 4, 0),
        Some(4),
        "nothing of the shutter reaches a cell past the rim"
    );
    assert_ne!(
        cell_of(&shut_frame, 0, 1),
        Some(4),
        "nothing of the heart survives above the line"
    );
}

#[test]
fn the_heart_follows_the_voice_and_the_moods() {
    let at = |mood: Mood, speaking: f32| {
        heart_shape(&scene_of(&CompanionState {
            t: 0.0,
            mood,
            speaking,
            ..Default::default()
        }))
    };
    assert_eq!(at(Mood::Neutral, 0.0), (2, 2), "the idle heart");
    assert_eq!(
        at(Mood::Neutral, 1.0),
        (3, 3),
        "the real voice swells the heart to 0.24 of the radius"
    );
    assert_eq!(
        at(Mood::Sad, 1.0),
        (2, 2),
        "a sad voice shrinks the heart to three quarters"
    );
    assert_eq!(at(Mood::Tired, 1.0), (2, 2), "tired shrinks it too");
    assert_eq!(
        at(Mood::Hype, 1.0),
        (4, 4),
        "hype grows the heart by a quarter"
    );
    assert_eq!(
        at(Mood::Sleepy, 0.0),
        (1, 1),
        "asleep the heart is only a tenth of the radius"
    );
    // A surprised face (the shout feeling) is wide: the heart grows taller than it is wide.
    let (wide, tall) = at(Mood::Shout, 1.0);
    assert_eq!((wide, tall), (3, 4), "a wide face makes the heart taller");
}

#[test]
fn a_mood_shakes_but_does_not_spin_the_wrong_way() {
    let tremor = |mood: Mood| {
        scene_of(&CompanionState {
            t: 0.25,
            mood,
            ..Default::default()
        })
    };
    for mood in [Mood::Upset, Mood::Shout] {
        let state = tremor(mood);
        assert!(state.tweaks.tremor > 0.0, "{mood:?} shakes");
        assert_eq!(state.yaw, 0.32 * 0.25, "{mood:?} keeps the idle spin");
    }
    for mood in [Mood::Neutral, Mood::Happy, Mood::Sad] {
        assert_eq!(tremor(mood).tweaks.tremor, 0.0, "{mood:?} holds still");
    }
}

#[test]
fn rendering_is_deterministic_for_a_fixed_state() {
    let state = CompanionState {
        t: 4.1,
        mood: Mood::Dizzy,
        speaking: 0.42,
        listening: 0.3,
        ..Default::default()
    };
    let first = frame_of(&state);
    // Render something else in between: cached sphere points must not carry state across frames.
    let _other = frame_of(&CompanionState {
        t: 0.0,
        form: Form::Cursor,
        thinking: true,
        ..Default::default()
    });
    let second = frame_of(&state);
    assert_eq!(
        first, second,
        "the same state must produce the same bytes on every render"
    );
}

#[test]
fn reduced_motion_holds_the_frame_still() {
    // Same state, ten seconds apart, with the animation frozen: one picture, byte for byte.
    // Thinking is on because its scan arc is the one term with its own clock.
    let first = CompanionState {
        t: 0.0,
        thinking: true,
        mood: Mood::Hype,
        reduced_motion: true,
        ..Default::default()
    };
    let later = CompanionState { t: 10.0, ..first };
    let scene = scene_of(&first);
    assert_eq!(scene.yaw, 0.0, "reduced motion stops the spin");
    assert_eq!(scene.wavy, 0.0, "reduced motion flattens the ripple");
    assert_eq!(scene.breath, 0.0, "reduced motion stops the breath");
    assert_eq!(scene.t, 0.0, "animated terms see a frozen clock");
    assert_eq!(
        frame_of(&first),
        frame_of(&later),
        "the same reduced-motion state renders the same bytes at t = 0 and t = 10"
    );
}

#[test]
fn full_motion_keeps_moving_at_the_same_two_times() {
    // The control: without the flag the clock is real, so ten seconds is a different picture.
    let first = CompanionState {
        t: 0.0,
        thinking: true,
        mood: Mood::Hype,
        ..Default::default()
    };
    let later = CompanionState { t: 10.0, ..first };
    assert_ne!(
        frame_of(&first),
        frame_of(&later),
        "full motion must differ between t = 0 and t = 10"
    );
}

#[test]
fn a_materialize_reveals_more_dots_as_it_advances() {
    let neutral = frame_of(&CompanionState {
        t: 1.0,
        ..Default::default()
    });
    let at = |entrance_t: f32| {
        let state = CompanionState {
            t: 1.0,
            entrance: Entrance::Materialize,
            entrance_t,
            ..Default::default()
        };
        frame_of(&state)
    };
    let start = at(0.0);
    let middle = at(0.5);
    let end = at(1.0);
    assert_eq!(
        lit_cells(&start, 1),
        0,
        "nothing has materialised at progress zero"
    );
    let start_lit = lit_cells(&start, 1);
    let middle_lit = lit_cells(&middle, 1);
    let end_lit = lit_cells(&end, 1);
    assert!(
        middle_lit > start_lit && end_lit > middle_lit,
        "the picture fills in: {start_lit} → {middle_lit} → {end_lit} lit cells"
    );
    // The first dots are the heart's: a centre cell arrives before the limb does.
    assert!(
        cell_of(&middle, 0, 0).is_some(),
        "the heart is the first thing to materialise"
    );
    let outer = |frame: &Frame| {
        let half = frame.height as i32 / CELL / 2;
        let mut count = 0;
        for y in -half..half {
            for x in 10..20 {
                if cell_of(frame, x, y).is_some() {
                    count += 1;
                }
            }
        }
        count
    };
    assert!(
        outer(&middle) < outer(&end),
        "the limb fills in after the heart: {} outer cells at half, {} at the end",
        outer(&middle),
        outer(&end)
    );
    assert_eq!(
        end, neutral,
        "a finished entrance is the neutral frame exactly"
    );
}

#[test]
fn a_crt_sweep_has_a_bright_scanline_that_moves_down() {
    let neutral = frame_of(&CompanionState {
        t: 1.0,
        ..Default::default()
    });
    let at = |entrance_t: f32| {
        frame_of(&CompanionState {
            t: 1.0,
            entrance: Entrance::Crt,
            entrance_t,
            ..Default::default()
        })
    };
    let early = at(0.3);
    let late = at(0.6);
    let row_early = brightest_row(&early);
    let row_late = brightest_row(&late);
    assert!(
        row_late > row_early,
        "the scanline travels down: row {row_early} at 30 %, row {row_late} at 60 %"
    );
    assert!(
        lit_in_rows(&early, row_early, row_early, 4) >= 8,
        "the line is a row of top-level cells, not a single dot"
    );
    let early_lit = lit_cells(&early, 1);
    let late_lit = lit_cells(&late, 1);
    assert!(
        late_lit > early_lit,
        "the beam reveals the cells behind it: {early_lit} then {late_lit}"
    );
    assert!(lit_cells(&at(0.0), 1) < early_lit, "the sweep starts empty");
    assert_eq!(
        at(1.0),
        neutral,
        "a finished sweep is the neutral frame exactly"
    );
}

#[test]
fn a_drop_squashes_and_lands_on_the_neutral_frame() {
    let neutral = frame_of(&CompanionState {
        t: 1.0,
        ..Default::default()
    });
    let height_at = |entrance_t: f32| {
        let frame = frame_of(&CompanionState {
            t: 1.0,
            entrance: Entrance::Drop,
            entrance_t,
            ..Default::default()
        });
        bounding_box(&frame, 2).3
    };
    let neutral_height = bounding_box(&neutral, 2).3;
    let squashed = height_at(0.0);
    let stretched = height_at(0.35);
    assert!(
        squashed < neutral_height * 4 / 5,
        "the globe arrives squashed: {squashed} px tall against {neutral_height}"
    );
    assert!(
        stretched > neutral_height,
        "the landing overshoots once: {stretched} px tall against {neutral_height}"
    );
    // Two consecutive 60 fps samples of the 280 ms fall are different pictures.
    let sample = 1.0 / 60.0 / 0.280;
    let first = frame_of(&CompanionState {
        t: 1.0,
        entrance: Entrance::Drop,
        entrance_t: 0.4,
        ..Default::default()
    });
    let second = frame_of(&CompanionState {
        t: 1.0,
        entrance: Entrance::Drop,
        entrance_t: 0.4 + sample,
        ..Default::default()
    });
    assert_ne!(first, second, "the drop moves between 60 fps samples");
    assert_eq!(
        frame_of(&CompanionState {
            t: 1.0,
            entrance: Entrance::Drop,
            entrance_t: 1.0,
            ..Default::default()
        }),
        neutral,
        "a landed globe is the neutral frame exactly"
    );
}

#[test]
fn a_blink_closes_the_heart_over_its_closure_amount() {
    let state = CompanionState {
        t: 1.0,
        ..Default::default()
    };
    let height = |closure: f32| {
        heart_shape(&scene_of(&CompanionState {
            blink_t: closure,
            ..state
        }))
        .1
    };
    assert_eq!(height(0.0), 2, "open, the heart is two cells tall");
    assert_eq!(height(1.0), 0, "shut, the heart is a line");
    assert_eq!(height(0.5), 1, "mid-close the heart is half shut");
    // The flag stays a full close, so an old caller's frame is unchanged.
    assert_eq!(
        frame_of(&CompanionState {
            blink: true,
            ..state
        }),
        frame_of(&CompanionState {
            blink_t: 1.0,
            ..state
        }),
        "the compatibility flag and a full closure draw the same frame"
    );
}

#[test]
fn an_emote_glyph_fades_in_above_the_sphere() {
    // The glyph lives entirely above the globe's top edge (cell -13 at this scale).
    let ink = |emote: Emote, emote_t: f32| {
        let frame = frame_of(&CompanionState {
            t: 1.0,
            emote,
            emote_t,
            ..Default::default()
        });
        lit_in_rows(&frame, -26, -14, 1)
    };
    let brightest = |emote: Emote, emote_t: f32| {
        let frame = frame_of(&CompanionState {
            t: 1.0,
            emote,
            emote_t,
            ..Default::default()
        });
        let mut level = 0;
        for y in -26..=-14 {
            for x in -2..=2 {
                if let Some(cell) = cell_of(&frame, x, y) {
                    level = level.max(cell);
                }
            }
        }
        level
    };
    assert_eq!(ink(Emote::Ask, 0.0), 0, "no fade, no glyph");
    assert_eq!(ink(Emote::None, 1.0), 0, "no emote, no glyph");
    let half = ink(Emote::Ask, 0.5);
    let full = ink(Emote::Ask, 1.0);
    assert!(half > 0, "halfway in, the glyph is already there");
    assert_eq!(
        full, half,
        "the fade changes brightness, not the glyph's cells"
    );
    assert_eq!(
        brightest(Emote::Ask, 0.5),
        3,
        "half fade is a level-3 glyph"
    );
    assert_eq!(
        brightest(Emote::Ask, 1.0),
        4,
        "full fade is a level-4 glyph"
    );
    for emote in [
        Emote::Ask,
        Emote::Idea,
        Emote::Note,
        Emote::Music,
        Emote::Error,
    ] {
        assert!(
            ink(emote, 1.0) > 0,
            "{emote:?} draws a glyph above the sphere"
        );
    }
}

#[test]
fn a_readout_draws_a_panel_above_the_sphere() {
    // The panel lives above the globe's top edge (radius 12.75 cells at this scale, so every
    // row from -14 up is clear of the disc) and well clear of the rim a poking dot might reach.
    let plain = CompanionState {
        t: 1.0,
        ..Default::default()
    };
    let heart = CompanionState {
        readout: Readout::Heart,
        readout_age: 0.3,
        ..plain
    };
    let plain_frame = frame_of(&plain);
    let heart_frame = frame_of(&heart);
    let plain_lit = lit_in_rows(&plain_frame, -40, -14, 1);
    let heart_lit = lit_in_rows(&heart_frame, -40, -14, 1);
    assert!(
        heart_lit > plain_lit + 10,
        "a heart readout lights cells above the globe that are absent without it: \
         {plain_lit} without, {heart_lit} with"
    );
    assert_ne!(heart_frame, plain_frame, "the readout changes the frame");
}

#[test]
fn a_readout_is_gone_once_its_duration_has_elapsed() {
    let plain = CompanionState {
        t: 1.0,
        ..Default::default()
    };
    let plain_frame = frame_of(&plain);
    for age in [READOUT_DUR, READOUT_DUR + 0.5] {
        let expired = CompanionState {
            readout: Readout::Heart,
            readout_age: age,
            ..plain
        };
        let expired_frame = frame_of(&expired);
        assert_eq!(
            lit_in_rows(&expired_frame, -40, -14, 1),
            lit_in_rows(&plain_frame, -40, -14, 1),
            "at age {age} no lit cells remain in the readout zone"
        );
        assert_eq!(
            expired_frame, plain_frame,
            "at age {age} the frame is back to the no-readout frame exactly"
        );
    }
}

#[test]
fn different_readouts_draw_different_glyphs() {
    let plain = CompanionState {
        t: 1.0,
        ..Default::default()
    };
    let plain_lit = lit_in_rows(&frame_of(&plain), -40, -14, 1);
    let at = |readout: Readout| {
        frame_of(&CompanionState {
            readout,
            readout_age: 1.0,
            ..plain
        })
    };
    let heart = at(Readout::Heart);
    let flame = at(Readout::Flame);
    assert_ne!(heart, flame, "heart and flame are different pictures");
    let changed = changed_pixels(&heart, &flame);
    assert!(
        changed > 40,
        "heart and flame differ in their glyph cells, not just a stray pixel: {changed} px"
    );
    for readout in [
        Readout::Bolt,
        Readout::Alarm,
        Readout::Clock,
        Readout::Anger,
    ] {
        assert!(
            lit_in_rows(&at(readout), -40, -14, 1) > plain_lit,
            "{readout:?} draws a panel above the globe"
        );
    }
}

#[test]
fn no_readout_is_the_default_frame() {
    let plain = CompanionState {
        t: 1.0,
        ..Default::default()
    };
    assert_eq!(
        plain.readout,
        Readout::None,
        "the default state carries no readout"
    );
    assert_eq!(plain.readout_age, 0.0, "the default readout age is zero");
    assert!(
        (READOUT_DUR - 2.8).abs() < 1e-6,
        "a readout moment lasts 2.8 seconds, saw {READOUT_DUR}"
    );
    let explicit = CompanionState {
        readout: Readout::None,
        readout_age: 0.3,
        ..plain
    };
    assert_eq!(
        frame_of(&explicit),
        frame_of(&plain),
        "Readout::None is byte-identical to the default frame, age and all"
    );
}

#[test]
fn reduced_motion_freezes_a_readout_open() {
    // Reduced motion freezes the readout's own clock mid-moment: the panel stands fully open
    // and still whatever age the caller hands it, until the caller lets the moment expire.
    let plain = CompanionState {
        t: 0.0,
        reduced_motion: true,
        ..Default::default()
    };
    let early = CompanionState {
        readout: Readout::Heart,
        readout_age: 0.0,
        ..plain
    };
    let later = CompanionState {
        t: 10.0,
        readout_age: 1.9,
        ..early
    };
    assert_eq!(
        frame_of(&early),
        frame_of(&later),
        "the frozen panel does not move with the caller's age or clock"
    );
    assert!(
        lit_in_rows(&frame_of(&early), -40, -14, 1)
            > lit_in_rows(&frame_of(&plain), -40, -14, 1) + 10,
        "the frozen panel is still drawn above the globe"
    );
    let expired = CompanionState {
        readout_age: READOUT_DUR,
        ..early
    };
    assert_eq!(
        frame_of(&expired),
        frame_of(&plain),
        "an expired readout stays expired under reduced motion"
    );
}

#[test]
fn a_mood_change_blends_instead_of_jumping() {
    let scene_at = |t: f32| {
        scene_of(&CompanionState {
            t,
            mood: Mood::Upset,
            prev_mood: Mood::Neutral,
            mood_changed_at: 0.0,
            ..Default::default()
        })
    };
    let before = scene_at(0.0).tweaks.tremor;
    let middle = scene_at(0.06).tweaks.tremor;
    let settled = scene_at(0.12).tweaks.tremor;
    assert_eq!(
        before, 0.0,
        "the previous mood's tremor is the starting point"
    );
    assert_eq!(settled, 0.35, "the new mood's tremor is the end point");
    assert!(
        middle > before && middle < settled,
        "halfway through 120 ms the tremor is between the two moods: {middle}"
    );

    // The heart's scale blends too: a sad mood shrinks it from one to three quarters.
    let heart_scale_at = |t: f32| {
        scene_of(&CompanionState {
            t,
            mood: Mood::Sad,
            prev_mood: Mood::Neutral,
            mood_changed_at: 0.0,
            ..Default::default()
        })
        .tweaks
        .heart_scale
    };
    let half = heart_scale_at(0.06);
    assert!(
        half > 0.75 && half < 1.0,
        "the heart shrinks through the transition, saw {half}"
    );
    // No stamp, no blend: the default keeps the target mood's exact values.
    let unstamped = scene_of(&CompanionState {
        t: 0.0,
        mood: Mood::Sad,
        ..Default::default()
    });
    assert_eq!(
        unstamped.tweaks.heart_scale, 0.75,
        "a caller that never stamps a change gets the plain mood"
    );
}

#[test]
fn every_entrance_changes_between_sixty_hertz_samples() {
    for entrance in [Entrance::Materialize, Entrance::Crt, Entrance::Drop] {
        let step = 1.0 / 60.0 / (entrance.duration_ms() as f32 / 1000.0);
        let at = |entrance_t: f32| {
            frame_of(&CompanionState {
                t: 1.0,
                entrance,
                entrance_t,
                ..Default::default()
            })
        };
        assert_ne!(
            at(0.05),
            at(0.05 + step),
            "{entrance:?} must move between two 60 fps samples"
        );
    }
}

/// The two companion panels. They keep the sphere's invariants — palette-only pixels, a
/// transparent background, no state carried between frames — while being laid out from their own
/// top-left corner rather than the centred LED grid.
mod companion_panels {
    use super::*;
    use crate::PANEL_CELL;
    use crate::bubble::{
        BORDER, BubbleSize, BubbleState, EQ_BARS, EQ_MAX, LINE, PAD_X, PAD_Y, TailSide,
        bubble_action_rects, bubble_size, equalizer_column, equalizer_heights, render_bubble,
        render_bubble_at_width, render_bubble_at_width_with, render_bubble_fitted,
        render_bubble_fitted_with, render_bubble_with, tail_dots,
    };
    use crate::card::{
        BODY_TOP, BULLET_TEXT_X, CardBody, CardState, ROW, TITLE_TEXT_X, TITLE_TOP, card_rects,
        render_card, render_card_with, timeline_columns,
    };
    use crate::font::GLYPH_H;

    /// The palette level of a panel cell, read at its dot's top-left pixel. A panel's cell
    /// `(0, 0)` starts at the frame's top-left pixel, and the dot starts at the cell's own
    /// corner — at a 2 px pitch the cell's middle is its gap, not its dot.
    fn panel_cell(frame: &Frame, x: i32, y: i32) -> Option<u8> {
        let pitch = i32::from(PANEL_CELL);
        let px = x * pitch;
        let py = y * pitch;
        if px < 0 || py < 0 || px >= frame.width as i32 || py >= frame.height as i32 {
            return None;
        }
        level_at(frame, px as u32, py as u32)
    }

    fn cells(frame: &Frame) -> (i32, i32) {
        (
            (frame.width / u32::from(PANEL_CELL)) as i32,
            (frame.height / u32::from(PANEL_CELL)) as i32,
        )
    }

    /// Cells inside a cell-space rect whose level is at least `at_least`. The panels fill their
    /// interior, so counting every lit cell would count the fill: the marks ask for their level.
    fn ink_at_least(
        frame: &Frame,
        left: i32,
        top: i32,
        right: i32,
        bottom: i32,
        at_least: u8,
    ) -> usize {
        let mut count = 0;
        for y in top..=bottom {
            for x in left..=right {
                if panel_cell(frame, x, y).is_some_and(|level| level >= at_least) {
                    count += 1;
                }
            }
        }
        count
    }

    fn bubble(text: &str, visible_chars: usize, level: f32) -> BubbleState<'_> {
        BubbleState {
            text,
            visible_chars,
            level,
            tail: TailSide::Bottom,
            size: BubbleSize::Medium,
            t: 0.0,
            pop_t: 1.0,
            actions: None,
        }
    }

    fn card<'a>(title: &'a str, body: CardBody<'a>, footer: Option<&'a str>) -> CardState<'a> {
        CardState {
            title,
            body,
            footer,
            width_cells: 96,
            reveal_t: 1.0,
            done_mask: &[],
            active_index: None,
        }
    }

    #[test]
    fn a_bubble_border_is_a_solid_rectangle() {
        let state = bubble("listening", 9, 0.5);
        let frame = render_bubble(&state, 200);
        let (w, h) = bubble_size(&state);
        let (w, h) = (i32::from(w), i32::from(h));

        // The outline is the body's outer BORDER pixels on every edge: a solid rectangle.
        // At PANEL_CELL that is one cell thick, in level-2 teal, corners included.
        assert_eq!(BORDER, 2, "the border is two pixels: one panel cell");
        for x in 0..w {
            assert_eq!(
                panel_cell(&frame, x, 0),
                Some(2),
                "top edge cell ({x}, 0) is border teal"
            );
            assert_eq!(
                panel_cell(&frame, x, h - 1),
                Some(2),
                "bottom edge cell ({x}, {}) is border teal",
                h - 1
            );
        }
        for y in 0..h {
            assert_eq!(
                panel_cell(&frame, 0, y),
                Some(2),
                "left edge cell (0, {y}) is border teal"
            );
            assert_eq!(
                panel_cell(&frame, w - 1, y),
                Some(2),
                "right edge cell ({}, {y}) is border teal",
                w - 1
            );
        }
        assert_eq!(
            panel_cell(&frame, w / 2, 1),
            Some(0),
            "one cell in from the top edge is the dark fill, not more border"
        );
    }

    #[test]
    fn a_bubble_shows_only_the_visible_characters() {
        // No spaces: every character of this label carries ink, so the count can only grow.
        let text = "abcdefghijklm";
        let ink_at = |visible_chars: usize| {
            let state = BubbleState {
                text,
                visible_chars,
                level: 0.0,
                tail: TailSide::Right,
                size: BubbleSize::Large,
                t: 0.0,
                pop_t: 1.0,
                actions: None,
            };
            let frame = render_bubble(&state, 200);
            let (w, _) = bubble_size(&state);
            ink_at_least(
                &frame,
                PAD_X,
                1 + PAD_Y,
                i32::from(w) - PAD_X,
                1 + PAD_Y + LINE - 1,
                3,
            )
        };

        let nothing = ink_at(0);
        let four = ink_at(4);
        let eight = ink_at(8);
        let all = ink_at(text.chars().count());
        assert_eq!(nothing, 0, "no visible characters, no text ink");
        assert!(four > 0, "four characters draw ink");
        assert!(
            eight > four,
            "more characters, more ink: {four} then {eight}"
        );
        assert!(
            all > eight,
            "the whole label out-inks a prefix: {eight} then {all}"
        );
    }

    #[test]
    fn the_equalizer_follows_the_voice_level() {
        let loud = equalizer_heights(0.9);
        let quiet = equalizer_heights(0.1);
        for bar in 0..EQ_BARS {
            assert!(
                loud[bar] > quiet[bar],
                "bar {bar} should rise with the voice: {} at 0.9, {} at 0.1",
                loud[bar],
                quiet[bar]
            );
            assert!(
                (1..=EQ_MAX).contains(&loud[bar]),
                "bar {bar} stays inside the band: {}",
                loud[bar]
            );
        }
        let loud_ink: i32 = loud.iter().sum();
        let quiet_ink: i32 = quiet.iter().sum();
        assert!(
            loud_ink > quiet_ink + 8,
            "the whole equalizer rises: {quiet_ink} cells at 0.1, {loud_ink} at 0.9"
        );
        assert_eq!(
            equalizer_heights(0.0),
            [1; EQ_BARS],
            "silence is one cell a bar"
        );

        // And the bars drawn in the frame are the heights the maths promised. The layout is
        // in pixels now: equalizer_column takes the px width and returns a px column, the
        // heights are px, and text_bottom is a px row — count lit pixels in the bar's left
        // pixel column below the text.
        let bar = 2;
        let count_bar = |level: f32| {
            let state = bubble("hello", 5, level);
            let frame = render_bubble(&state, 200);
            let (w, _) = bubble_size(&state);
            let column = equalizer_column(i32::from(w) * PANEL_CELL as i32, bar);
            let text_bottom = BORDER + PAD_Y + LINE;
            (text_bottom..frame.height as i32)
                .filter(|&y| column >= 0 && level_at(&frame, column as u32, y as u32) == Some(3))
                .count() as i32
        };
        assert_eq!(
            count_bar(0.9),
            loud[bar],
            "the drawn bar is the computed bar"
        );
        assert_eq!(
            count_bar(0.1),
            quiet[bar],
            "a quiet voice draws a short bar"
        );
    }

    #[test]
    fn a_bubble_tail_points_at_the_sphere_side() {
        for side in [
            TailSide::Right,
            TailSide::Left,
            TailSide::Bottom,
            TailSide::Top,
        ] {
            let state = BubbleState {
                text: "hm",
                visible_chars: 2,
                level: 0.4,
                tail: side,
                size: BubbleSize::Small,
                t: 0.0,
                pop_t: 1.0,
                actions: None,
            };
            let frame = render_bubble(&state, 200);
            let (w, h) = bubble_size(&state);
            let dots = tail_dots(i32::from(w), i32::from(h), side);
            for (x, y) in dots {
                assert_eq!(
                    panel_cell(&frame, x, y),
                    Some(2),
                    "{side:?}: tail dot ({x}, {y}) is missing from the frame"
                );
            }
            let (first, middle, last) = (dots[0], dots[1], dots[2]);
            match side {
                TailSide::Right => assert!(
                    last.0 > middle.0 && middle.0 > first.0,
                    "a right tail steps right: {first:?}, {middle:?}, {last:?}"
                ),
                TailSide::Left => assert!(
                    last.0 < middle.0 && middle.0 < first.0,
                    "a left tail steps left: {first:?}, {middle:?}, {last:?}"
                ),
                TailSide::Bottom => assert!(
                    last.1 > middle.1 && middle.1 > first.1,
                    "a bottom tail steps down: {first:?}, {middle:?}, {last:?}"
                ),
                TailSide::Top => assert!(
                    last.1 < middle.1 && middle.1 < first.1,
                    "a top tail steps up: {first:?}, {middle:?}, {last:?}"
                ),
            }
        }
    }

    #[test]
    fn a_bubble_tail_wiggles_only_while_speaking() {
        let tall = |level: f32, t: f32| BubbleState {
            text: "hm",
            visible_chars: 2,
            level,
            tail: TailSide::Right,
            size: BubbleSize::Small,
            t,
            pop_t: 1.0,
            actions: None,
        };
        let quiet = render_bubble(&tall(0.1, 0.0625), 200);
        let loud = render_bubble(&tall(0.5, 0.0625), 200);
        let still = render_bubble(&tall(0.5, 0.0), 200);
        let (w, h) = bubble_size(&tall(0.0, 0.0));
        let dots = tail_dots(i32::from(w), i32::from(h), TailSide::Right);
        let (x, y) = dots[0];

        assert_eq!(
            panel_cell(&quiet, x, y),
            Some(2),
            "a quiet tail sits on its canonical cell"
        );
        assert_eq!(
            panel_cell(&still, x, y),
            Some(2),
            "at t = 0 the wiggle is at zero, so the tail holds still even while talking"
        );
        assert_eq!(
            panel_cell(&loud, x, y + 2),
            Some(2),
            "a quarter of a wiggle in, the tail has swayed two cells"
        );
        assert_ne!(
            panel_cell(&loud, x, y),
            Some(2),
            "the loud tail has left its rest cell"
        );
        // Two moments a quarter-beat apart differ; the same moment does not.
        let later = render_bubble(&tall(0.5, 0.0625 + 0.0625), 200);
        assert_ne!(loud, later, "the tail keeps moving on its 4 Hz beat");
        assert_eq!(
            loud,
            render_bubble(&tall(0.5, 0.0625), 200),
            "the wiggle is a pure function of t"
        );
    }

    #[test]
    fn a_bubble_pops_in_when_the_text_starts() {
        let popped = |pop_t: f32| BubbleState {
            text: "hello",
            visible_chars: 5,
            level: 0.0,
            tail: TailSide::Bottom,
            size: BubbleSize::Medium,
            t: 0.0,
            pop_t,
            actions: None,
        };
        let tops = |frame: &Frame| {
            let (w, h) = cells(frame);
            let first = (0..h)
                .find(|y| (0..w).any(|x| panel_cell(frame, x, *y).is_some()))
                .unwrap_or(h);
            let last = (0..h)
                .rev()
                .find(|y| (0..w).any(|x| panel_cell(frame, x, *y).is_some()))
                .unwrap_or(0);
            (first, last)
        };
        let settled = render_bubble(&popped(1.0), 200);
        let starting = render_bubble(&popped(0.0), 200);
        let (settled_top, settled_bottom) = tops(&settled);
        let (start_top, start_bottom) = tops(&starting);
        assert!(
            start_top > settled_top && start_bottom < settled_bottom,
            "the pop starts smaller: {start_top}..{start_bottom} then {settled_top}..{settled_bottom}"
        );
        assert_ne!(starting, settled, "the pop is a visible change");
        // An empty bubble has nothing to pop, so it is drawn settled whatever the progress says.
        let empty = |pop_t: f32| BubbleState {
            text: "",
            visible_chars: 0,
            ..popped(pop_t)
        };
        assert_eq!(
            render_bubble(&empty(0.0), 200),
            render_bubble(&empty(1.0), 200),
            "no characters, no pop"
        );
    }

    #[test]
    fn a_card_slides_in_from_below() {
        let settled_state = card(
            "Cygnus X-1",
            CardBody::Bullets(&["waves heard"]),
            Some("Clear"),
        );
        let entering_state = CardState {
            reveal_t: 0.0,
            ..settled_state
        };
        let settled = render_card(&settled_state);
        let entering = render_card(&entering_state);
        let (w, h) = cells(&entering);
        let first_row = |frame: &Frame| {
            (0..h)
                .find(|y| (0..w).any(|x| panel_cell(frame, x, *y).is_some()))
                .unwrap_or(h)
        };
        assert_eq!(first_row(&settled), 0, "the settled card starts at the top");
        assert_eq!(
            first_row(&entering),
            8,
            "the entering card is eight cells lower"
        );
        for y in 0..8 {
            for x in 0..w {
                assert!(
                    panel_cell(&entering, x, y).is_none(),
                    "row {y} is still empty on the way in, saw ink at ({x}, {y})"
                );
            }
        }
        // The slide is a translation: each row lands eight cells lower, unchanged.
        let ink_in_row = |frame: &Frame, y: i32| {
            (0..w)
                .filter(|x| panel_cell(frame, *x, y).is_some())
                .count()
        };
        assert_eq!(
            ink_in_row(&entering, 8),
            ink_in_row(&settled, 0),
            "the card keeps its picture while it moves"
        );
        assert_eq!(
            render_card(&CardState {
                reveal_t: 1.0,
                ..settled_state
            }),
            settled,
            "a settled card is the unchanged render"
        );
    }

    #[test]
    fn a_card_title_bar_carries_the_title_and_a_close_glyph() {
        let state = card("Cygnus X-1", CardBody::Bullets(&["waves heard"]), None);
        let frame = render_card(&state);
        let rects = card_rects(&state);

        let title_ink = ink_at_least(
            &frame,
            TITLE_TEXT_X,
            TITLE_TOP,
            rects.close.x - 1,
            TITLE_TOP + GLYPH_H - 1,
            3,
        );
        assert!(
            title_ink >= 20,
            "the title band carries the title: only {title_ink} lit cells between the squares and the cross"
        );
        assert!(
            ink_at_least(
                &frame,
                PAD_X,
                TITLE_TOP,
                TITLE_TEXT_X - 1,
                TITLE_TOP + GLYPH_H,
                2
            ) > 0,
            "the two glyph squares sit at the left of the title bar"
        );

        assert!(!rects.close.is_empty(), "the close glyph has a hit box");
        let close_ink = ink_at_least(
            &frame,
            rects.close.x,
            rects.close.y,
            rects.close.x + rects.close.w - 1,
            rects.close.y + rects.close.h - 1,
            3,
        );
        assert_eq!(
            close_ink, 9,
            "the cross is two diagonals sharing a cell: 5 + 5 - 1"
        );
    }

    #[test]
    fn a_bullet_card_draws_one_row_per_bullet() {
        let items = ["Waves heard", "First photo", "Signal found"];
        let state = card("Ligo", CardBody::Bullets(&items), None);
        let frame = render_card(&state);
        let w = i32::from(state.width_cells);

        let mut bands = Vec::new();
        for row in 0..items.len() as i32 * ROW {
            let y = BODY_TOP + row;
            let inked = (BULLET_TEXT_X..w - PAD_X)
                .any(|x| panel_cell(&frame, x, y).is_some_and(|level| level >= 3));
            if inked {
                let band = (y - BODY_TOP) / ROW;
                if bands.last() != Some(&band) {
                    bands.push(band);
                }
            }
        }
        assert_eq!(
            bands,
            vec![0, 1, 2],
            "three bullets own three rows, saw bands {bands:?}"
        );
        // Each bullet's marker is a level-2 dash on its own row.
        for row in 0..items.len() as i32 {
            let top = BODY_TOP + row * ROW;
            assert!(
                ink_at_least(&frame, PAD_X, top, PAD_X + 4, top + GLYPH_H, 2) > 0,
                "bullet {row} has a teal marker"
            );
        }
    }

    #[test]
    fn a_timeline_card_places_one_dot_per_point() {
        let points = [("1971", "Cygnus X-1"), ("2019", "first photo")];
        let state = card("waves", CardBody::Timeline { points: &points }, None);
        let frame = render_card(&state);
        let line_row = BODY_TOP + GLYPH_H + 2;
        let columns = timeline_columns(96, points.len());

        let dots = columns
            .iter()
            .filter(|column| panel_cell(&frame, **column, line_row) == Some(3))
            .count();
        assert_eq!(dots, points.len(), "one level-3 dot per point on the axis");
        let dashes = (PAD_X..96 - PAD_X)
            .filter(|x| panel_cell(&frame, *x, line_row).is_some())
            .count();
        assert!(
            dashes > 20,
            "the axis between the dots is a dotted line: {dashes} cells"
        );
        // The caption sits a line under the axis, centred on its dot.
        assert!(
            ink_at_least(
                &frame,
                columns[0] - 8,
                line_row + 2,
                columns[0] + 8,
                line_row + 2 + GLYPH_H,
                1
            ) > 0,
            "the caption hangs under its dot"
        );
    }

    #[test]
    fn a_footer_pill_is_drawn_only_when_asked() {
        let bare = card("Cygnus", CardBody::Bullets(&["one"]), None);
        let with = card("Cygnus", CardBody::Bullets(&["one"]), Some("Clear all - 3"));
        let bare_frame = render_card(&bare);
        let with_frame = render_card(&with);
        let (bare_w, bare_h) = cells(&bare_frame);
        let (with_w, with_h) = cells(&with_frame);

        assert!(card_rects(&bare).footer.is_none(), "no label, no pill");
        assert_eq!(bare_w, with_w, "the pill does not change the card's width");
        assert!(
            with_h > bare_h,
            "the pill adds rows: {bare_h} cells without, {with_h} with"
        );

        let pill = card_rects(&with).footer.expect("a label gets a pill");
        assert!(!pill.is_empty(), "the pill has a hit box");
        assert_eq!(
            pill.h,
            GLYPH_H + 2,
            "the pill is the glyph plus its padding"
        );
        assert_eq!(
            with_h - bare_h,
            pill.h + 2,
            "the pill adds its own rows and the gap above it"
        );
        assert!(
            ink_at_least(
                &with_frame,
                pill.x,
                pill.y,
                pill.x + pill.w - 1,
                pill.y + pill.h - 1,
                2
            ) > 0,
            "the pill and its label are drawn"
        );
    }

    #[test]
    fn every_pixel_is_from_the_palette_or_transparent() {
        let state = bubble("the signal is a wave", 20, 0.7);
        let frames = [
            render_bubble(&state, 200),
            render_card(&card(
                "Cygnus X-1",
                CardBody::Stats {
                    left: ("predicted", "1916"),
                    right: ("waves heard", "2015"),
                },
                Some("Clear"),
            )),
        ];
        for frame in &frames {
            for y in 0..frame.height {
                for x in 0..frame.width {
                    let offset = ((y * frame.width + x) * 4) as usize;
                    let pixel = &frame.pixels[offset..offset + 4];
                    let transparent = pixel[3] == 0 && pixel[..3] == [0, 0, 0];
                    let in_palette =
                        pixel[3] == 255 && PALETTE.iter().any(|entry| entry[..] == pixel[..3]);
                    assert!(
                        transparent || in_palette,
                        "panel pixel ({x}, {y}) is {pixel:?}, which is neither transparent nor a palette colour"
                    );
                }
            }
        }
    }

    #[test]
    fn rendering_is_deterministic_for_a_fixed_state() {
        let bubble_state = bubble("the signal is a wave", 18, 0.62);
        let card_state = card(
            "Cygnus X-1",
            CardBody::Timeline {
                points: &[("1971", "Cygnus X-1"), ("2019", "first photo")],
            },
            Some("Clear all"),
        );
        let first = (render_bubble(&bubble_state, 200), render_card(&card_state));
        // Something else in between: no cache may leak from one call to the next.
        let _ = render_bubble(&bubble("other", 3, 0.0), 120);
        let second = (render_bubble(&bubble_state, 200), render_card(&card_state));
        assert_eq!(
            first, second,
            "the same panel state must produce the same bytes on every render"
        );
    }

    #[test]
    fn the_card_close_rect_sits_inside_the_frame() {
        let state = card(
            "Cygnus X-1",
            CardBody::Stats {
                left: ("predicted", "1916"),
                right: ("waves heard", "2015"),
            },
            Some("Clear all - 3"),
        );
        let frame = render_card(&state);
        let (w, h) = cells(&frame);
        let rects = card_rects(&state);

        assert_eq!(
            (rects.close.w, rects.close.h),
            (5, 5),
            "the cross is 5×5 cells"
        );
        assert!(
            rects.close.x >= 0
                && rects.close.y >= 0
                && rects.close.x + rects.close.w <= w
                && rects.close.y + rects.close.h <= h,
            "the close rect {:?} must lie inside the {w}×{h} cell frame",
            rects.close
        );
        assert!(rects.close.contains(rects.close.x, rects.close.y));
        assert!(
            !rects
                .close
                .contains(rects.close.x + rects.close.w, rects.close.y)
        );

        let pill = rects.footer.expect("the footer is asked for");
        assert!(
            pill.x >= 0 && pill.y >= 0 && pill.x + pill.w <= w && pill.y + pill.h <= h,
            "the footer rect {pill:?} must lie inside the {w}×{h} cell frame"
        );
    }

    #[test]
    fn bubble_action_buttons_reserve_a_row_and_expose_clickable_rects() {
        let plain = bubble("Allow tool?", 11, 0.2);
        assert!(bubble_action_rects(&plain, 200).is_none());

        let with_actions = plain.with_actions("Yes", "No");
        let (_, h_plain) = bubble_size(&plain);
        let (w_act, h_act) = bubble_size(&with_actions);
        assert!(
            h_act > h_plain,
            "actions reserve an extra button row: {h_act} > {h_plain}"
        );

        let rects = bubble_action_rects(&with_actions, 200).expect("actions produce rects");
        assert!(!rects.yes.is_empty() && !rects.no.is_empty());
        assert!(
            rects.yes.x + rects.yes.w <= rects.no.x,
            "Yes sits to the left of No: {:?} vs {:?}",
            rects.yes,
            rects.no
        );
        assert!(
            rects.no.x + rects.no.w <= i32::from(w_act),
            "No fits inside bubble width {w_act}: {:?}",
            rects.no
        );
        assert!(
            rects.yes.y + rects.yes.h <= i32::from(h_act),
            "buttons fit inside bubble height {h_act}: {:?}",
            rects.yes
        );

        let frame = render_bubble(&with_actions, 200);
        assert!(
            ink_at_least(
                &frame,
                rects.yes.x,
                rects.yes.y,
                rects.yes.x + rects.yes.w - 1,
                rects.yes.y + rects.yes.h - 1,
                3
            ) > 0,
            "Yes button has bright border/label ink"
        );
        assert!(
            ink_at_least(
                &frame,
                rects.no.x,
                rects.no.y,
                rects.no.x + rects.no.w - 1,
                rects.no.y + rects.no.h - 1,
                2
            ) > 0,
            "No button has border/label ink"
        );
    }

    #[test]
    fn card_bullets_draw_strikethrough_for_done_and_highlight_for_active() {
        let base = card(
            "Plan",
            CardBody::Bullets(&["first step", "second step", "third step"]),
            None,
        );
        let styled = base.with_step_states(&[true, false, false], Some(1));

        let base_frame = render_card(&base);
        let styled_frame = render_card(&styled);
        assert_ne!(base_frame, styled_frame);

        let strike_y = BODY_TOP + GLYPH_H / 2;
        for sx in BULLET_TEXT_X..BULLET_TEXT_X + 20 {
            assert!(
                panel_cell(&styled_frame, sx, strike_y).is_some_and(|l| l >= 3),
                "done row has continuous strikethrough at ({sx}, {strike_y})"
            );
        }

        let active_y = BODY_TOP + ROW;
        let dot_y = active_y + GLYPH_H / 2 - 1;
        assert_eq!(
            panel_cell(&styled_frame, crate::card::PAD_X + 1, dot_y + 1),
            Some(4),
            "active step has bright level-4 dot"
        );
    }

    /// Assert `frame` is `base` with every lit pixel's default palette level mapped through
    /// `palette`, and that transparency, dimensions and alpha never move.
    fn assert_recoloured(base: &Frame, frame: &Frame, palette: [[u8; 3]; 5], what: &str) {
        assert_eq!(frame.width, base.width, "{what}: width must not move");
        assert_eq!(frame.height, base.height, "{what}: height must not move");
        assert_eq!(frame.pixels.len(), base.pixels.len(), "{what}: byte length");
        for (base_pixel, pixel) in base.pixels.chunks(4).zip(frame.pixels.chunks(4)) {
            assert_eq!(
                pixel[3], base_pixel[3],
                "{what}: alpha must not depend on the look"
            );
            if base_pixel[3] == 0 {
                assert_eq!(pixel, [0, 0, 0, 0], "{what}: unlit pixels stay transparent");
                continue;
            }
            let level = PALETTE
                .iter()
                .position(|entry| entry[..] == base_pixel[..3])
                .expect("baseline panel pixels stay in the default palette");
            assert_eq!(
                pixel,
                [palette[level][0], palette[level][1], palette[level][2], 255],
                "{what}: level {level} must map to the look's own palette"
            );
        }
    }

    #[test]
    fn panel_renderers_match_their_palette_aware_forms_for_the_default_look() {
        let b = bubble("hello **world**", 13, 0.5);
        assert_eq!(
            render_bubble(&b, 200).pixels,
            render_bubble_with(&b, 200, PALETTE).pixels
        );
        assert_eq!(
            render_bubble_fitted(&b, 60, 3).pixels,
            render_bubble_fitted_with(&b, 60, 3, PALETTE).pixels
        );
        assert_eq!(
            render_bubble_at_width(&b, 40, 3).pixels,
            render_bubble_at_width_with(&b, 40, 3, PALETTE).pixels
        );

        let c = card(
            "Plan",
            CardBody::Bullets(&["first", "second"]),
            Some("footer"),
        );
        assert_eq!(render_card(&c).pixels, render_card_with(&c, PALETTE).pixels);
    }

    #[test]
    fn every_look_recolours_bubbles_and_cards_without_moving_geometry() {
        let b = bubble("hello **world**", 13, 0.4);
        let base_bubble = render_bubble(&b, 200);
        let base_fitted = render_bubble_fitted(&b, 60, 3);
        let base_at_width = render_bubble_at_width(&b, 40, 3);
        let c = card(
            "Plan",
            CardBody::Bullets(&["first", "second"]),
            Some("footer"),
        );
        let base_card = render_card(&c);

        let mut bubble_frames = Vec::new();
        let mut card_frames = Vec::new();
        for look in Look::ALL {
            let palette = look.palette();
            let name = look.as_str();

            let wide = render_bubble_with(&b, 200, palette);
            assert_recoloured(&base_bubble, &wide, palette, name);
            let fitted = render_bubble_fitted_with(&b, 60, 3, palette);
            assert_recoloured(&base_fitted, &fitted, palette, name);
            let at_width = render_bubble_at_width_with(&b, 40, 3, palette);
            assert_recoloured(&base_at_width, &at_width, palette, name);
            bubble_frames.push(wide.pixels);

            let drawn_card = render_card_with(&c, palette);
            assert_recoloured(&base_card, &drawn_card, palette, name);
            card_frames.push(drawn_card.pixels);
        }

        for (index, left) in bubble_frames.iter().enumerate() {
            for right in bubble_frames.iter().skip(index + 1) {
                assert_ne!(left, right, "every look must draw a distinct bubble");
            }
        }
        for (index, left) in card_frames.iter().enumerate() {
            for right in card_frames.iter().skip(index + 1) {
                assert_ne!(left, right, "every look must draw a distinct card");
            }
        }
        for (look, frame) in Look::ALL.into_iter().zip(&bubble_frames) {
            if look != Look::Vikram {
                assert_ne!(
                    frame,
                    &base_bubble.pixels,
                    "{} must visibly change the default bubble",
                    look.as_str()
                );
            }
        }
        for (look, frame) in Look::ALL.into_iter().zip(&card_frames) {
            if look != Look::Vikram {
                assert_ne!(
                    frame,
                    &base_card.pixels,
                    "{} must visibly change the default card",
                    look.as_str()
                );
            }
        }
    }
}

#[test]
fn blob_form_renders_dithered_body_eyes_and_reacts_to_blink_squash_and_voice() {
    let neutral = CompanionState {
        form: Form::Blob,
        ..CompanionState::default()
    };
    let frame = render(&neutral, 160, 160, 340.0);
    let lit = lit_cells(&frame, 1);
    assert!(lit > 0, "blob draws lit cells");
    for pixel in frame.pixels.as_chunks::<4>().0 {
        if pixel[3] != 0 {
            let rgb = [pixel[0], pixel[1], pixel[2]];
            assert!(
                PALETTE.contains(&rgb),
                "blob pixel {rgb:?} must stay in PALETTE"
            );
        }
    }

    let blinked = CompanionState {
        blink: true,
        ..neutral
    };
    assert_ne!(
        render(&blinked, 160, 160, 340.0),
        frame,
        "blink closes the blob's eyes"
    );

    let squashed = CompanionState {
        squash: 0.8,
        ..neutral
    };
    assert_ne!(
        render(&squashed, 160, 160, 340.0),
        frame,
        "squash deforms the blob"
    );

    let talking = CompanionState {
        speaking: 0.9,
        ..neutral
    };
    assert_ne!(
        render(&talking, 160, 160, 340.0),
        frame,
        "speaking animates the blob's mouth/core"
    );
}

fn digest(frame: &Frame) -> u64 {
    let mut hash = 1469598103934665603u64;
    for byte in &frame.pixels {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(1099511628211);
    }
    hash
}

#[test]
fn the_default_sphere_and_blob_frames_keep_their_baseline_digests() {
    let sphere = frame_of(&CompanionState::default());
    assert_eq!(sphere.pixels.len(), (W * H * 4) as usize);
    assert_eq!(digest(&sphere), 0x10bb_925d_4d75_49a8);

    let blob = render(
        &CompanionState {
            form: Form::Blob,
            ..CompanionState::default()
        },
        W,
        H,
        UNIT,
    );
    assert_eq!(digest(&blob), 0x4eb0_d543_cbe2_3a9e);
}

#[test]
fn the_default_palette_is_byte_identical_to_the_original() {
    assert_eq!(
        PALETTE,
        [
            [4, 16, 18],
            [14, 92, 96],
            [40, 196, 184],
            [120, 255, 226],
            [230, 255, 250],
        ]
    );
    assert_eq!(Look::Vikram.palette(), PALETTE);
    assert_eq!(CompanionState::default().look, Look::Vikram);
}

#[test]
fn every_look_name_round_trips_and_parses_case_insensitively() {
    assert_eq!(Look::ALL.len(), Look::NAMES.len());
    for (look, name) in Look::ALL.into_iter().zip(Look::NAMES) {
        assert_eq!(look.as_str(), name);
        assert_eq!(Look::parse(name), Some(look));
        assert_eq!(
            Look::parse(&format!("  {}  ", name.to_uppercase())),
            Some(look)
        );
    }
    assert_eq!(Look::parse(""), None);
    assert_eq!(Look::parse("ultraviolet"), None);
}

#[test]
fn every_look_palette_is_distinct() {
    for (index, left) in Look::ALL.into_iter().enumerate() {
        for right in Look::ALL.into_iter().skip(index + 1) {
            assert_ne!(
                left.palette(),
                right.palette(),
                "{} and {} must not share a palette",
                left.as_str(),
                right.as_str()
            );
        }
    }
}

#[test]
fn looks_recolour_without_moving_a_single_pixel() {
    let base = frame_of(&CompanionState::default());
    let mut digests = std::collections::BTreeSet::new();
    digests.insert(digest(&base));

    for look in Look::ALL {
        let frame = frame_of(&CompanionState {
            look,
            ..CompanionState::default()
        });
        let palette = look.palette();
        assert_eq!(frame.width, base.width);
        assert_eq!(frame.height, base.height);
        assert_eq!(frame.pixels.len(), base.pixels.len());

        for (base_pixel, pixel) in base.pixels.chunks(4).zip(frame.pixels.chunks(4)) {
            assert_eq!(pixel[3], base_pixel[3], "alpha must not depend on the look");
            if base_pixel[3] == 0 {
                assert_eq!(pixel, [0, 0, 0, 0], "unlit pixels stay transparent");
                continue;
            }
            let level = PALETTE
                .iter()
                .position(|entry| entry[..] == base_pixel[..3])
                .expect("the baseline uses the default palette");
            assert_eq!(
                pixel,
                [palette[level][0], palette[level][1], palette[level][2], 255],
                "{} must only map the same levels to its own palette",
                look.as_str()
            );
        }
        digests.insert(digest(&frame));
    }

    assert_eq!(
        digests.len(),
        Look::ALL.len(),
        "every look draws a visibly distinct frame"
    );
}
