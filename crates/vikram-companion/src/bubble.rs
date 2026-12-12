//! The speech bubble: a dotted LED outline, a dark fill, a streaming label, a voice equalizer
//! and a three-dot tail that reaches toward the sphere.
//!
//! Geometry is in cells and every mark is one LED, the same grid the sphere is drawn on, so the
//! bubble reads as another window onto the same matrix. The bubble is *not* bloomed: bloom is
//! the globe's glow, and smearing it over a dotted border would fill the dots into a solid line.
//!
//! The body is drawn from the frame's top-left corner, shifted three cells when the tail points
//! left or up so the tail still lands inside the frame.

use crate::font::{self, ADVANCE, GLYPH_H};
use crate::grid::Grid;
use crate::{Frame, PANEL_CELL, clamp01};

/// The outline is one cell thick, inset one cell from the frame edge.
pub(crate) const BORDER: i32 = 1;
/// Padding from the outline to the text, in cells.
pub(crate) const PAD_X: i32 = 4;
pub(crate) const PAD_Y: i32 = 2;
/// Corner cut: the first `CORNER` cells of each edge are dropped, which steps the corners of the
/// outline instead of squaring them.
pub(crate) const CORNER: i32 = 3;
/// One text row: the glyph plus a one-cell gap.
pub(crate) const LINE: i32 = GLYPH_H + 1;
/// Bars in the equalizer.
pub(crate) const EQ_BARS: usize = 5;
/// Tallest a bar can get, in cells.
pub(crate) const EQ_MAX: i32 = 6;
/// Cells between bar centres.
const EQ_PITCH: i32 = 2;
/// Cells between the last text row and the top of a full bar.
const EQ_GAP: i32 = 1;
/// Tail dots between the body and the sphere.
pub(crate) const TAIL_LEN: i32 = 3;
/// The voice level above which the tail wiggles. Below it the bubble is not talking, so a moving
/// tail would be liveness with nothing behind it.
pub(crate) const WIGGLE_LEVEL: f32 = 0.2;
/// The wiggle's frequency and lateral reach, in cells. Four beats a second, two cells each way.
const WIGGLE_HZ: f32 = 4.0;
const WIGGLE_CELLS: f32 = 2.0;
/// The bubble's pop-in starts at 85 % and settles at 100 %.
const POP_FROM: f32 = 0.85;
/// A frame is never narrower than this: below it the text has no column to stand in.
const MIN_WIDTH: i32 = 12;

/// Each bar's own reach, so the equalizer looks like a voice and not a staircase. The middle bar
/// runs tallest, the outer pair shortest.
const EQ_WEIGHTS: [f32; EQ_BARS] = [0.5, 0.8, 1.0, 0.7, 0.45];

const BORDER_LEVEL: f32 = 2.0;
const TEXT_LEVEL: f32 = 3.0;
const EQ_LEVEL: f32 = 3.0;
const TAIL_LEVEL: f32 = 2.0;
/// Palette level 0: the near-black fill behind the text.
const FILL_LEVEL: f32 = 0.0;

/// Which edge of the bubble the tail leaves from. Point it at the sphere.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TailSide {
    Right,
    Left,
    Bottom,
    Top,
}

/// The three widths the companion uses. Each is a whole number of cells.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BubbleSize {
    /// A short reaction.
    Small,
    /// A sentence or two.
    Medium,
    /// A paragraph.
    Large,
}

impl BubbleSize {
    /// The body width in cells, before the caller's cap. Doubled when
    /// [`crate::PANEL_CELL`] halved, so the pixel widths (116/148/200 cells at 4 px, now at
    /// 2 px) and the column counts the old sizes bought are preserved in pixels while each
    /// glyph draws half as wide.
    pub const fn cells(self) -> i32 {
        match self {
            BubbleSize::Small => 116,
            BubbleSize::Medium => 148,
            BubbleSize::Large => 200,
        }
    }
}

/// One frame's worth of bubble input. `visible_chars` is the typing head: characters past it are
/// not drawn, which is what makes the text stream in.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BubbleState<'a> {
    pub text: &'a str,
    pub visible_chars: usize,
    /// The voice envelope, 0..1: the equalizer's bar heights follow it.
    pub level: f32,
    pub tail: TailSide,
    pub size: BubbleSize,
    /// Seconds since the animation started. Drives the tail's wiggle while the voice level is
    /// above 0.2; with no clock the tail holds still.
    pub t: f32,
    /// The pop-in's progress, 0..1: the panel scales from 0.85 to 1 over 120 ms. 1 is the settled
    /// frame and is byte-identical to an unpopsed render; the scale is ignored while no characters
    /// are visible, because an empty bubble has not started speaking.
    pub pop_t: f32,
}

