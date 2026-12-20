//! The LED cell grid: level indices in, palette pixels out.
//!
//! A cell is `P` device pixels wide and holds one LED: a `3·P/4` square dot at the cell's
//! top-left and the remaining `P/4` as gap, exactly the 3×3 dot with a one-subpixel gap the
//! reference matrix uses. Cell `(0, 0)` starts at the centre of the frame, so a point drawn at
//! a cell coordinate lands its dot's top-left corner there.
//!
//! Writes are brightest-wins: two dots that round to the same cell keep the brighter one, which
//! is what lets 520 overlapping spiral points read as a globe.

use crate::{Frame, PALETTE};

/// A pixel no dot has touched. Kept out of the 0..=4 level range on purpose, so "darkest
/// palette entry" and "nothing drawn here" stay different answers.
pub(crate) const TRANSPARENT: u8 = u8::MAX;

/// The brightest palette index.
pub(crate) const TOP_LEVEL: u8 = 4;

pub(crate) struct Grid {
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) cell: i32,
    levels: Vec<u8>,
    origin_x: i32,
    origin_y: i32,
}

impl Grid {
    pub(crate) fn new(width: u32, height: u32, cell: i32) -> Self {
        Self::with_origin(width, height, cell, (width / 2) as i32, (height / 2) as i32)
    }

    /// A grid whose cell `(0, 0)` starts at the frame's top-left pixel. The panels — bubble and
    /// card — are laid out from their own corner, so they cannot use the sphere's centred origin.
    pub(crate) fn anchored(width: u32, height: u32, cell: i32) -> Self {
        Self::with_origin(width, height, cell, 0, 0)
    }

    fn with_origin(width: u32, height: u32, cell: i32, origin_x: i32, origin_y: i32) -> Self {
        assert!(
            cell >= 2 && cell % 2 == 0,
            "the cell must be a whole number of subpixels"
        );
        Self {
            width,
            height,
            cell,
            levels: vec![TRANSPARENT; (width as usize) * (height as usize)],
            origin_x,
            origin_y,
        }
    }

    /// The dot edge: three quarters of the cell, the rest is the gap.
    fn dot(&self) -> i32 {
        self.cell * 3 / 4
    }

    /// The top-left device pixel of a cell.
    fn corner(&self, x: i32, y: i32) -> (i32, i32) {
        (self.origin_x + x * self.cell, self.origin_y + y * self.cell)
    }

    /// Draw one LED at cell coordinates, brightest-wins.
    pub(crate) fn put(&mut self, x: i32, y: i32, level: f32) {
        let (left, top) = self.corner(x, y);
        let dot = self.dot();
        self.fill(left, top, dot, dot, quantise(level), false);
    }

    /// Write one device pixel, brightest-wins. The bubble's text is drawn at the face's native
    /// 7×14 px size — one pixel per font pixel — rather than as 2 px cells, so it needs a write
    /// that is finer than [`Grid::put`].
    pub(crate) fn pixel(&mut self, x: i32, y: i32, level: f32) {
        self.fill(x, y, 1, 1, quantise(level), false);
    }

    /// Fill a device-pixel rectangle, brightest-wins. The bubble's body is a solid rectangle
    /// rather than a field of dots: a dotted fill leaves three quarters of every cell empty, and
    /// whatever is behind the overlay reads through the gaps.
    pub(crate) fn solid(&mut self, left: i32, top: i32, wide: i32, high: i32, level: f32) {
        self.fill(left, top, wide, high, quantise(level), false);
    }

    /// The cells that intersect the frame, as `(first_x, first_y, columns, rows)`.
    pub(crate) fn cell_bounds(&self) -> (i32, i32, i32, i32) {
        let first_x = (-self.origin_x).div_euclid(self.cell);
        let first_y = (-self.origin_y).div_euclid(self.cell);
        let last_x = (self.width as i32 - 1 - self.origin_x).div_euclid(self.cell);
        let last_y = (self.height as i32 - 1 - self.origin_y).div_euclid(self.cell);
        (first_x, first_y, last_x - first_x + 1, last_y - first_y + 1)
    }

    /// The brightest level in a cell's dot, or [`TRANSPARENT`] when nothing was drawn there.
    pub(crate) fn cell_level(&self, x: i32, y: i32) -> u8 {
        let (left, top) = self.corner(x, y);
        let dot = self.dot();
        let mut level = TRANSPARENT;
        for py in top..top + dot {
            if py < 0 || py >= self.height as i32 {
                continue;
            }
            for px in left..left + dot {
                if px < 0 || px >= self.width as i32 {
                    continue;
                }
                let slot = self.levels[py as usize * self.width as usize + px as usize];
                if slot != TRANSPARENT && (level == TRANSPARENT || slot > level) {
                    level = slot;
                }
            }
        }
        level
    }

    /// Overwrite a cell's dot with one level. Bloom owns a cell once it has decided the final
    /// value, so this replaces rather than brightens — the glow can also *dim* the gap around a
    /// bright core.
    pub(crate) fn write_cell(&mut self, x: i32, y: i32, level: f32) {
        let (left, top) = self.corner(x, y);
        let dot = self.dot();
        self.fill(left, top, dot, dot, quantise(level), true);
    }

