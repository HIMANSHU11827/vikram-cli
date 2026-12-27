//! Pure-Rust vector glass surfaces for Companion v2:
//! Notch Capsule, Speech Bubble, Research Card, Ask Bar, Agent Home Corner, and Teal Ink.

use crate::orb::{MiniPose, draw_body, draw_mini};
use crate::text::{draw_text, measure_lines, wrap_lines};
use crate::theme::{
    BodyForm, ClickPulse, ControlState, Emote, HitAction, HitRect, Interaction, LiveViewport, Look,
    MenuCmd, Mood, PlacementMode, Rect, glass, mix_rgba,
};
use tiny_skia::{
    Color, FillRule, LineCap, LineJoin, Paint, PathBuilder, Pixmap, Stroke, Transform,
};

/// A background agent row shown in the top-right Agent Home corner.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentRow {
    pub id: String,
    pub name: String,
    pub status: String,
    pub pose: MiniPose,
    pub waiting_approval_id: Option<String>,
    pub made_files: Vec<String>,
}

/// An ink shape drawn by the companion or user pen.
#[derive(Clone, Debug, PartialEq)]
pub enum InkShape {
    Ring { cx: f32, cy: f32, r: f32 },
    Box { x: f32, y: f32, w: f32, h: f32 },
    Arrow { from: [f32; 2], to: [f32; 2] },
    Polyline(Vec<[f32; 2]>),
    Label { x: f32, y: f32, text: String },
}

/// Draws a frosted dark glass rounded rectangle with a subtle 1px border.
pub fn fill_glass_rect(pixmap: &mut Pixmap, rect: Rect, radius: f32, bg: [u8; 4], border: [u8; 4]) {
    let Some(path) = rounded_rect_path(rect, radius) else {
        return;
    };
    let mut paint = Paint::default();
    paint.set_color(Color::from_rgba8(bg[0], bg[1], bg[2], bg[3]));
    pixmap.fill_path(
        &path,
        &paint,
        FillRule::Winding,
        Transform::identity(),
        None,
    );

    paint.set_color(Color::from_rgba8(
        border[0], border[1], border[2], border[3],
    ));
    let mut stroke = Stroke::default();
    stroke.width = 1.25;
    pixmap.stroke_path(&path, &paint, &stroke, Transform::identity(), None);
}

fn rounded_rect_path(r: Rect, rad: f32) -> Option<tiny_skia::Path> {
    let rad = rad.min(r.w * 0.5).min(r.h * 0.5).max(0.0);
    let mut pb = PathBuilder::new();
    let (x, y, w, h) = (r.x, r.y, r.w, r.h);
    pb.move_to(x + rad, y);
    pb.line_to(x + w - rad, y);
    pb.quad_to(x + w, y, x + w, y + rad);
    pb.line_to(x + w, y + h - rad);
    pb.quad_to(x + w, y + h, x + w - rad, y + h);
    pb.line_to(x + rad, y + h);
    pb.quad_to(x, y + h, x, y + h - rad);
    pb.line_to(x, y + rad);
    pb.quad_to(x, y, x + rad, y);
    pb.close();
    pb.finish()
}

fn accent_rgba(look: Look) -> [u8; 4] {
    let pal = look.palette();
    [pal[3][0], pal[3][1], pal[3][2], 255]
}

fn button_colors(
    bg: [u8; 4],
    border: [u8; 4],
    state: ControlState,
    accent: [u8; 4],
) -> ([u8; 4], [u8; 4]) {
    match state {
        ControlState::Normal => (bg, border),
        ControlState::Hovered => (mix_rgba(bg, accent, 0.20), mix_rgba(border, accent, 0.80)),
        ControlState::Pressed => (mix_rgba(bg, accent, 0.38), accent),
        ControlState::Activated => (mix_rgba(bg, accent, 0.30), accent),
    }
}

fn semantic_button_colors(
    bg: [u8; 4],
    state: ControlState,
    hover_accent: [u8; 4],
) -> ([u8; 4], [u8; 4]) {
    match state {
        ControlState::Normal => (bg, glass::BORDER),
        ControlState::Hovered => (
            mix_rgba(bg, hover_accent, 0.24),
            mix_rgba(glass::BORDER, hover_accent, 0.90),
        ),
        ControlState::Pressed => (mix_rgba(bg, hover_accent, 0.42), hover_accent),
        ControlState::Activated => (mix_rgba(bg, hover_accent, 0.34), hover_accent),
    }
}

fn draw_focus_ring(pixmap: &mut Pixmap, cx: f32, cy: f32, radius: f32, color: [u8; 4], width: f32) {
    let Some(path) = PathBuilder::from_circle(cx, cy, radius) else {
        return;
    };
    let mut paint = Paint::default();
    paint.set_color(Color::from_rgba8(color[0], color[1], color[2], color[3]));
    let stroke = Stroke {
        width,
        ..Stroke::default()
    };
    pixmap.stroke_path(&path, &paint, &stroke, Transform::identity(), None);
}

/// Draws hover/pressed/activation feedback around the orb.
pub fn draw_orb_feedback(
    pixmap: &mut Pixmap,
    cx: f32,
    cy: f32,
    radius: f32,
    look: Look,
    state: ControlState,
) {
    let mut accent = accent_rgba(look);
    let (alpha, width) = match state {
        ControlState::Normal => return,
        ControlState::Hovered => (130, 2.0),
        ControlState::Pressed => (235, 3.0),
        ControlState::Activated => (195, 2.5),
    };
    accent[3] = alpha;
    draw_focus_ring(pixmap, cx, cy, radius + 4.0, accent, width);
}

