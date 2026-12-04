//! Dragging the sphere, and the double click that sends it home.
//!
//! The panel is 560 × 420 and almost all of it is transparent. Only the sphere takes pointer
//! input: [`sphere_input`] is the one rect the surface's `wl_region` is set to, so a click on the
//! bubble, the card, or anywhere else in the panel still falls through to the application
//! underneath.
//!
//! # The geometry
//!
//! The sphere is drawn in the panel's bottom-right corner, in a square [`sphere_frame`] of its own
//! (at the default unit 138 px: radius 51 plus the bloom padding either side). The input rect is
//! the sphere's disc plus [`GRAB_MARGIN`] — a few pixels of slack so the limb is easy to catch —
//! clipped to that square, and clipped again below [`panel::TAIL_REACH`] so the speech bubble's
//! tail is never covered by it. The rect never changes while the panel runs: dragging moves the
//! surface, not the sphere inside it.
//!
//! # Dragging
//!
//! A left press inside the input rect records the pointer's offset from the sphere's centre
//! ([`Grab`]). Every motion event then asks for the panel origin the pointer implies
//! ([`Drag::follow`]), clamped so the whole panel stays on the output. Releasing writes that spot
//! to the pin file, and from then on the pin decides where the sphere goes.
//!
//! **Cursor mode:** dropping the sphere switches this run to docked placement at the drop point,
//! and the same point is written to the pin file, so the next `--mode docked` run starts there.
//! The cursor mode's own launch flag is untouched: a fresh `--mode cursor` run still follows the
//! pointer, and a drag takes the sphere to the hand again.
//!
//! # The double click
//!
//! Two left presses on the same spot within [`DOUBLE_CLICK_MS`] and [`DOUBLE_CLICK_SLOP`], with no
//! drag between them, dock the sphere at the bottom-right corner and delete the pin. Docking is a
//! mode change as well as a position: the run stays docked afterwards, in either launch mode, the
//! same way a drag switches it. [`Clicks`] is the whole rule; it holds no clock, and takes the
//! time it is told to use.
//!
//! Everything here is arithmetic on plain numbers: no Wayland, no clock, no files.

use crate::layout::{Point, Rect};
use crate::panel;

/// How much slack the grab area keeps around the sphere's limb, in logical pixels.
pub const GRAB_MARGIN: f64 = 6.0;

/// Two presses this far apart in time are a double click, in milliseconds.
pub const DOUBLE_CLICK_MS: u64 = 400;

/// Two presses this far apart in space are a double click, in logical pixels.
pub const DOUBLE_CLICK_SLOP: f64 = 6.0;

/// The sphere's own square inside the panel: bottom-right, in panel pixels.
///
/// The composer blits the sphere frame into the panel's bottom-right corner, so this is exactly
/// the box the renderer drew into, lifted bounce excluded.
pub fn sphere_frame(panel_size: (u32, u32), sphere_side: u32) -> Rect {
    Rect::new(
        f64::from(panel_size.0.saturating_sub(sphere_side)),
        f64::from(panel_size.1.saturating_sub(sphere_side)),
        f64::from(sphere_side),
        f64::from(sphere_side),
    )
}

/// The one part of the panel that takes pointer input, in panel pixels.
///
/// The sphere's disc plus [`GRAB_MARGIN`], clipped to [`sphere_frame`] and clipped below the
/// bubble tail's reach. Nothing else in the panel is ever interactive.
pub fn sphere_input(panel_size: (u32, u32), sphere_side: u32, radius: f64) -> Rect {
    let frame = sphere_frame(panel_size, sphere_side);
    let side = (2.0 * (radius + GRAB_MARGIN)).min(frame.w).min(frame.h);
    let centred = Rect::new(
        frame.x + (frame.w - side) / 2.0,
        frame.y + (frame.h - side) / 2.0,
        side,
        side,
    );
    // The bubble's tail hangs into the top of the sphere's square; the input rect stops below it.
    let below_tail = Rect::new(
        frame.x,
        frame.y + f64::from(panel::TAIL_REACH),
        frame.w,
        (frame.h - f64::from(panel::TAIL_REACH)).max(0.0),
    );
    intersect(centred, below_tail).rounded()
}

