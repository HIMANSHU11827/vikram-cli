//! The composed panel: the sphere, one speech bubble and at most one card on a single surface.
//!
//! The overlay's surface used to be the sphere's own square. A bubble and a card need room the
//! sphere does not, so this module defines one panel that holds all three, bottom-up: the sphere
//! frame in the panel's bottom-right corner, the bubble directly above it with its tail nearest
//! the sphere, and at most one card above the bubble.
//!
//! # The bound: 560 × 760
//!
//! 560 × 760 logical pixels — 280 × 380 cells at [`CELL`] = 2 — holds the default stack: the
//! sphere frame in the panel's bottom-right corner, the bubble above the top of its HUD stack
//! (globe, emote or readout panel, whichever is on top), and at most one card above the bubble.
//! The bubble is a solid rectangle with small native-size text, content-sized up to 336 px wide
//! and at most [`MAX_BUBBLE_ROWS`] of 16 px rows; with a card present its row budget shrinks first
//! (see [`compose_with`]). It stays a glance-sized rectangle beside the sphere: short answers are
//! a line or two, and longer ones wrap inside the cap instead of covering the screen.
//!
//! Nothing is ever clipped: a part that does not fit above the sphere is not drawn, and the panel
//! itself is clamped to the output by the caller. A larger sphere (`--unit`) shrinks the bubble's
//! row budget first, then drops the card.
//!
//! # The tail, honestly
//!
//! `render_bubble` puts the three tail dots at the middle of the chosen edge and the sphere is
//! pinned to the panel's bottom-right corner, so a bubble wider than twice the sphere cannot have
//! its centre over the sphere without pushing half of itself past the panel's right edge. The
//! bubble is right-aligned to the same edge as the sphere, which puts the tail at the sphere's
//! left limb at the default unit — the closest an unclipped bubble of this width can sit, and
//! still the bubble's nearest mark to the sphere. See `bubble.rs` for the geometry itself.
//!
//! Everything here is a pure function of frames and strings: no Wayland, no clock, no socket.

use vikram_companion::bubble::{
    BubbleSize, BubbleState, TailSide, bubble_action_rects, content_width_cells,
    render_bubble_at_width_with, text_columns,
};
use vikram_companion::card::{CardBody, CardState, bullet_rects, card_rects, render_card_with};
use vikram_companion::{Frame, Look, PALETTE};

use crate::layout::Rect;

/// Device pixels per cell, the pitch every panel mark is drawn on.
pub const CELL: u32 = vikram_companion::PANEL_CELL as u32;

/// The panel's widest form, in logical pixels. See the module docs for the arithmetic.
pub const PANEL_WIDTH: u32 = 560;

/// The panel's tallest form, in logical pixels. It is tall because the bubble is: the text is
/// drawn at its native 14 px height, and the room above the sphere has to hold a whole answer
/// rather than the four rows the old cell-drawn glyphs allowed.
pub const PANEL_HEIGHT: u32 = 760;

/// The bubble's widest body, in cells: the panel's width less a cell of margin either side.
/// The bubble is still content-sized (`bubble::content_width_cells`), so a short line stays a
/// short rectangle and a long one uses this.
pub const BUBBLE_CELLS: u16 = 168;

/// The card's width in cells: 480 px at [`CELL`], wide enough for 27 glyph columns of a
/// plan step past the bullet marker.
pub const CARD_CELLS: u16 = 240;

/// The most text rows a bubble ever shows. The panel fit shrinks this to the room actually
/// available above the sphere (and below any card), so the cap only binds on very tall panels.
pub const MAX_BUBBLE_ROWS: usize = 16;

/// Glyph columns inside a full-width bubble at the default size.
pub const BUBBLE_COLUMNS: usize = 40;

/// How many plan steps one card may show before it counts the rest.
pub const MAX_BULLETS: usize = 3;

/// Pixels a bubble spends on its border, padding and equalizer band, above the text rows.
const BUBBLE_CHROME_PX: u32 = 30;

/// Pixels per text row in a bubble: the 14 px glyph plus its two-pixel gap.
const BUBBLE_ROW_PX: u32 = 16;

/// Cells the bubble's three-dot tail takes outside its body.
const TAIL_CELLS: u32 = 3;

/// The gap between the card and the bubble above it, in pixels.
pub const GAP: u32 = 8;

/// How far the bubble's tail reaches into the sphere frame's own 16 px bloom padding.
pub const TAIL_REACH: u32 = 12;

/// How tall the bubble's tail is below its body rect, in pixels: the three tail cells. The body
/// rect alone would leave the drawn tail outside the bubble's grab area.
pub const TAIL_PX: u32 = TAIL_CELLS * CELL;

/// The smallest side of the card close cross's hit rect, in pixels.
pub const CLOSE_MIN_PX: u32 = 20;

/// The card's rows above its text: title bar, separator and padding.
const CARD_HEAD_CELLS: u32 = 23;

/// Cells per card body row.
const CARD_ROW_CELLS: u32 = 15;

/// One bubble's worth of input, already windowed by [`window`].
pub struct Content<'a> {
    /// The sphere, drawn by the caller at its own square size.
    pub sphere: &'a Frame,
    /// How far the sphere is lifted off its rest corner, in pixels. A bounce moves the sphere
    /// only: the bubble and the card stay where they were, so the text does not jump.
    pub sphere_lift: i32,
    /// The streamed text, whole; [`window`] keeps the part that fits.
    pub text: &'a str,
    /// How many leading characters of `text` to draw. The stream passes the whole answer.
    pub visible_chars: usize,
    /// The speaking envelope for the bubble's equalizer, 0..1. Zero is silence: the equalizer
    /// draws its one-pixel floor.
    pub level: f32,
    /// The plan to draw, when one is live.
    pub plan: Option<Plan<'a>>,
    /// The draw-to-talk stroke in progress, in panel pixels. Drawn last, over the sphere, so
    /// the freehand ink sits on top like a marker over the screen; empty when not drawing.
    pub ink: &'a [(f64, f64)],
}

/// A plan as a card states it: a title, its steps, which steps are done, and the active step.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Plan<'a> {
    pub title: &'a str,
    pub steps: &'a [String],
    pub done: &'a [bool],
    pub active_index: Option<usize>,
}

/// Where each part went, in panel pixels (top-left corner).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Placement {
    pub sphere: (u32, u32),
    pub bubble: Option<(u32, u32)>,
    pub card: Option<(u32, u32)>,
}

/// The clickable regions this frame produced, in panel pixels.
///
/// The layer surface *is* the panel, so these are already surface coordinates: no offset is
/// applied when the surface is placed, because the panel's own top-left is the surface's.
///
/// The surface's input region is the sphere's rect alone ([`crate::drag::sphere_input`]), so a
/// click on any of these still falls through — the bubble and the card are not interactive this
/// round. They are recorded so the host has truthful geometry ready for the round that makes them
/// clickable, and they are what the tests check against the frame.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Hits {
    /// The bubble's body, without its tail.
    pub bubble: Option<Rect>,
    /// The card's close cross.
    pub card_close: Option<Rect>,
    /// One rect per menu row, when the card is the proximity menu (four rows is the cap).
    pub menu_rows: [Option<Rect>; 4],
    /// The `[Yes]` approval button inside the speech bubble, when an approval is pending.
    pub approval_yes: Option<Rect>,
    /// The `[No]` approval button inside the speech bubble, when an approval is pending.
    pub approval_no: Option<Rect>,
}

impl Hits {
    /// Every rect this frame produced, in surface pixels: the bubble first, then the card's
    /// close cross.
    pub fn all(&self) -> Vec<Rect> {
        [
            self.bubble,
            self.card_close,
            self.approval_yes,
            self.approval_no,
        ]
        .into_iter()
        .flatten()
        .chain(self.menu_rows.iter().flatten().copied())
        .collect()
    }

