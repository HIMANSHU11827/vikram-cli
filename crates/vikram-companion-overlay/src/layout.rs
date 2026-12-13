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

/// One monitor as the resolver sees it: its advertised name and its box. Pure on purpose — the
/// Wayland host builds these from `wl_output` info each time it needs one, so the selection
/// rules below are tested without a compositor. The name is empty when the compositor does not
/// advertise one (a protocol older than wl-output v4, or no xdg-output), which leaves the index
/// as the only way to ask for that monitor.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct OutputInfo {
    pub name: String,
    pub rect: Rect,
}

impl OutputInfo {
    pub fn new(name: impl Into<String>, rect: Rect) -> Self {
        Self {
            name: name.into(),
            rect,
        }
    }
}

/// Which output a selector landed on, and whether it genuinely matched one. `matched` is false
/// whenever the first output was kept by fallback — no selector, an empty one, an unknown name,
/// or an index past the end — so the caller can log the miss instead of silently obeying the
/// compositor's pick.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ResolvedOutput<'a> {
    pub info: &'a OutputInfo,
    pub matched: bool,
}

/// Resolve a `--output` selector against the available outputs.
///
/// The selector is trimmed. A name match wins first (case-insensitive, like `--mode` and
/// `--form`): an output literally named `1` is asked for by `1`, not shadowed by index 1. A
/// selector of nothing but digits then reads as a 0-based index into `outputs`. Anything else —
/// no selector, an empty one, an unknown name, an out-of-range index — keeps the first output,
/// unmatched. An empty `outputs` resolves to `None`: there is nowhere to put the sphere.
pub fn resolve_output<'a>(
    outputs: &'a [OutputInfo],
    selector: Option<&str>,
) -> Option<ResolvedOutput<'a>> {
    let first = outputs.first()?;
    let fallback = ResolvedOutput {
        info: first,
        matched: false,
    };
    let Some(selector) = selector
        .map(str::trim)
        .filter(|selector| !selector.is_empty())
    else {
        return Some(fallback);
    };
    if let Some(info) = outputs
        .iter()
        .find(|output| output.name.eq_ignore_ascii_case(selector))
    {
        return Some(ResolvedOutput {
            info,
            matched: true,
        });
    }
    if selector.bytes().all(|byte| byte.is_ascii_digit())
        && let Ok(index) = selector.parse::<usize>()
        && let Some(info) = outputs.get(index)
    {
        return Some(ResolvedOutput {
            info,
            matched: true,
        });
    }
    Some(fallback)
}

