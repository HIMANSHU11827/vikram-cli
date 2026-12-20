//! The glass card: a dotted LED panel with corner brackets, a title bar and four body layouts.
//!
//! The card is chrome, not a hologram, so its fill is dithered between palette levels 0 and 1 —
//! two cells in sixteen carry the lighter level — which reads as a dark pane with a little of
//! the world showing through. The fill covers the interior only, so the outline's gaps stay
//! transparent and the border keeps its dots.
//!
//! Every rect the card hands out is in the same cell space the card was drawn in, so a caller
//! multiplies by [`PANEL_CELL`] to hit-test device pixels.

use crate::font::{self, ADVANCE, GLYPH_H};
use crate::grid::{Grid, bayer_dot};
use crate::{Frame, PALETTE, PANEL_CELL};

/// One cell thick, inset one cell from the frame edge.
const BORDER: i32 = 1;
/// Padding from the outline to the content, in cells.
pub(crate) const PAD_X: i32 = 4;
pub(crate) const PAD_Y: i32 = 2;
/// Corner cut for the stepped outline.
const CORNER: i32 = 3;
/// The first row of the title's glyphs.
pub(crate) const TITLE_TOP: i32 = BORDER + PAD_Y;
/// The hairline under the title bar.
pub(crate) const SEPARATOR_ROW: i32 = TITLE_TOP + GLYPH_H + 1;
/// The first row of the body.
pub(crate) const BODY_TOP: i32 = SEPARATOR_ROW + 2;
/// One text row: the glyph plus a one-cell gap.
pub(crate) const ROW: i32 = GLYPH_H + 1;
/// The column a bullet's text starts at, one cell past the marker's slot.
pub(crate) const BULLET_TEXT_X: i32 = PAD_X + ADVANCE + 1;
/// The two glyphs at the left of the title bar.
const SQUARE: i32 = 3;
/// The column the title's first glyph stands on, after the two squares.
pub(crate) const TITLE_TEXT_X: i32 = PAD_X + 2 * (SQUARE + 1);
/// The close glyph's box.
const CLOSE: i32 = 5;
/// Cards narrower than this have no room for a title, two squares and a cross.
const MIN_WIDTH: i32 = 32;
/// The timeline's rows: label, gap, line, gap, label.
const TIMELINE_LABEL_BOTTOM: i32 = GLYPH_H + 2 + 1 + 2;
/// How far below its resting place the card starts its slide.
const SLIDE_CELLS: i32 = 8;

const BORDER_LEVEL: f32 = 2.0;
const ACCENT_LEVEL: f32 = 3.0;
const DIM_LEVEL: f32 = 2.0;
const NUMBER_LEVEL: f32 = 4.0;

/// A cell-space rectangle, for hit testing: multiply by [`PANEL_CELL`] for device pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl Rect {
    pub const fn new(x: i32, y: i32, w: i32, h: i32) -> Self {
        Self { x, y, w, h }
    }

    /// A rect with no cells in it: nothing to click.
    pub const fn is_empty(&self) -> bool {
        self.w <= 0 || self.h <= 0
    }

    /// Whether a cell lies inside the rect.
    pub const fn contains(&self, x: i32, y: i32) -> bool {
        x >= self.x && y >= self.y && x < self.x + self.w && y < self.y + self.h
    }
}

/// What the card says under its title.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CardBody<'a> {
    /// One teal dash and one row of text per item.
    Bullets(&'a [&'a str]),
    /// A label above a large number, twice: the left pair and the right pair.
    Stats {
        left: (&'a str, &'a str),
        right: (&'a str, &'a str),
    },
    /// A dotted axis with one dot per point: a caption above and a caption below each.
    Timeline { points: &'a [(&'a str, &'a str)] },
    /// Plain wrapped prose.
    Text(&'a str),
}

/// One card's worth of input.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CardState<'a> {
    pub title: &'a str,
    pub body: CardBody<'a>,
    pub footer: Option<&'a str>,
    pub width_cells: u16,
    /// The slide-in's progress, 0..1: the card rises from eight cells below its resting place with
    /// an ease-out over 180 ms. 1 is the settled card and is byte-identical to a card drawn before
    /// the slide existed; at 0 the card is displaced and its last eight rows are clipped.
    pub reveal_t: f32,
    /// Per-bullet completion flags for [`CardBody::Bullets`]: completed steps are drawn dimmer
    /// with a horizontal strikethrough across the text row.
    pub done_mask: &'a [bool],
    /// Optional index of the active step in [`CardBody::Bullets`], highlighted with a brighter
    /// dot and brighter text.
    pub active_index: Option<usize>,
}

