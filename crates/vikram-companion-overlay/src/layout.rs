//! Where the window sits, in logical compositor pixels.
//!
//! Everything here is arithmetic on plain numbers: a compositor is never involved, which is what
//! lets the placement rules be tested without a display.

use crate::mode::Mode;

/// A point in logical compositor space.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Point {
    pub x: f64,
    pub y: f64,
}

impl Point {
    pub fn new(x: f64, y: f64) -> Self {
        Self { x, y }
    }
}

/// A box in logical compositor space. `x`/`y` are the top-left corner.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

impl Rect {
    pub fn new(x: f64, y: f64, w: f64, h: f64) -> Self {
        Self { x, y, w, h }
    }

    /// A square of `side` logical pixels centred on `centre`.
    pub fn centred(centre: Point, side: f64) -> Self {
        Self::new(centre.x - side / 2.0, centre.y - side / 2.0, side, side)
    }

    pub fn right(&self) -> f64 {
        self.x + self.w
    }

    pub fn bottom(&self) -> f64 {
        self.y + self.h
    }

    pub fn centre(&self) -> Point {
        Point::new(self.x + self.w / 2.0, self.y + self.h / 2.0)
    }

    pub fn contains(&self, point: Point) -> bool {
        point.x >= self.x && point.x < self.right() && point.y >= self.y && point.y < self.bottom()
    }

    /// True when this box lies inside `outer` to within a pixel of rounding slop.
    pub fn fits_within(&self, outer: Rect) -> bool {
        const SLOP: f64 = 0.5;
        self.x >= outer.x - SLOP
            && self.y >= outer.y - SLOP
            && self.right() <= outer.right() + SLOP
            && self.bottom() <= outer.bottom() + SLOP
    }

    /// Shift (never shrink) the box so it lies inside `outer`.
    pub fn clamped_within(&self, outer: Rect) -> Rect {
        let x = if self.w >= outer.w {
            outer.x
        } else {
            self.x.clamp(outer.x, outer.right() - self.w)
        };
        let y = if self.h >= outer.h {
            outer.y
        } else {
            self.y.clamp(outer.y, outer.bottom() - self.h)
        };
        Rect::new(x, y, self.w, self.h)
    }

    /// Round to whole pixels, which is what a layer-shell margin carries.
    pub fn rounded(&self) -> Rect {
        Rect::new(
            self.x.round(),
            self.y.round(),
            self.w.round(),
            self.h.round(),
        )
    }
}

/// Which side of the pointer the sphere sits on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
    Left,
    Right,
}

impl Side {
    fn other(self) -> Side {
        match self {
            Side::Left => Side::Right,
            Side::Right => Side::Left,
        }
    }
}

/// Remembers the side the sphere is on, so it does not flicker between sides.
#[derive(Clone, Debug)]
pub struct SideMemory {
    side: Side,
}

impl Default for SideMemory {
    fn default() -> Self {
        Self { side: Side::Right }
    }
}

impl SideMemory {
    pub fn side(&self) -> Side {
        self.side
    }
}

/// The overlay's own geometry: the square window, the corner margin, and the pointer gap.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Config {
    /// Side of the square window, in logical pixels.
    pub window: f64,
    /// Distance from the output edge in docked mode.
    pub margin: f64,
    /// Distance from the pointer to the sphere's limb in cursor mode.
    pub gap: f64,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            window: 134.0,
            margin: 24.0,
            gap: 22.0,
        }
    }
}

/// The result of one placement decision.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Placement {
    /// Top-left corner and size of the window, in logical compositor space.
    pub rect: Rect,
    /// The mode that was actually used; cursor mode becomes docked when the pointer is unknown.
    pub mode: Mode,
}

/// Place the window.
///
/// In cursor mode the window's centre is `radius + gap` away from the pointer on the remembered
/// side, flipping sides only when the window would leave the output. In docked mode — and in
/// cursor mode with no pointer position — it sits `margin` from the bottom-right corner.
pub fn place(
    mode: Mode,
    cursor: Option<Point>,
    screen: Rect,
    config: Config,
    radius: f64,
    side: &mut SideMemory,
) -> Placement {
    let docked = Placement {
        rect: docked_rect(screen, config).clamped_within(screen),
        mode: Mode::Docked,
    };

    let Some(cursor) = cursor.filter(|point| point.x.is_finite() && point.y.is_finite()) else {
        return docked;
    };
    if mode == Mode::Docked {
        return docked;
    }

    let mut chosen = side.side;
    if !beside(cursor, config, radius, chosen).fits_within(screen) {
        let flipped = chosen.other();
        if beside(cursor, config, radius, flipped).fits_within(screen) {
            chosen = flipped;
        }
    }
    side.side = chosen;

    Placement {
        rect: beside(cursor, config, radius, chosen).clamped_within(screen),
        mode: Mode::Cursor,
    }
}