/// Draws a brief click confirmation ring at `(x, y)`.
pub fn draw_click_pulse(pixmap: &mut Pixmap, pulse: ClickPulse, look: Look) {
    let p = pulse.progress.clamp(0.0, 1.0);
    let accent = accent_rgba(look);
    let alpha = (((1.0 - p) * (1.0 - p)) * 220.0).round() as u8;
    if alpha == 0 {
        return;
    }
    let color = [accent[0], accent[1], accent[2], alpha];
    let radius = 7.0 + 15.0 * p;
    draw_focus_ring(
        pixmap,
        pulse.x,
        pulse.y,
        radius,
        color,
        (2.4 - 1.4 * p).max(0.8),
    );
}

fn draw_row_highlight(pixmap: &mut Pixmap, rect: Rect, state: ControlState, look: Look) {
    if !state.is_active() {
        return;
    }
    let accent = accent_rgba(look);
    let (alpha, border_alpha) = match state {
        ControlState::Hovered => (44, 120),
        ControlState::Pressed => (92, 225),
        ControlState::Activated => (74, 185),
        ControlState::Normal => return,
    };
    let fill = [accent[0], accent[1], accent[2], alpha];
    let border = [accent[0], accent[1], accent[2], border_alpha];
    fill_glass_rect(pixmap, rect, 7.0, fill, border);
    let bar = Rect::new(rect.x + 2.5, rect.y + 4.0, 3.0, (rect.h - 8.0).max(4.0));
    fill_glass_rect(
        pixmap,
        bar,
        1.5,
        [accent[0], accent[1], accent[2], 235],
        [accent[0], accent[1], accent[2], 235],
    );
}

/// Renders the top-center **Notch Capsule** (`notch.js` equivalent in pure Rust).
#[allow(clippy::too_many_arguments)]
pub fn draw_notch_capsule(
    pixmap: &mut Pixmap,
    screen_w: f32,
    screen_h: f32,
    notch_pos: Option<[f32; 2]>,
    look: Look,
    mood: Mood,
    emote: Emote,
    t: f32,
    voice: f32,
    text: &str,
    status_tag: Option<&str>,
    approval: Option<(&str, &str)>,
    interaction: &Interaction,
    hits: &mut Vec<HitRect>,
) -> Rect {
    let body_text = if let Some((_, prompt)) = approval {
        prompt
    } else if !text.trim().is_empty() {
        text.trim()
    } else {
        status_tag.unwrap_or("")
    };
    let lines = if body_text.is_empty() {
        Vec::new()
    } else {
        wrap_lines(body_text, 13.5, 400.0)
    };
    let visible_lines: Vec<String> = lines.into_iter().take(6).collect();
    let (tw, th) = if visible_lines.is_empty() {
        (0.0, 0.0)
    } else {
        measure_lines(&visible_lines, 13.5)
    };

    let pill_w = if visible_lines.is_empty() {
        172.0
    } else {
        (tw + 84.0).clamp(240.0, 500.0)
    };
    let extra_h = if approval.is_some() { 34.0 } else { 0.0 };
    let pill_h = if visible_lines.is_empty() {
        42.0
    } else {
        (th + 24.0 + extra_h).max(48.0)
    };
    let (notch_x, notch_y) = match notch_pos {
        Some([px, py]) => (
            px.clamp(8.0, (screen_w - pill_w - 8.0).max(8.0)),
            py.clamp(8.0, (screen_h - pill_h - 8.0).max(8.0)),
        ),
        None => ((screen_w - pill_w) * 0.5, 10.0),
    };
    let rect = Rect::new(notch_x, notch_y, pill_w, pill_h);
    let accent = accent_rgba(look);
    let notch_state = interaction.state(&HitAction::Notch);
    let (notch_bg, notch_border) = match notch_state {
        ControlState::Normal => (glass::BG, glass::BORDER),
        ControlState::Hovered => (glass::HOVER_BG, mix_rgba(glass::BORDER, accent, 0.55)),
        ControlState::Pressed | ControlState::Activated => (glass::PRESSED_BG, accent),
    };
    fill_glass_rect(pixmap, rect, 20.0, notch_bg, notch_border);
    hits.push(HitRect {
        rect,
        action: HitAction::Notch,
    });

    // Mini orb on left of capsule
    draw_body(
        pixmap,
        rect.x + 22.0,
        rect.y + 21.0,
        13.0,
        BodyForm::Sphere,
        look,
        mood,
        emote,
        t,
        voice,
        0.0,
        0.0,
    );

    if visible_lines.is_empty() {
        let label = match mood {
            Mood::Thinking => "thinking...",
            Mood::Listening => "listening...",
            Mood::Speaking => "speaking",
            _ => "vikram",
        };
        draw_text(
            pixmap,
            label,
            rect.x + 44.0,
            rect.y + 12.0,
            13.0,
            glass::MUTED,
        );
        draw_eq_bars(
            pixmap,
            rect.x + rect.w - 62.0,
            rect.y + 26.0,
            look,
            voice,
            t,
        );
    } else {
        for (i, line) in visible_lines.iter().enumerate() {
            draw_text(
                pixmap,
                line,
                rect.x + 46.0,
                rect.y + 11.0 + i as f32 * 18.0,
                13.5,
                glass::TEXT,
            );
        }
        if let Some((req_id, _)) = approval {
            draw_approval_buttons(
                pixmap,
                rect.x + 46.0,
                rect.y + rect.h - 30.0,
                req_id,
                look,
                interaction,
                hits,
            );
        }
    }

    draw_close_button(
        pixmap,
        rect.x + rect.w - 30.0,
        rect.y + 8.0,
        HitAction::DismissNotch,
        interaction,
        hits,
    );
    rect
}