    /// The box enclosing every hit rect, or `None` when nothing is hit-testable this frame. One
    /// test for "is the pointer over anything at all" before the per-rect check.
    pub fn union(&self) -> Option<Rect> {
        let mut rects = self.all().into_iter();
        let first = rects.next()?;
        Some(rects.fold(first, |union, rect| {
            let x = union.x.min(rect.x);
            let y = union.y.min(rect.y);
            Rect::new(
                x,
                y,
                union.right().max(rect.right()) - x,
                union.bottom().max(rect.bottom()) - y,
            )
        }))
    }
}

/// One composed frame and the geometry behind it.
pub struct Composed {
    pub frame: Frame,
    pub placement: Placement,
    pub hits: Hits,
}

/// The panel's size for a sphere of `sphere_side` pixels: never smaller than the sphere.
pub fn panel_size(sphere_side: u32) -> (u32, u32) {
    (PANEL_WIDTH.max(sphere_side), PANEL_HEIGHT.max(sphere_side))
}

/// How many text rows fit in `room_px` above the sphere, between one and [`MAX_BUBBLE_ROWS`].
pub fn bubble_rows(room_px: u32) -> usize {
    let rows = room_px.saturating_sub(BUBBLE_CHROME_PX) / BUBBLE_ROW_PX;
    (rows as usize).clamp(1, MAX_BUBBLE_ROWS)
}

/// The pixel height of a fitted bubble frame: the chrome plus one row band per text row.
fn bubble_frame_px(rows: usize) -> u32 {
    BUBBLE_CHROME_PX + BUBBLE_ROW_PX * rows as u32
}

/// Strip raw markdown syntax (`**`, `` ` ``, leading `# ` headings) so the speech
/// bubble reads as clean prose rather than raw formatting tokens.
fn clean_bubble_markdown(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for (idx, line) in raw.lines().enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        let trimmed = line.trim_start();
        let without_heading = trimmed.trim_start_matches('#');
        let line_body = if without_heading.len() < trimmed.len() && without_heading.starts_with(' ')
        {
            without_heading.trim_start()
        } else {
            line
        };
        let cleaned_line = line_body.replace("**", "").replace('`', "");
        out.push_str(&cleaned_line);
    }
    out
}

/// One bubble, measured against the panel it must fit before anything is drawn.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FittedBubble {
    /// The newest text that fits, behind a `..` mark when the window cut.
    pub text: String,
    /// How many characters of [`Self::text`] the renderer should show.
    pub visible_chars: usize,
    /// Body width in cells, capped by the panel width.
    pub width_cells: u16,
    /// Glyph columns inside that width.
    pub columns: usize,
    /// Text rows the room above the sphere affords.
    pub rows: usize,
    /// Whether even one row fits. When false the caller draws no bubble at all: a bubble
    /// that overflows its panel is worse than none, and partial glyphs clipped at the
    /// panel edge are the failure this exists to prevent.
    pub fits: bool,
}

/// Measure `text` against a `max_width_px` × `room_height_px` bubble box and return the
/// windowed text, columns and rows that provably fit it. The width follows the text up to the
/// panel's cap, the rows by the room; a box too small for one row (or for the renderer's
/// narrowest body) reports `fits: false` instead of a size that would overflow.
pub fn fit_text(
    text: &str,
    visible: usize,
    max_width_px: u32,
    room_height_px: u32,
) -> FittedBubble {
    let max_cells = (max_width_px / CELL).min(u32::from(BUBBLE_CELLS)) as i32;
    let rows = bubble_rows(room_height_px);
    // 12 cells is the narrowest body whose one glyph column fits between the padding.
    let fits = max_cells >= 12 && bubble_frame_px(rows) <= room_height_px;
    let width_cells = if fits {
        content_width_cells(text, max_cells)
    } else {
        max_cells.max(12)
    };
    let columns = if fits {
        text_columns(width_cells).max(1) as usize
    } else {
        1
    };
    let capacity = if fits { rows * columns } else { 0 };
    let (text, visible_chars) = window(text, visible, capacity.max(2));
    FittedBubble {
        text,
        visible_chars,
        width_cells: width_cells as u16,
        columns,
        rows,
        fits,
    }
}

/// The characters of `text` a bubble of `capacity` characters shows.
///
/// Only the first `visible` characters are eligible; when they overrun the bubble, the oldest
/// characters scroll out and a two-dot mark says so, so the last thing said is always on screen.
///
/// The window is taken by walking backwards from the visible end, so a frame costs the window
/// rather than the answer: at most `capacity + 1` characters are walked, whatever the answer's
/// length. A partial `visible` count still bounds the walk inside the string.
pub fn window(text: &str, visible: usize, capacity: usize) -> (String, usize) {
    // UTF-8 is at least one byte per character, so `visible` ≥ the byte length means every
    // character is visible and the head is the whole string.
    if visible >= text.len() {
        return tail_window(text, capacity);
    }
    match text.char_indices().nth(visible) {
        Some((head_end, _)) => tail_window(&text[..head_end], capacity),
        None => tail_window(text, capacity),
    }
}

/// The last `capacity` characters of `text`, behind a two-dot mark when it had to cut. The walk runs
/// backwards and stops after `capacity + 1` characters: it never sees the rest of the text.
fn tail_window(text: &str, capacity: usize) -> (String, usize) {
    let capacity = capacity.max(2);
    let mut newest: Vec<char> = text.chars().rev().take(capacity + 1).collect();
    if newest.len() <= capacity {
        newest.reverse();
        let out: String = newest.into_iter().collect();
        // Characters, not bytes: a glyph may be several of them.
        let length = out.chars().count();
        return (out, length);
    }
    // The two-dot mark takes the head of the window.
    newest.truncate(capacity - 2);
    newest.reverse();
    let mut out = String::with_capacity(capacity);
    out.push_str("..");
    out.extend(newest);
    // Characters, not bytes: the mark and the glyphs it precedes are not all one byte.
    let length = out.chars().count();
    (out, length)
}

/// The plan's lines for a card with room for `room` of them: the last slot counts the rest.
pub fn plan_bullets(steps: &[String], room: usize) -> Vec<String> {
    if steps.is_empty() || room == 0 {
        return Vec::new();
    }
    if steps.len() <= room {
        return steps.to_vec();
    }
    let shown = room.saturating_sub(1);
    let mut lines: Vec<String> = steps.iter().take(shown).cloned().collect();
    lines.push(format!("+{} more", steps.len() - shown));
    lines
}

/// A bullet card's height in cells, for `rows` bullets. Mirrors `card.rs`: a fixed head plus one
/// row per bullet and the bottom padding.
fn card_height(rows: usize) -> u32 {
    CARD_HEAD_CELLS + CARD_ROW_CELLS * rows as u32
}

/// How many text rows a rendered bubble actually used, from its own height. The frame may carry
/// a tail on the side it points at, so the tail's pixels come off before the rows are counted.
fn text_rows(frame: &Frame) -> usize {
    frame
        .height
        .saturating_sub(BUBBLE_CHROME_PX + TAIL_CELLS * CELL) as usize
        / BUBBLE_ROW_PX as usize
}

/// The interactive layer the host can add without changing [`Content`]: the proximity menu as a
/// card of clickable rows, and a composer as the bubble's text.
#[derive(Clone, Copy, Debug)]
pub struct Extra<'a> {
    pub menu: Option<&'a [&'a str]>,
    /// The menu card's title: "companion" normally, "allow fs.write?" while one waits.
    pub menu_title: &'a str,
    pub composer: Option<&'a str>,
    /// Draw interactive `[Yes]` and `[No]` approval buttons inside the speech bubble.
    pub approval_buttons: bool,
}

impl Default for Extra<'_> {
    fn default() -> Self {
        Self {
            menu: None,
            menu_title: "companion",
            composer: None,
            approval_buttons: false,
        }
    }
}