/// The body's size in cells, before any tail. A caller reserves this much room and places the
/// frame so the tail faces the sphere.
pub fn bubble_size(state: &BubbleState) -> (u16, u16) {
    let layout = BubbleLayout::new(state, state.size.cells(), usize::MAX);
    (layout.w as u16, layout.h as u16)
}

/// Glyph columns that fit a bubble body `width_cells` wide: the padding comes off both
/// edges, then one column per [`ADVANCE`]. Always at least one, matching the layout.
pub fn text_columns(width_cells: i32) -> i32 {
    ((width_cells.max(MIN_WIDTH) - 2 * PAD_X) / ADVANCE).max(1)
}

/// Wrap `text` (up to its typing head) for a body `max_width_cells` wide and at most
/// `max_rows` rows, keeping the newest rows when the wrap runs long. A single word longer
/// than a row is hard-split by [`font::wrap`], so every returned line is at most
/// [`text_columns`] glyphs: measured before drawing, the text provably fits the body it is
/// drawn in. An empty text is one empty row, the same blank line the layout draws.
pub fn fit_text(
    text: &str,
    visible_chars: usize,
    max_width_cells: i32,
    max_rows: usize,
) -> Vec<String> {
    let columns = text_columns(max_width_cells);
    let shown: String = text.chars().take(visible_chars).collect();
    let mut lines = font::wrap(&shown, columns);
    let max_rows = max_rows.max(1);
    if lines.len() > max_rows {
        lines.drain(..lines.len() - max_rows);
    }
    lines
}

/// Render the bubble, capped at `max_width_cells`. A cap narrower than the size wraps the text
/// into more rows, so the frame stays as wide as the caller allows and no wider.
pub fn render_bubble(state: &BubbleState, max_width_cells: u16) -> Frame {
    render_bubble_fitted(state, max_width_cells, usize::MAX)
}

/// Render the bubble capped at `max_width_cells` wide and `max_rows` text rows. Rows past
/// the cap are dropped from the top (the newest words stay), so the frame is never taller
/// than the rows the caller budgeted for — the guarantee [`fit_text`] measures.
pub fn render_bubble_fitted(state: &BubbleState, max_width_cells: u16, max_rows: usize) -> Frame {
    let layout = BubbleLayout::new(
        state,
        state.size.cells().min(max_width_cells as i32),
        max_rows,
    );
    let dots = wiggle(tail_dots(layout.w, layout.h, state.tail), state);
    let wide = matter(layout.origin.0 + layout.w, dots.iter().map(|dot| dot.0 + 1));
    let high = matter(layout.origin.1 + layout.h, dots.iter().map(|dot| dot.1 + 1));

    let cell = PANEL_CELL as u32;
    let mut grid = Grid::anchored(wide as u32 * cell, high as u32 * cell, PANEL_CELL as i32);

    fill(&mut grid, &layout);
    outline(&mut grid, &layout);
    text(&mut grid, &layout);
    equalizer(&mut grid, &layout, state.level);
    for (x, y) in dots {
        grid.put(x, y, TAIL_LEVEL);
    }

    // The pop-in scales the finished panel about its own centre. At `pop_t >= 1` the scale is
    // exactly one and the grid is untouched, so the settled frame does not move a single cell.
    let pop = clamp01(state.pop_t);
    if state.visible_chars > 0 && pop < 1.0 {
        let eased = 1.0 - (1.0 - pop).powi(3);
        let scale = POP_FROM + (1.0 - POP_FROM) * eased;
        grid.scale_about(wide as f32 / 2.0 - 0.5, high as f32 / 2.0 - 0.5, scale);
    }
    grid.into_frame()
}

/// The tail's lateral sway while speaking: four beats a second, two cells either side, read off
/// the clock so two frames of the same state always draw the same picture. A tail that points left
/// or right sways vertically; one that points up or down sways across.
fn wiggle(
    dots: [(i32, i32); TAIL_LEN as usize],
    state: &BubbleState,
) -> [(i32, i32); TAIL_LEN as usize] {
    if state.level <= WIGGLE_LEVEL || !state.t.is_finite() {
        return dots;
    }
    let offset =
        ((state.t * std::f32::consts::TAU * WIGGLE_HZ).sin() * WIGGLE_CELLS).round() as i32;
    if offset == 0 {
        return dots;
    }
    dots.map(|(x, y)| match state.tail {
        TailSide::Left | TailSide::Right => (x, y + offset),
        TailSide::Top | TailSide::Bottom => (x + offset, y),
    })
}