/// Renders a speech bubble above `(anchor_x, anchor_y)` with equalizer & optional approval buttons.
#[allow(clippy::too_many_arguments)]
pub fn draw_speech_bubble(
    pixmap: &mut Pixmap,
    anchor_x: f32,
    anchor_y: f32,
    screen_w: f32,
    look: Look,
    voice: f32,
    t: f32,
    text: &str,
    approval: Option<(&str, &str)>,
    interaction: &Interaction,
    hits: &mut Vec<HitRect>,
) -> Option<Rect> {
    let content = approval.map(|(_, q)| q).unwrap_or(text).trim();
    if content.is_empty() {
        return None;
    }
    let lines: Vec<String> = wrap_lines(content, 13.5, 300.0)
        .into_iter()
        .take(8)
        .collect();
    let (tw, th) = measure_lines(&lines, 13.5);
    let bw = (tw + 44.0).clamp(150.0, 380.0);
    let bh = th + 26.0 + if approval.is_some() { 34.0 } else { 0.0 };
    let bx = (anchor_x - bw * 0.5).clamp(12.0, (screen_w - bw - 12.0).max(12.0));
    let by = (anchor_y - bh - 16.0).max(12.0);
    let rect = Rect::new(bx, by, bw, bh);

    fill_glass_rect(pixmap, rect, 14.0, glass::BG, glass::BORDER);
    // 3-dot speech tail pointing toward the orb
    let tx = anchor_x.clamp(rect.x + 16.0, rect.x + rect.w - 16.0);
    for (dy, r_dot) in [(4.0_f32, 3.5_f32), (10.0, 2.5), (15.0, 1.8)] {
        let mut p = Paint::default();
        p.set_color(Color::from_rgba8(
            glass::BG[0],
            glass::BG[1],
            glass::BG[2],
            glass::BG[3],
        ));
        if let Some(circle) = PathBuilder::from_circle(tx, rect.y + rect.h + dy, r_dot) {
            pixmap.fill_path(&circle, &p, FillRule::Winding, Transform::identity(), None);
        }
    }
    for (i, line) in lines.iter().enumerate() {
        draw_text(
            pixmap,
            line,
            rect.x + 14.0,
            rect.y + 11.0 + i as f32 * 18.0,
            13.5,
            glass::TEXT,
        );
    }
    if voice > 0.01 {
        draw_eq_bars(
            pixmap,
            rect.x + rect.w - 38.0,
            rect.y + 18.0,
            look,
            voice,
            t,
        );
    }
    if let Some((req_id, _)) = approval {
        draw_approval_buttons(
            pixmap,
            rect.x + 14.0,
            rect.y + rect.h - 30.0,
            req_id,
            look,
            interaction,
            hits,
        );
    }
    draw_close_button(
        pixmap,
        rect.x + rect.w - 26.0,
        rect.y + 4.0,
        HitAction::DismissBubble,
        interaction,
        hits,
    );
    Some(rect)
}

/// Renders the **Research / Answer Card** (for lists, plans, or long replies).
pub fn draw_research_card(
    pixmap: &mut Pixmap,
    x: f32,
    y: f32,
    title: &str,
    items: &[String],
    sources: &[String],
    look: Look,
    interaction: &Interaction,
    hits: &mut Vec<HitRect>,
) -> Rect {
    let mut wrapped: Vec<String> = Vec::new();
    for item in items.iter().take(10) {
        let lines = wrap_lines(&format!("• {item}"), 13.0, 360.0);
        wrapped.extend(lines);
    }
    for src in sources.iter().take(3) {
        wrapped.push(format!("Source: {src}"));
    }
    let (_, body_h) = measure_lines(&wrapped, 13.0);
    let cw = 400.0;
    let ch = (42.0 + body_h + 14.0).clamp(90.0, 460.0);
    let rect = Rect::new(x.max(12.0), y.max(12.0), cw, ch);

    fill_glass_rect(pixmap, rect, 14.0, glass::BG_ALT, glass::BORDER);
    let pal = look.palette();
    draw_text(
        pixmap,
        title,
        rect.x + 14.0,
        rect.y + 11.0,
        13.0,
        [pal[3][0], pal[3][1], pal[3][2], 255],
    );

    draw_close_button(
        pixmap,
        rect.x + rect.w - 32.0,
        rect.y + 6.0,
        HitAction::CloseCard,
        interaction,
        hits,
    );

    for (i, line) in wrapped.iter().take(18).enumerate() {
        let col = if line.starts_with("Source:") {
            glass::MUTED
        } else {
            glass::TEXT
        };
        draw_text(
            pixmap,
            line,
            rect.x + 14.0,
            rect.y + 38.0 + i as f32 * 17.5,
            13.0,
            col,
        );
    }
    rect
}

/// Renders the floating **Ask Bar** (`ask-bar.js`).
pub fn draw_ask_bar(
    pixmap: &mut Pixmap,
    x: f32,
    y: f32,
    draft: &str,
    cursor: usize,
    look: Look,
    interaction: &Interaction,
    hits: &mut Vec<HitRect>,
) -> Rect {
    let rect = Rect::new(x, y, 320.0, 40.0);
    let accent = accent_rgba(look);
    let state = interaction.state(&HitAction::AskBar);
    let (bg, border) = match state {
        ControlState::Normal => (glass::BG_ALT, glass::INK_TEAL),
        ControlState::Hovered => (mix_rgba(glass::BG_ALT, accent, 0.14), accent),
        ControlState::Pressed | ControlState::Activated => {
            (mix_rgba(glass::BG_ALT, accent, 0.26), accent)
        }
    };
    fill_glass_rect(pixmap, rect, 12.0, bg, border);
    hits.push(HitRect {
        rect,
        action: HitAction::AskBar,
    });
    let shown = if draft.is_empty() {
        "Ask Vikram...".to_owned()
    } else {
        let chars: Vec<char> = draft.chars().collect();
        let cursor = cursor.min(chars.len());
        let start = cursor.saturating_sub(28);
        let end = (start + 30).min(chars.len());
        let mut out = String::from("> ");
        for (i, ch) in chars.iter().enumerate().take(end).skip(start) {
            if i == cursor {
                out.push('_');
            }
            out.push(*ch);
        }
        if cursor >= end {
            out.push('_');
        }
        out
    };
    let col = if draft.is_empty() {
        glass::MUTED
    } else {
        glass::TEXT
    };
    draw_text(pixmap, &shown, rect.x + 12.0, rect.y + 11.0, 13.5, col);
    draw_close_button(
        pixmap,
        rect.x + rect.w - 28.0,
        rect.y + 9.0,
        HitAction::CloseAskBar,
        interaction,
        hits,
    );
    rect
}