/// The topmost lit row of a sphere frame, in frame pixels: the top of whatever stack the
/// frame currently carries — the globe alone, the scan arc while thinking, an emote glyph,
/// a readout panel. The bubble rests on this row (plus its tail's reach into it), so adding
/// a taller HUD moment to the frame moves the bubble up instead of drawing over it.
///
/// The scan only walks rows until the first lit pixel, and the frame's own centre rows are
/// always lit, so the walk is the empty headroom and no more. A wholly transparent frame
/// reports 0 — the historical frame-top anchor — rather than inventing a globe.
pub fn sphere_top_px(frame: &Frame) -> u32 {
    // The renderer writes lit pixels fully opaque and leaves the rest zeroed, so any nonzero
    // byte in a row is a lit row. Chunks, not a scan per row: the walk costs the lit rows it
    // passes, once.
    let row_bytes = (frame.width.saturating_mul(4)) as usize;
    if row_bytes == 0 {
        return 0;
    }
    frame
        .pixels
        .chunks(row_bytes)
        .position(|row| row.iter().any(|&b| b != 0))
        .map(|y| y as u32)
        .unwrap_or(0)
}

/// Compose without the interactive layer: the historical surface.
pub fn compose(panel: (u32, u32), content: &Content<'_>) -> Composed {
    compose_with(panel, content, Extra::default())
}

/// Compose one panel: card, then bubble, then the sphere, then any draw-to-talk ink last so
/// the freehand marks sit on top of everything.
pub fn compose_with(panel: (u32, u32), content: &Content<'_>, extra: Extra<'_>) -> Composed {
    compose_with_look(panel, content, extra, Look::Vikram)
}

/// Compose one panel under an explicit look, recolouring the bubble, card and ink to match
/// the sphere without moving any geometry.
pub fn compose_with_look(
    panel: (u32, u32),
    content: &Content<'_>,
    extra: Extra<'_>,
    look: Look,
) -> Composed {
    let palette = look.palette();
    let (width, height) = panel;
    // A `--size` of 4096 is 64 MiB of pixels; the arithmetic is done in `usize` so the multiply
    // cannot wrap before the allocation sees it.
    let mut frame = Frame {
        width,
        height,
        pixels: vec![0; width as usize * height as usize * 4],
    };

    let sphere_at = (
        width.saturating_sub(content.sphere.width),
        height.saturating_sub(content.sphere.height),
    );
    // The bubble hangs off the sphere's *rest* stack: a bounce lifts the sphere alone, and
    // the tail reaches into the top of whatever the frame carries — globe, emote or readout.
    // Clamped to the panel's own height: a frame taller than the panel (a tiny panel, an
    // explicit `--size`) must not float the anchor past the panel's bottom edge, where a
    // bubble would fit against a room that is not on screen.
    let bubble_bottom = sphere_at
        .1
        .saturating_add(sphere_top_px(content.sphere))
        .saturating_add(TAIL_REACH)
        .min(height);
    let lifted_at = (
        sphere_at.0,
        sphere_at
            .1
            .saturating_sub(u32::try_from(content.sphere_lift.max(0)).unwrap_or(0)),
    );

    let cleaned = if extra.composer.is_some() {
        None
    } else {
        Some(clean_bubble_markdown(content.text))
    };
    let text = extra.composer.or(cleaned.as_deref()).unwrap_or("");
    let visible_chars = if extra.composer.is_some() {
        text.chars().count()
    } else {
        content.visible_chars.min(text.chars().count())
    };
    // A card takes its room before the bubble does: the bubble is shortened to make space.
    let card_room = match (extra.menu, content.plan) {
        // A menu draws every row it is handed (the renderer sizes the card to the rows), so its
        // room is every row's, not the plan's three-bullet budget: a fourth menu row must not
        // overlap the bubble it was placed above.
        (Some(rows), _) => card_height(rows.len()) * CELL + GAP,
        (None, Some(plan)) => card_height(plan.steps.len().min(MAX_BULLETS)) * CELL + GAP,
        (None, None) => 0,
    };
    let room = bubble_bottom.saturating_sub(card_room);

    let mut bubble: Option<(Frame, u32)> = None;
    let mut approval_local_rects: Option<(Rect, Rect)> = None;
    if !text.is_empty() {
        // Measured before drawing: the bubble body is capped by the panel width and its
        // rows by the room, and a box too small for one row draws no bubble at all.
        let fitted = fit_text(text, visible_chars, width, room);
        if fitted.fits {
            let max_cells = (width / CELL).min(u32::from(BUBBLE_CELLS)) as u16;
            let bubble_size = if extra.approval_buttons {
                BubbleSize::Large
            } else {
                BubbleSize::Medium
            };
            let bubble_width_cells = if extra.approval_buttons {
                fitted
                    .width_cells
                    .max(72)
                    .min(bubble_size.cells() as u16)
                    .min(max_cells)
            } else {
                fitted.width_cells
            };
            let mut capacity = fitted.rows * fitted.columns;
            loop {
                let (text, visible_chars) = window(text, visible_chars, capacity);
                let state = BubbleState {
                    text: &text,
                    visible_chars,
                    // The host's speaking envelope, handed through the stream: zero draws the
                    // equalizer's one-pixel floor, which is what silence looks like.
                    level: content.level,
                    tail: TailSide::Bottom,
                    size: bubble_size,
                    // With no level the tail's wiggle threshold is never crossed, so the clock only
                    // has to be finite. The panel is a pure function and has no clock of its own.
                    t: 0.0,
                    // Settled: the pop-in is a one-shot on a new bubble's first characters, and this
                    // compose is a pure function with no clock. One is the settled frame.
                    pop_t: 1.0,
                    actions: extra.approval_buttons.then_some(("Yes", "No")),
                };
                let drawn =
                    render_bubble_at_width_with(&state, bubble_width_cells, fitted.rows, palette);
                // The fitted render keeps the newest rows, so this is a backstop: a row's
                // worth of characters comes off until the frame is inside the room, and a
                // bubble that still does not fit is omitted rather than drawn clipped at
                // the panel edge.
                let fits = drawn.width <= width
                    && drawn.height <= room
                    && text_rows(&drawn) <= fitted.rows;
                if fits {
                    if extra.approval_buttons
                        && let Some(action_rects) = bubble_action_rects(&state, bubble_width_cells)
                    {
                        let to_px = |r: vikram_companion::Rect| {
                            Rect::new(
                                f64::from(r.x.max(0) as u32 * CELL),
                                f64::from(r.y.max(0) as u32 * CELL),
                                f64::from(r.w.max(0) as u32 * CELL),
                                f64::from(r.h.max(0) as u32 * CELL),
                            )
                        };
                        approval_local_rects =
                            Some((to_px(action_rects.yes), to_px(action_rects.no)));
                    }
                    let y = bubble_bottom.saturating_sub(drawn.height);
                    bubble = Some((drawn, y));
                    break;
                }
                if capacity <= fitted.columns {
                    break;
                }
                capacity = capacity.saturating_sub(fitted.columns);
            }
        }
    }

    let mut card: Option<(Frame, u32, vikram_companion::card::CardRects)> = None;
    let top = bubble.as_ref().map(|(_, y)| *y).unwrap_or(bubble_bottom);
    if let Some(rows) = extra.menu {
        if !rows.is_empty() {
            let tall = card_height(rows.len()) * CELL;
            if top >= tall + GAP {
                let state = CardState {
                    title: extra.menu_title,
                    body: CardBody::Bullets(rows),
                    footer: None,
                    width_cells: CARD_CELLS,
                    reveal_t: 1.0,
                    done_mask: &[],
                    active_index: None,
                };
                let drawn = render_card_with(&state, palette);
                card = Some((drawn, top - tall - GAP, card_rects(&state)));
            }
        }
    } else if let Some(plan) = content.plan {
        for count in (1..=plan.steps.len().min(MAX_BULLETS)).rev() {
            let lines = plan_bullets(plan.steps, count);
            let tall = card_height(lines.len()) * CELL;
            if top < tall + GAP {
                continue;
            }
            let labels: Vec<&str> = lines.iter().map(String::as_str).collect();
            let shown_steps = if plan.steps.len() <= count {
                lines.len()
            } else {
                count.saturating_sub(1)
            };
            let done_slice = &plan.done[..plan.done.len().min(shown_steps)];
            let state = CardState {
                title: plan.title,
                body: CardBody::Bullets(&labels),
                footer: None,
                width_cells: CARD_CELLS,
                // Settled: `card_rects` reports the resting geometry, so a card mid-slide would
                // hand out hit rects its drawing has not reached yet. One is that resting card.
                reveal_t: 1.0,
                done_mask: done_slice,
                active_index: plan.active_index.filter(|&idx| idx < shown_steps),
            };
            let drawn = render_card_with(&state, palette);
            card = Some((drawn, top - tall - GAP, card_rects(&state)));
            break;
        }
    }

    let mut placement = Placement {
        sphere: lifted_at,
        bubble: None,
        card: None,
    };
    let mut hits = Hits::default();

    if let Some((drawn, y, _rects)) = card.as_ref() {
        let x = width.saturating_sub(drawn.width);
        blit(&mut frame, drawn, x, *y);
        placement.card = Some((x, *y));
    }
    if let Some((drawn, y)) = bubble.as_ref() {
        let x = width.saturating_sub(drawn.width);
        blit(&mut frame, drawn, x, *y);
        placement.bubble = Some((x, *y));
        let body = drawn.height.saturating_sub(TAIL_CELLS * CELL);
        hits.bubble = Some(Rect::new(
            f64::from(x),
            f64::from(*y),
            f64::from(drawn.width),
            f64::from(body),
        ));
        if let Some((yes_local, no_local)) = approval_local_rects {
            hits.approval_yes = Some(Rect::new(
                f64::from(x) + yes_local.x,
                f64::from(*y) + yes_local.y,
                yes_local.w,
                yes_local.h,
            ));
            hits.approval_no = Some(Rect::new(
                f64::from(x) + no_local.x,
                f64::from(*y) + no_local.y,
                no_local.w,
                no_local.h,
            ));
        }
    }
    if let Some((drawn, y, rects)) = card.as_ref()
        && let Some((x, _)) = placement.card
    {
        let close = rects.close;
        let cross = Rect::new(
            f64::from(x) + f64::from(close.x as u32 * CELL),
            f64::from(*y) + f64::from(close.y as u32 * CELL),
            f64::from(close.w as u32 * CELL),
            f64::from(close.h as u32 * CELL),
        );
        // The drawn cross is 5 cells — 10 px at this pitch, too small to aim at. The hit
        // rect grows to a 20 px target around it, clamped inside the card.
        let side = f64::from(CLOSE_MIN_PX);
        let centre_x = cross.x + cross.w / 2.0;
        let centre_y = cross.y + cross.h / 2.0;
        let card_right = f64::from(x + drawn.width);
        let card_bottom = f64::from(*y + drawn.height);
        hits.card_close = Some(Rect::new(
            (centre_x - side / 2.0).clamp(f64::from(x), (card_right - side).max(f64::from(x))),
            (centre_y - side / 2.0).clamp(f64::from(*y), (card_bottom - side).max(f64::from(*y))),
            side.min(cross.w.max(side)),
            side.min(cross.h.max(side)),
        ));
        if let Some(rows) = extra.menu {
            let state = CardState {
                title: extra.menu_title,
                body: CardBody::Bullets(rows),
                footer: None,
                width_cells: CARD_CELLS,
                reveal_t: 1.0,
                done_mask: &[],
                active_index: None,
            };
            for (slot, row) in hits.menu_rows.iter_mut().zip(bullet_rects(&state)) {
                *slot = Some(Rect::new(
                    f64::from(x) + f64::from(row.x as u32 * CELL),
                    f64::from(*y) + f64::from(row.y as u32 * CELL),
                    f64::from(row.w as u32 * CELL),
                    f64::from(row.h as u32 * CELL),
                ));
            }
        }
    }

    blit(&mut frame, content.sphere, lifted_at.0, lifted_at.1);
    draw_ink_with(&mut frame, content.ink, palette);
    Composed {
        frame,
        placement,
        hits,
    }
}