/// Whether `point`, in panel pixels, lands on the sphere's grab area.
pub fn hits_sphere(input: Rect, point: Point) -> bool {
    input.contains(point)
}

/// The overlap of two boxes; an empty box at `b`'s corner when they do not overlap.
fn intersect(a: Rect, b: Rect) -> Rect {
    let x = a.x.max(b.x);
    let y = a.y.max(b.y);
    let right = a.right().min(b.right());
    let bottom = a.bottom().min(b.bottom());
    Rect::new(x, y, (right - x).max(0.0), (bottom - y).max(0.0))
}

/// The sphere's centre for a panel whose top-left corner is at `panel.x/y`.
///
/// The sphere is anchored by its bottom-right corner, so this is the inverse of the placement
/// arithmetic in [`crate::layout::anchored_at`].
pub fn centre_of(panel: Rect, window: f64) -> Point {
    Point::new(
        panel.x + panel.w - window / 2.0,
        panel.y + panel.h - window / 2.0,
    )
}

/// The panel box for a sphere centred on `centre`, before it is clamped to the output.
fn panel_of(centre: Point, window: f64, panel_size: (u32, u32)) -> Rect {
    Rect::new(
        centre.x + window / 2.0 - f64::from(panel_size.0),
        centre.y + window / 2.0 - f64::from(panel_size.1),
        f64::from(panel_size.0),
        f64::from(panel_size.1),
    )
}

/// The nearest sphere centre whose whole panel fits on `screen`.
///
/// A saved pin outlives the output it was made on: when the monitors change, the pinned centre is
/// pulled back until the panel is fully on screen rather than left hanging off the edge.
pub fn clamp_centre(centre: Point, window: f64, _panel_size: (u32, u32), screen: Rect) -> Point {
    // The sphere is the visible, draggable thing; the panel may hang off the edge and be clipped.
    // Clamping the panel here is what used to stop the sphere 420 px short of the top edge.
    Rect::centred(centre, window)
        .clamped_within(screen)
        .centre()
}

/// Where the pointer was when the drag started: the offset from the sphere's centre that is kept
/// under the hand for as long as the button is held.
///
/// The sphere sits in the panel's bottom-right corner, so a pointer position inside the panel is
/// also the vector from the sphere's own centre to the pointer, up to one constant. The panel is
/// moved by `pointer_now − pointer_at` measured against the panel's *current* box, which is what
/// makes the drag survive the surface moving under the pointer: a position a `wl_pointer` reports
/// is relative to the surface, and the difference from the box the surface has now is exactly the
/// distance the hand has travelled since the press.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Grab {
    /// Pointer position in panel pixels at the press.
    pub at: Point,
}

/// A drag in progress.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Drag {
    grab: Grab,
    /// How far the pointer has travelled in total, in logical pixels.
    travel: f64,
    /// Whether that travel passed [`DRAG_SLOP`]: this press is a drag, not half a double click.
    moved: bool,
}

/// How far, in logical pixels, the pointer has to travel before a press is a drag, not a click.
pub const DRAG_SLOP: f64 = 3.0;

impl Drag {
    /// Start a drag with the pointer at `at`, in panel pixels.
    pub fn start(at: Point) -> Self {
        Self {
            grab: Grab { at },
            travel: 0.0,
            moved: false,
        }
    }

    pub fn grab(&self) -> Grab {
        self.grab
    }

    /// True once the pointer has travelled past [`DRAG_SLOP`]: this press is a drag, and no
    /// double click can be made from it.
    pub fn moved(&self) -> bool {
        self.moved
    }