/// Renders the **Game Mode / Sidebar** edge panel (`sidebar.js`).
#[allow(clippy::too_many_arguments)]
pub fn draw_sidebar_panel(
    pixmap: &mut Pixmap,
    screen_w: f32,
    screen_h: f32,
    look: Look,
    mood: Mood,
    emote: Emote,
    t: f32,
    voice: f32,
    speech_text: &str,
    status_tag: Option<&str>,
    approval: Option<(&str, &str)>,
    interaction: &Interaction,
    hits: &mut Vec<HitRect>,
) -> Rect {
    let w = 264.0;
    let body = if !speech_text.trim().is_empty() {
        speech_text.trim()
    } else {
        status_tag.unwrap_or("Sidebar active")
    };
    let lines = wrap_lines(body, w - 32.0, 12.5);
    let text_h = (lines.len().clamp(1, 8) as f32) * 17.5;
    let apv_h = if approval.is_some() { 40.0 } else { 0.0 };
    let h = (64.0 + text_h + apv_h + 18.0).clamp(112.0, 320.0);
    let x = (screen_w - w - 12.0).max(12.0);
    let y = ((screen_h - h) * 0.5).max(16.0);
    let rect = Rect::new(x, y, w, h);
    let accent = accent_rgba(look);
    let panel_state = interaction
        .state(&HitAction::Notch)
        .max(interaction.state(&HitAction::Orb));
    let (panel_bg, panel_border) = match panel_state {
        ControlState::Normal => (glass::BG, glass::BORDER),
        ControlState::Hovered => (glass::HOVER_BG, mix_rgba(glass::BORDER, accent, 0.55)),
        ControlState::Pressed | ControlState::Activated => (glass::PRESSED_BG, accent),
    };
    fill_glass_rect(pixmap, rect, 16.0, panel_bg, panel_border);
    hits.push(HitRect {
        rect,
        action: HitAction::Notch,
    });
    hits.push(HitRect {
        rect: Rect::new(x, y, w, 48.0),
        action: HitAction::Orb,
    });

    draw_body(
        pixmap,
        x + 28.0,
        y + 28.0,
        16.0,
        BodyForm::Sphere,
        look,
        mood,
        emote,
        t,
        voice,
        0.0,
        0.0,
    );
    let pal = look.palette();
    draw_text(
        pixmap,
        "VIKRAM SIDEBAR",
        x + 54.0,
        y + 20.0,
        11.0,
        [pal[4][0], pal[4][1], pal[4][2], 255],
    );
    for (i, line) in lines.iter().take(8).enumerate() {
        draw_text(
            pixmap,
            line,
            x + 16.0,
            y + 56.0 + i as f32 * 17.5,
            12.5,
            glass::TEXT,
        );
    }
    if let Some((req_id, _)) = approval {
        let by = rect.y + rect.h - 36.0;
        draw_approval_buttons(pixmap, rect.x + 16.0, by, req_id, look, interaction, hits);
    }
    draw_close_button(
        pixmap,
        rect.x + rect.w - 30.0,
        rect.y + 14.0,
        HitAction::DismissSidebar,
        interaction,
        hits,
    );
    rect
}

/// Renders the right-click context menu.
pub fn draw_context_menu(
    pixmap: &mut Pixmap,
    x: f32,
    y: f32,
    screen_w: f32,
    screen_h: f32,
    mode: PlacementMode,
    permission_label: &str,
    form: BodyForm,
    look: Look,
    interaction: &Interaction,
    hits: &mut Vec<HitRect>,
) -> Rect {
    let permission = if permission_label.trim().is_empty() {
        "Accept edit"
    } else {
        permission_label.trim()
    };
    let items = [
        ("Ask Vikram...".to_owned(), MenuCmd::Ask),
        (format!("Mode: {}", mode.as_str()), MenuCmd::CycleMode),
        (
            format!("Permission: {permission}"),
            MenuCmd::CyclePermission,
        ),
        (format!("Form: {}", form.as_str()), MenuCmd::CycleForm),
        (format!("Look: {}", look.as_str()), MenuCmd::CycleLook),
        ("Clear Ink / Card".to_owned(), MenuCmd::Clear),
        ("Quit Companion".to_owned(), MenuCmd::Quit),
    ];
    let w = 196.0;
    let row_h = 28.0;
    let h = items.len() as f32 * row_h + 12.0;
    let mx = x.clamp(12.0, (screen_w - w - 12.0).max(12.0));
    let my = y.clamp(12.0, (screen_h - h - 12.0).max(12.0));
    let rect = Rect::new(mx, my, w, h);
    fill_glass_rect(pixmap, rect, 12.0, glass::BG_ALT, glass::BORDER);

    for (i, (label, cmd)) in items.into_iter().enumerate() {
        let ry = my + 6.0 + i as f32 * row_h;
        let row_rect = Rect::new(mx + 6.0, ry, w - 12.0, row_h - 2.0);
        let action = HitAction::MenuItem(cmd);
        let state = interaction.state(&action);
        draw_row_highlight(pixmap, row_rect, state, look);
        let base_col = if cmd == MenuCmd::Quit {
            [248, 130, 136, 255]
        } else {
            glass::TEXT
        };
        let col = match state {
            ControlState::Normal => base_col,
            ControlState::Hovered => mix_rgba(base_col, [255, 255, 255, 255], 0.18),
            ControlState::Pressed | ControlState::Activated => [255, 255, 255, 255],
        };
        let (dx, dy) = match state {
            ControlState::Pressed => (1.0, 1.0),
            ControlState::Activated => (0.5, 0.5),
            _ => (0.0, 0.0),
        };
        draw_text(
            pixmap,
            &label,
            row_rect.x + 11.0 + dx,
            row_rect.y + 6.0 + dy,
            12.5,
            col,
        );
        hits.push(HitRect {
            rect: row_rect,
            action,
        });
    }
    rect
}

