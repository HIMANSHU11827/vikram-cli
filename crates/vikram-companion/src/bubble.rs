//! The speech bubble: a solid rectangle, a dark fill, the answer's text, a voice equalizer and a
//! three-dot tail that reaches toward the sphere.
//!
//! The body is a rectangle, not a dotted ring: a fill drawn as one LED per cell leaves three
//! quarters of every cell empty, and whatever sits behind the overlay reads through those gaps —
//! the desktop app's own transcript showed through the bubble it was talking about. The outline
//! and the fill are therefore solid bands of pixels, and only the tail keeps the dotted LED step.
//!
//! The text is drawn at the face's native size, one device pixel per font pixel (`font::draw_fine`).
//! Drawn as cells it was 28 px tall per line at the panel's 2 px pitch, which put three words on
//! screen and pushed the rest out of the panel; at native size the same rectangle holds four times
//! the words and the reader can see a whole answer at once.
//!
//! Geometry here is in device pixels. The frame is rounded to whole cells so the panel that places
//! it — which counts in cells — and this module cannot disagree by half a pixel.

use crate::font::{self, ADVANCE, GLYPH_H};
use crate::grid::Grid;
use crate::{Frame, PALETTE, PANEL_CELL, clamp01};

/// Device pixels per cell, the pitch the panel's LED marks use.
const CELL: i32 = PANEL_CELL as i32;

/// The outline is two pixels thick — one cell — at the frame's edge.
pub(crate) const BORDER: i32 = 2;
/// Padding from the outline to the text, in device pixels.
pub(crate) const PAD_X: i32 = 8;
pub(crate) const PAD_Y: i32 = 6;
/// One text row: the 14 px glyph plus a two-pixel gap. The glyph keeps its native height, so a
/// row is half as tall as a cell-drawn one.
pub(crate) const LINE: i32 = GLYPH_H + 2;
/// Bars in the equalizer.
pub(crate) const EQ_BARS: usize = 5;
/// Tallest a bar can get, in device pixels.
pub(crate) const EQ_MAX: i32 = 10;
/// Bar width and the pixel step between bar left edges.
const EQ_WIDTH: i32 = 2;
const EQ_PITCH: i32 = 4;
/// Pixels between the last text row and the top of a full bar.
const EQ_GAP: i32 = 4;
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
/// A frame is never narrower than this, in device pixels: the padding plus one glyph column.
const MIN_WIDTH: i32 = 2 * PAD_X + ADVANCE;

/// Each bar's own reach, so the equalizer looks like a voice and not a staircase. The middle bar
/// runs tallest, the outer pair shortest.
const EQ_WEIGHTS: [f32; EQ_BARS] = [0.5, 0.8, 1.0, 0.7, 0.45];

const BORDER_LEVEL: f32 = 2.0;
const TEXT_LEVEL: f32 = 3.0;
const EQ_LEVEL: f32 = 3.0;
const TAIL_LEVEL: f32 = 2.0;
/// Palette level 0: the near-black fill behind the text.
const FILL_LEVEL: f32 = 0.0;

/// Action button geometry in device pixels (even so cell-space rects align exactly).
const BTN_PAD_X: i32 = 6;
const BTN_PAD_Y: i32 = 2;
const BTN_BORDER: i32 = 1;
const BTN_GAP_X: i32 = 6;
const BTN_GAP_Y: i32 = 4;
const BTN_HEIGHT: i32 = 2 * BTN_BORDER + 2 * BTN_PAD_Y + GLYPH_H;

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
    /// The body width in cells, before the caller's cap. Regular bubble sizes at
    /// [`crate::PANEL_CELL`] px: 176/224/300 px wide, glyphs small enough that a
    /// sentence fits without dominating the screen.
    pub const fn cells(self) -> i32 {
        match self {
            BubbleSize::Small => 88,
            BubbleSize::Medium => 112,
            BubbleSize::Large => 150,
        }
    }
}

/// One frame's worth of bubble input. Only the first `visible_chars` characters are drawn; the
/// overlay passes the whole answer's count, while tests and transient labels may pass less.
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
    /// Optional `(yes_label, no_label)` action buttons drawn in a reserved row at the bottom-right.
    pub actions: Option<(&'a str, &'a str)>,
}