    /// The panel box the pointer asks for, given the panel's current box and the pointer's
    /// position in panel pixels.
    ///
    /// The panel follows the pointer by exactly the distance the pointer travelled from where it
    /// was grabbed, so the point grabbed stays under the hand, and the result is clamped so the
    /// panel stays wholly on `screen`.
    pub fn follow(&mut self, current: Rect, pointer: Point, screen: Rect, window: f64) -> Rect {
        let dx = pointer.x - self.grab.at.x;
        let dy = pointer.y - self.grab.at.y;
        self.travel = self.travel.max(dx.hypot(dy));
        if self.travel > DRAG_SLOP {
            self.moved = true;
        }
        let wanted = Rect::new(current.x + dx, current.y + dy, current.w, current.h);
        let panel = (wanted.w.round() as u32, wanted.h.round() as u32);
        let centre = clamp_centre(centre_of(wanted, window), window, panel, screen);
        panel_of(centre, window, panel).rounded()
    }
}

/// Two left presses, and whether the second one is a double click.
#[derive(Clone, Debug, Default)]
pub struct Clicks {
    last: Option<(u64, Point)>,
}

impl Clicks {
    /// Record a press at `at` (panel pixels) at `now_ms`, and report whether it completes a
    /// double click with the press before it.
    ///
    /// A double click consumes the pair, so a third press starts counting again instead of
    /// chaining into a triple.
    pub fn press(&mut self, now_ms: u64, at: Point) -> bool {
        let double = is_double(self.last, now_ms, at);
        self.last = if double { None } else { Some((now_ms, at)) };
        double
    }

    /// Forget the last press: a drag happened between the two clicks, so they are not a pair.
    pub fn cancel(&mut self) {
        self.last = None;
    }

    /// Whether a press is still on record.
    pub fn is_pending(&self) -> bool {
        self.last.is_some()
    }
}

/// Whether a press at `at`/`now_ms` follows `previous` closely enough to be its partner.
pub fn is_double(previous: Option<(u64, Point)>, now_ms: u64, at: Point) -> bool {
    let Some((then, there)) = previous else {
        return false;
    };
    if now_ms < then {
        // A clock that went backwards never pairs: the overlay's own clock is monotonic, so this
        // only guards a caller that hands in something else.
        return false;
    }
    let elapsed = now_ms - then;
    elapsed <= DOUBLE_CLICK_MS && (at.x - there.x).hypot(at.y - there.y) <= DOUBLE_CLICK_SLOP
}

#[cfg(test)]
mod tests {
    use super::*;
    use vikram_companion::{CompanionState, Frame};

    const PANEL: (u32, u32) = (panel::PANEL_WIDTH, panel::PANEL_HEIGHT);

    fn screen() -> Rect {
        Rect::new(0.0, 0.0, 1920.0, 1080.0)
    }

    fn radius() -> f64 {
        crate::sphere_radius(crate::args::DEFAULT_UNIT)
    }

    fn side() -> u32 {
        crate::window_side(crate::args::DEFAULT_UNIT, None)
    }

    fn sphere() -> Frame {
        vikram_companion::render(
            &CompanionState::default(),
            side(),
            side(),
            crate::args::DEFAULT_UNIT,
        )
    }

    #[test]
    fn the_input_rect_is_the_disc_plus_a_grab_margin() {
        let input = sphere_input(PANEL, side(), radius());
        assert_eq!(
            input.w,
            2.0 * (radius() + GRAB_MARGIN),
            "the disc, plus the grab margin either side"
        );
        let frame = sphere_frame(PANEL, side());
        let centre = input.centre();
        assert_eq!(
            centre.x,
            frame.centre().x,
            "the grab area is centred on the sphere"
        );
        assert!(
            (centre.y - frame.centre().y).abs() <= f64::from(panel::TAIL_REACH) / 2.0,
            "the tail clip may only nudge the box down the sphere's own square, got {input:?}"
        );
        for unit in [90.0, 180.0, 340.0, 700.0, 1500.0] {
            let side = crate::window_side(unit, None);
            let input = sphere_input(panel::panel_size(side), side, crate::sphere_radius(unit));
            let frame = sphere_frame(panel::panel_size(side), side);
            assert_eq!(
                input.w,
                (2.0 * (crate::sphere_radius(unit) + GRAB_MARGIN)).min(frame.w)
            );
            assert!(
                input.h >= 2.0 * crate::sphere_radius(unit),
                "unit {unit}: {input:?} no longer covers the disc"
            );
            assert!(
                input.fits_within(frame),
                "unit {unit}: {input:?} vs {frame:?}"
            );
        }
    }