impl<'a> CardState<'a> {
    /// Attach per-step completion flags and active step index for [`CardBody::Bullets`].
    pub const fn with_step_states(
        mut self,
        done_mask: &'a [bool],
        active_index: Option<usize>,
    ) -> Self {
        self.done_mask = done_mask;
        self.active_index = active_index;
        self
    }
}

/// The card's clickable cells, in the card's own cell space.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CardRects {
    pub close: Rect,
    pub footer: Option<Rect>,
}

/// Twice the body size when both stats numbers fit across the card with a two-cell gap, else the
/// body size.
pub(crate) fn stats_scale(left: &str, right: &str, w: i32) -> i32 {
    let usable = w - 2 * PAD_X;
    if font::width(left, 2) + font::width(right, 2) + 2 <= usable {
        2
    } else {
        1
    }
}

/// The card's size in cells, before any fill. `render_card` and `card_rects` both read it.
pub(crate) fn card_height(layout: &CardLayout) -> i32 {
    let bottom = match layout.pill {
        Some(pill) => pill.y + pill.h,
        None => BODY_TOP + layout.body_height,
    };
    bottom + PAD_Y + BORDER
}

/// The card's clickable cells. The close cross always exists; the footer pill exists only when
/// the state carries a label.
/// One clickable rect per bullet, in the card's own cell space. Empty for every other body.
/// The row spans the card's full width so a menu can use a whole line as a button.
pub fn bullet_rects(state: &CardState) -> Vec<Rect> {
    let CardBody::Bullets(items) = state.body else {
        return Vec::new();
    };
    let layout = CardLayout::new(state);
    (0..items.len())
        .map(|index| Rect::new(0, BODY_TOP + index as i32 * ROW, layout.w, ROW))
        .collect()
}

pub fn card_rects(state: &CardState) -> CardRects {
    let layout = CardLayout::new(state);
    CardRects {
        close: layout.close,
        footer: layout.pill,
    }
}

/// Render the card at its requested width.
pub fn render_card(state: &CardState) -> Frame {
    render_card_with(state, PALETTE)
}

/// Like [`render_card`], with an explicit five-level palette.
pub fn render_card_with(state: &CardState, palette: [[u8; 3]; 5]) -> Frame {
    let layout = CardLayout::new(state);
    let cell = PANEL_CELL as u32;
    let mut grid = Grid::anchored(
        layout.w as u32 * cell,
        layout.h as u32 * cell,
        PANEL_CELL as i32,
    );

    fill(&mut grid, &layout);
    outline(&mut grid, &layout);
    brackets(&mut grid, &layout);
    title(&mut grid, &layout, state.title);
    close(&mut grid, &layout);
    separator(&mut grid, &layout);
    body(&mut grid, &layout, state);
    if let Some(pill) = layout.pill {
        footer(&mut grid, pill, state.footer.unwrap_or_default());
    }
    // The slide: at reveal 0 the drawing sits eight cells lower and the frame clips its bottom;
    // at 1 the offset is zero and the grid is the settled card, untouched.
    let reveal = crate::clamp01(state.reveal_t);
    if reveal < 1.0 {
        let eased = 1.0 - (1.0 - reveal).powi(3);
        grid.shift_y(((1.0 - eased) * SLIDE_CELLS as f32).round() as i32);
    }
    grid.into_frame_with(palette)
}

