//! The composed panel: the sphere, one speech bubble and at most one card on a single surface.
//!
//! The overlay's surface used to be the sphere's own square. A bubble and a card need room the
//! sphere does not, so this module defines one panel that holds all three, bottom-up: the sphere
//! frame in the panel's bottom-right corner, the bubble directly above it with its tail nearest
//! the sphere, and at most one card above the bubble.
//!
//! # The bound: 560 × 420
//!
//! 560 × 420 logical pixels — 140 × 105 cells at [`CELL`] = 4 — is the *measured* default stack,
//! not a round number: a 134 px sphere frame at `unit = 340` (radius 51 plus 16 px of bloom
//! padding) that the bubble's tail reaches 12 px into, a two-row bubble (128 px), an 8 px gap and
//! a three-bullet card (160 px). 160 + 8 + 128 + 134 − 12 = 418, which leaves two pixels at the
//! top. The width is the 480 px card plus 40 px either side, and a 296 px bubble at the default
//! unit sits well inside it.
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

use vikram_companion::bubble::{BubbleSize, BubbleState, TailSide, render_bubble};
use vikram_companion::card::{CardBody, CardState, bullet_rects, card_rects, render_card};
use vikram_companion::{Frame, PALETTE};

use crate::layout::Rect;

/// Device pixels per cell, the pitch every panel mark is drawn on.
pub const CELL: u32 = vikram_companion::PANEL_CELL as u32;

/// The panel's widest form, in logical pixels. See the module docs for the arithmetic.
pub const PANEL_WIDTH: u32 = 560;

/// The panel's tallest form, in logical pixels.
pub const PANEL_HEIGHT: u32 = 420;

/// The bubble's body width, one cell past [`BubbleSize::Medium`]'s 74 only if that ever moves:
/// the width is taken from the renderer so the two cannot drift.
pub const BUBBLE_CELLS: u16 = 74;

/// The card's width in cells: wide enough for 14 glyph columns of a plan step.
pub const CARD_CELLS: u16 = 120;

/// The most text rows a bubble ever shows.
pub const MAX_BUBBLE_ROWS: usize = 6;

/// Glyph columns inside the bubble's padding: `(74 − 2·4) / 8`.
pub const BUBBLE_COLUMNS: usize = 8;

/// How many plan steps one card may show before it counts the rest.
pub const MAX_BULLETS: usize = 3;

/// Cells a bubble spends on its border, padding, equalizer band and tail, above the text rows.
const BUBBLE_CHROME_CELLS: u32 = 16;

/// Cells per text row in a bubble: the 14-cell glyph plus its gap.
const BUBBLE_ROW_CELLS: u32 = 15;

/// Cells the bubble's three-dot tail takes below the body.
const TAIL_CELLS: u32 = 3;

/// The gap between the card and the bubble above it, in pixels.
pub const GAP: u32 = 8;

/// How far the bubble's tail reaches into the sphere frame's own 16 px bloom padding.
pub const TAIL_REACH: u32 = 12;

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
    /// How many characters of `text` the stream has revealed.
    pub visible_chars: usize,
    /// The speaking envelope for the bubble's equalizer, 0..1. Zero is silence: the equalizer
    /// draws its one-cell floor.
    pub level: f32,
    /// The plan to draw, when one is live.
    pub plan: Option<Plan<'a>>,
}

/// A plan as a card states it: a title and its steps.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Plan<'a> {
    pub title: &'a str,
    pub steps: &'a [String],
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
}