    #[test]
    fn the_input_rect_lies_inside_the_panel_and_inside_the_rendered_sphere() {
        let input = sphere_input(PANEL, side(), radius());
        let panel = Rect::new(0.0, 0.0, f64::from(PANEL.0), f64::from(PANEL.1));
        let frame = sphere_frame(PANEL, side());
        assert!(input.fits_within(panel), "{input:?} leaves {panel:?}");
        assert!(
            input.fits_within(frame),
            "{input:?} leaves the sphere's own square {frame:?}"
        );
        assert!(
            input.w >= 2.0 * radius() && input.h >= 2.0 * radius(),
            "the whole disc must be grabbable, got {input:?}"
        );
    }

    #[test]
    fn the_input_rect_excludes_the_bubble_and_the_card() {
        let steps = vec![
            "read the wire".to_string(),
            "compose the panel".to_string(),
            "run the tests".to_string(),
        ];
        let composed = panel::compose(
            PANEL,
            &panel::Content {
                sphere: &sphere(),
                sphere_lift: 0,
                text: "the tests pass, so the change is safe to land.",
                visible_chars: 48,
                level: 0.0,
                plan: Some(panel::Plan {
                    title: "PLAN 2/3",
                    steps: &steps,
                }),
            },
        );
        let input = sphere_input(PANEL, side(), radius());
        let bubble = composed.hits.bubble.expect("the text draws a bubble");
        let close = composed.hits.card_close.expect("a plan draws a card");
        assert!(
            !intersects(input, bubble),
            "{input:?} overlaps the bubble {bubble:?}"
        );
        assert!(
            !intersects(input, close),
            "{input:?} overlaps the card's close cross {close:?}"
        );
        assert!(
            input.y >= bubble.bottom(),
            "the input region starts below the bubble, tail included"
        );
        let (card_x, card_y) = composed.placement.card.expect("a card");
        let card = Rect::new(
            f64::from(card_x),
            f64::from(card_y),
            f64::from(panel::CARD_CELLS) * f64::from(panel::CELL),
            bubble.y - f64::from(card_y),
        );
        assert!(
            !intersects(input, card),
            "{input:?} overlaps the card {card:?}"
        );
    }

    fn intersects(a: Rect, b: Rect) -> bool {
        a.x < b.right() && b.x < a.right() && a.y < b.bottom() && b.y < a.bottom()
    }

    #[test]
    fn the_hit_test_answers_inside_and_outside_the_disc() {
        let input = sphere_input(PANEL, side(), radius());
        let middle = input.centre();
        assert!(hits_sphere(input, middle));
        assert!(hits_sphere(input, Point::new(input.x, input.y)));
        assert!(hits_sphere(
            input,
            Point::new(input.right() - 0.5, input.bottom() - 0.5)
        ));
        assert!(!hits_sphere(input, Point::new(input.x - 0.5, middle.y)));
        assert!(!hits_sphere(input, Point::new(middle.x, input.bottom())));
        assert!(
            !hits_sphere(input, Point::new(0.0, 0.0)),
            "the panel's top-left corner is not the sphere"
        );
    }

    #[test]
    fn a_drag_moves_the_panel_by_the_distance_the_pointer_travelled() {
        let mut drag = Drag::start(Point::new(480.0, 340.0));
        let current = Rect::new(1360.0, 660.0, 560.0, 420.0);
        let moved = drag.follow(current, Point::new(460.0, 330.0), screen(), 134.0);
        assert_eq!((moved.x, moved.y), (1340.0, 650.0));
        assert!(drag.moved(), "20 px is a drag");
        assert_eq!(
            (moved.w, moved.h),
            (560.0, 420.0),
            "the panel never resizes"
        );
        assert_eq!(
            drag.grab(),
            Grab {
                at: Point::new(480.0, 340.0)
            }
        );
    }

