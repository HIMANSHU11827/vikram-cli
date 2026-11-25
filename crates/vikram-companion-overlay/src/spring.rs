//! A critically damped spring, the only smoothing the overlay needs.
//!
//! A critically damped spring reaches its target without overshooting, so the sphere never
//! wobbles past the pointer and back. Integrating in fixed substeps keeps one long frame (a
//! compositor stall) from blowing the system up.

use crate::layout::Point;

/// Below this many seconds of step the spring is considered still.
pub const MIN_STEP: f64 = 1.0 / 240.0;

/// A two-dimensional spring with one stiffness for both axes.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Spring {
    position: Point,
    velocity: Point,
    omega: f64,
}

impl Spring {
    /// A spring at rest at `position`, tuned to settle in roughly a third of a second.
    pub fn new(position: Point) -> Self {
        Self {
            position,
            velocity: Point::default(),
            omega: 9.0,
        }
    }

    /// The same spring with a different stiffness (radians per second).
    pub fn with_stiffness(mut self, omega: f64) -> Self {
        if omega.is_finite() && omega > 0.0 {
            self.omega = omega;
        }
        self
    }

    pub fn position(&self) -> Point {
        self.position
    }

    pub fn velocity(&self) -> Point {
        self.velocity
    }

    /// Jump straight to `target`, dropping all velocity. Used for the first frame so the sphere
    /// does not fly in from the origin.
    pub fn snap_to(&mut self, target: Point) {
        self.position = target;
        self.velocity = Point::default();
    }

    /// Advance `dt` seconds toward `target` and return the new position.
    pub fn step(&mut self, target: Point, dt: f64) -> Point {
        if !dt.is_finite() || dt <= 0.0 || !target.x.is_finite() || !target.y.is_finite() {
            return self.position;
        }
        let total = dt.min(0.25);
        let mut remaining = total;
        while remaining > 0.0 {
            let h = remaining.min(MIN_STEP * 4.0);
            let k = self.omega * self.omega;
            let c = 2.0 * self.omega;
            let ax = k * (target.x - self.position.x) - c * self.velocity.x;
            let ay = k * (target.y - self.position.y) - c * self.velocity.y;
            self.velocity.x += ax * h;
            self.velocity.y += ay * h;
            self.position.x += self.velocity.x * h;
            self.position.y += self.velocity.y * h;
            remaining -= h;
        }
        self.position
    }

    /// True when the spring is within `tolerance` of `target` and effectively still.
    pub fn is_settled(&self, target: Point, tolerance: f64) -> bool {
        let dx = (target.x - self.position.x).abs();
        let dy = (target.y - self.position.y).abs();
        let speed = self.velocity.x.hypot(self.velocity.y);
        dx <= tolerance && dy <= tolerance && speed <= tolerance * self.omega
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_spring_converges_on_a_still_target() {
        let target = Point::new(100.0, 50.0);
        let mut spring = Spring::new(Point::default());
        for _ in 0..240 {
            spring.step(target, 1.0 / 60.0);
        }
        let settled = spring.position();
        assert!(
            (settled.x - target.x).abs() < 0.01 && (settled.y - target.y).abs() < 0.01,
            "expected to settle on {target:?}, got {settled:?}"
        );
        assert!(spring.is_settled(target, 0.05));
    }

    #[test]
    fn a_critically_damped_spring_does_not_overshoot_its_target() {
        let target = Point::new(200.0, 0.0);
        let mut spring = Spring::new(Point::default());
        let mut furthest = 0.0_f64;
        for _ in 0..600 {
            let at = spring.step(target, 1.0 / 120.0);
            furthest = furthest.max(at.x);
        }
        assert!(
            furthest <= target.x + 0.001,
            "the spring reached {furthest}, past its target {}",
            target.x
        );
    }

    #[test]
    fn a_zero_delta_time_leaves_the_spring_untouched() {
        let mut spring = Spring::new(Point::new(10.0, 10.0));
        let before = spring.position();
        spring.step(Point::new(500.0, 500.0), 0.0);
        assert_eq!(spring.position(), before);
        spring.step(Point::new(500.0, 500.0), f64::NAN);
        assert_eq!(spring.position(), before);
    }

    #[test]
    fn one_long_frame_does_not_explode_the_spring() {
        let mut spring = Spring::new(Point::default());
        spring.step(Point::new(1000.0, 1000.0), 30.0);
        assert!(spring.position().x.is_finite() && spring.position().x <= 1_000.000_001);
    }

    #[test]
    fn snapping_drops_the_old_velocity() {
        let mut spring = Spring::new(Point::default());
        spring.step(Point::new(500.0, 0.0), 1.0 / 60.0);
        spring.snap_to(Point::new(7.0, 7.0));
        assert_eq!(spring.position(), Point::new(7.0, 7.0));
        assert_eq!(spring.velocity(), Point::default());
    }
}