/// Renders the top-right **Agent Home Corner** (`agent-home.js`).
pub fn draw_agent_home(
    pixmap: &mut Pixmap,
    screen_w: f32,
    agents: &[AgentRow],
    look: Look,
    t: f32,
    interaction: &Interaction,
    hits: &mut Vec<HitRect>,
) {
    if agents.is_empty() {
        return;
    }
    let w = 250.0;
    let x = (screen_w - w - 16.0).max(12.0);
    let mut y = 16.0;
    for agent in agents.iter().take(4) {
        let extra_files = agent.made_files.len().min(3) as f32 * 22.0;
        let row_h = if agent.waiting_approval_id.is_some() {
            68.0 + extra_files
        } else {
            42.0 + extra_files
        };
        let rect = Rect::new(x, y, w, row_h);
        fill_glass_rect(pixmap, rect, 12.0, glass::BG, glass::BORDER);
        draw_mini(
            pixmap,
            rect.x + 20.0,
            rect.y + 21.0,
            22.0,
            look,
            agent.pose,
            t,
        );
        draw_text(
            pixmap,
            &agent.name,
            rect.x + 38.0,
            rect.y + 7.0,
            12.5,
            glass::TEXT,
        );
        draw_text(
            pixmap,
            &agent.status,
            rect.x + 38.0,
            rect.y + 22.0,
            11.0,
            glass::MUTED,
        );

        let stop_rect = Rect::new(rect.x + rect.w - 46.0, rect.y + 9.0, 38.0, 20.0);
        let stop_action = HitAction::StopAgent(agent.id.clone());
        let stop_state = interaction.state(&stop_action);
        let (stop_bg, stop_border) =
            semantic_button_colors(glass::DENY_BG, stop_state, [255, 150, 156, 255]);
        fill_glass_rect(pixmap, stop_rect, 6.0, stop_bg, stop_border);
        let stop_offset = if stop_state == ControlState::Pressed {
            1.0
        } else {
            0.0
        };
        draw_text(
            pixmap,
            "Stop",
            stop_rect.x + 5.0,
            stop_rect.y + 3.0 + stop_offset,
            11.0,
            glass::TEXT,
        );
        hits.push(HitRect {
            rect: stop_rect,
            action: stop_action,
        });

        if let Some(req_id) = agent.waiting_approval_id.as_deref() {
            draw_approval_buttons(
                pixmap,
                rect.x + 38.0,
                rect.y + 42.0,
                req_id,
                look,
                interaction,
                hits,
            );
        }
        let mut fy = rect.y
            + if agent.waiting_approval_id.is_some() {
                68.0
            } else {
                42.0
            };
        for file in agent.made_files.iter().take(3) {
            let label = std::path::Path::new(file)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or(file);
            let tile = Rect::new(rect.x + 38.0, fy, rect.w - 48.0, 18.0);
            let artifact_action = HitAction::OpenArtifact(file.clone());
            let tile_state = interaction.state(&artifact_action);
            let (tile_bg, tile_border) =
                button_colors(glass::BG_ALT, glass::BORDER, tile_state, accent_rgba(look));
            fill_glass_rect(pixmap, tile, 5.0, tile_bg, tile_border);
            let tile_offset = if tile_state == ControlState::Pressed {
                1.0
            } else {
                0.0
            };
            draw_text(
                pixmap,
                label,
                tile.x + 6.0 + tile_offset,
                tile.y + 2.0,
                11.0,
                glass::INK_TEAL,
            );
            hits.push(HitRect {
                rect: tile,
                action: artifact_action,
            });
            fy += 22.0;
        }
        y += row_h + 8.0;
    }
}

/// Draws the browser live viewport card: the downsampled RGB frame scaled up as sharp LED-like
/// blocks, with a title strip and a close button. Returns the card rect.
pub fn draw_live_viewport(
    pixmap: &mut Pixmap,
    x: f32,
    y: f32,
    viewport: &LiveViewport,
    look: Look,
    interaction: &Interaction,
    hits: &mut Vec<HitRect>,
) -> Rect {
    let cols = viewport.width.max(1);
    let rows = viewport.height.max(1);
    let frame_w = 352.0_f32;
    let cell_w = frame_w / cols as f32;
    let cell_h = (cell_w * 1.35).max(4.0);
    let frame_h = cell_h * rows as f32;
    let rect = Rect::new(
        x.max(12.0),
        y.max(12.0),
        frame_w + 20.0,
        34.0 + frame_h + 10.0,
    );
    fill_glass_rect(pixmap, rect, 14.0, glass::BG_ALT, glass::BORDER);
    let pal = look.palette();
    let title = if viewport.title.trim().is_empty() {
        "LIVE VIEW".to_owned()
    } else {
        format!("LIVE VIEW · {}", viewport.title.trim())
    };
    draw_text(
        pixmap,
        &title,
        rect.x + 12.0,
        rect.y + 9.0,
        12.5,
        [pal[3][0], pal[3][1], pal[3][2], 255],
    );
    draw_close_button(
        pixmap,
        rect.x + rect.w - 32.0,
        rect.y + 6.0,
        HitAction::CloseOverlayCard,
        interaction,
        hits,
    );
    let mut paint = Paint::default();
    paint.anti_alias = false;
    let base_x = rect.x + 10.0;
    let base_y = rect.y + 34.0;
    for gy in 0..rows {
        for gx in 0..cols {
            let idx = ((gy * cols + gx) * 3) as usize;
            let Some(chunk) = viewport.rgb.get(idx..idx + 3) else {
                continue;
            };
            paint.set_color(Color::from_rgba8(chunk[0], chunk[1], chunk[2], 255));
            if let Some(cell) = tiny_skia::Rect::from_xywh(
                base_x + gx as f32 * cell_w,
                base_y + gy as f32 * cell_h,
                cell_w + 0.5,
                cell_h + 0.5,
            ) {
                pixmap.fill_rect(cell, &paint, Transform::identity(), None);
            }
        }
    }
    rect
}