/// The undamped target: window centred `radius + gap` to one side of the pointer.
pub fn beside(cursor: Point, config: Config, radius: f64, side: Side) -> Rect {
    let reach = radius + config.gap;
    let centre = match side {
        Side::Right => Point::new(cursor.x + reach, cursor.y),
        Side::Left => Point::new(cursor.x - reach, cursor.y),
    };
    Rect::centred(centre, config.window)
}

/// The docked corner: bottom-right of `screen`, `margin` in from both edges.
pub fn docked_rect(screen: Rect, config: Config) -> Rect {
    Rect::new(
        screen.right() - config.window - config.margin,
        screen.bottom() - config.window - config.margin,
        config.window,
        config.window,
    )
}

/// The panel's box: its bottom-right corner sits on the sphere's, then it is pulled back inside
/// the output and rounded to whole pixels.
///
/// The sphere's corner is the anchor because it is the point `place` has always pinned — docked,
/// the sphere keeps exactly the corner it had when the surface was its own square.
pub fn anchored_at(sphere: Rect, panel: (u32, u32), _screen: Rect) -> Rect {
    let width = f64::from(panel.0);
    let height = f64::from(panel.1);
    // Only the sphere has to stay on screen. The bubble/card panel may extend past the edge and be
    // clipped there; clamping the panel would stop the sphere short of the top and left edges.
    Rect::new(
        sphere.right() - width,
        sphere.bottom() - height,
        width,
        height,
    )
    .rounded()
}

/// How far the pointer may sit from the sphere and still turn its face the whole way: at
/// this range the look saturates at `(±1, ±1)`, per axis. Three hundred and twenty logical
/// pixels is most of a glance across a docked corner without pinning the gaze to the edge.
pub const LOOK_RANGE_PX: f64 = 320.0;