/// Everything the marks need, resolved once, so `card_rects` and `render_card` cannot disagree.
pub(crate) struct CardLayout {
    pub(crate) w: i32,
    pub(crate) h: i32,
    pub(crate) close: Rect,
    pub(crate) pill: Option<Rect>,
    body_height: i32,
    /// 2 when the two stats numbers fit side by side at twice the body's size, else 1.
    number_scale: i32,
    /// The wrapped rows of a [`CardBody::Text`] body; empty for the other variants.
    lines: Vec<String>,
}

impl CardLayout {
    fn new(state: &CardState) -> Self {
        let w = (state.width_cells as i32).max(MIN_WIDTH);
        let columns = ((w - 2 * PAD_X) / ADVANCE).max(1);
        let (lines, body_height, number_scale) = match &state.body {
            CardBody::Bullets(items) => (Vec::new(), items.len().max(1) as i32 * ROW, 1),
            CardBody::Stats { left, right } => {
                // The pair of numbers shares the row, so they are set large only when both fit
                // side by side at that size; otherwise they drop to the body's own size.
                let scale = stats_scale(left.1, right.1, w);
                (Vec::new(), GLYPH_H + 2 + scale * GLYPH_H, scale)
            }
            CardBody::Timeline { .. } => (Vec::new(), TIMELINE_LABEL_BOTTOM + GLYPH_H, 1),
            CardBody::Text(text) => {
                let lines = font::wrap(text, columns);
                let height = lines.len() as i32 * ROW;
                (lines, height, 1)
            }
        };
        let pill = state.footer.map(|label| {
            let wide = (font::width(label, 1) + 4).min(w - 2 * PAD_X).max(4);
            Rect::new(PAD_X, BODY_TOP + body_height + 2, wide, GLYPH_H + 2)
        });
        let mut layout = Self {
            w,
            h: 0,
            close: Rect::new(w - PAD_X - CLOSE, TITLE_TOP + 1, CLOSE, CLOSE),
            pill,
            body_height,
            number_scale,
            lines,
        };
        layout.h = card_height(&layout);
        layout
    }
}

/// The pane: palette level 0 with two cells in sixteen of level 1, which is what makes it read as
/// glass rather than enamel. The Bayer cell decides, so the pattern is stable across frames.
fn fill(grid: &mut Grid, layout: &CardLayout) {
    for y in 1..layout.h - 1 {
        for x in 1..layout.w - 1 {
            let level = if bayer_dot(x, y) < 2 { 1.0 } else { 0.0 };
            grid.put(x, y, level);
        }
    }
}

/// The dotted, stepped outline. Same rule as the bubble: every other outline cell, corners cut
/// back by [`CORNER`].
fn outline(grid: &mut Grid, layout: &CardLayout) {
    for y in 0..layout.h {
        for x in 0..layout.w {
            if !on_outline(x, y, layout.w, layout.h) || (x + y).rem_euclid(2) != 0 {
                continue;
            }
            grid.put(x, y, BORDER_LEVEL);
        }
    }
}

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

/// An L of three cells just inside each corner: the card's own framing mark, brighter than the
/// dotted border so the corners read first.
fn brackets(grid: &mut Grid, layout: &CardLayout) {
    let inset = 2;
    let length = 3;
    let (w, h) = (layout.w, layout.h);
    for step in 0..length {
        grid.put(inset + step, inset, ACCENT_LEVEL);
        grid.put(inset, inset + step, ACCENT_LEVEL);
        grid.put(w - 1 - inset - step, inset, ACCENT_LEVEL);
        grid.put(w - 1 - inset, inset + step, ACCENT_LEVEL);
        grid.put(inset + step, h - 1 - inset, ACCENT_LEVEL);
        grid.put(inset, h - 1 - inset - step, ACCENT_LEVEL);
        grid.put(w - 1 - inset - step, h - 1 - inset, ACCENT_LEVEL);
        grid.put(w - 1 - inset, h - 1 - inset - step, ACCENT_LEVEL);
    }
}