/// Draws the agent's live pointer marker (crosshair, halo ring, click dot) at screen `(cx, cy)`.
pub fn draw_agent_cursor(pixmap: &mut Pixmap, cx: f32, cy: f32) {
    let mut halo = Paint::default();
    halo.set_color(Color::from_rgba8(
        glass::INK_HALO[0],
        glass::INK_HALO[1],
        glass::INK_HALO[2],
        210,
    ));
    let mut ink = Paint::default();
    ink.set_color(Color::from_rgba8(
        glass::INK_TEAL[0],
        glass::INK_TEAL[1],
        glass::INK_TEAL[2],
        255,
    ));
    if let Some(path) = tiny_skia::PathBuilder::from_circle(cx, cy, 20.0) {
        let halo_stroke = Stroke {
            width: 6.0,
            ..Stroke::default()
        };
        pixmap.stroke_path(&path, &halo, &halo_stroke, Transform::identity(), None);
        let ink_stroke = Stroke {
            width: 2.5,
            ..Stroke::default()
        };
        pixmap.stroke_path(&path, &ink, &ink_stroke, Transform::identity(), None);
    }
    let mut cross = tiny_skia::PathBuilder::new();
    cross.move_to(cx - 28.0, cy);
    cross.line_to(cx - 10.0, cy);
    cross.move_to(cx + 10.0, cy);
    cross.line_to(cx + 28.0, cy);
    cross.move_to(cx, cy - 28.0);
    cross.line_to(cx, cy - 10.0);
    cross.move_to(cx, cy + 10.0);
    cross.line_to(cx, cy + 28.0);
    if let Some(path) = cross.finish() {
        let stroke = Stroke {
            width: 2.5,
            ..Stroke::default()
        };
        pixmap.stroke_path(&path, &ink, &stroke, Transform::identity(), None);
    }
    if let Some(dot) = tiny_skia::PathBuilder::from_circle(cx, cy, 3.5) {
        pixmap.fill_path(&dot, &ink, FillRule::Winding, Transform::identity(), None);
    }
}

/// Renders glowing teal screen ink (`ink.js` + `pen.js`) with progressive `progress` (0.0..=1.0).
pub fn draw_ink_shapes(pixmap: &mut Pixmap, shapes: &[InkShape], progress: f32) {
    if shapes.len() >= 2 && !shapes.iter().all(|s| matches!(s, InkShape::Polyline(_))) {
        let mut min_x = f32::INFINITY;
        let mut min_y = f32::INFINITY;
        let mut max_x = f32::NEG_INFINITY;
        let mut max_y = f32::NEG_INFINITY;
        for s in shapes {
            match s {
                InkShape::Ring { cx, cy, r } => {
                    min_x = min_x.min(cx - r);
                    min_y = min_y.min(cy - r);
                    max_x = max_x.max(cx + r);
                    max_y = max_y.max(cy + r);
                }
                InkShape::Box { x, y, w, h } => {
                    min_x = min_x.min(*x);
                    min_y = min_y.min(*y);
                    max_x = max_x.max(x + w);
                    max_y = max_y.max(y + h);
                }
                InkShape::Arrow { from, to } => {
                    min_x = min_x.min(from[0].min(to[0]));
                    min_y = min_y.min(from[1].min(to[1]));
                    max_x = max_x.max(from[0].max(to[0]));
                    max_y = max_y.max(from[1].max(to[1]));
                }
                InkShape::Polyline(pts) => {
                    for &[px, py] in pts {
                        min_x = min_x.min(px);
                        min_y = min_y.min(py);
                        max_x = max_x.max(px);
                        max_y = max_y.max(py);
                    }
                }
                InkShape::Label { x, y, .. } => {
                    min_x = min_x.min(*x);
                    min_y = min_y.min(*y);
                    max_x = max_x.max(x + 160.0);
                    max_y = max_y.max(y + 32.0);
                }
            }
        }
        if min_x.is_finite() && max_x > min_x && max_y > min_y {
            let pad = 24.0;
            let bg_rect = Rect::new(
                (min_x - pad).max(8.0),
                (min_y - pad).max(8.0),
                (max_x - min_x + pad * 2.0).max(120.0),
                (max_y - min_y + pad * 2.0).max(120.0),
            );
            fill_glass_rect(pixmap, bg_rect, 16.0, glass::BG, glass::BORDER);
        }
    }

    let p = progress.clamp(0.0, 1.0);
    let mut halo_paint = Paint::default();
    halo_paint.set_color(Color::from_rgba8(
        glass::INK_HALO[0],
        glass::INK_HALO[1],
        glass::INK_HALO[2],
        glass::INK_HALO[3],
    ));
    let mut ink_paint = Paint::default();
    ink_paint.set_color(Color::from_rgba8(
        glass::INK_TEAL[0],
        glass::INK_TEAL[1],
        glass::INK_TEAL[2],
        glass::INK_TEAL[3],
    ));

    let halo_stroke = Stroke {
        width: 6.5,
        line_cap: LineCap::Round,
        line_join: LineJoin::Round,
        ..Stroke::default()
    };
    let ink_stroke = Stroke {
        width: 3.0,
        line_cap: LineCap::Round,
        line_join: LineJoin::Round,
        ..Stroke::default()
    };

    let mut placed_labels: Vec<Rect> = Vec::new();
    for shape in shapes {
        if let InkShape::Label { x, y, text } = shape {
            let lines = wrap_lines(text, 12.5, 220.0);
            let (tw, th) = measure_lines(&lines, 12.5);
            let mut rect = Rect::new(*x, *y, (tw + 18.0).max(48.0), th + 10.0);
            for _ in 0..6 {
                let overlaps = placed_labels.iter().any(|prev| {
                    rect.x < prev.x + prev.w
                        && rect.x + rect.w > prev.x
                        && rect.y < prev.y + prev.h
                        && rect.y + rect.h > prev.y
                });
                if !overlaps {
                    break;
                }
                rect.y += rect.h + 4.0;
            }
            placed_labels.push(rect);
            fill_glass_rect(pixmap, rect, 8.0, glass::BG_ALT, glass::INK_TEAL);
            for (i, line) in lines.iter().take(3).enumerate() {
                draw_text(
                    pixmap,
                    line,
                    rect.x + 9.0,
                    rect.y + 5.0 + i as f32 * 16.0,
                    12.5,
                    glass::TEXT,
                );
            }
            continue;
        }
        let path = match shape {
            InkShape::Ring { cx, cy, r } => {
                let mut pb = PathBuilder::new();
                let steps = ((32.0 * p).ceil() as usize).max(2);
                for i in 0..=steps {
                    let a = (i as f32 / 32.0) * std::f32::consts::TAU;
                    let px = cx + a.cos() * r;
                    let py = cy + a.sin() * r;
                    if i == 0 {
                        pb.move_to(px, py);
                    } else {
                        pb.line_to(px, py);
                    }
                }
                pb.finish()
            }
            InkShape::Box { x, y, w, h } => rounded_rect_path(Rect::new(*x, *y, *w, *h), 8.0),
            InkShape::Arrow { from, to } => {
                let ex = from[0] + (to[0] - from[0]) * p;
                let ey = from[1] + (to[1] - from[1]) * p;
                let mut pb = PathBuilder::new();
                pb.move_to(from[0], from[1]);
                pb.line_to(ex, ey);
                if p > 0.6 {
                    let ang = (ey - from[1]).atan2(ex - from[0]);
                    let head = 10.0_f32;
                    for sign in [-0.45_f32, 0.45_f32] {
                        pb.move_to(ex, ey);
                        pb.line_to(
                            ex - head * (ang + sign).cos(),
                            ey - head * (ang + sign).sin(),
                        );
                    }
                }
                pb.finish()
            }
            InkShape::Polyline(pts) => {
                let take_n = ((pts.len() as f32 * p).ceil() as usize).max(1);
                let mut pb = PathBuilder::new();
                for (i, pt) in pts.iter().take(take_n).enumerate() {
                    if i == 0 {
                        pb.move_to(pt[0], pt[1]);
                    } else {
                        pb.line_to(pt[0], pt[1]);
                    }
                }
                pb.finish()
            }
            InkShape::Label { .. } => None,
        };
        if let Some(path) = path {
            pixmap.stroke_path(
                &path,
                &halo_paint,
                &halo_stroke,
                Transform::identity(),
                None,
            );
            pixmap.stroke_path(&path, &ink_paint, &ink_stroke, Transform::identity(), None);
        }
    }
}