/// Where the globe should look, `-1..=1` per axis (positive y is down-screen, the renderer's
/// convention), for a pointer at `cursor` against the sphere's `centre`. No pointer — a
/// compositor that will not report one — is no look: straight ahead, as before.
pub fn look_at(centre: Point, cursor: Option<Point>) -> (f32, f32) {
    let Some(cursor) = cursor else {
        return (0.0, 0.0);
    };
    let axis = |delta: f64| -> f32 {
        if delta.is_finite() {
            (delta / LOOK_RANGE_PX).clamp(-1.0, 1.0) as f32
        } else {
            0.0
        }
    };
    (axis(cursor.x - centre.x), axis(cursor.y - centre.y))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn screen() -> Rect {
        Rect::new(0.0, 0.0, 1920.0, 1080.0)
    }

    fn config() -> Config {
        Config {
            window: 134.0,
            ..Config::default()
        }
    }

    #[test]
    fn the_globe_looks_toward_the_pointer() {
        let centre = Point::new(500.0, 500.0);
        assert_eq!(look_at(centre, None), (0.0, 0.0), "no pointer, no look");
        assert_eq!(
            look_at(centre, Some(centre)),
            (0.0, 0.0),
            "a pointer on the globe is a straight-ahead stare"
        );
        assert_eq!(
            look_at(centre, Some(Point::new(500.0 + LOOK_RANGE_PX, 500.0))),
            (1.0, 0.0),
            "a pointer one range to the right is a full right look"
        );
        let (x, y) = look_at(centre, Some(Point::new(660.0, 340.0)));
        assert!(
            (x - 0.5).abs() < 1e-9 && (y + 0.5).abs() < 1e-9,
            "half a range right and up is a half look each way, y down-screen positive: ({x}, {y})"
        );
        assert_eq!(
            look_at(centre, Some(Point::new(9_999.0, -9_999.0))),
            (1.0, -1.0),
            "a far pointer saturates instead of throwing the face away"
        );
    }

    #[test]
    fn the_window_fits_the_sphere_with_padding() {
        let config = config();
        assert_eq!(config.window, 134.0);
        assert!(config.window > 2.0 * 51.0);
    }

    #[test]
    fn the_docked_box_sits_in_the_bottom_right_corner() {
        let rect = docked_rect(screen(), config());
        assert_eq!(rect.right(), 1920.0 - 24.0);
        assert_eq!(rect.bottom(), 1080.0 - 24.0);
        assert_eq!(rect.w, 134.0);
    }

    #[test]
    fn the_docked_box_respects_the_output_origin() {
        let second = Rect::new(1920.0, 0.0, 2560.0, 1440.0);
        let rect = docked_rect(second, config()).clamped_within(second);
        assert_eq!(rect.right(), 1920.0 + 2560.0 - 24.0);
        assert_eq!(rect.bottom(), 1440.0 - 24.0);
        assert!(
            rect.fits_within(second),
            "{rect:?} should lie inside {second:?}"
        );
    }

    #[test]
    fn the_sphere_sits_beside_the_pointer_on_the_right_by_default() {
        let mut side = SideMemory::default();
        let placement = place(
            Mode::Cursor,
            Some(Point::new(400.0, 500.0)),
            screen(),
            config(),
            51.0,
            &mut side,
        );
        assert_eq!(placement.mode, Mode::Cursor);
        assert_eq!(placement.rect.centre().x, 400.0 + 51.0 + 22.0);
        assert_eq!(placement.rect.centre().y, 500.0);
    }

    #[test]
    fn the_sphere_flips_to_the_left_near_the_right_edge() {
        let mut side = SideMemory::default();
        let placement = place(
            Mode::Cursor,
            Some(Point::new(1900.0, 500.0)),
            screen(),
            config(),
            51.0,
            &mut side,
        );
        assert_eq!(side.side(), Side::Left);
        assert_eq!(placement.rect.centre().x, 1900.0 - 51.0 - 22.0);
        assert!(placement.rect.fits_within(screen()));
    }

    #[test]
    fn the_sphere_keeps_its_side_until_the_edge_is_reached() {
        let mut side = SideMemory::default();
        place(
            Mode::Cursor,
            Some(Point::new(1850.0, 500.0)),
            screen(),
            config(),
            51.0,
            &mut side,
        );
        assert_eq!(side.side(), Side::Left);

        place(
            Mode::Cursor,
            Some(Point::new(700.0, 500.0)),
            screen(),
            config(),
            51.0,
            &mut side,
        );
        assert_eq!(
            side.side(),
            Side::Left,
            "the side is kept after a flip, not snapped back to the default"
        );
    }

    #[test]
    fn the_sphere_stays_inside_the_output_at_the_bottom_edge() {
        let mut side = SideMemory::default();
        let placement = place(
            Mode::Cursor,
            Some(Point::new(600.0, 1075.0)),
            screen(),
            config(),
            51.0,
            &mut side,
        );
        assert!(placement.rect.fits_within(screen()));
    }

    #[test]
    fn a_cursor_mode_without_a_pointer_degrades_to_the_docked_corner() {
        let mut side = SideMemory::default();
        let placement = place(Mode::Cursor, None, screen(), config(), 51.0, &mut side);
        assert_eq!(placement.mode, Mode::Docked);
        assert_eq!(
            placement.rect,
            docked_rect(screen(), config()).clamped_within(screen())
        );
    }

    #[test]
    fn a_nan_pointer_position_counts_as_no_pointer() {
        let mut side = SideMemory::default();
        let placement = place(
            Mode::Cursor,
            Some(Point::new(f64::NAN, 10.0)),
            screen(),
            config(),
            51.0,
            &mut side,
        );
        assert_eq!(placement.mode, Mode::Docked);
    }

    #[test]
    fn a_window_larger_than_the_output_is_pinned_to_its_origin() {
        let tiny = Rect::new(0.0, 0.0, 100.0, 100.0);
        let big = Config {
            window: 240.0,
            ..Config::default()
        };
        let rect = docked_rect(tiny, big).clamped_within(tiny);
        assert_eq!(rect.x, 0.0);
        assert_eq!(rect.y, 0.0);
    }

    #[test]
    fn a_point_is_inside_its_own_output() {
        assert!(screen().contains(Point::new(0.0, 0.0)));
        assert!(!screen().contains(Point::new(1920.0, 10.0)));
    }

    #[test]
    fn the_panel_hangs_off_the_spheres_bottom_right_corner() {
        let sphere = Rect::new(600.0, 400.0, 134.0, 134.0);
        let panel = anchored_at(sphere, (560, 420), screen());
        assert_eq!(panel.right(), sphere.right());
        assert_eq!(panel.bottom(), sphere.bottom());
        assert_eq!((panel.w, panel.h), (560.0, 420.0));
        assert!(panel.fits_within(screen()));
    }

    #[test]
    fn the_panel_may_leave_the_output_so_the_sphere_can_reach_the_corner() {
        let sphere = Rect::new(10.0, 20.0, 134.0, 134.0);
        let panel = anchored_at(sphere, (560, 420), screen());
        assert_eq!(panel.right(), sphere.right());
        assert_eq!(panel.bottom(), sphere.bottom());
        assert!(panel.x < 0.0, "the panel is allowed to clip on the left");
        assert!(panel.y < 0.0, "the panel is allowed to clip on the top");
    }
}