/// The two glyph squares and the title between them and the cross.
fn title(grid: &mut Grid, layout: &CardLayout, text: &str) {
    let top = TITLE_TOP + 2;
    for square in 0..2 {
        let left = PAD_X + square * (SQUARE + 1);
        for step in 0..SQUARE {
            grid.put(left + step, top, ACCENT_LEVEL);
            grid.put(left + step, top + SQUARE - 1, ACCENT_LEVEL);
            grid.put(left, top + step, ACCENT_LEVEL);
            grid.put(left + SQUARE - 1, top + step, ACCENT_LEVEL);
        }
    }
    let max_x = layout.close.x - 1;
    font::draw(grid, TITLE_TEXT_X, TITLE_TOP, text, ACCENT_LEVEL, 1, max_x);
}

/// A 5×5 diagonal cross: the card's dismiss button.
fn close(grid: &mut Grid, layout: &CardLayout) {
    let rect = layout.close;
    for step in 0..CLOSE {
        grid.put(rect.x + step, rect.y + step, ACCENT_LEVEL);
        grid.put(rect.x + CLOSE - 1 - step, rect.y + step, ACCENT_LEVEL);
    }
}

/// One hairline row of dim cells under the title bar.
fn separator(grid: &mut Grid, layout: &CardLayout) {
    for x in 1..layout.w - 1 {
        grid.put(x, SEPARATOR_ROW, DIM_LEVEL);
    }
}

fn body(grid: &mut Grid, layout: &CardLayout, state: &CardState) {
    let max_x = layout.w - PAD_X;
    match &state.body {
        CardBody::Bullets(items) => {
            if items.is_empty() {
                return;
            }
            for (row, item) in items.iter().enumerate() {
                let y = BODY_TOP + row as i32 * ROW;
                let is_done = state.done_mask.get(row).copied().unwrap_or(false);
                let is_active = !is_done && state.active_index == Some(row);

                if is_done {
                    font::draw(grid, PAD_X, y, "-", DIM_LEVEL, 1, max_x);
                    font::draw(grid, BULLET_TEXT_X, y, item, DIM_LEVEL, 1, max_x);
                    let strike_y = y + GLYPH_H / 2;
                    let strike_end = (BULLET_TEXT_X + font::width(item, 1)).min(max_x);
                    for sx in BULLET_TEXT_X..strike_end {
                        grid.put(sx, strike_y, ACCENT_LEVEL);
                    }
                } else if is_active {
                    let dot_y = y + GLYPH_H / 2 - 1;
                    for dy in 0..3 {
                        for dx in 0..3 {
                            grid.put(PAD_X + dx, dot_y + dy, NUMBER_LEVEL);
                        }
                    }
                    font::draw(grid, BULLET_TEXT_X, y, item, NUMBER_LEVEL, 1, max_x);
                } else {
                    font::draw(grid, PAD_X, y, "-", BORDER_LEVEL, 1, max_x);
                    font::draw(grid, BULLET_TEXT_X, y, item, ACCENT_LEVEL, 1, max_x);
                }
            }
        }
        CardBody::Stats { left, right } => {
            let labels = BODY_TOP;
            font::draw(grid, PAD_X, labels, left.0, DIM_LEVEL, 1, max_x);
            font::draw(
                grid,
                max_x - font::width(right.0, 1),
                labels,
                right.0,
                DIM_LEVEL,
                1,
                max_x,
            );
            // The numbers are the card's one statement of fact, so they are the only level-4 ink
            // on the panel, and the right number grows leftwards from the padding.
            let numbers = labels + GLYPH_H + 2;
            let scale = layout.number_scale;
            let left_end = PAD_X + font::width(left.1, scale);
            let right_x = (max_x - font::width(right.1, scale)).max(left_end + 2);
            font::draw(
                grid,
                PAD_X,
                numbers,
                left.1,
                NUMBER_LEVEL,
                scale,
                right_x - 2,
            );
            font::draw(grid, right_x, numbers, right.1, NUMBER_LEVEL, scale, max_x);
        }
        CardBody::Timeline { points } => {
            if points.is_empty() {
                return;
            }
            let line_row = BODY_TOP + GLYPH_H + 2;
            let columns = timeline_columns(layout.w, points.len());
            for x in PAD_X..=layout.w - PAD_X {
                if (x - PAD_X).rem_euclid(2) == 0 {
                    grid.put(x, line_row, DIM_LEVEL);
                }
            }
            let slot = if points.len() > 1 {
                (layout.w - 2 * PAD_X) / (points.len() as i32 - 1)
            } else {
                layout.w - 2 * PAD_X
            };
            for (index, (point, column)) in points.iter().zip(&columns).enumerate() {
                grid.put(*column, line_row, ACCENT_LEVEL);
                // Each caption owns the half-slot either side of its dot, so a long name is cut
                // short instead of writing over its neighbour.
                let left = if index == 0 { PAD_X } else { column - slot / 2 };
                let right = if index + 1 == points.len() {
                    layout.w - PAD_X
                } else {
                    column + slot / 2
                };
                label(grid, *column, BODY_TOP, point.0, (left, right));
                label(grid, *column, line_row + 3, point.1, (left, right));
            }
        }
        CardBody::Text(_) => {
            for (row, line) in layout.lines.iter().enumerate() {
                font::draw(
                    grid,
                    PAD_X,
                    BODY_TOP + row as i32 * ROW,
                    line,
                    ACCENT_LEVEL,
                    1,
                    max_x,
                );
            }
        }
    }
}