    /// Take a cell's dot back to untouched. Used by the entrance masks, which reveal the frame a
    /// piece at a time instead of drawing a second, different picture.
    pub(crate) fn clear_cell(&mut self, x: i32, y: i32) {
        let (left, top) = self.corner(x, y);
        let dot = self.dot();
        self.fill(left, top, dot, dot, TRANSPARENT, true);
    }

    /// Move every lit cell through `map`, brightest-wins where two land together. This is how the
    /// motions that are a pure transform — a card sliding, a bubble popping, a sphere squashing —
    /// stay one drawing pass instead of a second renderer.
    fn remap(&mut self, map: impl Fn(f32, f32) -> (f32, f32)) {
        let (first_x, first_y, columns, rows) = self.cell_bounds();
        let mut cells = Vec::new();
        for y in first_y..first_y + rows {
            for x in first_x..first_x + columns {
                let level = self.cell_level(x, y);
                if level != TRANSPARENT {
                    cells.push((x, y, level));
                }
            }
        }
        if cells.is_empty() {
            return;
        }
        self.levels.fill(TRANSPARENT);
        for (x, y, level) in cells {
            let (moved_x, moved_y) = map(x as f32, y as f32);
            self.put(
                moved_x.round() as i32,
                moved_y.round() as i32,
                f32::from(level),
            );
        }
    }

    /// Scale the drawing about `(centre_x, centre_y)` in cell space. A scale of exactly one is a
    /// no-op, so the settled frame stays byte-identical to an unscaled render.
    pub(crate) fn scale_about(&mut self, centre_x: f32, centre_y: f32, scale: f32) {
        if !scale.is_finite() || (scale - 1.0).abs() < f32::EPSILON {
            return;
        }
        self.remap(|x, y| {
            (
                centre_x + (x - centre_x) * scale,
                centre_y + (y - centre_y) * scale,
            )
        });
    }

    /// Move the drawing down by `cells`. Negative moves it up; zero is a no-op.
    pub(crate) fn shift_y(&mut self, cells: i32) {
        if cells == 0 {
            return;
        }
        self.remap(|x, y| (x, y + cells as f32));
    }

    /// Squash or stretch vertically: `y' = y · scale + offset`. The x axis is untouched, which is
    /// what makes a drop read as weight on one axis rather than a zoom.
    pub(crate) fn stretch_y(&mut self, scale: f32, offset: f32) {
        if !scale.is_finite() || scale <= 0.0 {
            return;
        }
        if (scale - 1.0).abs() < f32::EPSILON && offset.abs() < f32::EPSILON {
            return;
        }
        self.remap(|x, y| (x, y * scale + offset));
    }

    fn fill(&mut self, left: i32, top: i32, wide: i32, high: i32, index: u8, overwrite: bool) {
        if index == TRANSPARENT && !overwrite {
            return;
        }
        for py in top..top + high {
            if py < 0 || py >= self.height as i32 {
                continue;
            }
            let row = py as usize * self.width as usize;
            for px in left..left + wide {
                if px < 0 || px >= self.width as i32 {
                    continue;
                }
                let slot = &mut self.levels[row + px as usize];
                if overwrite || *slot == TRANSPARENT || index > *slot {
                    *slot = index;
                }
            }
        }
    }

    pub(crate) fn into_frame(self) -> Frame {
        self.into_frame_with(PALETTE)
    }

    pub(crate) fn into_frame_with(self, palette: [[u8; 3]; 5]) -> Frame {
        let mut pixels = Vec::with_capacity(self.levels.len() * 4);
        for level in self.levels {
            if level == TRANSPARENT {
                pixels.extend_from_slice(&[0, 0, 0, 0]);
            } else {
                let [r, g, b] = palette[level.min(TOP_LEVEL) as usize];
                pixels.extend_from_slice(&[r, g, b, 255]);
            }
        }
        Frame {
            width: self.width,
            height: self.height,
            pixels,
        }
    }
}

/// 4×4 ordered dither, the one table the whole crate samples. Eight of the sixteen thresholds are
/// under 0.5, so a pass at 0.5 keeps exactly half of the cells.
pub(crate) const BAYER: [u8; 16] = [
    0, 8, 2, 10, //
    12, 4, 14, 6, //
    3, 11, 1, 9, //
    15, 7, 13, 5,
];

/// The ordered-dither value of a cell, 0..=15.
pub(crate) fn bayer_dot(x: i32, y: i32) -> u8 {
    BAYER[((y & 3) * 4 + (x & 3)) as usize]
}

/// The ordered-dither threshold of a cell, in 0..1.
pub(crate) fn bayer_threshold(x: i32, y: i32) -> f32 {
    (bayer_dot(x, y) as f32 + 0.5) / 16.0
}

/// Round to a palette index, clamped to the five levels.
pub(crate) fn quantise(level: f32) -> u8 {
    if level.is_finite() {
        level.clamp(0.0, TOP_LEVEL as f32).round() as u8
    } else {
        0
    }
}