    #[test]
    fn a_still_pointer_leaves_the_panel_where_the_surface_moved_it() {
        // A `wl_pointer` position is relative to the surface. Once the surface has moved to follow
        // the hand, the same physical spot reports the press offset again, and the panel must not
        // creep another step for it.
        let mut drag = Drag::start(Point::new(480.0, 340.0));
        let settled = Rect::new(1340.0, 650.0, 560.0, 420.0);
        let again = drag.follow(settled, Point::new(480.0, 340.0), screen(), 134.0);
        assert_eq!(again, settled, "no movement is no movement");
        let further = drag.follow(settled, Point::new(500.0, 340.0), screen(), 134.0);
        assert_eq!(
            further.x,
            settled.x + 20.0,
            "the next real movement is still 1:1"
        );
    }

    #[test]
    fn a_drag_of_one_or_two_pixels_is_still_a_click() {
        let mut drag = Drag::start(Point::new(480.0, 340.0));
        let current = Rect::new(1360.0, 660.0, 560.0, 420.0);
        drag.follow(current, Point::new(481.0, 341.0), screen(), 134.0);
        assert!(!drag.moved(), "a wobble is not a drag");
        drag.follow(current, Point::new(482.0, 342.0), screen(), 134.0);
        assert!(
            !drag.moved(),
            "two pixels of travel is still under the slop"
        );
        drag.follow(current, Point::new(484.0, 342.0), screen(), 134.0);
        assert!(drag.moved(), "four pixels is a drag");
    }

    #[test]
    fn a_drag_is_clamped_at_all_four_edges_of_the_output() {
        let current = Rect::new(1360.0, 660.0, 560.0, 420.0);
        let start = Point::new(480.0, 340.0);
        let sphere = |panel: Rect| Rect::centred(centre_of(panel, 134.0), 134.0);

        let mut left = Drag::start(start);
        let far_left = left.follow(current, Point::new(-5000.0, 340.0), screen(), 134.0);
        let left_sphere = sphere(far_left);
        assert_eq!(left_sphere.x, 0.0, "the sphere's left edge");
        assert!(left_sphere.fits_within(screen()));

        let mut up = Drag::start(start);
        let far_up = up.follow(current, Point::new(480.0, -5000.0), screen(), 134.0);
        let up_sphere = sphere(far_up);
        assert_eq!(up_sphere.y, 0.0, "the sphere's top edge");
        assert!(up_sphere.fits_within(screen()));
        assert!(
            far_up.y < 0.0,
            "the panel is allowed to clip above the output"
        );

        let mut right = Drag::start(start);
        let far_right = right.follow(current, Point::new(5000.0, 340.0), screen(), 134.0);
        let right_sphere = sphere(far_right);
        assert_eq!(right_sphere.right(), 1920.0, "the sphere's right edge");
        assert!(right_sphere.fits_within(screen()));

        let mut down = Drag::start(start);
        let far_down = down.follow(current, Point::new(480.0, 5000.0), screen(), 134.0);
        let down_sphere = sphere(far_down);
        assert_eq!(down_sphere.bottom(), 1080.0, "the sphere's bottom edge");
        assert!(down_sphere.fits_within(screen()));
    }

    #[test]
    fn a_drag_stopped_at_an_edge_moves_again_when_the_hand_comes_back() {
        let mut drag = Drag::start(Point::new(480.0, 340.0));
        let current = Rect::new(1360.0, 660.0, 560.0, 420.0);
        let pinned = drag.follow(current, Point::new(550.0, 340.0), screen(), 134.0);
        assert_eq!(pinned.right(), 1920.0, "the right edge stopped it");
        let back = drag.follow(
            Rect::new(pinned.x, pinned.y, 560.0, 420.0),
            Point::new(470.0, 340.0),
            screen(),
            134.0,
        );
        assert_eq!(
            back.x,
            pinned.x - 10.0,
            "ten pixels back is ten pixels of movement, not a wait"
        );
    }