impl<'a> BubbleState<'a> {
    /// Attach `(yes_label, no_label)` action buttons to the bubble.
    pub const fn with_actions(mut self, yes: &'a str, no: &'a str) -> Self {
        self.actions = Some((yes, no));
        self
    }
}

/// Clickable `[Yes]` / `[No]` button rects in the bubble's cell space.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BubbleActionRects {
    pub yes: crate::card::Rect,
    pub no: crate::card::Rect,
}

/// Clickable action button rects in cell space for `render_bubble(state, max_width_cells)`.
pub fn bubble_action_rects(state: &BubbleState, max_width_cells: u16) -> Option<BubbleActionRects> {
    let layout = BubbleLayout::new(
        state,
        state.size.cells().min(max_width_cells as i32),
        usize::MAX,
    );
    layout.actions.as_ref().map(|actions| BubbleActionRects {
        yes: rect_from_px(
            layout.at(actions.yes_x, actions.y),
            actions.yes_w,
            BTN_HEIGHT,
        ),
        no: rect_from_px(layout.at(actions.no_x, actions.y), actions.no_w, BTN_HEIGHT),
    })
}

fn rect_from_px((x, y): (i32, i32), w: i32, h: i32) -> crate::card::Rect {
    crate::card::Rect::new(x / CELL, y / CELL, w / CELL, h / CELL)
}

/// The body's size in cells, before any tail. A caller reserves this much room and places the
/// frame so the tail faces the sphere.
pub fn bubble_size(state: &BubbleState) -> (u16, u16) {
    let layout = BubbleLayout::new(state, state.size.cells(), usize::MAX);
    // Ceil division by hand: i32::div_ceil is not stable on this toolchain.
    (
        ((layout.w.max(0) + CELL - 1) / CELL) as u16,
        ((layout.h.max(0) + CELL - 1) / CELL) as u16,
    )
}

/// Glyph columns that fit a bubble body `width_cells` wide: the pixel padding comes off both
/// edges, then one pixel column per [`ADVANCE`]. Always at least one, matching the layout.
pub fn text_columns(width_cells: i32) -> i32 {
    let width = (width_cells * CELL).max(MIN_WIDTH);
    ((width - 2 * PAD_X) / ADVANCE).max(1)
}

/// The body width in cells the text asks for on one line, clamped to one column and the
/// caller's cap. A short line keeps a short rectangle; a longer one grows to the cap and wraps.
pub fn content_width_cells(text: &str, max_cells: i32) -> i32 {
    let min_cells = div_up(MIN_WIDTH, CELL);
    let needed = font::width_fine(text) + 2 * PAD_X;
    div_up(needed, CELL).clamp(min_cells, max_cells.max(min_cells))
}

/// `value / by`, rounded up. Both are positive, so the plain integer form is exact.
fn div_up(value: i32, by: i32) -> i32 {
    (value + by - 1) / by
}

/// Wrap `text` (up to `visible_chars`) for a body `max_width_cells` wide and at most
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
    render_bubble_with(state, max_width_cells, PALETTE)
}

/// Like [`render_bubble`], with an explicit five-level palette.
pub fn render_bubble_with(
    state: &BubbleState,
    max_width_cells: u16,
    palette: [[u8; 3]; 5],
) -> Frame {
    render_bubble_fitted_with(state, max_width_cells, usize::MAX, palette)
}

/// Render the bubble capped at `max_width_cells` wide and `max_rows` text rows. Rows past
/// the cap are dropped from the top (the newest words stay), so the frame is never taller
/// than the rows the caller budgeted for — the guarantee [`fit_text`] measures.
pub fn render_bubble_fitted(state: &BubbleState, max_width_cells: u16, max_rows: usize) -> Frame {
    render_bubble_fitted_with(state, max_width_cells, max_rows, PALETTE)
}

/// Like [`render_bubble_fitted`], with an explicit five-level palette.
pub fn render_bubble_fitted_with(
    state: &BubbleState,
    max_width_cells: u16,
    max_rows: usize,
    palette: [[u8; 3]; 5],
) -> Frame {
    render_bubble_with_width(
        state,
        state.size.cells().min(max_width_cells as i32),
        max_rows,
        palette,
    )
}