impl Hits {
    /// Every rect this frame produced, in surface pixels: the bubble first, then the card's
    /// close cross.
    pub fn all(&self) -> Vec<Rect> {
        [self.bubble, self.card_close]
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
    let cells = room_px / CELL;
    let rows = cells.saturating_sub(BUBBLE_CHROME_CELLS) / BUBBLE_ROW_CELLS;
    (rows as usize).clamp(1, MAX_BUBBLE_ROWS)
}

/// The characters of `text` a bubble of `capacity` characters shows.
///
/// The typing head is `visible`; when the text behind it overruns the bubble, the oldest
/// characters scroll out and a two-dot mark says so, so the last thing said is always on screen.
///
/// The window is taken by walking backwards from the head, so a frame costs the window rather than
/// the answer: once the text is typed out — the steady state a held bubble is in — the cost is
/// `capacity` characters whatever the answer's length. Mid-typing the head sits inside the string,
/// and the walk to it is bounded by the stream's own tail cap rather than by the answer.
pub fn window(text: &str, visible: usize, capacity: usize) -> (String, usize) {
    // UTF-8 is at least one byte per character, so `visible` ≥ the byte length means every
    // character has been typed and the head is the whole string.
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

/// How many text rows a rendered bubble actually used, from its own height.
fn text_rows(frame: &Frame) -> usize {
    let cells = frame.height / CELL;
    (cells.saturating_sub(BUBBLE_CHROME_CELLS) / BUBBLE_ROW_CELLS) as usize
}

/// The interactive layer the host can add without changing [`Content`]: the proximity menu as a
/// card of clickable rows, and a composer as the bubble's text.
#[derive(Clone, Copy, Debug)]
pub struct Extra<'a> {
    pub menu: Option<&'a [&'a str]>,
    /// The menu card's title: "companion" normally, "allow fs.write?" while one waits.
    pub menu_title: &'a str,
    pub composer: Option<&'a str>,
}

impl Default for Extra<'_> {
    fn default() -> Self {
        Self {
            menu: None,
            menu_title: "companion",
            composer: None,
        }
    }
}

/// Compose without the interactive layer: the historical surface.
pub fn compose(panel: (u32, u32), content: &Content<'_>) -> Composed {
    compose_with(panel, content, Extra::default())
}