/// A caption centred on its dot, trimmed to its slot and pulled back inside it when it would
/// hang over.
fn label(grid: &mut Grid, column: i32, y: i32, text: &str, bounds: (i32, i32)) {
    let (left_bound, right_bound) = bounds;
    let room = ((right_bound - left_bound + 1) / ADVANCE).max(1) as usize;
    let trimmed: String = text.chars().take(room).collect();
    let wide = font::width(&trimmed, 1);
    let left = (column - wide / 2).clamp(left_bound, (right_bound - wide).max(left_bound));
    font::draw(grid, left, y, &trimmed, DIM_LEVEL, 1, right_bound + 1);
}

/// The pill button: a solid outline — a button is not a dotted panel — with its label centred.
fn footer(grid: &mut Grid, pill: Rect, label: &str) {
    let right = pill.x + pill.w - 1;
    let bottom = pill.y + pill.h - 1;
    for x in pill.x..=right {
        if x > pill.x {
            grid.put(x, pill.y, BORDER_LEVEL);
        }
        if x < right {
            grid.put(x, bottom, BORDER_LEVEL);
        }
    }
    for y in pill.y..=bottom {
        if y > pill.y {
            grid.put(pill.x, y, BORDER_LEVEL);
        }
        if y < bottom {
            grid.put(right, y, BORDER_LEVEL);
        }
    }
    let text_x = pill.x + (pill.w - font::width(label, 1)) / 2;
    font::draw(grid, text_x, pill.y + 1, label, ACCENT_LEVEL, 1, right);
}

/// Evenly spaced dot columns across the card's content width.
pub(crate) fn timeline_columns(w: i32, count: usize) -> Vec<i32> {
    let usable = w - 2 * PAD_X;
    (0..count)
        .map(|index| {
            if count <= 1 {
                PAD_X + usable / 2
            } else {
                PAD_X + index as i32 * usable / (count as i32 - 1)
            }
        })
        .collect()
}

#[cfg(test)]
mod bullet_tests {
    use super::*;

    #[test]
    fn bullet_rects_are_one_clickable_row_each() {
        let state = CardState {
            title: "companion",
            body: CardBody::Bullets(&["Type a message", "Stop turn"]),
            footer: None,
            width_cells: 120,
            reveal_t: 1.0,
            done_mask: &[],
            active_index: None,
        };
        let rows = bullet_rects(&state);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].y + rows[0].h, rows[1].y, "rows are contiguous");
        assert!(rows[0].w > 0 && rows[0].h > 0);
        let prose = CardState {
            body: CardBody::Text("x"),
            ..state
        };
        assert!(bullet_rects(&prose).is_empty());
    }
}