/// The frame's extent in cells: the body, grown if the tail reaches past it.
fn matter(body: i32, extents: impl Iterator<Item = i32>) -> i32 {
    extents.fold(body, |wide, edge| wide.max(edge)).max(1)
}

/// Everything the marks need, resolved once. Text is wrapped here so the height and the drawing
/// cannot disagree about how many rows the label takes.
struct BubbleLayout {
    w: i32,
    h: i32,
    /// Cell the body starts at: three cells right or down when the tail points left or up.
    origin: (i32, i32),
    text_y: i32,
    lines: Vec<String>,
    eq_bottom: i32,
}

impl BubbleLayout {
    fn new(state: &BubbleState, wanted: i32, max_rows: usize) -> Self {
        let w = wanted.max(MIN_WIDTH);
        let lines = fit_text(state.text, state.visible_chars, w, max_rows);
        let text_y = BORDER + PAD_Y;
        let body = lines.len() as i32 * LINE;
        let eq_bottom = text_y + body + EQ_GAP + EQ_MAX - 1;
        let h = eq_bottom + 1 + PAD_Y + BORDER;
        let origin = match state.tail {
            TailSide::Left => (TAIL_LEN, 0),
            TailSide::Top => (0, TAIL_LEN),
            TailSide::Right | TailSide::Bottom => (0, 0),
        };
        Self {
            w,
            h,
            origin,
            text_y,
            lines,
            eq_bottom,
        }
    }

    /// Shift a body-local cell into frame cells.
    fn at(&self, x: i32, y: i32) -> (i32, i32) {
        (self.origin.0 + x, self.origin.1 + y)
    }
}

/// The near-black panel. Only the interior is filled, so the gaps between the outline's dots
/// stay transparent and the border still reads as dots.
fn fill(grid: &mut Grid, layout: &BubbleLayout) {
    for y in 1..layout.h - 1 {
        for x in 1..layout.w - 1 {
            let (cell_x, cell_y) = layout.at(x, y);
            grid.put(cell_x, cell_y, FILL_LEVEL);
        }
    }
}

/// The dotted outline. A cell is on the outline when it lies on an edge and outside the corner
/// cut; the dots are every other outline cell, so the line is dashed at the same pitch in every
/// direction.
fn outline(grid: &mut Grid, layout: &BubbleLayout) {
    for y in 0..layout.h {
        for x in 0..layout.w {
            if !on_outline(x, y, layout.w, layout.h) || (x + y).rem_euclid(2) != 0 {
                continue;
            }
            let (cell_x, cell_y) = layout.at(x, y);
            grid.put(cell_x, cell_y, BORDER_LEVEL);
        }
    }
}

/// Whether a body-local cell belongs to the stepped outline.
fn on_outline(x: i32, y: i32, w: i32, h: i32) -> bool {
    if x < 0 || y < 0 || x >= w || y >= h {
        return false;
    }
    let to_edge_x = x.min(w - 1 - x);
    let to_edge_y = y.min(h - 1 - y);
    if to_edge_x > 0 && to_edge_y > 0 {
        return false;
    }
    to_edge_x + to_edge_y >= CORNER
}

fn text(grid: &mut Grid, layout: &BubbleLayout) {
    let max_x = layout.origin.0 + layout.w - PAD_X;
    for (row, line) in layout.lines.iter().enumerate() {
        let (cell_x, cell_y) = layout.at(PAD_X, layout.text_y + row as i32 * LINE);
        font::draw(grid, cell_x, cell_y, line, TEXT_LEVEL, 1, max_x);
    }
}

/// The bar heights for a voice level. Every bar has at least one cell, so the equalizer is
/// visible in silence, and the tallest is `EQ_MAX`.
pub(crate) fn equalizer_heights(level: f32) -> [i32; EQ_BARS] {
    let level = clamp01(level);
    let mut heights = [1; EQ_BARS];
    for (bar, weight) in EQ_WEIGHTS.iter().enumerate() {
        heights[bar] = 1 + (level * weight * (EQ_MAX - 1) as f32).round() as i32;
    }
    heights
}

/// The column of bar `bar`, counted from the left edge of the body.
pub(crate) fn equalizer_column(w: i32, bar: usize) -> i32 {
    w - 1 - PAD_X - (EQ_BARS - 1 - bar) as i32 * EQ_PITCH
}