/// Copy `source` into `frame` at `(x, y)`, clipping anything outside and skipping transparent
/// pixels so the panel stays a hole wherever nothing was drawn. A source whose pixel
/// buffer is shorter than its declared size contributes nothing past its end rather
/// than panicking the compose.
fn blit(frame: &mut Frame, source: &Frame, x: u32, y: u32) {
    for row in 0..source.height {
        let target_y = y + row;
        if target_y >= frame.height {
            break;
        }
        for column in 0..source.width {
            let target_x = x + column;
            if target_x >= frame.width {
                break;
            }
            let at = (row as usize * source.width as usize + column as usize) * 4;
            let Some(pixel) = source.pixels.get(at..at + 4) else {
                continue;
            };
            if pixel[3] == 0 {
                continue;
            }
            let to = (target_y as usize * frame.width as usize + target_x as usize) * 4;
            if let Some(dst) = frame.pixels.get_mut(to..to + 4) {
                dst.copy_from_slice(pixel);
            }
        }
    }
}

/// Paint a freehand stroke as a 2 px polyline in the brightest palette level: the ink the
/// operator draws with draw-to-talk, in panel pixels. Segments are clipped to the frame, so a
/// stroke that leaves the panel paints only its on-frame part; a lone point paints its dot, and
/// an empty stroke paints nothing.
pub fn draw_ink(frame: &mut Frame, points: &[(f64, f64)]) {
    draw_ink_with(frame, points, PALETTE);
}

/// Like [`draw_ink`], painting the stroke in the brightest level of `palette`.
pub fn draw_ink_with(frame: &mut Frame, points: &[(f64, f64)], palette: [[u8; 3]; 5]) {
    if points.is_empty() || frame.width == 0 || frame.height == 0 {
        return;
    }
    fn paint(frame: &mut Frame, x: f64, y: f64, colour: [u8; 3]) {
        if !x.is_finite() || !y.is_finite() {
            return;
        }
        let x = x.round() as i32;
        let y = y.round() as i32;
        for dy in 0..2_i32 {
            for dx in 0..2_i32 {
                let (x, y) = (x + dx, y + dy);
                if x < 0 || y < 0 || x >= frame.width as i32 || y >= frame.height as i32 {
                    continue;
                }
                let at = (y as usize * frame.width as usize + x as usize) * 4;
                if let Some(pixel) = frame.pixels.get_mut(at..at + 4) {
                    pixel[0] = colour[0];
                    pixel[1] = colour[1];
                    pixel[2] = colour[2];
                    pixel[3] = 255;
                }
            }
        }
    }
    let colour = palette[4];
    if points.len() == 1 {
        paint(frame, points[0].0, points[0].1, colour);
        return;
    }
    for segment in points.windows(2) {
        let Some((ax, ay, bx, by)) = clip_segment(
            segment[0],
            segment[1],
            f64::from(frame.width),
            f64::from(frame.height),
        ) else {
            continue;
        };
        let steps = ((bx - ax).abs().max((by - ay).abs()).ceil() as u32).max(1);
        for step in 0..=steps {
            let t = f64::from(step) / f64::from(steps);
            paint(frame, ax + (bx - ax) * t, ay + (by - ay) * t, colour);
        }
    }
}

/// One segment clipped to the frame (one pixel of slack for the 2 px brush), Liang–Barsky:
/// `None` when the segment lies wholly outside or carries a non-finite coordinate.
fn clip_segment(
    a: (f64, f64),
    b: (f64, f64),
    width: f64,
    height: f64,
) -> Option<(f64, f64, f64, f64)> {
    if ![a.0, a.1, b.0, b.1].iter().all(|value| value.is_finite()) {
        return None;
    }
    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
    let (mut t0, mut t1) = (0.0_f64, 1.0_f64);
    for (p, q) in [
        (-dx, a.0 + 1.0),
        (dx, width - a.0),
        (-dy, a.1 + 1.0),
        (dy, height - a.1),
    ] {
        if p == 0.0 {
            if q < 0.0 {
                return None;
            }
        } else {
            let r = q / p;
            if p < 0.0 {
                if r > t1 {
                    return None;
                }
                t0 = t0.max(r);
            } else {
                if r < t0 {
                    return None;
                }
                t1 = t1.min(r);
            }
        }
    }
    Some((a.0 + dx * t0, a.1 + dy * t0, a.0 + dx * t1, a.1 + dy * t1))
}