/// Render the bubble at an explicit body width in cells. The panel measures its content-sized
/// width first (a short line stays narrow; a long answer may use nearly the whole panel), then
/// draws at exactly that width instead of letting [`BubbleSize`] cap it again.
pub fn render_bubble_at_width(state: &BubbleState, width_cells: u16, max_rows: usize) -> Frame {
    render_bubble_at_width_with(state, width_cells, max_rows, PALETTE)
}

/// Like [`render_bubble_at_width`], with an explicit five-level palette.
pub fn render_bubble_at_width_with(
    state: &BubbleState,
    width_cells: u16,
    max_rows: usize,
    palette: [[u8; 3]; 5],
) -> Frame {
    render_bubble_with_width(state, width_cells as i32, max_rows, palette)
}

fn render_bubble_with_width(
    state: &BubbleState,
    width_cells: i32,
    max_rows: usize,
    palette: [[u8; 3]; 5],
) -> Frame {
    let layout = BubbleLayout::new(state, width_cells, max_rows);
    // The tail steps in whole cells, so it is laid out in cells and drawn as cell-sized pixels.
    let dots = wiggle(
        tail_dots(layout.w / CELL, layout.h / CELL, state.tail),
        state,
    );
    let wide = matter(
        layout.origin.0 + layout.w,
        dots.iter().map(|dot| dot.0 * CELL + CELL),
    );
    let high = matter(
        layout.origin.1 + layout.h,
        dots.iter().map(|dot| dot.1 * CELL + CELL),
    );

    let mut grid = Grid::anchored(wide as u32, high as u32, CELL);

    fill(&mut grid, &layout);
    outline(&mut grid, &layout);
    text(&mut grid, &layout);
    equalizer(&mut grid, &layout, state.level);
    if let Some(actions) = &layout.actions {
        draw_actions(&mut grid, &layout, actions);
    }
    for (x, y) in dots {
        grid.solid(x * CELL, y * CELL, CELL, CELL, TAIL_LEVEL);
    }

    // The pop-in scales the finished panel about its own centre. At `pop_t >= 1` the scale is
    // exactly one and the grid is untouched, so the settled frame does not move a single cell.
    let pop = clamp01(state.pop_t);
    if state.visible_chars > 0 && pop < 1.0 {
        let eased = 1.0 - (1.0 - pop).powi(3);
        let scale = POP_FROM + (1.0 - POP_FROM) * eased;
        grid.scale_about(
            wide as f32 / (2.0 * CELL as f32) - 0.5,
            high as f32 / (2.0 * CELL as f32) - 0.5,
            scale,
        );
    }
    grid.into_frame_with(palette)
}

fn draw_actions(grid: &mut Grid, layout: &BubbleLayout, actions: &ActionLayout) {
    draw_button(
        grid,
        layout.at(actions.yes_x, actions.y),
        actions.yes_w,
        actions.yes_label,
        TEXT_LEVEL,
        4.0,
    );
    draw_button(
        grid,
        layout.at(actions.no_x, actions.y),
        actions.no_w,
        actions.no_label,
        BORDER_LEVEL,
        TEXT_LEVEL,
    );
}

fn draw_button(
    grid: &mut Grid,
    (x, y): (i32, i32),
    w: i32,
    label: &str,
    border_level: f32,
    text_level: f32,
) {
    grid.solid(x, y, w, BTN_BORDER, border_level);
    grid.solid(x, y + BTN_HEIGHT - BTN_BORDER, w, BTN_BORDER, border_level);
    grid.solid(x, y, BTN_BORDER, BTN_HEIGHT, border_level);
    grid.solid(x + w - BTN_BORDER, y, BTN_BORDER, BTN_HEIGHT, border_level);

    let text_w = font::width_fine(label);
    let text_x = x + ((w - text_w) / 2).max(BTN_BORDER);
    let text_y = y + BTN_BORDER + BTN_PAD_Y;
    font::draw_fine(grid, text_x, text_y, label, text_level, x + w - BTN_BORDER);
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

/// The frame's extent in device pixels: the body, grown if the tail reaches past it.
fn matter(body: i32, extents: impl Iterator<Item = i32>) -> i32 {
    extents.fold(body, |wide, edge| wide.max(edge)).max(1)
}

struct ActionLayout<'a> {
    yes_label: &'a str,
    no_label: &'a str,
    yes_x: i32,
    yes_w: i32,
    no_x: i32,
    no_w: i32,
    y: i32,
}