/// Draws the shared close button with hover/pressed color feedback.
pub fn draw_close_button(
    pixmap: &mut Pixmap,
    x: f32,
    y: f32,
    action: HitAction,
    interaction: &Interaction,
    hits: &mut Vec<HitRect>,
) {
    let btn = Rect::new(x, y, 22.0, 22.0);
    let state = interaction.state(&action);
    let (bg, border, text) = match state {
        ControlState::Normal => (glass::BG_ALT, glass::BORDER, glass::MUTED),
        ControlState::Hovered => (
            glass::CLOSE_HOVER_BG,
            glass::CLOSE_HOVER_BORDER,
            glass::CLOSE_TEXT,
        ),
        ControlState::Pressed => (
            glass::CLOSE_PRESSED_BG,
            glass::CLOSE_HOVER_BORDER,
            glass::CLOSE_TEXT,
        ),
        ControlState::Activated => (
            glass::CLOSE_HOVER_BG,
            glass::CLOSE_HOVER_BORDER,
            glass::CLOSE_TEXT,
        ),
    };
    fill_glass_rect(pixmap, btn, 6.0, bg, border);
    let offset = if state == ControlState::Pressed {
        1.0
    } else {
        0.0
    };
    draw_text(
        pixmap,
        "x",
        btn.x + 8.0 + offset,
        btn.y + 4.0 + offset,
        12.0,
        text,
    );
    hits.push(HitRect { rect: btn, action });
}

fn draw_approval_buttons(
    pixmap: &mut Pixmap,
    x: f32,
    y: f32,
    req_id: &str,
    look: Look,
    interaction: &Interaction,
    hits: &mut Vec<HitRect>,
) {
    let allow = Rect::new(x, y, 64.0, 22.0);
    let deny = Rect::new(x + 72.0, y, 64.0, 22.0);
    let allow_action = HitAction::Approve(req_id.to_owned());
    let deny_action = HitAction::Deny(req_id.to_owned());
    let allow_state = interaction.state(&allow_action);
    let deny_state = interaction.state(&deny_action);
    let (allow_bg, allow_border) =
        semantic_button_colors(glass::ALLOW_BG, allow_state, [110, 231, 183, 255]);
    let (deny_bg, deny_border) =
        semantic_button_colors(glass::DENY_BG, deny_state, [255, 150, 156, 255]);
    let (allow_dx, allow_dy) = if allow_state == ControlState::Pressed {
        (1.0, 1.0)
    } else {
        (0.0, 0.0)
    };
    let (deny_dx, deny_dy) = if deny_state == ControlState::Pressed {
        (1.0, 1.0)
    } else {
        (0.0, 0.0)
    };
    let _ = look;
    fill_glass_rect(pixmap, allow, 6.0, allow_bg, allow_border);
    fill_glass_rect(pixmap, deny, 6.0, deny_bg, deny_border);
    draw_text(
        pixmap,
        "Allow",
        allow.x + 12.0 + allow_dx,
        allow.y + 4.0 + allow_dy,
        11.5,
        glass::TEXT,
    );
    draw_text(
        pixmap,
        "Deny",
        deny.x + 14.0 + deny_dx,
        deny.y + 4.0 + deny_dy,
        11.5,
        glass::TEXT,
    );
    hits.push(HitRect {
        rect: allow,
        action: allow_action,
    });
    hits.push(HitRect {
        rect: deny,
        action: deny_action,
    });
}