fn equalizer(grid: &mut Grid, layout: &BubbleLayout, level: f32) {
    for (bar, height) in equalizer_heights(level).iter().enumerate() {
        let x = equalizer_column(layout.w, bar);
        // Right-aligned against the padding, and bottom-aligned on the band, so a silent voice
        // is a row of single cells rather than a floating stub.
        for step in 0..*height {
            let (cell_x, cell_y) = layout.at(x, layout.eq_bottom - step);
            grid.put(cell_x, cell_y, EQ_LEVEL);
        }
    }
}

/// The three tail dots, in frame cells, stepping away from `side`. The third dot is the one
/// nearest the sphere.
pub(crate) fn tail_dots(w: i32, h: i32, side: TailSide) -> [(i32, i32); TAIL_LEN as usize] {
    let (shift_x, shift_y) = match side {
        TailSide::Left => (TAIL_LEN, 0),
        TailSide::Top => (0, TAIL_LEN),
        TailSide::Right | TailSide::Bottom => (0, 0),
    };
    let middle_x = w / 2 - 1;
    let middle_y = h / 2 - 1;
    let mut dots = [(0, 0); TAIL_LEN as usize];
    for (step, dot) in dots.iter_mut().enumerate() {
        let step = step as i32;
        let (x, y) = match side {
            TailSide::Right => (w + step, middle_y + step),
            TailSide::Left => (-1 - step, middle_y + step),
            TailSide::Bottom => (middle_x + step, h + step),
            TailSide::Top => (middle_x + step, -1 - step),
        };
        *dot = (x + shift_x, y + shift_y);
    }
    dots
}

#[cfg(test)]
mod fit_tests {
    use super::*;

    #[test]
    fn fitted_lines_never_exceed_the_columns_or_the_row_budget() {
        // 148 cells wide is 17 columns; a long answer wraps past six rows and keeps the newest.
        let text = "the quick brown fox jumps over the lazy dog and keeps running on and on";
        let lines = fit_text(text, text.len(), 148, 6);
        assert!(lines.len() <= 6, "{lines:?}");
        assert!(
            lines.iter().all(|line| line.chars().count() <= 17),
            "{lines:?}"
        );
        assert_eq!(lines.last().unwrap(), "and on");
    }

    #[test]
    fn a_single_long_word_is_hard_split_inside_the_row() {
        let word = "x".repeat(40);
        let lines = fit_text(&word, 40, 148, 6);
        assert_eq!(lines.len(), 3, "{lines:?}");
        assert!(lines.iter().all(|line| line.chars().count() <= 17));
    }

    #[test]
    fn text_exactly_at_the_bound_stays_on_one_row() {
        let lines = fit_text("12345678901234567", 17, 148, 6);
        assert_eq!(lines, ["12345678901234567"]);
        let over = fit_text("123456789012345678", 18, 148, 6);
        assert_eq!(over.len(), 2, "{over:?}");
    }

    #[test]
    fn empty_and_untyped_text_fit_as_one_blank_row() {
        assert_eq!(fit_text("", 0, 148, 6), [""]);
        assert_eq!(fit_text("hello", 0, 148, 6), [""]);
    }

    #[test]
    fn a_narrower_body_wraps_to_fewer_columns_instead_of_overflowing() {
        // 44 cells is the smallest body that still holds columns: (44 − 8) / 8 = 4.
        let lines = fit_text("aa bb cc dd ee", 14, 44, 6);
        assert!(
            lines.iter().all(|line| line.chars().count() <= 4),
            "{lines:?}"
        );
        assert_eq!(text_columns(44), 4);
        assert_eq!(text_columns(0), 1, "a degenerate width still has a column");
    }

    #[test]
    fn a_fitted_render_is_never_taller_than_its_row_budget() {
        let state = BubbleState {
            text: "the quick brown fox jumps over the lazy dog and keeps running on and on and on",
            visible_chars: 78,
            level: 0.0,
            tail: TailSide::Bottom,
            size: BubbleSize::Medium,
            t: 0.0,
            pop_t: 1.0,
        };
        let frame = render_bubble_fitted(&state, 148, 2);
        // Two rows: body height is 43 cells, plus the 3-cell tail, at PANEL_CELL px.
        assert_eq!(frame.height, 46 * u32::from(crate::PANEL_CELL));
        assert!(frame.width <= 148 * u32::from(crate::PANEL_CELL));
    }
}
