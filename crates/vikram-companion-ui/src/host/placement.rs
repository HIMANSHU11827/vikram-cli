//! Pure layer-shell placement math (anchors + margins) for the Loom host.

use crate::model::Mode;

pub const MARGIN: f64 = 20.0;
pub const RAIL_MARGIN: f64 = 12.0;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Placement {
    pub anchor_top: bool,
    pub anchor_bottom: bool,
    pub anchor_left: bool,
    pub anchor_right: bool,
    pub margin_top: i32,
    pub margin_right: i32,
    pub margin_bottom: i32,
    pub margin_left: i32,
}

fn clamp_margin(value: f64, max: f64) -> i32 {
    value.clamp(0.0, max.max(0.0)).round() as i32
}

/// Computes anchors and margins for a surface of `size` on a logical `viewport`.
/// `float_margin` is the dragged offset from the bottom-right corner in float mode.
pub fn placement_for(
    mode: Mode,
    size: (f64, f64),
    viewport: (f64, f64),
    float_margin: (f64, f64),
) -> Placement {
    match mode {
        Mode::Rail => Placement {
            anchor_top: true,
            anchor_bottom: false,
            anchor_left: false,
            anchor_right: false,
            margin_top: RAIL_MARGIN.round() as i32,
            margin_right: 0,
            margin_bottom: 0,
            margin_left: 0,
        },
        Mode::Float => {
            let max_right = (viewport.0 - size.0).max(0.0);
            let max_bottom = (viewport.1 - size.1).max(0.0);
            Placement {
                anchor_top: false,
                anchor_bottom: true,
                anchor_left: false,
                anchor_right: true,
                margin_top: 0,
                margin_right: clamp_margin(float_margin.0, max_right),
                margin_bottom: clamp_margin(float_margin.1, max_bottom),
                margin_left: 0,
            }
        }
        Mode::Docked | Mode::Paired => Placement {
            anchor_top: false,
            anchor_bottom: true,
            anchor_left: false,
            anchor_right: true,
            margin_top: 0,
            margin_right: MARGIN.round() as i32,
            margin_bottom: MARGIN.round() as i32,
            margin_left: 0,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn docked_and_paired_anchor_bottom_right_with_margin() {
        for mode in [Mode::Docked, Mode::Paired] {
            let p = placement_for(mode, (360.0, 56.0), (1920.0, 1080.0), (20.0, 20.0));
            assert!(!p.anchor_top && !p.anchor_left);
            assert!(p.anchor_bottom && p.anchor_right);
            assert_eq!((p.margin_right, p.margin_bottom), (20, 20));
        }
    }

    #[test]
    fn rail_anchors_top_centered_with_margin() {
        let p = placement_for(Mode::Rail, (360.0, 56.0), (1920.0, 1080.0), (20.0, 20.0));
        assert!(p.anchor_top);
        assert!(!p.anchor_bottom && !p.anchor_left && !p.anchor_right);
        assert_eq!(p.margin_top, 12);
        assert_eq!((p.margin_left, p.margin_right), (0, 0));
    }

    #[test]
    fn float_clamps_drag_to_viewport() {
        let p = placement_for(Mode::Float, (360.0, 200.0), (1920.0, 1080.0), (-50.0, 2000.0));
        assert!(p.anchor_bottom && p.anchor_right);
        assert_eq!(p.margin_right, 0);
        assert_eq!(p.margin_bottom, 880);
    }
}