fn draw_eq_bars(pixmap: &mut Pixmap, x: f32, baseline_y: f32, look: Look, voice: f32, t: f32) {
    let pal = look.palette();
    let mut paint = Paint::default();
    paint.set_color(Color::from_rgba8(pal[3][0], pal[3][1], pal[3][2], 240));
    for i in 0..4 {
        let phase = (t * 10.0 + i as f32 * 1.4).sin().abs();
        let h = 3.0 + (voice * 12.0 * phase).clamp(0.0, 12.0);
        if let Some(r) = tiny_skia::Rect::from_xywh(x + i as f32 * 6.0, baseline_y - h, 3.5, h) {
            pixmap.fill_rect(r, &paint, Transform::identity(), None);
        }
    }
}

/// Estimated height of the pending-question card for a given width.
pub fn question_card_height(question: &str, choices: &[String], width: f32) -> f32 {
    let text_w = (width - 32.0).max(120.0);
    let lines = wrap_lines(question, 13.5, text_w).len().clamp(1, 6) as f32;
    let choice_count = choices.len().min(5) as f32;
    let base = 14.0 + 18.0 + lines * 18.0 + 12.0 + 14.0;
    let rows = choice_count * 34.0;
    let footer = 22.0;
    let pad = 14.0;
    base + rows + footer + pad
}

fn ellipsize_first_line(text: &str, px_size: f32, max_px: f32) -> String {
    let lines = wrap_lines(text, px_size, max_px);
    if lines.len() <= 1 {
        return lines.into_iter().next().unwrap_or_default();
    }
    let mut first = lines.into_iter().next().unwrap_or_default();
    while first.chars().count() > 1 && measure_lines(&[format!("{first}...")], px_size).0 > max_px {
        first.pop();
    }
    format!("{first}...")
}

/// Renders the pending `ask.user` question card with clickable choices.
#[allow(clippy::too_many_arguments)]
pub fn draw_question_card(
    pixmap: &mut Pixmap,
    x: f32,
    y: f32,
    width: f32,
    question: &str,
    choices: &[String],
    look: Look,
    interaction: &Interaction,
    hits: &mut Vec<HitRect>,
) -> Rect {
    let height = question_card_height(question, choices, width);
    let rect = Rect::new(x, y, width, height);
    let accent = accent_rgba(look);
    let card_action = HitAction::AskQuestion;
    let card_state = interaction.state(&card_action);
    let (card_bg, card_border) = match card_state {
        ControlState::Normal => (glass::BG_ALT, accent),
        ControlState::Hovered => (mix_rgba(glass::BG_ALT, accent, 0.12), accent),
        ControlState::Pressed | ControlState::Activated => {
            (mix_rgba(glass::BG_ALT, accent, 0.22), accent)
        }
    };
    fill_glass_rect(pixmap, rect, 14.0, card_bg, card_border);
    hits.push(HitRect {
        rect,
        action: card_action,
    });

    let text_w = (width - 32.0).max(120.0);
    let pal = look.palette();
    draw_text(
        pixmap,
        "VIKRAM NEEDS YOUR ANSWER",
        rect.x + 16.0,
        rect.y + 14.0,
        11.0,
        [pal[3][0], pal[3][1], pal[3][2], 255],
    );

    let q_lines: Vec<String> = wrap_lines(question, 13.5, text_w)
        .into_iter()
        .take(6)
        .collect();
    let mut cy = rect.y + 34.0;
    for line in &q_lines {
        draw_text(pixmap, line, rect.x + 16.0, cy, 13.5, glass::TEXT);
        cy += 18.0;
    }
    cy += 12.0;

    for (i, choice) in choices.iter().take(5).enumerate() {
        let row = Rect::new(rect.x + 16.0, cy, (width - 32.0).max(100.0), 28.0);
        let action = HitAction::AskChoice(i);
        let state = interaction.state(&action);
        draw_row_highlight(pixmap, row, state, look);
        let (row_bg, row_border) = button_colors(glass::BG_ALT, glass::BORDER, state, accent);
        fill_glass_rect(pixmap, row, 7.0, row_bg, row_border);
        let (dx, dy) = match state {
            ControlState::Pressed => (1.0, 1.0),
            ControlState::Activated => (0.5, 0.5),
            _ => (0.0, 0.0),
        };
        let label = ellipsize_first_line(choice, 12.5, row.w - 42.0);
        let fill = match state {
            ControlState::Normal => glass::TEXT,
            ControlState::Hovered => mix_rgba(glass::TEXT, [255, 255, 255, 255], 0.15),
            ControlState::Pressed | ControlState::Activated => [255, 255, 255, 255],
        };
        draw_text(
            pixmap,
            &format!("{}. {label}", i + 1),
            row.x + 12.0 + dx,
            row.y + 6.0 + dy,
            12.5,
            fill,
        );
        hits.push(HitRect { rect: row, action });
        cy += 34.0;
    }

    let hint = if choices.is_empty() {
        "Type your answer in the Ask Bar and press Enter"
    } else {
        "Pick a choice, or type your own answer in the Ask Bar"
    };
    draw_text(
        pixmap,
        hint,
        rect.x + 16.0,
        rect.y + height - 26.0,
        10.5,
        glass::MUTED,
    );
    rect
}