    #[test]
    fn a_panel_larger_than_the_output_is_pinned_to_the_origin() {
        let tiny = Rect::new(0.0, 0.0, 100.0, 100.0);
        let mut drag = Drag::start(Point::new(10.0, 10.0));
        let current = Rect::new(0.0, 0.0, 560.0, 420.0);
        let moved = drag.follow(current, Point::new(400.0, 400.0), tiny, 134.0);
        let sphere = Rect::centred(centre_of(moved, 134.0), 134.0);
        assert_eq!(
            (sphere.x, sphere.y),
            (0.0, 0.0),
            "the sphere is pinned to the origin"
        );
    }
    #[test]
    fn the_sphere_centre_and_the_panel_corner_convert_both_ways() {
        let panel = Rect::new(1360.0, 660.0, 560.0, 420.0);
        let window = 134.0;
        let centre = centre_of(panel, window);
        assert_eq!(centre, Point::new(1920.0 - 67.0, 1080.0 - 67.0));
        let back = panel_of(centre, window, (560, 420));
        assert_eq!(back, panel);
    }

    #[test]
    fn a_pinned_centre_that_left_the_output_is_pulled_back_on() {
        let window = 134.0;
        let off = Point::new(5000.0, -400.0);
        let clamped = clamp_centre(off, window, PANEL, screen());
        let sphere = Rect::centred(clamped, window);
        assert!(
            sphere.fits_within(screen()),
            "{sphere:?} should lie inside the output"
        );
        assert_eq!(sphere.right(), 1920.0);
        assert_eq!(sphere.y, 0.0);
        assert!(
            panel_of(clamped, window, PANEL).y < 0.0,
            "the panel may clip above the output"
        );

        let on_screen = Point::new(900.0, 500.0);
        assert_eq!(
            clamp_centre(on_screen, window, PANEL, screen()),
            on_screen,
            "a centre that already fits is left alone"
        );
    }

    #[test]
    fn two_quick_clicks_on_the_same_spot_are_a_double_click() {
        let mut clicks = Clicks::default();
        let at = Point::new(500.0, 380.0);
        assert!(!clicks.press(1_000, at), "the first click is not a pair");
        assert!(clicks.press(1_300, at));
        assert!(
            !clicks.press(1_350, at),
            "the pair is consumed, so the third click starts again"
        );
    }

    #[test]
    fn a_slow_second_click_is_two_single_clicks() {
        let mut clicks = Clicks::default();
        let at = Point::new(500.0, 380.0);
        clicks.press(1_000, at);
        assert!(!clicks.press(1_000 + DOUBLE_CLICK_MS + 1, at));
        assert!(clicks.press(1_500, at), "the second pair is still a pair");
    }

    #[test]
    fn a_second_click_somewhere_else_is_not_a_double_click() {
        let mut clicks = Clicks::default();
        clicks.press(1_000, Point::new(500.0, 380.0));
        assert!(!clicks.press(1_100, Point::new(510.0, 380.0)));
        assert!(
            clicks.is_pending(),
            "a miss keeps the new press for the next one"
        );
    }

    #[test]
    fn a_drag_between_two_clicks_cancels_the_pair() {
        let mut clicks = Clicks::default();
        let at = Point::new(500.0, 380.0);
        clicks.press(1_000, at);
        clicks.cancel();
        assert!(!clicks.is_pending());
        assert!(
            !clicks.press(1_100, at),
            "the press that followed a drag is a single click"
        );
        assert!(
            clicks.press(1_150, at),
            "and the click after it still pairs up"
        );
    }

    #[test]
    fn the_double_click_window_and_distance_are_the_documented_ones() {
        let at = Point::new(500.0, 380.0);
        assert!(is_double(Some((1_000, at)), 1_400, at), "400 ms is inside");
        assert!(!is_double(Some((1_000, at)), 1_401, at));
        let edge = Point::new(500.0 + DOUBLE_CLICK_SLOP, 380.0);
        assert!(is_double(Some((1_000, at)), 1_100, edge));
        let beyond = Point::new(500.0 + DOUBLE_CLICK_SLOP + 0.5, 380.0);
        assert!(!is_double(Some((1_000, at)), 1_100, beyond));
        assert!(!is_double(None, 1_100, at));
        assert!(
            !is_double(Some((1_000, at)), 900, at),
            "a clock that runs backwards is not a double click"
        );
    }
}