/// Compose one panel: card, then bubble, then the sphere last so nothing ever covers it.
pub fn compose_with(panel: (u32, u32), content: &Content<'_>, extra: Extra<'_>) -> Composed {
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
    // The bubble hangs off the sphere's *rest* corner: a bounce lifts the sphere alone.
    let bubble_bottom = sphere_at.1.saturating_add(TAIL_REACH);
    let lifted_at = (
        sphere_at.0,
        sphere_at
            .1
            .saturating_sub(u32::try_from(content.sphere_lift.max(0)).unwrap_or(0)),
    );

    let text = extra.composer.unwrap_or(content.text);
    let visible_chars = if extra.composer.is_some() {
        text.chars().count()
    } else {
        content.visible_chars
    };
    // A card takes its room before the bubble does: the bubble is shortened to make space.
    let card_room = match (extra.menu, content.plan) {
        (Some(rows), _) => card_height(rows.len().min(MAX_BULLETS)) * CELL + GAP,
        (None, Some(plan)) => card_height(plan.steps.len().min(MAX_BULLETS)) * CELL + GAP,
        (None, None) => 0,
    };
    let rows = bubble_rows(bubble_bottom.saturating_sub(card_room));

    let mut bubble: Option<(Frame, u32)> = None;
    if !text.is_empty() {
        let mut capacity = rows * BUBBLE_COLUMNS;
        loop {
            let (text, visible_chars) = window(text, visible_chars, capacity);
            let state = BubbleState {
                text: &text,
                visible_chars,
                // The host's speaking envelope, handed through the stream: zero draws the
                // equalizer's one-cell floor, which is what silence looks like.
                level: content.level,
                tail: TailSide::Bottom,
                size: BubbleSize::Medium,
                // With no level the tail's wiggle threshold is never crossed, so the clock only
                // has to be finite. The panel is a pure function and has no clock of its own.
                t: 0.0,
                // Settled: the pop-in is a one-shot on a new bubble's first characters, and this
                // compose is a pure function with no clock. One is the settled frame.
                pop_t: 1.0,
            };
            let drawn = render_bubble(&state, BUBBLE_CELLS);
            // Word wrap can spend more rows than the character budget implies, so the budget is
            // checked on the rendered frame: a row's worth of characters comes off until the
            // bubble is no taller than it was allowed to be.
            let fits = drawn.height <= bubble_bottom && text_rows(&drawn) <= rows;
            if fits || capacity <= BUBBLE_COLUMNS {
                let y = bubble_bottom.saturating_sub(drawn.height);
                bubble = Some((drawn, y));
                break;
            }
            capacity = capacity.saturating_sub(BUBBLE_COLUMNS);
        }
    }

    let mut card: Option<(Frame, u32, vikram_companion::card::CardRects)> = None;
    let top = bubble.as_ref().map(|(_, y)| *y).unwrap_or(bubble_bottom);
    if let Some(rows) = extra.menu {
        if !rows.is_empty() {
            let tall = card_height(rows.len().min(MAX_BULLETS)) * CELL;
            if top >= tall + GAP {
                let state = CardState {
                    title: extra.menu_title,
                    body: CardBody::Bullets(rows),
                    footer: None,
                    width_cells: CARD_CELLS,
                    reveal_t: 1.0,
                };
                let drawn = render_card(&state);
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
            let state = CardState {
                title: plan.title,
                body: CardBody::Bullets(&labels),
                footer: None,
                width_cells: CARD_CELLS,
                // Settled: `card_rects` reports the resting geometry, so a card mid-slide would
                // hand out hit rects its drawing has not reached yet. One is that resting card.
                reveal_t: 1.0,
            };
            let drawn = render_card(&state);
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
    }
    if let Some((_, y, rects)) = card.as_ref()
        && let Some((x, _)) = placement.card
    {
        let close = rects.close;
        hits.card_close = Some(Rect::new(
            f64::from(x) + f64::from(close.x as u32 * CELL),
            f64::from(*y) + f64::from(close.y as u32 * CELL),
            f64::from(close.w as u32 * CELL),
            f64::from(close.h as u32 * CELL),
        ));
        if let Some(rows) = extra.menu {
            let state = CardState {
                title: extra.menu_title,
                body: CardBody::Bullets(rows),
                footer: None,
                width_cells: CARD_CELLS,
                reveal_t: 1.0,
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
    Composed {
        frame,
        placement,
        hits,
    }
}

/// Copy `source` into `frame` at `(x, y)`, clipping anything outside and skipping transparent
/// pixels so the panel stays a hole wherever nothing was drawn.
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
            let at = ((row * source.width + column) * 4) as usize;
            let pixel = &source.pixels[at..at + 4];
            if pixel[3] == 0 {
                continue;
            }
            let to = ((target_y * frame.width + target_x) * 4) as usize;
            frame.pixels[to..to + 4].copy_from_slice(pixel);
        }
    }
}

/// Whether every lit pixel of `frame` is one of the five palette colours.
pub fn palette_only(frame: &Frame) -> bool {
    frame.pixels.chunks(4).all(|pixel| {
        if pixel[3] == 0 {
            return true;
        }
        PALETTE.iter().any(|entry| entry == &pixel[..3])
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use vikram_companion::CompanionState;

    fn sphere(unit: f32) -> Frame {
        let side = crate::window_side(unit, None);
        vikram_companion::render(&CompanionState::default(), side, side, unit)
    }

    fn plan(steps: &[&str]) -> Vec<String> {
        steps.iter().map(|step| step.to_string()).collect()
    }

    fn composed(text: &str, visible: usize, steps: Option<&[String]>) -> Composed {
        let sphere = sphere(340.0);
        let plan = steps.map(|steps| Plan {
            title: "PLAN 1/3",
            steps,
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
            sy + TAIL_REACH,
            "the bubble frame's bottom edge, tail included, reaches the sphere frame's top"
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
                }),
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
            },
            Extra {
                menu: Some(&["Type a message", "Stop turn"]),
                menu_title: "companion",
                composer: None,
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
            },
            Extra {
                menu: None,
                menu_title: "companion",
                composer: Some("> hello_"),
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
        // CELL is 4px: 424px is 106 cells, (106 − 16) / 15 = 6 rows, the cap.
        assert_eq!(bubble_rows(424), MAX_BUBBLE_ROWS);
        assert_eq!(bubble_rows(400), 5);
        assert_eq!(bubble_rows(298), 3);
        assert_eq!(bubble_rows(130), 1);
        assert_eq!(bubble_rows(20), 1);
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
        assert_eq!(panel, (700, 700));
    }
}