fn button_width(label: &str) -> i32 {
    let raw = font::width_fine(label) + 2 * BTN_PAD_X + 2 * BTN_BORDER;
    div_up(raw, CELL) * CELL
}

/// Everything the marks need, resolved once. Text is wrapped here so the height and the drawing
/// cannot disagree about how many rows the label takes.
struct BubbleLayout<'a> {
    /// Body width and height in device pixels; both are even, so cell-space callers agree.
    w: i32,
    h: i32,
    /// Pixel the body starts at: a tail-length right or down when the tail points left or up.
    origin: (i32, i32),
    text_y: i32,
    lines: Vec<String>,
    eq_bottom: i32,
    actions: Option<ActionLayout<'a>>,
}

impl<'a> BubbleLayout<'a> {
    fn new(state: &BubbleState<'a>, wanted_cells: i32, max_rows: usize) -> Self {
        let w = (wanted_cells * CELL).max(MIN_WIDTH);
        let lines = fit_text(state.text, state.visible_chars, w / CELL, max_rows);
        let text_y = BORDER + PAD_Y;
        let body = lines.len().max(1) as i32 * LINE;
        let eq_bottom = text_y + body + EQ_GAP + EQ_MAX - 1;
        let (h, actions) = match state.actions {
            Some((yes_label, no_label)) => {
                let y = eq_bottom + 1 + BTN_GAP_Y;
                let no_w = button_width(no_label);
                let yes_w = button_width(yes_label);
                let no_x = (w - PAD_X - no_w).max(BORDER);
                let yes_x = (no_x - BTN_GAP_X - yes_w).max(BORDER);
                let h = y + BTN_HEIGHT + PAD_Y + BORDER;
                (
                    h,
                    Some(ActionLayout {
                        yes_label,
                        no_label,
                        yes_x,
                        yes_w,
                        no_x,
                        no_w,
                        y,
                    }),
                )
            }
            None => (eq_bottom + 1 + PAD_Y + BORDER, None),
        };
        let origin = match state.tail {
            TailSide::Left => (TAIL_LEN * CELL, 0),
            TailSide::Top => (0, TAIL_LEN * CELL),
            TailSide::Right | TailSide::Bottom => (0, 0),
        };
        Self {
            w,
            h,
            origin,
            text_y,
            lines,
            eq_bottom,
            actions,
        }
    }

    /// Shift a body-local pixel into frame pixels.
    fn at(&self, x: i32, y: i32) -> (i32, i32) {
        (self.origin.0 + x, self.origin.1 + y)
    }
}

/// The near-black panel: a solid rectangle, so nothing behind the overlay shows through it.
fn fill(grid: &mut Grid, layout: &BubbleLayout) {
    let (x, y) = layout.at(0, 0);
    grid.solid(x, y, layout.w, layout.h, FILL_LEVEL);
}

/// The rectangular outline: the body's outer `BORDER` pixels on every edge. A rectangle, not a
/// dotted ring and not a stepped corner.
fn outline(grid: &mut Grid, layout: &BubbleLayout) {
    let (x, y) = layout.at(0, 0);
    grid.solid(x, y, layout.w, BORDER, BORDER_LEVEL);
    grid.solid(x, y + layout.h - BORDER, layout.w, BORDER, BORDER_LEVEL);
    grid.solid(x, y, BORDER, layout.h, BORDER_LEVEL);
    grid.solid(x + layout.w - BORDER, y, BORDER, layout.h, BORDER_LEVEL);
}

fn text(grid: &mut Grid, layout: &BubbleLayout) {
    let max_x = layout.origin.0 + layout.w - PAD_X;
    for (row, line) in layout.lines.iter().enumerate() {
        let (x, y) = layout.at(PAD_X, layout.text_y + row as i32 * LINE);
        font::draw_fine(grid, x, y, line, TEXT_LEVEL, max_x);
    }
}