/// Whether a surface created for a chosen `--output` must be recreated on another output.
///
/// Layer-shell fixes a surface's output at creation, so following a chosen monitor across
/// hot-plug means destroying and recreating the surface; this is only the decision. `current`
/// and `desired` are positions in the *same* snapshot of the output list, rebuilt after the
/// change being handled — an output that no longer exists has no position, so `current` is
/// `None` for a surface whose entered output is gone. `desired` is the selector's matched
/// position, or the first remaining output when the match is gone (see [`resolve_output`]);
/// it is `None` when no selector was given or no output remains, and then the surface never
/// moves: an unchosen surface keeps the compositor's pick, as it always did.
pub fn output_move_needed(current: Option<usize>, desired: Option<usize>) -> bool {
    match desired {
        None => false,
        Some(desired) => current != Some(desired),
    }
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

/// The reticle on the pointer: the window centred so its hotspot coincides with `cursor`.
///
/// `hotspot_from_centre` is the vector from the frame centre (the reticle's heart) to the
/// hotspot in logical pixels — for the cursor form, (-4, -7) cells at the sphere's cell
/// pitch, per `draw_hotspot`'s first tick at (-TIP.x, -TIP.y). The centre is therefore
/// `cursor - hotspot_from_centre`, and the box is clamped inside `screen`: near an edge
/// the clamp shifts the box and the hotspot drifts off the pointer rather than leaving
/// the output. Callers filter a non-finite `cursor` first, as [`place`] does, and fall
/// back to docked placement for it.
pub fn on_tip(cursor: Point, screen: Rect, config: Config, hotspot_from_centre: Point) -> Rect {
    let centre = Point::new(
        cursor.x - hotspot_from_centre.x,
        cursor.y - hotspot_from_centre.y,
    );
    Rect::centred(centre, config.window).clamped_within(screen)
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

    #[test]
    fn the_reticle_hotspot_lands_on_the_pointer() {
        // `draw_hotspot` seats the tip at (-4, -7) cells from the heart; at a 4 px pitch
        // that is (-16, -28) px from the centre, so the centre must sit at
        // `cursor - hotspot_from_centre` for the hotspot to coincide with the pointer.
        let cursor = Point::new(400.0, 500.0);
        let hotspot_from_centre = Point::new(-16.0, -28.0);
        let rect = on_tip(cursor, screen(), config(), hotspot_from_centre);
        let centre = rect.centre();
        assert_eq!(
            Point::new(
                centre.x + hotspot_from_centre.x,
                centre.y + hotspot_from_centre.y
            ),
            cursor,
            "centre plus the hotspot offset is the pointer"
        );
        assert_eq!(centre, Point::new(416.0, 528.0));
        assert!(rect.fits_within(screen()));
    }

    #[test]
    fn the_reticle_clamps_inside_the_output_at_a_corner() {
        let hotspot_from_centre = Point::new(-16.0, -28.0);
        let top_left = on_tip(
            Point::new(2.0, 2.0),
            screen(),
            config(),
            hotspot_from_centre,
        );
        assert!(top_left.fits_within(screen()));
        assert_eq!(
            (top_left.x, top_left.y),
            (0.0, 0.0),
            "clamped to the output: the hotspot drifts off the pointer rather than leaving it"
        );

        let bottom_right = on_tip(
            Point::new(1918.0, 1078.0),
            screen(),
            config(),
            hotspot_from_centre,
        );
        assert!(bottom_right.fits_within(screen()));
        assert_eq!(bottom_right.right(), screen().right());
        assert_eq!(bottom_right.bottom(), screen().bottom());
    }

    fn outputs() -> Vec<OutputInfo> {
        vec![
            OutputInfo::new("HDMI-A-1", Rect::new(0.0, 0.0, 1920.0, 1080.0)),
            OutputInfo::new("DP-1", Rect::new(1920.0, 0.0, 2560.0, 1440.0)),
            OutputInfo::new("eDP-1", Rect::new(4480.0, 0.0, 1366.0, 768.0)),
        ]
    }

    #[test]
    fn an_output_name_selects_its_output() {
        let outputs = outputs();
        let resolved = resolve_output(&outputs, Some("DP-1")).unwrap();
        assert!(resolved.matched);
        assert_eq!(resolved.info.name, "DP-1");
        assert_eq!(resolved.info.rect.x, 1920.0);
    }

    #[test]
    fn an_output_name_matches_case_insensitively_and_trimmed() {
        let outputs = outputs();
        for selector in ["dp-1", "DP-1 ", " HdMi-A-1"] {
            let resolved = resolve_output(&outputs, Some(selector)).unwrap();
            assert!(resolved.matched, "{selector:?}");
            assert_eq!(
                resolved.info.name.to_ascii_lowercase(),
                selector.trim().to_ascii_lowercase(),
                "{selector:?}"
            );
        }
    }

    #[test]
    fn a_numeric_selector_selects_by_zero_based_index() {
        let outputs = outputs();
        let resolved = resolve_output(&outputs, Some("1")).unwrap();
        assert!(resolved.matched);
        assert_eq!(resolved.info.name, "DP-1");
        assert_eq!(
            resolve_output(&outputs, Some("0")).unwrap().info.name,
            "HDMI-A-1"
        );
        assert_eq!(
            resolve_output(&outputs, Some(" 2 ")).unwrap().info.name,
            "eDP-1"
        );
    }

    #[test]
    fn a_name_that_reads_as_an_index_wins_over_the_index() {
        let outputs = vec![
            OutputInfo::new("1", Rect::default()),
            OutputInfo::new("DP-1", Rect::default()),
        ];
        let resolved = resolve_output(&outputs, Some("1")).unwrap();
        assert!(resolved.matched);
        assert_eq!(resolved.info.name, "1");
    }

    #[test]
    fn an_unknown_output_falls_back_to_the_first_unmatched() {
        let outputs = outputs();
        for selector in [Some("VGA-0"), Some("9"), Some("-1")] {
            let resolved = resolve_output(&outputs, selector).unwrap();
            assert!(!resolved.matched, "{selector:?}");
            assert_eq!(resolved.info.name, "HDMI-A-1", "{selector:?}");
        }
    }

    #[test]
    fn no_selector_keeps_the_first_output() {
        let outputs = outputs();
        for selector in [None, Some(""), Some("   ")] {
            let resolved = resolve_output(&outputs, selector).unwrap();
            assert!(!resolved.matched, "{selector:?}");
            assert_eq!(resolved.info.name, "HDMI-A-1", "{selector:?}");
        }
    }

    #[test]
    fn an_output_without_a_name_is_reached_by_index_only() {
        let outputs = vec![
            OutputInfo::new("", Rect::default()),
            OutputInfo::new("DP-1", Rect::default()),
        ];
        let by_index = resolve_output(&outputs, Some("0")).unwrap();
        assert!(by_index.matched);
        assert_eq!(by_index.info.name, "");
    }

    #[test]
    fn no_outputs_resolve_to_none() {
        let outputs: Vec<OutputInfo> = Vec::new();
        assert!(resolve_output(&outputs, Some("DP-1")).is_none());
        assert!(resolve_output(&outputs, Some("0")).is_none());
        assert!(resolve_output(&outputs, None).is_none());
    }

    fn index_of(outputs: &[OutputInfo], info: &OutputInfo) -> usize {
        outputs
            .iter()
            .position(|output| std::ptr::eq(output, info))
            .unwrap()
    }

    #[test]
    fn no_selector_never_moves_the_surface() {
        // `desired` is `None` when no selector was given (and when no output
        // remains): wherever the surface sits, there is nothing to chase.
        assert!(!output_move_needed(Some(0), None));
        assert!(!output_move_needed(Some(2), None));
        assert!(!output_move_needed(None, None));
    }

    #[test]
    fn a_surface_already_on_its_desired_output_stays() {
        assert!(!output_move_needed(Some(0), Some(0)));
        assert!(!output_move_needed(Some(1), Some(1)));
    }

    #[test]
    fn a_chosen_output_that_appears_later_is_moved_to() {
        assert!(output_move_needed(Some(0), Some(1)));
        // Not yet entered anywhere, but a chosen target exists: move to it.
        assert!(output_move_needed(None, Some(1)));
    }

    #[test]
    fn a_destroyed_chosen_output_moves_to_the_first_remaining() {
        assert!(output_move_needed(None, Some(0)));
    }

    #[test]
    fn hotplug_scenarios_resolve_against_one_snapshot() {
        // Both indices come from the same output list, rebuilt after the
        // change: the gone output has no position (`None`), while the
        // desired one is the selector's match or the first remaining.
        let before = outputs();
        let chosen = resolve_output(&before, Some("DP-1")).unwrap();
        assert!(chosen.matched);
        assert_eq!(index_of(&before, chosen.info), 1);
        assert!(!output_move_needed(
            Some(index_of(&before, chosen.info)),
            Some(index_of(&before, chosen.info))
        ));

        // DP-1 unplugged: the snapshot lists only the survivors, the
        // surface's entered output (DP-1) is absent from it, and the
        // selector falls back to the first remaining output.
        let after: Vec<OutputInfo> = before
            .iter()
            .filter(|output| output.name != "DP-1")
            .cloned()
            .collect();
        let fallback = resolve_output(&after, Some("DP-1")).unwrap();
        assert!(!fallback.matched, "a gone name cannot match");
        let desired = index_of(&after, fallback.info);
        let current = after.iter().position(|output| output.name == "DP-1");
        assert_eq!(current, None);
        assert_eq!(desired, 0, "the first remaining output");
        assert!(output_move_needed(current, Some(desired)));

        // Starting on the fallback first output, then the chosen monitor
        // appears: desired becomes its position and the surface moves.
        let only_first = vec![before[0].clone()];
        let start = resolve_output(&only_first, Some("DP-1")).unwrap();
        assert!(!start.matched);
        assert!(!output_move_needed(
            Some(index_of(&only_first, start.info)),
            Some(index_of(&only_first, start.info))
        ));
        let now = outputs();
        let appeared = resolve_output(&now, Some("DP-1")).unwrap();
        assert!(appeared.matched);
        assert!(output_move_needed(
            Some(0),
            Some(index_of(&now, appeared.info))
        ));
    }
}