/// Whether every lit pixel of `frame` is one of the five palette colours.
pub fn palette_only(frame: &Frame) -> bool {
    palette_only_with(frame, PALETTE)
}

/// Like [`palette_only`], checking against an explicit five-level palette.
pub fn palette_only_with(frame: &Frame, palette: [[u8; 3]; 5]) -> bool {
    frame.pixels.chunks(4).all(|pixel| {
        if pixel[3] == 0 {
            return true;
        }
        palette.iter().any(|entry| entry == &pixel[..3])
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use vikram_companion::CompanionState;

    #[test]
    fn clean_bubble_markdown_strips_headings_bold_and_backticks() {
        assert_eq!(
            clean_bubble_markdown("### News\n- **Today**: check `~/Work`"),
            "News\n- Today: check ~/Work"
        );
    }

    fn sphere(unit: f32) -> Frame {
        let side = crate::window_side(unit, None);
        vikram_companion::render(&CompanionState::default(), side, side, unit)
    }

    fn sphere_with_look(look: Look, unit: f32) -> Frame {
        let side = crate::window_side(unit, None);
        vikram_companion::render(
            &CompanionState {
                look,
                ..CompanionState::default()
            },
            side,
            side,
            unit,
        )
    }

    fn plan(steps: &[&str]) -> Vec<String> {
        steps.iter().map(|step| step.to_string()).collect()
    }

    fn composed(text: &str, visible: usize, steps: Option<&[String]>) -> Composed {
        let sphere = sphere(340.0);
        let plan = steps.map(|steps| Plan {
            title: "PLAN 1/3",
            steps,
            done: &[],
            active_index: None,
        });
        compose(
            panel_size(sphere.width),
            &Content {
                sphere: &sphere,
                sphere_lift: 0,
                text,
                visible_chars: visible,
                level: 0.0,
                plan,
                ink: &[],
            },
        )
    }

    #[test]
    fn the_panel_holds_the_sphere_in_its_bottom_right_corner() {
        let sphere = sphere(340.0);
        let panel = panel_size(sphere.width);
        assert_eq!(panel, (PANEL_WIDTH, PANEL_HEIGHT));
        let composed = compose(
            panel,
            &Content {
                sphere: &sphere,
                sphere_lift: 0,
                text: "",
                visible_chars: 0,
                level: 0.0,
                plan: None,
                ink: &[],
            },
        );
        assert_eq!(
            composed.placement.sphere,
            (PANEL_WIDTH - sphere.width, PANEL_HEIGHT - sphere.height),
            "the sphere frame ends at the panel's own corner"
        );
        assert!(composed.hits.bubble.is_none());
        assert!(composed.hits.card_close.is_none());
    }

    #[test]
    fn the_bubble_sits_above_the_sphere_with_its_tail_nearest_it() {
        let composed = composed("the tests pass, so the change is safe to land.", 50, None);
        let (bx, by) = composed.placement.bubble.expect("the text draws a bubble");
        let (_, sy) = composed.placement.sphere;
        let bubble = composed.hits.bubble.expect("a bubble body has a rect");

        assert_eq!(
            by + bubble.h as u32 + TAIL_CELLS * CELL,
            sy + sphere_top_px(&sphere(340.0)) + TAIL_REACH,
            "the bubble frame's bottom edge, tail included, reaches into the sphere stack's top"
        );
        assert_eq!(
            bx + bubble.w as u32,
            composed.frame.width,
            "the bubble and the sphere both end at the panel's right edge"
        );

        // The tail is the bubble's lowest mark: the body's rect is shorter than the frame, and
        // the cells below it are lit.
        let tail_top = by + bubble.h as u32;
        let lit = |y: u32| {
            (bx..bx + bubble.w as u32).any(|x| {
                composed.frame.pixels[((y * composed.frame.width + x) * 4 + 3) as usize] > 0
            })
        };
        assert!(
            (tail_top..tail_top + TAIL_CELLS * CELL).any(lit),
            "the tail is drawn below the body"
        );
    }

    #[test]
    fn the_bubble_rests_on_whatever_sits_above_the_globe() {
        let side = crate::window_side(340.0, None);
        let plain = vikram_companion::render(&CompanionState::default(), side, side, 340.0);
        let asking = vikram_companion::render(
            &CompanionState {
                emote: vikram_companion::Emote::Ask,
                emote_t: 1.0,
                ..Default::default()
            },
            side,
            side,
            340.0,
        );
        assert!(
            sphere_top_px(&asking) < sphere_top_px(&plain),
            "the emote glyph really does sit above the globe's own top"
        );

        let composed = compose(
            panel_size(side),
            &Content {
                sphere: &asking,
                sphere_lift: 0,
                text: "thinking about it",
                visible_chars: 17,
                level: 0.0,
                plan: None,
                ink: &[],
            },
        );
        let (_, by) = composed.placement.bubble.expect("the text draws a bubble");
        let (_, sy) = composed.placement.sphere;
        let bubble = composed.hits.bubble.expect("a bubble body has a rect");
        assert_eq!(
            by + bubble.h as u32 + TAIL_CELLS * CELL,
            sy + sphere_top_px(&asking) + TAIL_REACH,
            "the bubble's tail rests on the top of the whole stack, emote included"
        );
    }

    #[test]
    fn a_plan_draws_one_card_of_bullets_above_the_bubble() {
        let steps = plan(&["read the wire", "compose the panel", "run the tests"]);
        // A taller panel than the default: at the current glyph size a three-bullet card
        // plus the bubble does not fit the default height, and compose would (correctly)
        // shrink the card instead of placing all three steps this test is about.
        let sphere = sphere(340.0);
        let composed = compose(
            (PANEL_WIDTH, PANEL_HEIGHT * 2),
            &Content {
                sphere: &sphere,
                sphere_lift: 0,
                text: "running",
                visible_chars: 7,
                level: 0.0,
                plan: Some(Plan {
                    title: "PLAN 1/3",
                    steps: &steps,
                    done: &[],
                    active_index: None,
                }),
                ink: &[],
            },
        );
        let (cx, cy) = composed.placement.card.expect("a plan draws a card");
        let (_, by) = composed
            .placement
            .bubble
            .expect("the text still draws a bubble");
        assert!(
            cy + card_height(3) * CELL + GAP <= by,
            "the card sits above the bubble"
        );
        assert_eq!(cx, PANEL_WIDTH - u32::from(CARD_CELLS) * CELL);
        assert!(composed.hits.card_close.is_some());
    }

    #[test]
    fn the_proximity_menu_draws_a_card_with_one_rect_per_row() {
        let composed = compose_with(
            panel_size(sphere(340.0).width),
            &Content {
                sphere: &sphere(340.0),
                sphere_lift: 0,
                text: "",
                visible_chars: 0,
                level: 0.0,
                plan: None,
                ink: &[],
            },
            Extra {
                menu: Some(&["Type a message", "Stop turn"]),
                menu_title: "companion",
                composer: None,
                approval_buttons: false,
            },
        );
        assert!(composed.placement.card.is_some(), "the menu is a card");
        let rows: Vec<Rect> = composed.hits.menu_rows.iter().flatten().copied().collect();
        assert_eq!(rows.len(), 2, "one click target per row");
        assert!(rows[0].y < rows[1].y);
        assert!(rows[1].bottom() <= f64::from(composed.frame.height));
        assert!(
            composed.hits.card_close.is_some(),
            "the card keeps its cross"
        );
    }

    #[test]
    fn a_composer_becomes_the_bubble_text() {
        let composed = compose_with(
            panel_size(sphere(340.0).width),
            &Content {
                sphere: &sphere(340.0),
                sphere_lift: 0,
                text: "",
                visible_chars: 0,
                level: 0.0,
                plan: None,
                ink: &[],
            },
            Extra {
                menu: None,
                menu_title: "companion",
                composer: Some("> hello_"),
                approval_buttons: false,
            },
        );
        assert!(composed.hits.bubble.is_some(), "the composer is visible");
        assert!(composed.placement.bubble.is_some());
    }

    #[test]
    fn a_plan_longer_than_the_card_counts_the_steps_it_cut() {
        let steps = plan(&["one", "two", "three", "four", "five"]);
        let lines = plan_bullets(&steps, MAX_BULLETS);
        assert_eq!(lines.len(), MAX_BULLETS);
        assert_eq!(lines[0], "one");
        assert_eq!(lines[2], "+3 more");
        assert_eq!(plan_bullets(&steps, 5), steps);
        assert!(plan_bullets(&[], 3).is_empty());
    }

    #[test]
    fn the_hit_rects_sit_inside_the_panel() {
        let steps = plan(&["read the wire", "compose the panel", "run the tests"]);
        let composed = composed("the tests pass.", 15, Some(&steps));
        let panel = Rect::new(
            0.0,
            0.0,
            f64::from(composed.frame.width),
            f64::from(composed.frame.height),
        );
        let bubble = composed.hits.bubble.expect("bubble rect");
        let close = composed.hits.card_close.expect("close rect");
        assert!(bubble.fits_within(panel), "{bubble:?} leaves {panel:?}");
        assert!(close.fits_within(panel), "{close:?} leaves {panel:?}");
        assert!(
            close.w >= 20.0 && close.h >= 20.0,
            "a target nobody has to aim at"
        );
        // The close cross is inside the card's top-right corner, not floating in the panel.
        let (cx, cy) = composed.placement.card.unwrap();
        assert!(close.x >= f64::from(cx) && close.y >= f64::from(cy));
        assert!(close.right() <= f64::from(cx) + f64::from(CARD_CELLS) * f64::from(CELL));
    }

    #[test]
    fn the_panel_corners_stay_transparent_and_the_ink_stays_in_the_palette() {
        let steps = plan(&["read the wire", "compose the panel", "run the tests"]);
        let composed = composed(
            "everything is composed on one transparent panel now.",
            52,
            Some(&steps),
        );
        let frame = &composed.frame;
        let corners = [
            (0, 0),
            (frame.width - 1, 0),
            (0, frame.height - 1),
            (frame.width - 1, frame.height - 1),
        ];
        for (x, y) in corners {
            let at = ((y * frame.width + x) * 4) as usize;
            assert_eq!(&frame.pixels[at..at + 4], &[0, 0, 0, 0], "corner {x},{y}");
        }
        assert!(palette_only(frame), "a non-palette pixel reached the panel");
    }

    #[test]
    fn the_same_input_composes_the_same_frame() {
        let steps = plan(&["read the wire", "compose the panel"]);
        let first = composed("deterministic", 13, Some(&steps));
        let second = composed("deterministic", 13, Some(&steps));
        assert_eq!(first.frame, second.frame);
        assert_eq!(first.placement, second.placement);
        assert_eq!(first.hits, second.hits);
    }

    #[test]
    fn a_long_message_scrolls_inside_the_bubble_instead_of_growing_past_the_panel() {
        let long = "the quick brown fox jumps over the lazy dog and keeps on running until the \
                    message is far longer than any bubble could ever be";
        let composed = composed(long, long.len(), None);
        let (_, by) = composed.placement.bubble.expect("a bubble");
        assert!(by < PANEL_HEIGHT - 100, "the bubble starts near the top");
        let bubble = composed.hits.bubble.unwrap();
        assert!(bubble.y >= 0.0 && bubble.bottom() <= f64::from(PANEL_HEIGHT));
    }

    #[test]
    fn a_long_answer_uses_the_full_rectangle_the_fit_measured() {
        let long = "Goodbye! Take care, and I'll see you again in the next video. Bye for now, \
                    and thanks for watching all the way to the end of this one.";
        let composed = composed(long, long.len(), None);
        let bubble = composed.hits.bubble.expect("a bubble");
        assert_eq!(
            bubble.w,
            f64::from(BUBBLE_CELLS) * f64::from(CELL),
            "the drawn rectangle is as wide as fit_text measured"
        );
    }

    #[test]
    fn the_bubble_window_keeps_the_newest_words_and_says_it_cut() {
        let (text, shown) = window("abcdefghij", 10, 6);
        assert_eq!(text, "..ghij");
        assert_eq!(shown, 6);
        let (text, shown) = window("abc", 2, 6);
        assert_eq!((text.as_str(), shown), ("ab", 2));
    }

    #[test]
    fn the_window_counts_characters_not_bytes() {
        // Three-byte characters: `..糖果糖果` is 14 bytes and 6 characters.
        let (text, shown) = window("糖果糖果糖果糖果", 8, 6);
        assert_eq!(text, "..糖果糖果");
        assert_eq!(text.len(), 14);
        assert_eq!(shown, 6, "`out.len()` was bytes and read this as 14");
    }

    #[test]
    fn a_million_character_answer_costs_the_window_not_the_answer() {
        let huge = "x".repeat(1_000_000);
        // Typed out: one reverse walk of `capacity + 1`, however long the answer is.
        let (text, shown) = window(&huge, huge.len(), 6);
        assert_eq!((text.as_str(), shown), ("..xxxx", 6));
        // Mid-typing: the head is 100 characters in, and only that far is walked.
        let (text, shown) = window(&huge, 100, 6);
        assert_eq!((text.as_str(), shown), ("..xxxx", 6));
        assert_eq!(window(&huge, 3, 6), ("xxx".to_string(), 3));
        assert_eq!(window(&huge, 0, 6), (String::new(), 0));
    }

    #[test]
    fn a_panel_of_the_largest_size_allocates_without_wrapping() {
        let sphere = sphere(340.0);
        let side = crate::args::MAX_SIZE;
        let composed = compose(
            (side, side),
            &Content {
                sphere: &sphere,
                sphere_lift: 0,
                text: "big",
                visible_chars: 3,
                level: 0.0,
                plan: None,
                ink: &[],
            },
        );
        assert_eq!(
            composed.frame.pixels.len(),
            side as usize * side as usize * 4,
            "4096 × 4096 × 4 does not fit in a u32, and must not be multiplied as one"
        );
    }

    #[test]
    fn the_bubble_row_budget_follows_the_room_above_the_sphere() {
        // 30px of chrome, then a 16px row: (room − 30) / 16, capped at MAX_BUBBLE_ROWS.
        assert_eq!(bubble_rows(700), MAX_BUBBLE_ROWS);
        assert_eq!(bubble_rows(480), MAX_BUBBLE_ROWS);
        assert_eq!(bubble_rows(318), MAX_BUBBLE_ROWS);
        assert_eq!(bubble_rows(270), 15);
        assert_eq!(bubble_rows(94), 4);
        assert_eq!(bubble_rows(62), 2);
        assert_eq!(bubble_rows(46), 1);
        assert_eq!(bubble_rows(20), 1);
    }

    #[test]
    fn fit_text_measures_long_words_empty_and_exact_bounds() {
        // A single word longer than the row is windowed to rows × columns newest chars.
        let word = "x".repeat(500);
        let fitted = fit_text(&word, 500, 560, 420);
        assert!(fitted.fits);
        assert_eq!(fitted.width_cells, BUBBLE_CELLS);
        assert_eq!(fitted.columns, BUBBLE_COLUMNS);
        assert_eq!(
            fitted.rows, MAX_BUBBLE_ROWS,
            "the row cap binds before the room does"
        );
        assert_eq!(
            fitted.visible_chars, 500,
            "the whole word is inside the room"
        );
        assert!(fitted.text.chars().count() <= fitted.visible_chars);

        // Exactly at the bound: one row's worth of columns stays whole.
        let line = "x".repeat(BUBBLE_COLUMNS);
        let exact = fit_text(&line, BUBBLE_COLUMNS, 560, 62);
        assert!(exact.fits);
        assert_eq!(exact.text, line);

        // Empty text fits as an empty window.
        let empty = fit_text("", 0, 560, 420);
        assert!(empty.fits);
        assert_eq!(empty.text, "");
        assert_eq!(empty.visible_chars, 0);
    }

    #[test]
    fn fit_text_refuses_a_box_too_small_for_one_row_or_one_column() {
        // 45px of room is one pixel short of a one-row bubble frame (46px).
        assert!(!fit_text("hello", 5, 560, 45).fits);
        assert!(fit_text("hello", 5, 560, 46).fits);
        // 23px wide cannot hold one glyph column between the padding (needs 24px).
        assert!(!fit_text("hello", 5, 23, 420).fits);
        assert!(fit_text("hello", 5, 24, 420).fits);
    }

    #[test]
    fn fit_text_caps_the_body_by_the_panel_width() {
        // A 100px panel cuts the body to 50 cells and 10 columns, never the full 336px.
        let fitted = fit_text("hello world, hello", 18, 100, 420);
        assert!(fitted.fits);
        assert_eq!(fitted.width_cells, 50);
        assert_eq!(fitted.columns, 10);
    }

    #[test]
    fn a_bubble_never_draws_past_a_tiny_panel() {
        // A 40×40 panel has room for neither a row nor a column: no bubble, no overflow.
        let sphere = sphere(340.0);
        let composed = compose(
            (40, 40),
            &Content {
                sphere: &sphere,
                sphere_lift: 0,
                text: "hello hello hello",
                visible_chars: 17,
                level: 0.0,
                plan: None,
                ink: &[],
            },
        );
        assert!(composed.placement.bubble.is_none());
        assert!(composed.hits.bubble.is_none());
    }

    #[test]
    fn a_short_sphere_buffer_composes_without_panicking() {
        // A caller frame claiming 10×10 with no pixels: blit skips what is not there.
        let stub = Frame {
            width: 10,
            height: 10,
            pixels: Vec::new(),
        };
        let composed = compose(
            (200, 200),
            &Content {
                sphere: &stub,
                sphere_lift: 0,
                text: "hi",
                visible_chars: 2,
                level: 0.0,
                plan: None,
                ink: &[],
            },
        );
        assert_eq!(composed.frame.pixels.len(), 200 * 200 * 4);
    }

    #[test]
    fn the_cumulative_hit_rects_lie_inside_the_panel_and_their_union_covers_them() {
        let steps = plan(&["read the wire", "compose the panel", "run the tests"]);
        let composed = composed("the tests pass.", 15, Some(&steps));
        let panel = Rect::new(
            0.0,
            0.0,
            f64::from(composed.frame.width),
            f64::from(composed.frame.height),
        );

        let all = composed.hits.all();
        assert_eq!(all.len(), 2, "the bubble and the card's close cross");
        for rect in &all {
            assert!(rect.fits_within(panel), "{rect:?} leaves {panel:?}");
        }
        let union = composed.hits.union().expect("two rects make a union");
        assert_eq!(union.x, all[0].x.min(all[1].x));
        assert_eq!(union.right(), all[0].right().max(all[1].right()));
        assert_eq!(union.bottom(), all[0].bottom().max(all[1].bottom()));
        assert!(union.fits_within(panel), "{union:?} leaves {panel:?}");
        assert!(
            all.iter().all(|rect| rect.fits_within(union)),
            "the union must enclose every hit rect"
        );

        let empty = Hits::default();
        assert!(empty.all().is_empty());
        assert_eq!(empty.union(), None);
    }

    #[test]
    fn a_bounce_lifts_the_sphere_but_not_the_bubble_or_the_card() {
        let sphere = sphere(340.0);
        let steps = plan(&["read the wire"]);
        let panel = panel_size(sphere.width);
        let plan = Plan {
            title: "PLAN 0/1",
            steps: &steps,
            done: &[],
            active_index: None,
        };
        let rest = compose(
            panel,
            &Content {
                sphere: &sphere,
                sphere_lift: 0,
                text: "a tool finished",
                visible_chars: 15,
                level: 0.0,
                plan: Some(plan),
                ink: &[],
            },
        );
        let lifted = compose(
            panel,
            &Content {
                sphere: &sphere,
                sphere_lift: 6,
                text: "a tool finished",
                visible_chars: 15,
                level: 0.0,
                plan: Some(plan),
                ink: &[],
            },
        );
        assert_eq!(lifted.placement.sphere.1, rest.placement.sphere.1 - 6);
        assert_eq!(lifted.placement.sphere.0, rest.placement.sphere.0);
        assert_eq!(
            lifted.placement.bubble, rest.placement.bubble,
            "the text stays put"
        );
        assert_eq!(lifted.placement.card, rest.placement.card);
        assert_eq!(lifted.hits, rest.hits, "hit rects do not follow the sphere");
    }

    #[test]
    fn a_sphere_too_large_for_the_panel_still_fits_it() {
        let panel = panel_size(700);
        assert_eq!(panel, (700, PANEL_HEIGHT.max(700)));
    }

    fn blank_frame(side: u32) -> Frame {
        Frame {
            width: side,
            height: side,
            pixels: vec![0; side as usize * side as usize * 4],
        }
    }

    fn ink_pixel(frame: &Frame, x: u32, y: u32) -> Vec<u8> {
        let at = ((y * frame.width + x) * 4) as usize;
        frame.pixels[at..at + 4].to_vec()
    }

    #[test]
    fn ink_paints_a_two_pixel_polyline_in_the_brightest_palette_level() {
        let mut frame = blank_frame(32);
        draw_ink(&mut frame, &[(2.0, 3.0), (20.0, 3.0), (20.0, 12.0)]);
        let bright = vec![PALETTE[4][0], PALETTE[4][1], PALETTE[4][2], 255];
        assert_eq!(ink_pixel(&frame, 10, 3), bright, "the horizontal run");
        assert_eq!(ink_pixel(&frame, 10, 4), bright, "two pixels thick");
        assert_eq!(ink_pixel(&frame, 10, 5), vec![0, 0, 0, 0], "and no thicker");
        assert_eq!(
            ink_pixel(&frame, 20, 8),
            bright,
            "the turn joins the segments"
        );
        assert_eq!(
            ink_pixel(&frame, 2, 3),
            bright,
            "the first point is painted"
        );
    }

    #[test]
    fn empty_ink_paints_nothing_and_a_lone_point_paints_a_dot() {
        let mut frame = blank_frame(16);
        draw_ink(&mut frame, &[]);
        assert!(
            frame.pixels.iter().all(|&byte| byte == 0),
            "empty is a no-op"
        );
        draw_ink(&mut frame, &[(5.0, 5.0)]);
        assert_eq!(
            ink_pixel(&frame, 5, 5)[3],
            255,
            "a press paints its dot at once"
        );
    }

    #[test]
    fn ink_outside_the_frame_is_clipped_not_wrapped_or_panicked() {
        let mut frame = blank_frame(32);
        // A segment crossing the corner paints only its on-frame part.
        draw_ink(&mut frame, &[(-40.0, -40.0), (10.0, 10.0)]);
        assert_eq!(ink_pixel(&frame, 5, 5)[3], 255);
        // Wholly outside segments and points paint nothing.
        let mut outside = blank_frame(32);
        draw_ink(&mut outside, &[(100.0, 100.0), (200.0, 100.0)]);
        draw_ink(&mut outside, &[(1000.0, 1000.0)]);
        draw_ink(&mut outside, &[(f64::NAN, 1.0), (5.0, 5.0)]);
        assert!(
            outside.pixels.iter().all(|&byte| byte == 0),
            "nothing outside reaches the frame"
        );
    }

    #[test]
    fn compose_draws_ink_last_on_top_of_the_panel() {
        let sphere = sphere(340.0);
        let composed = compose(
            panel_size(sphere.width),
            &Content {
                sphere: &sphere,
                sphere_lift: 0,
                text: "",
                visible_chars: 0,
                level: 0.0,
                plan: None,
                ink: &[(4.0, 4.0), (40.0, 4.0)],
            },
        );
        let bright = vec![PALETTE[4][0], PALETTE[4][1], PALETTE[4][2], 255];
        assert_eq!(
            ink_pixel(&composed.frame, 20, 4),
            bright,
            "ink sits in the panel's empty corner, over the transparent ground"
        );
        assert_eq!(ink_pixel(&composed.frame, 20, 20), vec![0, 0, 0, 0]);
        assert!(palette_only(&composed.frame), "ink stays in the palette");
    }

    #[test]
    fn approval_buttons_render_inside_bubble_and_report_hit_rects() {
        let sphere = sphere(340.0);
        let composed = compose_with(
            panel_size(sphere.width),
            &Content {
                sphere: &sphere,
                sphere_lift: 0,
                text: "fs.write\nsrc/main.rs",
                visible_chars: 20,
                level: 0.0,
                plan: None,
                ink: &[],
            },
            Extra {
                approval_buttons: true,
                ..Extra::default()
            },
        );
        let bubble = composed.hits.bubble.expect("bubble rect");
        let yes = composed.hits.approval_yes.expect("Yes button rect");
        let no = composed.hits.approval_no.expect("No button rect");
        assert!(yes.fits_within(bubble), "{yes:?} vs {bubble:?}");
        assert!(no.fits_within(bubble), "{no:?} vs {bubble:?}");
        assert!(yes.right() <= no.x, "Yes sits left of No");
        assert!(palette_only(&composed.frame), "buttons stay in the palette");
    }

    #[test]
    fn completed_plan_steps_draw_strikethrough_in_palette() {
        let sphere = sphere(340.0);
        let steps = plan(&["read wire", "write code"]);
        let done = [true, false];
        let without_strike = compose(
            (PANEL_WIDTH, PANEL_HEIGHT * 2),
            &Content {
                sphere: &sphere,
                sphere_lift: 0,
                text: "working",
                visible_chars: 7,
                level: 0.0,
                plan: Some(Plan {
                    title: "PLAN 1/2",
                    steps: &steps,
                    done: &[false, false],
                    active_index: None,
                }),
                ink: &[],
            },
        );
        let with_strike = compose(
            (PANEL_WIDTH, PANEL_HEIGHT * 2),
            &Content {
                sphere: &sphere,
                sphere_lift: 0,
                text: "working",
                visible_chars: 7,
                level: 0.0,
                plan: Some(Plan {
                    title: "PLAN 1/2",
                    steps: &steps,
                    done: &done,
                    active_index: Some(1),
                }),
                ink: &[],
            },
        );
        assert_ne!(without_strike.frame.pixels, with_strike.frame.pixels);
        assert!(palette_only(&with_strike.frame));
    }

    #[test]
    fn draw_ink_with_and_palette_only_with_use_the_given_palette() {
        let palette = Look::Orchid.palette();
        let mut frame = blank_frame(32);
        draw_ink_with(&mut frame, &[(4.0, 4.0), (20.0, 4.0)], palette);
        assert_eq!(
            ink_pixel(&frame, 10, 4),
            vec![palette[4][0], palette[4][1], palette[4][2], 255],
            "ink takes the brightest level of the given palette"
        );
        assert!(palette_only_with(&frame, palette));
        assert!(
            !palette_only(&frame),
            "another look's ink must not pass the default palette check"
        );

        let blank = blank_frame(8);
        assert!(palette_only(&blank));
        assert!(palette_only_with(&blank, Look::Cobalt.palette()));
    }

    #[test]
    fn compose_with_look_matches_compose_for_the_default_look() {
        let s = sphere(340.0);
        let steps = plan(&["read wire", "write code"]);
        let content = Content {
            sphere: &s,
            sphere_lift: 0,
            text: "working on it",
            visible_chars: 13,
            level: 0.3,
            plan: Some(Plan {
                title: "PLAN 1/2",
                steps: &steps,
                done: &[true, false],
                active_index: Some(1),
            }),
            ink: &[(4.0, 4.0), (40.0, 10.0)],
        };
        let extra = Extra {
            approval_buttons: true,
            ..Extra::default()
        };
        let base = compose_with(panel_size(s.width), &content, extra);
        let same = compose_with_look(panel_size(s.width), &content, extra, Look::Vikram);
        assert_eq!(same.frame.pixels, base.frame.pixels);
        assert_eq!(same.placement, base.placement);
        assert_eq!(same.hits, base.hits);
    }

    #[test]
    fn every_look_recolours_a_composed_panel_without_moving_geometry() {
        let unit = 340.0;
        let steps = plan(&["read wire", "write code"]);
        let done = [true, false];
        let ink = [(4.0, 4.0), (40.0, 10.0)];
        let panel = (PANEL_WIDTH, PANEL_HEIGHT * 2);
        let extra = Extra {
            approval_buttons: true,
            ..Extra::default()
        };
        let base_sphere = sphere(unit);
        let base = compose_with(
            panel,
            &Content {
                sphere: &base_sphere,
                sphere_lift: 0,
                text: "working on it",
                visible_chars: 13,
                level: 0.3,
                plan: Some(Plan {
                    title: "PLAN 1/2",
                    steps: &steps,
                    done: &done,
                    active_index: Some(1),
                }),
                ink: &ink,
            },
            extra,
        );

        let mut frames = Vec::new();
        for look in Look::ALL {
            let palette = look.palette();
            let name = look.as_str();
            let s = sphere_with_look(look, unit);
            let drawn = compose_with_look(
                panel,
                &Content {
                    sphere: &s,
                    sphere_lift: 0,
                    text: "working on it",
                    visible_chars: 13,
                    level: 0.3,
                    plan: Some(Plan {
                        title: "PLAN 1/2",
                        steps: &steps,
                        done: &done,
                        active_index: Some(1),
                    }),
                    ink: &ink,
                },
                extra,
                look,
            );
            assert_eq!(
                drawn.placement, base.placement,
                "{name}: layout must not move"
            );
            assert_eq!(drawn.hits, base.hits, "{name}: hit rects must not move");
            assert_eq!(drawn.frame.width, base.frame.width, "{name}: width");
            assert_eq!(drawn.frame.height, base.frame.height, "{name}: height");
            for (base_pixel, pixel) in base
                .frame
                .pixels
                .chunks(4)
                .zip(drawn.frame.pixels.chunks(4))
            {
                assert_eq!(pixel[3], base_pixel[3], "{name}: alpha must not move");
                if base_pixel[3] == 0 {
                    assert_eq!(pixel, [0, 0, 0, 0], "{name}: unlit stays transparent");
                    continue;
                }
                let level = PALETTE
                    .iter()
                    .position(|entry| entry[..] == base_pixel[..3])
                    .expect("baseline composed pixels stay in the default palette");
                assert_eq!(
                    pixel,
                    [palette[level][0], palette[level][1], palette[level][2], 255],
                    "{name}: bubble, card, ink and sphere must all map level {level} to the look"
                );
            }
            frames.push(drawn.frame.pixels);
        }

        for (index, left) in frames.iter().enumerate() {
            for right in frames.iter().skip(index + 1) {
                assert_ne!(
                    left, right,
                    "every look must draw a distinct composed panel"
                );
            }
        }
        for (look, frame) in Look::ALL.into_iter().zip(&frames) {
            if look == Look::Vikram {
                assert_eq!(frame, &base.frame.pixels, "vikram keeps the default frame");
            } else {
                assert_ne!(
                    frame,
                    &base.frame.pixels,
                    "{} must visibly recolour the composed panel",
                    look.as_str()
                );
            }
        }
    }
}