/// The bar heights for a voice level, in device pixels. Every bar has at least one pixel, so the
/// equalizer is visible in silence, and the tallest is `EQ_MAX`.
pub(crate) fn equalizer_heights(level: f32) -> [i32; EQ_BARS] {
    let level = clamp01(level);
    let mut heights = [1; EQ_BARS];
    for (bar, weight) in EQ_WEIGHTS.iter().enumerate() {
        heights[bar] = 1 + (level * weight * (EQ_MAX - 1) as f32).round() as i32;
    }
    heights
}

/// The left pixel of bar `bar`, counted from the left edge of the body.
pub(crate) fn equalizer_column(w: i32, bar: usize) -> i32 {
    w - PAD_X - (EQ_BARS - 1 - bar) as i32 * EQ_PITCH - EQ_WIDTH
}

fn equalizer(grid: &mut Grid, layout: &BubbleLayout, level: f32) {
    for (bar, height) in equalizer_heights(level).iter().enumerate() {
        let x = equalizer_column(layout.w, bar);
        // Right-aligned against the padding, and bottom-aligned on the band, so a silent voice
        // is a row of single pixels rather than a floating stub.
        for step in 0..*height {
            let (pixel_x, pixel_y) = layout.at(x, layout.eq_bottom - step);
            grid.solid(pixel_x, pixel_y, EQ_WIDTH, 1, EQ_LEVEL);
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
        // 60 cells wide is 120 px: (120 − 16) / 8 = 13 columns. A long answer wraps past four
        // rows and keeps the newest.
        let text = "the quick brown fox jumps over the lazy dog and keeps running on and on";
        let lines = fit_text(text, text.len(), 60, 4);
        assert!(lines.len() <= 4, "{lines:?}");
        assert!(
            lines.iter().all(|line| line.chars().count() <= 13),
            "{lines:?}"
        );
        assert!(lines.last().unwrap().ends_with("on"), "{lines:?}");
    }

    #[test]
    fn a_single_long_word_is_hard_split_inside_the_row() {
        let word = "x".repeat(40);
        let lines = fit_text(&word, 40, 60, 6);
        assert_eq!(lines.len(), 4, "{lines:?}");
        assert!(lines.iter().all(|line| line.chars().count() <= 13));
    }

    #[test]
    fn text_exactly_at_the_bound_stays_on_one_row() {
        let lines = fit_text("1234567890123", 13, 60, 6);
        assert_eq!(lines, ["1234567890123"]);
        let over = fit_text("12345678901234", 14, 60, 6);
        assert_eq!(over.len(), 2, "{over:?}");
    }

    #[test]
    fn empty_and_untyped_text_fit_as_one_blank_row() {
        assert_eq!(fit_text("", 0, 148, 6), [""]);
        assert_eq!(fit_text("hello", 0, 148, 6), [""]);
    }

    #[test]
    fn a_narrower_body_wraps_to_fewer_columns_instead_of_overflowing() {
        // 20 cells is 40 px: (40 − 16) / 8 = 3 columns.
        let lines = fit_text("aa bb cc dd ee", 14, 20, 6);
        assert!(
            lines.iter().all(|line| line.chars().count() <= 3),
            "{lines:?}"
        );
        assert_eq!(text_columns(20), 3);
        assert_eq!(text_columns(0), 1, "a degenerate width still has a column");
    }

    #[test]
    fn an_explicit_width_is_not_capped_again_by_the_size() {
        let state = BubbleState {
            text: "the quick brown fox jumps over the lazy dog and keeps running on and on and on",
            visible_chars: 78,
            level: 0.0,
            tail: TailSide::Bottom,
            size: BubbleSize::Medium,
            t: 0.0,
            pop_t: 1.0,
            actions: None,
        };
        let frame = render_bubble_at_width(&state, 200, 2);
        assert_eq!(frame.width, 400, "200 cells at the 2 px panel pitch");
        assert_eq!(frame.height, 68);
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
            actions: None,
        };
        let frame = render_bubble_fitted(&state, 148, 2);
        // Two rows: 30 px of border, padding and equalizer band, two 16 px rows, and the
        // three-cell (6 px) tail.
        assert_eq!(frame.height, 68);
        assert!(frame.width <= 112 * u32::from(crate::PANEL_CELL));
    }
}
