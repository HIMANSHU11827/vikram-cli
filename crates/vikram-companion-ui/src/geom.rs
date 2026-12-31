//! Logical geometry shared by scene layout, hit testing and the host.

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Size {
    pub w: f32,
    pub h: f32,
}

impl Size {
    pub const fn new(w: f32, h: f32) -> Self {
        Self { w, h }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Rect {
    pub const fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        Self { x, y, w, h }
    }

    pub fn right(&self) -> f32 {
        self.x + self.w
    }

    pub fn bottom(&self) -> f32 {
        self.y + self.h
    }

    pub fn contains(&self, px: f32, py: f32) -> bool {
        px >= self.x && py >= self.y && px < self.right() && py < self.bottom()
    }
}

/// Clamps a floating-mode cluster origin so the whole cluster stays inside the output.
pub fn clamp_float_pos(pos: (f32, f32), cluster: (f32, f32), viewport: (f32, f32)) -> (f32, f32) {
    let max_x = (viewport.0 - cluster.0).max(0.0);
    let max_y = (viewport.1 - cluster.1).max(0.0);
    (pos.0.clamp(0.0, max_x), pos.1.clamp(0.0, max_y))
}

/// Initial floating-mode position: bottom-right with a 20px margin, clamped to the output.
pub fn default_float_pos(cluster: (f32, f32), viewport: (f32, f32)) -> (f32, f32) {
    clamp_float_pos(
        (viewport.0 - cluster.0 - 20.0, viewport.1 - cluster.1 - 20.0),
        cluster,
        viewport,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rect_contains_is_half_open() {
        let r = Rect::new(10.0, 20.0, 30.0, 40.0);
        assert!(r.contains(10.0, 20.0));
        assert!(r.contains(39.9, 59.9));
        assert!(!r.contains(40.0, 30.0));
        assert!(!r.contains(10.0, 60.0));
    }

    #[test]
    fn float_clamp_keeps_cluster_inside_output() {
        let pos = clamp_float_pos((-50.0, 2000.0), (520.0, 300.0), (1920.0, 1080.0));
        assert_eq!(pos, (0.0, 780.0));
    }

    #[test]
    fn float_clamp_handles_cluster_larger_than_viewport() {
        let pos = clamp_float_pos((100.0, 100.0), (800.0, 600.0), (640.0, 480.0));
        assert_eq!(pos, (0.0, 0.0));
    }

    #[test]
    fn default_float_is_bottom_right_with_margin() {
        let pos = default_float_pos((360.0, 160.0), (1920.0, 1080.0));
        assert_eq!(pos, (1540.0, 900.0));
    }
}
