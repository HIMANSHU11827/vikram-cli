//! OpenCode v2 pixel-faithful rendering in `ratatui 0.30`.

use crate::error_display::format_error;
use crate::plasma::PlasmaIndicator;
use crate::spinner::ClaudeSpinner;
use crate::state::{
    AutocompleteKind, BotManagerMode, DialogState, HiveManagerMode, InlinePermissionState,
    LiveViewportFrame, QueueDialogMode, Route, SCANNER_CELLS, SessionTabState, TabUnread,
    TextSelection, ToolRowStatus, TranscriptRow, TuiPermissionPosture, TuiReasoningMode, TuiState,
    WorkspaceEntity, compute_tab_bar_layout,
};
use crate::theme::{ThemeName, ThemePalette, dim_color, rgb_tint};
use crate::viewport_gfx::ViewportSlot;
use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Paragraph};
use ratatui_image::Image as TerminalImage;
use std::collections::{HashMap, HashSet};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};
use vikram_kernel::{
    ActivityState, EntityType, SessionBelief, SessionState, activity_for_tool,
    classify_session_entity, estimate_cost_usd,
};

/// 6-row pixel-art bitmap for `VIKRAM` (`0`=bg, `1`=foreground, `2`=tinted shadow).
/// Rendered into 3 terminal rows via half-block characters `▀` / `▄` / `█`.
const VIKRAM_LOGO_BITMAP: [&str; 6] = [
    "##..##...####...##.##...####.....###....##..##.",
    "##..##s...##s...##.#s...##.##s..##.##s..######s",
    "##..##s...##s...###s....####s...#####s..######s",
    ".####s....##s...##.#s...##.#s...##.##s..##..##s",
    "..##ss...####s..##.##s..##.##s..##.##s..##..##s",
    "...ss.....ssss...ss.ss...ss.ss...ss.ss...ss..ss",
];

/// Render the entire OpenCode v2 TUI frame.
pub fn render_tui(frame: &mut Frame, state: &TuiState) {
    let area = frame.area();
    if area.width == 0 || area.height == 0 {
        return;
    }

    // Paint solid base background across the entire viewport.
    fill_rect(
        frame,
        area,
        Style::default()
            .fg(state.theme.text)
            .bg(state.theme.bg_base),
    );

    if area.height >= 2 {
        let split = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Length(1), Constraint::Min(1)])
            .split(area);
        render_tab_bar(frame, split[0], state);
        match state.route {
            Route::Home => render_home(frame, split[1], state),
            Route::Session => render_session(frame, split[1], state),
        }
    } else {
        match state.route {
            Route::Home => render_home(frame, area, state),
            Route::Session => render_session(frame, area, state),
        }
    }

    if let Some(sel) = state.selection
        && sel.anchor != sel.cursor
    {
        apply_text_selection_highlight(frame, area, sel, &state.theme);
    }

    // Dimmed RGB modal scrim + centered DialogSelect when a modal is open.
    if let Some(dialog) = &state.dialog {
        apply_modal_scrim(frame, area, &state.theme);
        render_dialog(frame, area, state, dialog);
    }

    // Top-right ┃...┃ toast stack.
    render_toasts(frame, area, state);
}

fn render_tab_bar(frame: &mut Frame, area: Rect, state: &TuiState) {
    if area.width < 6 || area.height == 0 {
        return;
    }
    let theme = &state.theme;
    fill_rect(
        frame,
        area,
        Style::default().fg(theme.text).bg(theme.bg_base),
    );

    let layout = compute_tab_bar_layout(state, area.width);
    let mut right_edge = area.x + 1;

    if let (Some(bx0), Some(bx1)) = (layout.before_x_start, layout.before_x_end) {
        let marker_rect = Rect {
            x: area.x + bx0,
            y: area.y,
            width: bx1.saturating_sub(bx0),
            height: 1,
        };
        frame.render_widget(
            Paragraph::new(Span::styled(
                format!("‹{}", layout.overflow_before),
                Style::default().fg(theme.text_muted).bg(theme.bg_base),
            )),
            marker_rect,
        );
        right_edge = marker_rect.x + marker_rect.width;
    }

    for pill in &layout.pills {
        let is_active = pill.tab_index == state.active_tab;
        let Some(tab) = state.tabs.get(pill.tab_index) else {
            continue;
        };
        let has_approval = if is_active {
            state.pending_approval.is_some()
        } else {
            tab.pending_approval.is_some()
        };
        let is_running = if is_active {
            state.is_running
        } else {
            tab.is_running
        };
        let unread = if is_active { None } else { tab.unread };

        let pill_bg = if is_active {
            theme.bg_panel
        } else {
            theme.bg_base
        };
        let ind_fg = if has_approval {
            theme.warning
        } else if is_running {
            theme.primary
        } else {
            match unread {
                Some(TabUnread::Error) => theme.error,
                Some(TabUnread::Done) => theme.accent,
                None if is_active => theme.primary,
                None => theme.text_muted,
            }
        };
        let title_fg = if is_active {
            theme.text
        } else {
            theme.text_muted
        };
        let mut title_style = Style::default().fg(title_fg).bg(pill_bg);
        if is_active {
            title_style = title_style.add_modifier(Modifier::BOLD);
        }

        let line = Line::from(vec![
            Span::styled(" ", Style::default().bg(pill_bg)),
            Span::styled(
                pill.indicator.clone(),
                Style::default()
                    .fg(ind_fg)
                    .bg(pill_bg)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(" ", Style::default().bg(pill_bg)),
            Span::styled(pill.title.clone(), title_style),
            Span::styled(" ×", Style::default().fg(theme.text_muted).bg(pill_bg)),
            Span::styled(" ", Style::default().bg(pill_bg)),
        ]);
        let pill_rect = Rect {
            x: area.x + pill.x_start,
            y: area.y,
            width: pill.x_end.saturating_sub(pill.x_start),
            height: 1,
        };
        frame.render_widget(Paragraph::new(line), pill_rect);
        right_edge = pill_rect.x + pill_rect.width;
    }

    if let (Some(ax0), Some(ax1)) = (layout.after_x_start, layout.after_x_end) {
        let marker_rect = Rect {
            x: area.x + ax0,
            y: area.y,
            width: ax1.saturating_sub(ax0),
            height: 1,
        };
        frame.render_widget(
            Paragraph::new(Span::styled(
                format!("{}›", layout.overflow_after),
                Style::default().fg(theme.text_muted).bg(theme.bg_base),
            )),
            marker_rect,
        );
        right_edge = marker_rect.x + marker_rect.width;
    }

    if let (Some(px0), Some(px1)) = (layout.plus_x_start, layout.plus_x_end) {
        let plus_rect = Rect {
            x: area.x + px0,
            y: area.y,
            width: px1.saturating_sub(px0),
            height: 1,
        };
        frame.render_widget(
            Paragraph::new(Span::styled(
                " + ",
                Style::default().fg(theme.text_muted).bg(theme.bg_base),
            )),
            plus_rect,
        );
        right_edge = plus_rect.x + plus_rect.width;
    }

    let full_hint = "ctrl+t new · ctrl+w close · ctrl+tab switch · ctrl+shift+t reopen · alt+1-9 ";
    let short_hint = "ctrl+t · ctrl+w · ctrl+tab ";
    let hint = if area.x + area.width > right_edge + (full_hint.width() as u16) + 2 {
        Some(full_hint)
    } else if area.x + area.width > right_edge + (short_hint.width() as u16) + 2 {
        Some(short_hint)
    } else {
        None
    };
    if let Some(hint) = hint {
        let hint_w = hint.width() as u16;
        let hint_rect = Rect {
            x: area.x + area.width - hint_w,
            y: area.y,
            width: hint_w,
            height: 1,
        };
        frame.render_widget(
            Paragraph::new(Span::styled(
                hint,
                Style::default().fg(theme.text_muted).bg(theme.bg_base),
            )),
            hint_rect,
        );
    }
}

fn home_prompt_rect(area: Rect, state: &TuiState) -> Rect {
    let prompt_width = area.width.saturating_sub(4).clamp(20, 75).min(area.width);
    let prompt_height = composer_height(state, prompt_width);
    let logo_height = 3u16;
    let gap_logo_to_prompt = 2u16;
    let hints_height = 1u16;
    let status_bar_height = 1u16;

    let body_height = area.height.saturating_sub(status_bar_height);
    let content_total = logo_height + gap_logo_to_prompt + prompt_height + 1 + hints_height;
    let top_y = area.y + body_height.saturating_sub(content_total) / 2;

    let prompt_x = area.x + area.width.saturating_sub(prompt_width) / 2;
    let prompt_y = (top_y + logo_height + gap_logo_to_prompt)
        .min(area.y + body_height.saturating_sub(prompt_height));
    Rect {
        x: prompt_x,
        y: prompt_y,
        width: prompt_width,
        height: prompt_height.min(area.y + body_height - prompt_y),
    }
}

fn render_home(frame: &mut Frame, area: Rect, state: &TuiState) {
    let theme = &state.theme;
    let prompt_area = home_prompt_rect(area, state);
    let prompt_width = prompt_area.width;
    let prompt_height = composer_height(state, prompt_width);
    let logo_height = 3u16;
    let gap_logo_to_prompt = 2u16;
    let hints_height = 1u16;
    let status_bar_height = 1u16;

    let body_height = area.height.saturating_sub(status_bar_height);
    let content_total = logo_height + gap_logo_to_prompt + prompt_height + 1 + hints_height;
    let top_y = area.y + body_height.saturating_sub(content_total) / 2;

    // 1. Half-block shaded VIKRAM logo.
    let logo_area = Rect {
        x: area.x,
        y: top_y,
        width: area.width,
        height: logo_height.min(body_height),
    };
    render_half_block_logo(frame, logo_area, theme);

    // 2. Centered max-75-col floating prompt box (or PermissionPrompt if triggered on Home).
    let prompt_x = prompt_area.x;

    if let Some(perm) = &state.pending_approval {
        render_permission_prompt(frame, prompt_area, state, perm);
    } else {
        render_composer(frame, prompt_area, state);
    }

    // Floating autocomplete above prompt box if open.
    if state.prompt.autocomplete.is_some() {
        render_autocomplete_popup(frame, prompt_area, state);
    }

    // 3. Keybind hints below prompt box.
    let hints_y = prompt_area.y + prompt_area.height + 1;
    if hints_y < area.y + body_height {
        let hints_area = Rect {
            x: prompt_x,
            y: hints_y,
            width: prompt_width,
            height: 1,
        };
        let hints = Line::from(vec![
            Span::styled("tab", Style::default().fg(theme.text)),
            Span::styled(" mode   ", Style::default().fg(theme.text_muted)),
            Span::styled("ctrl+t", Style::default().fg(theme.text)),
            Span::styled(" new tab   ", Style::default().fg(theme.text_muted)),
            Span::styled("ctrl+p", Style::default().fg(theme.text)),
            Span::styled(" commands   ", Style::default().fg(theme.text_muted)),
            Span::styled("ctrl+x", Style::default().fg(theme.text)),
            Span::styled(" leader   ", Style::default().fg(theme.text_muted)),
            Span::styled("@", Style::default().fg(theme.text)),
            Span::styled(" files   ", Style::default().fg(theme.text_muted)),
            Span::styled("/", Style::default().fg(theme.text)),
            Span::styled(" commands", Style::default().fg(theme.text_muted)),
        ]);
        frame.render_widget(Paragraph::new(hints), hints_area);
    }

    // 4. Bottom MCP / belief / version status bar.
    if area.height >= 2 {
        let status_area = Rect {
            x: area.x,
            y: area.y + area.height - 1,
            width: area.width,
            height: 1,
        };
        render_home_status_bar(frame, status_area, state);
    }
}

pub(crate) fn render_half_block_logo(frame: &mut Frame, area: Rect, theme: &ThemePalette) {
    if area.height < 3 {
        return;
    }
    let bitmap_width = VIKRAM_LOGO_BITMAP[0].len() as u16;
    if area.width < bitmap_width + 2 {
        // Fallback centered plain title for ultra-narrow terminals.
        let label = "V I K R A M";
        let x = area.x + area.width.saturating_sub(label.len() as u16) / 2;
        frame.render_widget(
            Paragraph::new(Span::styled(
                label,
                Style::default()
                    .fg(theme.brand)
                    .bg(theme.bg_base)
                    .add_modifier(Modifier::BOLD),
            )),
            Rect {
                x,
                y: area.y + 1,
                width: area.width.saturating_sub(x - area.x),
                height: 1,
            },
        );
        return;
    }

    let fg_main = theme.brand;
    let shadow_base = if theme.bg_base == Color::Reset {
        Color::Rgb(0x1a, 0x1c, 0x26)
    } else {
        theme.bg_base
    };
    let fg_shadow = rgb_tint(shadow_base, fg_main, 0.35);
    let start_x = area.x + (area.width - bitmap_width) / 2;
    let buf = frame.buffer_mut();

    for row_pair in 0..3usize {
        let top_bytes = VIKRAM_LOGO_BITMAP[row_pair * 2].as_bytes();
        let bot_bytes = VIKRAM_LOGO_BITMAP[row_pair * 2 + 1].as_bytes();
        let y = area.y + row_pair as u16;

        for (col, (&top_ch, &bot_ch)) in top_bytes.iter().zip(bot_bytes.iter()).enumerate() {
            let top = pixel_color(top_ch, fg_main, fg_shadow);
            let bot = pixel_color(bot_ch, fg_main, fg_shadow);
            let x = start_x + col as u16;
            if let Some(cell) = buf.cell_mut((x, y)) {
                match (top, bot) {
                    (None, None) => {
                        cell.set_char(' ').set_fg(theme.text).set_bg(theme.bg_base);
                    }
                    (Some(tc), None) => {
                        cell.set_char('▀').set_fg(tc).set_bg(theme.bg_base);
                    }
                    (None, Some(bc)) => {
                        cell.set_char('▄').set_fg(bc).set_bg(theme.bg_base);
                    }
                    (Some(tc), Some(bc)) if tc == bc => {
                        cell.set_char('█').set_fg(tc).set_bg(theme.bg_base);
                    }
                    (Some(tc), Some(bc)) => {
                        cell.set_char('▀').set_fg(tc).set_bg(bc);
                    }
                }
            }
        }
    }
}

fn pixel_color(b: u8, main: Color, shadow: Color) -> Option<Color> {
    match b {
        b'#' => Some(main),
        b's' => Some(shadow),
        _ => None,
    }
}

fn render_home_status_bar(frame: &mut Frame, area: Rect, state: &TuiState) {
    let theme = &state.theme;
    fill_rect(frame, area, Style::default().bg(theme.bg_base));

    let cwd_display = format_short_path(&state.workspace_root);
    let left_raw = match &state.git_branch {
        Some(branch) => format!(" {cwd_display} ({branch})"),
        None => format!(" {cwd_display}"),
    };

    let right_text = format!("● vikram v{} ", env!("CARGO_PKG_VERSION"));

    let right_w = right_text.width();
    let left_budget = (area.width as usize).saturating_sub(right_w + 1);
    let left_text = truncate_str(&left_raw, left_budget);
    let left_w = left_text.width();
    let pad = (area.width as usize).saturating_sub(left_w + right_w);

    let line = Line::from(vec![
        Span::styled(left_text, Style::default().fg(theme.text_muted)),
        Span::raw(" ".repeat(pad)),
        Span::styled("●", Style::default().fg(theme.accent)),
        Span::styled(
            right_text.trim_start_matches('●'),
            Style::default().fg(theme.text_muted),
        ),
    ]);
    frame.render_widget(Paragraph::new(line), area);
}

fn render_session(frame: &mut Frame, area: Rect, state: &TuiState) {
    let areas = compute_session_areas(area, state);

    if let Some(hdr_area) = areas.workspace_header {
        render_workspace_header(frame, hdr_area, state);
    }

    render_transcript(frame, areas.transcript, state);

    if let Some(perm) = &state.pending_approval {
        render_permission_prompt(frame, areas.composer, state, perm);
    } else {
        render_composer(frame, areas.composer, state);
    }

    if state.prompt.autocomplete.is_some() {
        render_autocomplete_popup(frame, areas.composer, state);
    }

    if let Some(sb_area) = areas.sidebar {
        render_sidebar(frame, sb_area, state);
    }

    render_footer(frame, areas.footer, state);
}

/// Click or hover target identified inside the right sidebar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SidebarHitTarget {
    Agent { id: String, name: String },
    Bot { id: String, name: String },
    Hive { id: String, name: String },
    LiveViewport,
}

const LIVE_VIEWPORT_SIDEBAR_ROWS: usize = 16;

/// Target identified when clicking inside the session transcript pane.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TranscriptClick {
    JumpToLatest,
    Row(usize),
}

struct SessionAreas {
    workspace_header: Option<Rect>,
    transcript: Rect,
    composer: Rect,
    sidebar: Option<Rect>,
    footer: Rect,
}

fn workspace_header_height(state: &TuiState) -> u16 {
    match &state.active_entity {
        WorkspaceEntity::Session { .. } => 0,
        WorkspaceEntity::Agent { .. } | WorkspaceEntity::Bot { .. } => 3,
        WorkspaceEntity::Hive { id } => {
            let hive = state
                .runtime_info
                .hive_details
                .iter()
                .find(|h| h.id == *id || h.name.eq_ignore_ascii_case(id));
            let has_desc = hive.is_some_and(|h| !h.description.trim().is_empty());
            let has_members = hive.is_some_and(|h| !h.members.is_empty());
            1 + u16::from(has_desc) + u16::from(has_members) + 1
        }
    }
}

fn compute_session_areas(area: Rect, state: &TuiState) -> SessionAreas {
    let vertical = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(3), Constraint::Length(1)])
        .split(area);
    let body_area = vertical[0];
    let footer = vertical[1];

    let show_sidebar = state.sidebar_visible(area.width);
    let (left_area, sidebar) = if show_sidebar {
        let cols = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Min(30), Constraint::Length(42)])
            .split(body_area);
        (cols[0], Some(cols[1]))
    } else {
        (body_area, None)
    };

    let h_pad = if left_area.width < 44 { 1u16 } else { 2u16 };
    let padded_left = Rect {
        x: left_area.x + h_pad,
        y: left_area.y,
        width: left_area.width.saturating_sub(h_pad * 2),
        height: left_area.height,
    };

    let comp_h =
        composer_height(state, padded_left.width).min(padded_left.height.saturating_sub(2));
    let left_split = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(1), Constraint::Length(comp_h)])
        .split(padded_left);
    let raw_transcript = left_split[0];
    let top_pad = u16::from(raw_transcript.height >= 4);
    let padded_top = Rect {
        x: raw_transcript.x,
        y: raw_transcript.y + top_pad,
        width: raw_transcript.width,
        height: raw_transcript.height.saturating_sub(top_pad),
    };
    let hdr_h = workspace_header_height(state);
    let (workspace_header, transcript) = if hdr_h > 0 && padded_top.height > hdr_h + 1 {
        let split = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Length(hdr_h), Constraint::Min(1)])
            .split(padded_top);
        (Some(split[0]), split[1])
    } else {
        (None, padded_top)
    };
    let composer = left_split[1];

    SessionAreas {
        workspace_header,
        transcript,
        composer,
        sidebar,
        footer,
    }
}

/// Resolves terminal coordinates `(col, row)` inside the session transcript pane to a
/// clickable target (`JumpToLatest` pill or toggleable transcript row index).
pub fn transcript_click_target(
    state: &TuiState,
    col: u16,
    row: u16,
    width: u16,
    height: u16,
) -> Option<TranscriptClick> {
    if height < 2 || width < 6 {
        return None;
    }
    let root_split = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(1), Constraint::Min(1)])
        .split(Rect::new(0, 0, width, height));
    let areas = compute_session_areas(root_split[1], state);
    if areas.transcript.width < 6
        || areas.transcript.height == 0
        || col < areas.transcript.x
        || col >= areas.transcript.x + areas.transcript.width
        || row < areas.transcript.y
        || row >= areas.transcript.y + areas.transcript.height
    {
        return None;
    }

    let (lines, owners) = build_transcript_lines(state, areas.transcript.width);
    let total = lines.len();
    let view_h = areas.transcript.height as usize;
    let max_scroll = total.saturating_sub(view_h);
    let scroll_back = state.scroll_from_bottom.min(max_scroll);
    let end = total.saturating_sub(scroll_back);
    let start = end.saturating_sub(view_h);

    if scroll_back > 0 && areas.transcript.width >= 20 {
        let pill = " Jump to latest ↓ ";
        let pill_w = pill.width() as u16;
        let pill_x = areas.transcript.x + areas.transcript.width.saturating_sub(pill_w + 2);
        let pill_y = areas.transcript.y + areas.transcript.height - 1;
        if row == pill_y && col >= pill_x && col < pill_x + pill_w {
            return Some(TranscriptClick::JumpToLatest);
        }
    }

    let line_idx = start + (row - areas.transcript.y) as usize;
    owners
        .get(line_idx)
        .copied()
        .flatten()
        .map(TranscriptClick::Row)
}

/// Maps an internal tool identifier and lifecycle status to a human-friendly OpenCode v2 label.
pub fn format_tool_label(tool: &str, status: ToolRowStatus) -> String {
    let known = match tool {
        "fs.list" => Some(("Listing", "Listed", "List failed", "List aborted")),
        "fs.delete" => Some(("Deleting", "Deleted", "Delete failed", "Delete aborted")),
        "fs.move" => Some(("Moving", "Moved", "Move failed", "Move aborted")),
        "git.status" => Some((
            "Checking git",
            "Checked git",
            "Git status failed",
            "Git status aborted",
        )),
        "git.diff" => Some(("Diffing", "Diffed", "Git diff failed", "Git diff aborted")),
        "git.log" => Some((
            "Reading git log",
            "Read git log",
            "Git log failed",
            "Git log aborted",
        )),
        "time.now" => Some((
            "Checking time",
            "Checked time",
            "Time check failed",
            "Time check aborted",
        )),
        "fs.read" => Some(("Reading", "Read", "Read failed", "Read aborted")),
        "fs.write" => Some(("Writing", "Wrote", "Write failed", "Write aborted")),
        "fs.edit" => Some(("Editing", "Edited", "Edit failed", "Edit aborted")),
        "fs.patch" | "fs.apply_patch" => {
            Some(("Patching", "Patched", "Patch failed", "Patch aborted"))
        }
        "search.glob" => Some((
            "Finding files",
            "Found files",
            "Glob failed",
            "Glob aborted",
        )),
        "search.grep" => Some(("Searching", "Searched", "Search failed", "Search aborted")),
        "shell.run" | "shell.exec" => Some(("Running", "Ran", "Command failed", "Command aborted")),
        "tools.search" => Some((
            "Discovering tools",
            "Discovered tools",
            "Tool search failed",
            "Tool search aborted",
        )),
        "lcm.expand" => Some((
            "Expanding context",
            "Expanded context",
            "Expand failed",
            "Expand aborted",
        )),
        "output.read" => Some((
            "Reading output",
            "Read output",
            "Read output failed",
            "Read output aborted",
        )),
        "plan.update" => Some((
            "Updating plan",
            "Updated plan",
            "Plan update failed",
            "Plan update aborted",
        )),
        "code.execute" => Some((
            "Executing code",
            "Executed code",
            "Execution failed",
            "Execution aborted",
        )),
        "memory.search" => Some((
            "Recalling memory",
            "Recalled memory",
            "Memory search failed",
            "Memory search aborted",
        )),
        "memory.assert" => Some((
            "Remembering",
            "Remembered",
            "Memory assert failed",
            "Memory assert aborted",
        )),
        "subagent.spawn" => Some((
            "Spawning agent",
            "Spawned agent",
            "Agent failed",
            "Agent aborted",
        )),
        "checkpoint.list" => Some((
            "Listing checkpoints",
            "Listed checkpoints",
            "Checkpoint list failed",
            "Checkpoint list aborted",
        )),
        "checkpoint.restore" => Some((
            "Restoring checkpoint",
            "Restored checkpoint",
            "Checkpoint restore failed",
            "Checkpoint restore aborted",
        )),
        "process.spawn" => Some((
            "Starting process",
            "Started process",
            "Process start failed",
            "Process start aborted",
        )),
        "process.read" => Some((
            "Reading process",
            "Read process",
            "Process read failed",
            "Process read aborted",
        )),
        "process.write" => Some((
            "Writing to process",
            "Wrote to process",
            "Process write failed",
            "Process write aborted",
        )),
        "process.list" => Some((
            "Listing processes",
            "Listed processes",
            "Process list failed",
            "Process list aborted",
        )),
        "process.kill" => Some((
            "Stopping process",
            "Stopped process",
            "Process stop failed",
            "Process stop aborted",
        )),
        "session.search" => Some((
            "Searching sessions",
            "Searched sessions",
            "Session search failed",
            "Session search aborted",
        )),
        "bot.list" => Some((
            "Listing bots",
            "Listed bots",
            "Bot list failed",
            "Bot list aborted",
        )),
        "bot.run" => Some(("Running bot", "Ran bot", "Bot failed", "Bot aborted")),
        "hive.status" => Some((
            "Checking hive",
            "Checked hive",
            "Hive check failed",
            "Hive check aborted",
        )),
        "hive.message" => Some((
            "Messaging hive",
            "Messaged hive",
            "Hive message failed",
            "Hive message aborted",
        )),
        "web.fetch" => Some(("Fetching", "Fetched", "Fetch failed", "Fetch aborted")),
        "web.search" => Some((
            "Searching web",
            "Searched web",
            "Web search failed",
            "Web search aborted",
        )),
        "cron.create" => Some((
            "Scheduling job",
            "Scheduled job",
            "Schedule failed",
            "Schedule aborted",
        )),
        "cron.list" => Some((
            "Listing schedules",
            "Listed schedules",
            "Schedule list failed",
            "Schedule list aborted",
        )),
        "cron.delete" => Some((
            "Removing schedule",
            "Removed schedule",
            "Remove schedule failed",
            "Remove schedule aborted",
        )),
        "cron.toggle" => Some((
            "Updating schedule",
            "Updated schedule",
            "Update schedule failed",
            "Update schedule aborted",
        )),
        "cron.run_now" => Some((
            "Triggering schedule",
            "Triggered schedule",
            "Trigger failed",
            "Trigger aborted",
        )),
        "skills.list" => Some((
            "Listing skills",
            "Listed skills",
            "Skill list failed",
            "Skill list aborted",
        )),
        "skills.read" => Some((
            "Loading skill",
            "Loaded skill",
            "Skill load failed",
            "Skill load aborted",
        )),
        "browser.navigate" => Some((
            "Navigating browser",
            "Navigated browser",
            "Browser navigate failed",
            "Browser navigate aborted",
        )),
        "browser.click" => Some((
            "Clicking page",
            "Clicked page",
            "Page click failed",
            "Page click aborted",
        )),
        "browser.type" => Some((
            "Typing in page",
            "Typed in page",
            "Page type failed",
            "Page type aborted",
        )),
        "browser.screenshot" => Some((
            "Capturing page",
            "Captured page",
            "Page capture failed",
            "Page capture aborted",
        )),
        "browser.eval" => Some((
            "Evaluating JS",
            "Evaluated JS",
            "JS eval failed",
            "JS eval aborted",
        )),
        "browser.close" => Some((
            "Closing browser",
            "Closed browser",
            "Browser close failed",
            "Browser close aborted",
        )),
        "computer.screenshot" => Some((
            "Capturing screen",
            "Captured screen",
            "Screen capture failed",
            "Screen capture aborted",
        )),
        "computer.windows" => Some((
            "Listing windows",
            "Listed windows",
            "Window list failed",
            "Window list aborted",
        )),
        "computer.click" => Some((
            "Clicking screen",
            "Clicked screen",
            "Screen click failed",
            "Screen click aborted",
        )),
        "computer.type" => Some((
            "Typing keys",
            "Typed text",
            "Key type failed",
            "Key type aborted",
        )),
        "computer.key" => Some((
            "Pressing key",
            "Pressed key",
            "Key press failed",
            "Key press aborted",
        )),
        "computer.scroll" => Some((
            "Scrolling screen",
            "Scrolled screen",
            "Scroll failed",
            "Scroll aborted",
        )),
        "computer.focus" => Some((
            "Focusing window",
            "Focused window",
            "Window focus failed",
            "Window focus aborted",
        )),
        "code.symbols" => Some((
            "Searching symbols",
            "Searched symbols",
            "Symbol search failed",
            "Symbol search aborted",
        )),
        "code.outline" => Some((
            "Outlining file",
            "Outlined file",
            "Outline failed",
            "Outline aborted",
        )),
        "code.references" => Some((
            "Finding references",
            "Found references",
            "Reference search failed",
            "Reference search aborted",
        )),
        "code.repomap" => Some((
            "Mapping repo",
            "Mapped repo",
            "Repo map failed",
            "Repo map aborted",
        )),
        "git.branch" => Some((
            "Checking branches",
            "Updated branches",
            "Git branch failed",
            "Git branch aborted",
        )),
        "git.commit" => Some((
            "Committing changes",
            "Committed changes",
            "Git commit failed",
            "Git commit aborted",
        )),
        "system.info" => Some((
            "Inspecting system",
            "Inspected system",
            "System info failed",
            "System info aborted",
        )),
        "lsp.diagnostics" => Some((
            "Checking diagnostics",
            "Checked diagnostics",
            "Diagnostics failed",
            "Diagnostics aborted",
        )),
        "lsp.definition" => Some((
            "Finding definition",
            "Found definition",
            "Definition lookup failed",
            "Definition lookup aborted",
        )),
        "lsp.hover" => Some((
            "Inspecting type",
            "Inspected type",
            "Type inspect failed",
            "Type inspect aborted",
        )),
        "lsp.references" => Some((
            "Finding references",
            "Found references",
            "Reference search failed",
            "Reference search aborted",
        )),
        "db.tables" => Some((
            "Listing SQLite tables",
            "Listed SQLite tables",
            "Table list failed",
            "Table list aborted",
        )),
        "db.query" => Some((
            "Querying SQLite",
            "Queried SQLite",
            "SQLite query failed",
            "SQLite query aborted",
        )),
        "ticket.create" => Some((
            "Creating ticket",
            "Created ticket",
            "Ticket create failed",
            "Ticket create aborted",
        )),
        "ticket.list" => Some((
            "Listing tickets",
            "Listed tickets",
            "Ticket list failed",
            "Ticket list aborted",
        )),
        "ticket.update" => Some((
            "Updating ticket",
            "Updated ticket",
            "Ticket update failed",
            "Ticket update aborted",
        )),
        "ticket.comment" => Some((
            "Commenting on ticket",
            "Commented on ticket",
            "Ticket comment failed",
            "Ticket comment aborted",
        )),
        "doc.read" => Some((
            "Reading doc",
            "Read doc",
            "Doc read failed",
            "Doc read aborted",
        )),
        "media.play" => Some((
            "Playing media",
            "Played media",
            "Media play failed",
            "Media play aborted",
        )),
        "media.stop" => Some((
            "Stopping media",
            "Stopped media",
            "Media stop failed",
            "Media stop aborted",
        )),
        "media.status" => Some((
            "Checking media",
            "Checked media",
            "Media status failed",
            "Media status aborted",
        )),
        "verify.run" => Some((
            "Verifying",
            "Verified",
            "Verification failed",
            "Verification aborted",
        )),
        "ask.user" => Some((
            "Asking user",
            "Asked user",
            "Ask user failed",
            "Ask user aborted",
        )),
        "skill.create" => Some((
            "Creating skill",
            "Created skill",
            "Skill create failed",
            "Skill create aborted",
        )),
        "fs.copy" => Some(("Copying", "Copied", "Copy failed", "Copy aborted")),
        "fs.stat" => Some((
            "Inspecting file",
            "Inspected file",
            "File inspect failed",
            "File inspect aborted",
        )),
        "git.checkout" => Some((
            "Checking out",
            "Checked out",
            "Checkout failed",
            "Checkout aborted",
        )),
        "media.probe" => Some((
            "Probing media",
            "Probed media",
            "Media probe failed",
            "Media probe aborted",
        )),
        "browser.scroll" => Some((
            "Scrolling page",
            "Scrolled page",
            "Page scroll failed",
            "Page scroll aborted",
        )),
        "browser.text" => Some((
            "Reading page text",
            "Read page text",
            "Page text failed",
            "Page text aborted",
        )),
        "browser.links" => Some((
            "Listing links",
            "Listed links",
            "Link list failed",
            "Link list aborted",
        )),
        "browser.dom" => Some((
            "Inspecting DOM",
            "Inspected DOM",
            "DOM inspect failed",
            "DOM inspect aborted",
        )),
        "browser.tabs" => Some((
            "Listing tabs",
            "Listed tabs",
            "Tab list failed",
            "Tab list aborted",
        )),
        "browser.console" => Some((
            "Reading console",
            "Read console",
            "Console read failed",
            "Console read aborted",
        )),
        "browser.stream" => Some((
            "Streaming browser",
            "Streamed browser",
            "Browser stream failed",
            "Browser stream aborted",
        )),
        _ => None,
    };

    if let Some((running, completed, failed, aborted)) = known {
        return match status {
            ToolRowStatus::Running => running,
            ToolRowStatus::Completed => completed,
            ToolRowStatus::Failed => failed,
            ToolRowStatus::Aborted => aborted,
        }
        .to_owned();
    }

    if tool.starts_with("mcp.") {
        return match status {
            ToolRowStatus::Running => "Running MCP",
            ToolRowStatus::Completed => "Ran MCP",
            ToolRowStatus::Failed => "MCP failed",
            ToolRowStatus::Aborted => "MCP aborted",
        }
        .to_owned();
    }

    match status {
        ToolRowStatus::Running => format!("Running {tool}"),
        ToolRowStatus::Completed => format!("Ran {tool}"),
        ToolRowStatus::Failed => format!("{tool} failed"),
        ToolRowStatus::Aborted => format!("{tool} aborted"),
    }
}

fn render_transcript(frame: &mut Frame, area: Rect, state: &TuiState) {
    if area.width < 6 || area.height == 0 {
        return;
    }
    let theme = &state.theme;
    let (lines, _) = build_transcript_lines(state, area.width);

    let total = lines.len();
    let view_h = area.height as usize;
    let max_scroll = total.saturating_sub(view_h);
    let scroll_back = state.scroll_from_bottom.min(max_scroll);
    let end = total.saturating_sub(scroll_back);
    let start = end.saturating_sub(view_h);

    let visible: Vec<Line<'static>> = lines[start..end].to_vec();
    frame.render_widget(Paragraph::new(visible), area);

    if scroll_back > 0 && area.width >= 20 {
        let pill = " Jump to latest ↓ ";
        let pill_w = pill.width() as u16;
        let pill_area = Rect {
            x: area.x + area.width.saturating_sub(pill_w + 2),
            y: area.y + area.height - 1,
            width: pill_w,
            height: 1,
        };
        frame.render_widget(
            Paragraph::new(Span::styled(
                pill,
                Style::default()
                    .fg(theme.primary)
                    .bg(theme.action_focused_bg)
                    .add_modifier(Modifier::BOLD),
            )),
            pill_area,
        );
    }
}

fn build_transcript_lines(
    state: &TuiState,
    area_width: u16,
) -> (Vec<Line<'static>>, Vec<Option<usize>>) {
    let theme = &state.theme;
    let mut lines: Vec<Line<'static>> = Vec::new();
    let mut owners: Vec<Option<usize>> = Vec::new();
    let inner_width = area_width.saturating_sub(2) as usize;

    let push_owned = |lines: &mut Vec<Line<'static>>,
                      owners: &mut Vec<Option<usize>>,
                      line: Line<'static>,
                      owner: Option<usize>| {
        lines.push(line);
        owners.push(owner);
    };

    let hive_msgs: Vec<crate::TuiHiveMessage> =
        if let WorkspaceEntity::Hive { id } = &state.active_entity {
            if let Some(cached) = state.hive_session_messages.get(&state.session_id) {
                cached.clone()
            } else if let Some(hive) = state
                .runtime_info
                .hive_details
                .iter()
                .find(|h| h.id == *id || h.name.eq_ignore_ascii_case(id))
            {
                hive.messages.clone()
            } else {
                Vec::new()
            }
        } else {
            Vec::new()
        };

    if matches!(state.active_entity, WorkspaceEntity::Hive { .. }) {
        if hive_msgs.is_empty() && state.transcript.is_empty() {
            push_owned(
                &mut lines,
                &mut owners,
                Line::from(Span::styled(
                    "  No messages yet. Type below to message the hive.",
                    Style::default().fg(theme.text_muted),
                )),
                None,
            );
        } else if !hive_msgs.is_empty() {
            let body_w = inner_width.saturating_sub(4).max(10);
            for (midx, msg) in hive_msgs.iter().enumerate() {
                if midx > 0 {
                    push_owned(&mut lines, &mut owners, Line::default(), None);
                }
                let target = msg
                    .to_member
                    .as_deref()
                    .map(|t| format!("@{t}"))
                    .unwrap_or_else(|| "@all".to_owned());
                let sender_color = if msg.from_member == "user" {
                    theme.primary
                } else {
                    theme.accent
                };
                push_owned(
                    &mut lines,
                    &mut owners,
                    Line::from(vec![
                        Span::raw("  "),
                        Span::styled(
                            msg.from_member.clone(),
                            Style::default()
                                .fg(sender_color)
                                .add_modifier(Modifier::BOLD),
                        ),
                        Span::styled(
                            format!(" -> {target}"),
                            Style::default().fg(theme.text_muted),
                        ),
                    ]),
                    None,
                );
                for raw in msg.body.lines() {
                    for wrapped in wrap_text(raw, body_w) {
                        push_owned(
                            &mut lines,
                            &mut owners,
                            Line::from(vec![
                                Span::raw("    "),
                                Span::styled(wrapped, Style::default().fg(theme.text)),
                            ]),
                            None,
                        );
                    }
                }
            }
        }
    }

    let mut rendered_any_transcript = false;
    for (idx, row) in state.transcript.iter().enumerate() {
        if matches!(state.active_entity, WorkspaceEntity::Hive { .. })
            && let TranscriptRow::UserCard { text, chips, .. } = row
            && chips.is_empty()
            && hive_msgs
                .iter()
                .any(|m| m.from_member == "user" && m.body == *text)
        {
            continue;
        }
        if rendered_any_transcript || !lines.is_empty() {
            push_owned(&mut lines, &mut owners, Line::default(), None);
        }
        rendered_any_transcript = true;
        match row {
            TranscriptRow::UserCard {
                text,
                permission_posture,
                chips,
            } => {
                let mode_color = theme.primary;
                let card_bg = theme.bg_panel;
                let card_width = area_width as usize;
                let text_width = card_width.saturating_sub(3).max(8);

                // Top padding line on bg_panel.
                push_owned(
                    &mut lines,
                    &mut owners,
                    user_card_line("", mode_color, card_bg, theme.text, card_width),
                    None,
                );

                if !chips.is_empty() {
                    let chip_line = chips.join(" ");
                    for wrapped in wrap_text(&chip_line, text_width) {
                        push_owned(
                            &mut lines,
                            &mut owners,
                            user_card_line(&wrapped, mode_color, card_bg, theme.info, card_width),
                            None,
                        );
                    }
                }

                for raw_line in text.lines() {
                    for wrapped in wrap_text(raw_line, text_width) {
                        push_owned(
                            &mut lines,
                            &mut owners,
                            user_card_line(&wrapped, mode_color, card_bg, theme.text, card_width),
                            None,
                        );
                    }
                }
                if text.is_empty() && chips.is_empty() {
                    push_owned(
                        &mut lines,
                        &mut owners,
                        user_card_line("", mode_color, card_bg, theme.text, card_width),
                        None,
                    );
                }

                // Bottom padding line with permission posture label.
                let badge = format!("{} ", permission_posture.label());
                let pad_left = card_width.saturating_sub(badge.width() + 1);
                push_owned(
                    &mut lines,
                    &mut owners,
                    Line::from(vec![
                        Span::styled("┃", Style::default().fg(mode_color).bg(card_bg)),
                        Span::styled(" ".repeat(pad_left), Style::default().bg(card_bg)),
                        Span::styled(
                            badge,
                            Style::default()
                                .fg(mode_color)
                                .bg(card_bg)
                                .add_modifier(Modifier::BOLD),
                        ),
                    ]),
                    None,
                );
            }
            TranscriptRow::ThinkingBlock {
                text,
                collapsed,
                finished: _,
            } => {
                if *collapsed {
                    let line_count = text.lines().count().max(1);
                    let preview_max = inner_width.saturating_sub(24).min(48);
                    let preview = if preview_max >= 8 {
                        text.lines()
                            .map(str::trim)
                            .find(|l| !l.is_empty())
                            .map(|l| truncate_str(l, preview_max))
                    } else {
                        None
                    };
                    let mut spans = vec![
                        Span::raw("  "),
                        Span::styled("+ Thought", Style::default().fg(theme.warning)),
                    ];
                    if let Some(snippet) = preview {
                        spans.push(Span::styled(
                            format!(": {snippet}"),
                            Style::default().fg(theme.text_muted),
                        ));
                    }
                    spans.push(Span::styled(
                        format!(" ({line_count} lines)"),
                        Style::default().fg(theme.text_muted),
                    ));
                    push_owned(&mut lines, &mut owners, Line::from(spans), Some(idx));
                } else {
                    push_owned(
                        &mut lines,
                        &mut owners,
                        Line::from(vec![
                            Span::raw("  "),
                            Span::styled("┃ ", Style::default().fg(theme.warning)),
                            Span::styled(
                                "- Thinking:",
                                Style::default()
                                    .fg(theme.warning)
                                    .add_modifier(Modifier::BOLD),
                            ),
                        ]),
                        Some(idx),
                    );
                    let think_fg = dim_color(theme.text, 0.72);
                    for raw_line in text.lines() {
                        for wrapped in wrap_text(raw_line, inner_width.saturating_sub(2).max(8)) {
                            push_owned(
                                &mut lines,
                                &mut owners,
                                Line::from(vec![
                                    Span::raw("  "),
                                    Span::styled("┃ ", Style::default().fg(theme.warning)),
                                    Span::styled(wrapped, Style::default().fg(think_fg)),
                                ]),
                                Some(idx),
                            );
                        }
                    }
                }
            }
            TranscriptRow::AssistantText {
                text,
                model: _,
                finished: _,
            } => {
                let before = lines.len();
                render_markdown_lines(text, inner_width.max(8), theme, &mut lines);
                owners.resize(lines.len(), None);
                let _ = before;
            }
            TranscriptRow::InlineTool {
                tool,
                effect_class: _,
                summary,
                input_preview,
                output_preview,
                status,
                duration_ms,
                artifact_uri,
                expanded,
                error,
                ..
            } => {
                let (icon, icon_color) = match status {
                    ToolRowStatus::Running => (
                        ClaudeSpinner::frame_for_tick(state.tick_count, true, state.reduced_motion)
                            .unwrap_or("✳")
                            .to_string(),
                        theme.primary,
                    ),
                    ToolRowStatus::Completed => ("✓".to_string(), theme.accent),
                    ToolRowStatus::Failed => ("✗".to_string(), theme.error),
                    ToolRowStatus::Aborted => ("✱".to_string(), theme.warning),
                };

                let label = format_tool_label(tool, *status);
                let compact_uri = artifact_uri.as_deref().map(compact_artifact_uri);
                let uri_suffix_len = compact_uri.as_ref().map_or(0, |u| 3 + u.width());
                let dur_suffix_len = duration_ms.map_or(0, |ms| format!("  {ms}ms").width());
                let fixed_width =
                    2 + icon.width() + 1 + label.width() + uri_suffix_len + dur_suffix_len + 1;
                let max_detail = inner_width.saturating_sub(fixed_width);

                let mut spans = vec![
                    Span::raw("  "),
                    Span::styled(format!("{icon} "), Style::default().fg(icon_color)),
                    Span::styled(
                        label,
                        Style::default().fg(theme.text).add_modifier(Modifier::BOLD),
                    ),
                ];

                if max_detail >= 6
                    && let Some(detail) = summary.as_deref().filter(|s| !s.is_empty())
                {
                    spans.push(Span::raw(" "));
                    spans.push(Span::styled(
                        truncate_str(detail, max_detail),
                        Style::default().fg(theme.text_muted),
                    ));
                }

                if let Some(uri) = compact_uri {
                    spans.push(Span::styled(" → ", Style::default().fg(theme.info)));
                    spans.push(Span::styled(uri, Style::default().fg(theme.text_muted)));
                }

                if let Some(ms) = duration_ms {
                    spans.push(Span::styled(
                        format!("  {ms}ms"),
                        Style::default().fg(theme.text_muted),
                    ));
                }

                push_owned(&mut lines, &mut owners, Line::from(spans), Some(idx));

                if *expanded {
                    let rail_w = inner_width.saturating_sub(6).max(8);
                    let rail_style = Style::default().fg(theme.border_active);
                    let has_input = input_preview.as_deref().is_some_and(|s| !s.is_empty());
                    let has_output = output_preview.as_deref().is_some_and(|s| !s.is_empty());
                    let has_artifact = artifact_uri.as_deref().is_some_and(|s| !s.is_empty());
                    let has_error = error.as_deref().is_some_and(|s| !s.is_empty());

                    if let Some(inp) = input_preview.as_deref().filter(|s| !s.is_empty()) {
                        let code_fg = dim_color(theme.text, 0.85);
                        for raw_line in inp.lines() {
                            let fg = if raw_line.starts_with('+') && !raw_line.starts_with("+++") {
                                theme.accent
                            } else if raw_line.starts_with('-') && !raw_line.starts_with("---") {
                                theme.error
                            } else if raw_line.starts_with("@@") {
                                theme.info
                            } else {
                                code_fg
                            };
                            for wrapped in wrap_text(raw_line, rail_w) {
                                push_owned(
                                    &mut lines,
                                    &mut owners,
                                    Line::from(vec![
                                        Span::raw("    "),
                                        Span::styled("┃ ", rail_style),
                                        Span::styled(wrapped, Style::default().fg(fg)),
                                    ]),
                                    Some(idx),
                                );
                            }
                        }
                    }

                    if let Some(out) = output_preview.as_deref().filter(|s| !s.is_empty()) {
                        if has_input {
                            push_owned(
                                &mut lines,
                                &mut owners,
                                Line::from(vec![
                                    Span::raw("    "),
                                    Span::styled("┃ ", rail_style),
                                    Span::styled(
                                        "── output ──",
                                        Style::default().fg(theme.text_muted),
                                    ),
                                ]),
                                Some(idx),
                            );
                        }
                        let out_fg = dim_color(theme.text, 0.80);
                        for raw_line in out.lines() {
                            for wrapped in wrap_text(raw_line, rail_w) {
                                push_owned(
                                    &mut lines,
                                    &mut owners,
                                    Line::from(vec![
                                        Span::raw("    "),
                                        Span::styled("┃ ", rail_style),
                                        Span::styled(wrapped, Style::default().fg(out_fg)),
                                    ]),
                                    Some(idx),
                                );
                            }
                        }
                    }

                    if let Some(uri) = artifact_uri.as_deref().filter(|s| !s.is_empty()) {
                        push_owned(
                            &mut lines,
                            &mut owners,
                            Line::from(vec![
                                Span::raw("    "),
                                Span::styled(
                                    format!("artifact: {uri}"),
                                    Style::default().fg(theme.text_muted),
                                ),
                            ]),
                            Some(idx),
                        );
                    }

                    if !has_input && !has_output && !has_artifact && !has_error {
                        push_owned(
                            &mut lines,
                            &mut owners,
                            Line::from(vec![
                                Span::raw("    "),
                                Span::styled("┃ ", rail_style),
                                Span::styled("(no output)", Style::default().fg(theme.text_muted)),
                            ]),
                            Some(idx),
                        );
                    }
                }

                if let Some(err) = error {
                    push_error_notice(
                        &mut lines,
                        &mut owners,
                        err,
                        theme,
                        inner_width,
                        "    ",
                        Some(idx),
                    );
                }
            }
            TranscriptRow::CompactionDivider {
                folded_messages,
                saved_chars,
                ..
            } => {
                let label =
                    format!(" Compaction ({folded_messages} msgs, {saved_chars} chars saved) ");
                let side = inner_width.saturating_sub(label.width()) / 2;
                let rule = "─".repeat(side.max(3));
                push_owned(
                    &mut lines,
                    &mut owners,
                    Line::from(vec![
                        Span::raw("  "),
                        Span::styled(
                            format!("{rule}{label}{rule}"),
                            Style::default().fg(theme.text_muted),
                        ),
                    ]),
                    None,
                );
            }
            TranscriptRow::StopGateNotice { gate, reason } => {
                let reason_width = inner_width.saturating_sub(4).max(8);
                let mut first = true;
                for wrapped in wrap_text(reason, reason_width) {
                    let mut spans = vec![Span::raw("  ")];
                    if first {
                        first = false;
                        spans.push(Span::styled(
                            format!("△ Stop gate [{gate}]: "),
                            Style::default()
                                .fg(theme.warning)
                                .add_modifier(Modifier::BOLD),
                        ));
                    } else {
                        spans.push(Span::raw("    "));
                    }
                    spans.push(Span::styled(wrapped, Style::default().fg(theme.text)));
                    push_owned(&mut lines, &mut owners, Line::from(spans), None);
                }
            }
            TranscriptRow::QuestionNotice {
                question,
                choices,
                answer,
            } => {
                push_question_notice(
                    &mut lines,
                    &mut owners,
                    question,
                    choices,
                    answer.as_deref(),
                    theme,
                    inner_width,
                );
            }
            TranscriptRow::SystemNotice { text, is_error } => {
                if *is_error {
                    push_error_notice(
                        &mut lines,
                        &mut owners,
                        text,
                        theme,
                        inner_width,
                        "  ",
                        None,
                    );
                } else {
                    let color = theme.text_muted;
                    let notice_width = inner_width.saturating_sub(2).max(8);
                    let mut first_line = true;
                    for raw_line in text.split('\n') {
                        for wrapped in wrap_text(raw_line, notice_width) {
                            let prefix = if first_line {
                                first_line = false;
                                Span::styled("● ", Style::default().fg(color))
                            } else {
                                Span::raw("  ")
                            };
                            push_owned(
                                &mut lines,
                                &mut owners,
                                Line::from(vec![
                                    Span::raw("  "),
                                    prefix,
                                    Span::styled(wrapped, Style::default().fg(color)),
                                ]),
                                None,
                            );
                        }
                    }
                }
            }
        }
    }

    (lines, owners)
}

/// Render an error as a compact card: a short red headline, plain body text, an optional next
/// step, and the provider's own message in muted text. Raw JSON stays out of the transcript.
fn push_error_notice(
    lines: &mut Vec<Line<'static>>,
    owners: &mut Vec<Option<usize>>,
    raw: &str,
    theme: &ThemePalette,
    inner_width: usize,
    indent: &'static str,
    owner: Option<usize>,
) {
    let error = format_error(raw);
    let base_width = inner_width.saturating_sub(indent.width() + 2).max(8);
    let icon_style = Style::default().fg(theme.error);
    let title_style = Style::default()
        .fg(theme.error)
        .add_modifier(Modifier::BOLD);
    let rail_style = Style::default().fg(theme.text_muted);
    let body_style = Style::default().fg(theme.text);
    let detail_style = Style::default().fg(theme.text_muted);
    let hint_arrow_style = Style::default()
        .fg(theme.warning)
        .add_modifier(Modifier::BOLD);

    let mut push_line = |spans: Vec<Span<'static>>| {
        lines.push(Line::from(spans));
        owners.push(owner);
    };

    let mut first = true;
    for wrapped in wrap_text(&error.title, base_width) {
        let prefix = if first {
            first = false;
            Span::styled("✖ ", icon_style)
        } else {
            Span::raw("  ")
        };
        push_line(vec![
            Span::raw(indent),
            prefix,
            Span::styled(wrapped, title_style),
        ]);
    }
    if !error.message.is_empty() {
        for wrapped in wrap_text(&error.message, base_width) {
            push_line(vec![
                Span::raw(indent),
                Span::styled("┃ ", rail_style),
                Span::styled(wrapped, body_style),
            ]);
        }
    }
    if let Some(hint) = error.hint.as_deref().filter(|hint| !hint.is_empty()) {
        let hint_width = base_width.saturating_sub(2).max(4);
        for (idx, wrapped) in wrap_text(hint, hint_width).into_iter().enumerate() {
            let prefix = if idx == 0 {
                Span::styled("→ ", hint_arrow_style)
            } else {
                Span::raw("  ")
            };
            push_line(vec![
                Span::raw(indent),
                Span::styled("┃ ", rail_style),
                prefix,
                Span::styled(wrapped, body_style),
            ]);
        }
    }
    if let Some(detail) = error.detail.as_deref().filter(|detail| !detail.is_empty()) {
        let text = format!("Provider said: {detail}");
        for (idx, wrapped) in wrap_text(&text, base_width).into_iter().enumerate() {
            let prefix = if idx == 0 {
                Span::styled("↳ ", Style::default().fg(theme.text_muted))
            } else {
                Span::raw("  ")
            };
            push_line(vec![
                Span::raw(indent),
                Span::styled("┃ ", rail_style),
                prefix,
                Span::styled(wrapped, detail_style),
            ]);
        }
    }
}

/// Render a question asked by the assistant in the conversation flow, with its choices and,
/// once answered, the operator's reply.
fn push_question_notice(
    lines: &mut Vec<Line<'static>>,
    owners: &mut Vec<Option<usize>>,
    question: &str,
    choices: &[String],
    answer: Option<&str>,
    theme: &ThemePalette,
    inner_width: usize,
) {
    let content_width = inner_width.saturating_sub(6).max(8);
    let question_lines: Vec<String> = if question.trim().is_empty() {
        vec!["(no question text)".to_owned()]
    } else {
        question
            .lines()
            .flat_map(|line| wrap_text(line, content_width))
            .collect()
    };
    let mut first = true;
    for wrapped in question_lines {
        let prefix = if first {
            first = false;
            Span::styled(
                "? ",
                Style::default()
                    .fg(theme.accent)
                    .add_modifier(Modifier::BOLD),
            )
        } else {
            Span::raw("  ")
        };
        lines.push(Line::from(vec![
            Span::raw("  "),
            prefix,
            Span::styled(
                wrapped,
                Style::default().fg(theme.text).add_modifier(Modifier::BOLD),
            ),
        ]));
        owners.push(None);
    }
    let choice_width = inner_width.saturating_sub(8).max(8);
    for (idx, choice) in choices.iter().enumerate() {
        for (line_idx, wrapped) in wrap_text(&format!("{}. {choice}", idx + 1), choice_width)
            .into_iter()
            .enumerate()
        {
            let pad = if line_idx == 0 { "      " } else { "         " };
            lines.push(Line::from(vec![
                Span::raw("  "),
                Span::raw(pad),
                Span::styled(wrapped, Style::default().fg(theme.text_muted)),
            ]));
            owners.push(None);
        }
    }
    if let Some(answer) = answer {
        let shown = if answer == "cancelled" {
            "Skipped"
        } else {
            answer
        };
        let answer_width = inner_width.saturating_sub(8).max(8);
        for (idx, wrapped) in wrap_text(&format!("Answer: {shown}"), answer_width)
            .into_iter()
            .enumerate()
        {
            let prefix = if idx == 0 {
                Span::styled(
                    "↳ ",
                    Style::default()
                        .fg(theme.accent)
                        .add_modifier(Modifier::BOLD),
                )
            } else {
                Span::raw("  ")
            };
            lines.push(Line::from(vec![
                Span::raw("  "),
                prefix,
                Span::styled(wrapped, Style::default().fg(theme.text)),
            ]));
            owners.push(None);
        }
    } else {
        lines.push(Line::from(vec![
            Span::raw("  "),
            Span::styled(
                "  … waiting for your answer",
                Style::default().fg(theme.text_muted),
            ),
        ]));
        owners.push(None);
    }
}

fn user_card_line(
    content: &str,
    bar_color: Color,
    card_bg: Color,
    text_fg: Color,
    card_width: usize,
) -> Line<'static> {
    let used = 2 + content.width(); // "┃ " + content
    let pad = card_width.saturating_sub(used);
    Line::from(vec![
        Span::styled("┃", Style::default().fg(bar_color).bg(card_bg)),
        Span::styled(" ", Style::default().bg(card_bg)),
        Span::styled(
            content.to_string(),
            Style::default().fg(text_fg).bg(card_bg),
        ),
        Span::styled(" ".repeat(pad), Style::default().bg(card_bg)),
    ])
}

#[derive(Clone, Copy, Debug)]
struct VikramTableStyleSheet {
    border: Color,
    header: Color,
    text: Color,
    code_fg: Color,
    code_bg: Color,
    link: Color,
}

impl VikramTableStyleSheet {
    fn from_theme(theme: &ThemePalette) -> Self {
        Self {
            border: theme.border,
            header: theme.primary,
            text: theme.text,
            code_fg: theme.accent,
            code_bg: theme.bg_element,
            link: theme.info,
        }
    }
}

impl tui_markdown::StyleSheet for VikramTableStyleSheet {
    fn table_header(&self) -> Style {
        Style::default()
            .fg(self.header)
            .add_modifier(Modifier::BOLD)
    }

    fn table_cell(&self) -> Style {
        Style::default().fg(self.text)
    }

    fn table_border(&self) -> Style {
        Style::default().fg(self.border)
    }

    fn code(&self) -> Style {
        Style::default().fg(self.code_fg).bg(self.code_bg)
    }

    fn link(&self) -> Style {
        Style::default()
            .fg(self.link)
            .add_modifier(Modifier::UNDERLINED)
    }
}

fn is_pipe_table_row(line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.is_empty()
        || !trimmed.contains('|')
        || trimmed.starts_with('#')
        || trimmed.starts_with('>')
        || trimmed.starts_with("```")
    {
        return false;
    }
    let stripped = trimmed
        .strip_prefix('|')
        .unwrap_or(trimmed)
        .strip_suffix('|')
        .unwrap_or(trimmed.strip_prefix('|').unwrap_or(trimmed));
    let has_unescaped_pipe = {
        let mut escaped = false;
        let mut found = false;
        for ch in stripped.chars() {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '|' {
                found = true;
                break;
            }
        }
        found
    };
    has_unescaped_pipe || (trimmed.starts_with('|') && trimmed.ends_with('|'))
}

fn is_pipe_table_separator(line: &str) -> bool {
    let trimmed = line.trim();
    if !trimmed.contains('|') {
        return false;
    }
    let inner = trimmed.strip_prefix('|').unwrap_or(trimmed);
    let inner = inner.strip_suffix('|').unwrap_or(inner);
    let cells: Vec<&str> = inner.split('|').collect();
    if cells.is_empty() {
        return false;
    }
    cells.iter().all(|cell| {
        let c = cell.trim();
        let c = c.strip_prefix(':').unwrap_or(c);
        let c = c.strip_suffix(':').unwrap_or(c);
        !c.is_empty() && c.chars().all(|ch| ch == '-')
    })
}

fn render_markdown_lines(
    text: &str,
    width: usize,
    theme: &ThemePalette,
    out: &mut Vec<Line<'static>>,
) {
    let raw_lines: Vec<&str> = text.split('\n').collect();
    let mut in_code_block = false;
    let mut idx = 0usize;

    while idx < raw_lines.len() {
        let raw_line = raw_lines[idx];
        let trimmed = raw_line.trim_start();
        if let Some(lang) = trimmed.strip_prefix("```") {
            in_code_block = !in_code_block;
            let header = if in_code_block && !lang.trim().is_empty() {
                format!("┌─ {} ", lang.trim())
            } else if in_code_block {
                "┌─ code ".to_string()
            } else {
                "└─".to_string()
            };
            out.push(Line::from(vec![
                Span::raw("  "),
                Span::styled(header, Style::default().fg(theme.text_muted)),
            ]));
            idx += 1;
            continue;
        }

        if in_code_block {
            if let Some(rest) = raw_line.strip_prefix("@@") {
                out.push(Line::from(vec![
                    Span::raw("  "),
                    Span::styled(
                        format!("@@{rest}"),
                        Style::default().fg(theme.diff_hunk).bg(theme.bg_panel),
                    ),
                ]));
            } else if raw_line.starts_with('+') && !raw_line.starts_with("+++") {
                out.push(Line::from(vec![
                    Span::raw("  "),
                    Span::styled(
                        raw_line.to_string(),
                        Style::default()
                            .fg(theme.diff_added_fg)
                            .bg(theme.diff_added_bg),
                    ),
                ]));
            } else if raw_line.starts_with('-') && !raw_line.starts_with("---") {
                out.push(Line::from(vec![
                    Span::raw("  "),
                    Span::styled(
                        raw_line.to_string(),
                        Style::default()
                            .fg(theme.diff_removed_fg)
                            .bg(theme.diff_removed_bg),
                    ),
                ]));
            } else {
                for wrapped in wrap_text(raw_line, width.saturating_sub(2).max(8)) {
                    out.push(Line::from(vec![
                        Span::raw("  "),
                        Span::styled(
                            format!("  {wrapped}"),
                            Style::default().fg(theme.text).bg(theme.bg_panel),
                        ),
                    ]));
                }
            }
            idx += 1;
            continue;
        }

        if idx + 1 < raw_lines.len()
            && is_pipe_table_row(raw_line)
            && is_pipe_table_separator(raw_lines[idx + 1])
        {
            let mut end = idx + 2;
            while end < raw_lines.len() && is_pipe_table_row(raw_lines[end]) {
                end += 1;
            }
            let table_md = raw_lines[idx..end].join("\n");
            let table_width = u16::try_from(width.max(12)).unwrap_or(u16::MAX);
            let options = tui_markdown::Options::new(VikramTableStyleSheet::from_theme(theme))
                .table_width(table_width)
                .table_row_dividers(true);
            let rendered = tui_markdown::from_str_with_options(&table_md, &options);
            for line in rendered.lines {
                let mut spans = vec![Span::raw("  ")];
                for span in line.spans {
                    spans.push(Span::styled(span.content.into_owned(), span.style));
                }
                out.push(Line::from(spans));
            }
            idx = end;
            continue;
        }

        if let Some(heading) = trimmed.strip_prefix('#') {
            let clean = heading.trim_start_matches('#').trim();
            for wrapped in wrap_text(clean, width) {
                out.push(Line::from(vec![
                    Span::raw("  "),
                    Span::styled(
                        wrapped,
                        Style::default()
                            .fg(theme.primary)
                            .add_modifier(Modifier::BOLD),
                    ),
                ]));
            }
            idx += 1;
            continue;
        }

        if let Some(quote) = trimmed.strip_prefix("> ") {
            for wrapped in wrap_text(quote, width.saturating_sub(2).max(8)) {
                out.push(Line::from(vec![
                    Span::raw("  "),
                    Span::styled("│ ", Style::default().fg(theme.border_active)),
                    Span::styled(wrapped, Style::default().fg(theme.text_muted)),
                ]));
            }
            idx += 1;
            continue;
        }

        for wrapped in wrap_text(raw_line, width) {
            let mut spans = vec![Span::raw("  ")];
            spans.extend(parse_inline_markdown(&wrapped, theme));
            out.push(Line::from(spans));
        }
        idx += 1;
    }
}

fn parse_inline_markdown(line: &str, theme: &ThemePalette) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    let mut buf = String::new();
    let chars: Vec<char> = line.chars().collect();
    let mut i = 0;

    while i < chars.len() {
        if chars[i] == '`'
            && let Some(end) = chars[i + 1..].iter().position(|&c| c == '`')
        {
            if !buf.is_empty() {
                spans.push(Span::styled(
                    std::mem::take(&mut buf),
                    Style::default().fg(theme.text),
                ));
            }
            let code: String = chars[i + 1..i + 1 + end].iter().collect();
            spans.push(Span::styled(
                code,
                Style::default().fg(theme.accent).bg(theme.bg_element),
            ));
            i += end + 2;
            continue;
        }

        if i + 1 < chars.len()
            && chars[i] == '*'
            && chars[i + 1] == '*'
            && let Some(end) = chars[i + 2..]
                .windows(2)
                .position(|w| w[0] == '*' && w[1] == '*')
        {
            if !buf.is_empty() {
                spans.push(Span::styled(
                    std::mem::take(&mut buf),
                    Style::default().fg(theme.text),
                ));
            }
            let bold_text: String = chars[i + 2..i + 2 + end].iter().collect();
            spans.push(Span::styled(
                bold_text,
                Style::default().fg(theme.text).add_modifier(Modifier::BOLD),
            ));
            i += end + 4;
            continue;
        }

        buf.push(chars[i]);
        i += 1;
    }

    if !buf.is_empty() {
        spans.push(Span::styled(buf, Style::default().fg(theme.text)));
    }
    if spans.is_empty() {
        spans.push(Span::raw(""));
    }
    spans
}

fn strip_session_instance_suffix(id: &str) -> &str {
    if let Some((head, tail)) = id.rsplit_once("--")
        && !head.is_empty()
        && !tail.is_empty()
        && tail.chars().all(|c| c.is_ascii_digit())
    {
        return head;
    }
    id
}

fn activity_from_belief(belief: &SessionBelief, display_name: &str) -> ActivityState {
    match belief.state {
        SessionState::Completed => ActivityState::Completed,
        SessionState::Failed => ActivityState::Failed,
        SessionState::WaitingApproval | SessionState::Suspended => ActivityState::WaitingInput,
        SessionState::Idle => ActivityState::Standby,
        SessionState::Running => {
            if let Some(tool) = belief.active_tools.last() {
                activity_for_tool(tool, display_name)
            } else {
                let lower = display_name.to_ascii_lowercase();
                if lower.contains("plan") {
                    ActivityState::Planning
                } else if lower.contains("research")
                    || lower.contains("review")
                    || lower.contains("architect")
                    || lower.contains("debug")
                {
                    ActivityState::Analyzing
                } else if lower.contains("explor") {
                    ActivityState::Reading
                } else if lower.contains("devops") || lower.contains("deploy") {
                    ActivityState::Deploying
                } else {
                    ActivityState::Thinking
                }
            }
        }
    }
}

fn is_idle_empty_session(belief: &SessionBelief) -> bool {
    belief.state == SessionState::Idle
        && belief.active_step == 0
        && belief.active_tools.is_empty()
        && belief
            .summary
            .as_deref()
            .is_none_or(|s| s.trim().is_empty())
}

fn activity_color(activity: ActivityState, theme: &ThemePalette) -> Color {
    match activity {
        ActivityState::Standby => theme.text_muted,
        ActivityState::WaitingInput => theme.warning,
        ActivityState::Completed => theme.accent,
        ActivityState::Failed | ActivityState::Cancelled => theme.error,
        _ => theme.primary,
    }
}

fn is_hive_active(
    state: &TuiState,
    hive_id: &str,
    hive_name: &str,
    members: &[(String, String)],
) -> bool {
    if state.entity_activities.values().any(|e| {
        e.entity_type == EntityType::Hive
            && e.activity.is_active()
            && (e.entity_id == hive_id || e.display_name.eq_ignore_ascii_case(hive_name))
    }) {
        return true;
    }

    if state.belief_snapshot.active_sessions.values().any(|s| {
        if s.state != SessionState::Running {
            return false;
        }
        let (etype, eid, dname) = classify_session_entity(&s.session_id);
        let base_eid = strip_session_instance_suffix(&eid);
        etype == EntityType::Hive
            && (base_eid == hive_id
                || base_eid.eq_ignore_ascii_case(hive_name)
                || dname.eq_ignore_ascii_case(hive_name))
            || s.session_id.contains(hive_id)
            || s.session_id.contains(hive_name)
    }) {
        return true;
    }

    members.iter().any(|(member_id, _)| {
        let base_member = strip_session_instance_suffix(member_id);
        state.entity_activities.values().any(|e| {
            e.activity.is_active()
                && (e.entity_id == *member_id
                    || e.display_name.eq_ignore_ascii_case(member_id)
                    || e.display_name.eq_ignore_ascii_case(base_member))
        }) || state.belief_snapshot.active_sessions.values().any(|s| {
            if s.state != SessionState::Running {
                return false;
            }
            let (_, eid, dname) = classify_session_entity(&s.session_id);
            let base_eid = strip_session_instance_suffix(&eid);
            s.session_id == *member_id
                || base_eid.eq_ignore_ascii_case(member_id)
                || dname.eq_ignore_ascii_case(member_id)
        })
    })
}

fn resolve_agent_activity(
    state: &TuiState,
    entity_id: &str,
    display_name: &str,
) -> (ActivityState, Option<String>) {
    if let Some(ev) = state.entity_activities.get(entity_id) {
        return (ev.activity, ev.task.clone());
    }
    if let Some(ev) = state.entity_activities.values().find(|e| {
        e.entity_type == EntityType::Agent && e.display_name.eq_ignore_ascii_case(display_name)
    }) {
        return (ev.activity, ev.task.clone());
    }
    if let Some(belief) = state.belief_snapshot.active_sessions.get(entity_id) {
        return (
            activity_from_belief(belief, display_name),
            belief.summary.clone(),
        );
    }
    if matches!(&state.active_entity, WorkspaceEntity::Agent { id } if id == entity_id)
        && state.is_running
    {
        return (ActivityState::Working, None);
    }
    (ActivityState::Standby, None)
}

fn resolve_bot_activity(state: &TuiState, bot_name: &str) -> (ActivityState, Option<String>) {
    if let Some(ev) = state.entity_activities.values().find(|e| {
        e.entity_type == EntityType::Bot
            && (e.entity_id.eq_ignore_ascii_case(bot_name)
                || e.display_name.eq_ignore_ascii_case(bot_name))
    }) {
        return (ev.activity, ev.task.clone());
    }
    if let Some(belief) = state.belief_snapshot.active_sessions.values().find(|s| {
        let (etype, eid, dname) = classify_session_entity(&s.session_id);
        let base_eid = strip_session_instance_suffix(&eid);
        let base_dname = strip_session_instance_suffix(&dname);
        etype == EntityType::Bot
            && (base_eid.eq_ignore_ascii_case(bot_name)
                || base_dname.eq_ignore_ascii_case(bot_name))
    }) {
        return (
            activity_from_belief(belief, bot_name),
            belief.summary.clone(),
        );
    }
    if matches!(&state.active_entity, WorkspaceEntity::Bot { id } if id.eq_ignore_ascii_case(bot_name))
        && state.is_running
    {
        return (ActivityState::Working, None);
    }
    (ActivityState::Standby, None)
}

fn render_workspace_header(frame: &mut Frame, area: Rect, state: &TuiState) {
    if area.width < 8 || area.height < 2 {
        return;
    }
    let theme = &state.theme;
    let max_w = area.width as usize;
    let mut lines: Vec<Line<'static>> = Vec::new();

    match &state.active_entity {
        WorkspaceEntity::Session { .. } => return,
        WorkspaceEntity::Agent { id } => {
            let display_name = state
                .entity_activities
                .get(id)
                .map(|e| e.display_name.clone())
                .unwrap_or_else(|| classify_session_entity(id).2);
            let (activity, task) = resolve_agent_activity(state, id, &display_name);
            let active = activity.is_active();
            let act_color = activity_color(activity, theme);
            let sym = ClaudeSpinner::frame_for_tick(state.tick_count, active, state.reduced_motion)
                .unwrap_or("◇");

            let mut row0 = vec![
                Span::styled(format!("{sym} "), Style::default().fg(act_color)),
                Span::styled(
                    format!("Agent · {}", truncate_str(&display_name, max_w / 2)),
                    Style::default().fg(theme.text).add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    format!("   {}", activity.label()),
                    Style::default().fg(act_color),
                ),
            ];
            if state.active_entity_removed {
                row0.push(Span::styled(
                    "  [removed]",
                    Style::default()
                        .fg(theme.error)
                        .add_modifier(Modifier::BOLD),
                ));
            }
            lines.push(Line::from(row0));

            let subline = match task.as_deref().map(str::trim).filter(|t| !t.is_empty()) {
                Some(t) => format!("Task: {t}"),
                None => format!("Session: {id}"),
            };
            lines.push(Line::from(Span::styled(
                truncate_str(&subline, max_w),
                Style::default().fg(theme.text_muted),
            )));
        }
        WorkspaceEntity::Bot { id } => {
            let bot = state
                .runtime_info
                .bot_details
                .iter()
                .find(|b| b.name.eq_ignore_ascii_case(id))
                .cloned()
                .or_else(|| {
                    state
                        .runtime_info
                        .bots
                        .iter()
                        .find(|(n, _)| n.eq_ignore_ascii_case(id))
                        .map(|(name, role)| crate::TuiBotInfo {
                            name: name.clone(),
                            role: role.clone(),
                            ..Default::default()
                        })
                })
                .unwrap_or_else(|| crate::TuiBotInfo {
                    name: id.clone(),
                    ..Default::default()
                });
            let (activity, _task) = resolve_bot_activity(state, &bot.name);
            let active = activity.is_active();
            let act_color = activity_color(activity, theme);
            let sym = ClaudeSpinner::frame_for_tick(state.tick_count, active, state.reduced_motion)
                .unwrap_or("⚙");

            let mut row0 = vec![
                Span::styled(format!("{sym} "), Style::default().fg(act_color)),
                Span::styled(
                    format!("Bot · {}", bot.name),
                    Style::default().fg(theme.text).add_modifier(Modifier::BOLD),
                ),
            ];
            if !bot.role.trim().is_empty() {
                row0.push(Span::styled(
                    format!("  ·  {}", bot.role.trim()),
                    Style::default().fg(theme.text_muted),
                ));
            }
            row0.push(Span::styled(
                format!("   {}", activity.label()),
                Style::default().fg(act_color),
            ));
            if state.active_entity_removed {
                row0.push(Span::styled(
                    "  [removed]",
                    Style::default()
                        .fg(theme.error)
                        .add_modifier(Modifier::BOLD),
                ));
            }
            lines.push(Line::from(row0));

            let model_name = bot
                .preferred_model
                .as_deref()
                .filter(|m| !m.trim().is_empty())
                .unwrap_or(&state.model_label);
            let tools_part = if bot.allowed_tools.is_empty() {
                String::new()
            } else {
                format!(" · Tools: {}", bot.allowed_tools.join(", "))
            };
            let meta = format!(
                "Model: {model_name}{}  ·  {} · /new · /sessions",
                tools_part, state.session_id
            );
            lines.push(Line::from(Span::styled(
                truncate_str(&meta, max_w),
                Style::default().fg(theme.text_muted),
            )));
        }
        WorkspaceEntity::Hive { id } => {
            let hive = state
                .runtime_info
                .hive_details
                .iter()
                .find(|h| h.id == *id || h.name.eq_ignore_ascii_case(id))
                .cloned()
                .or_else(|| {
                    state
                        .runtime_info
                        .hives
                        .iter()
                        .find(|(n, _)| n.eq_ignore_ascii_case(id))
                        .map(|(name, _)| crate::TuiHiveInfo {
                            id: id.clone(),
                            name: name.clone(),
                            ..Default::default()
                        })
                })
                .unwrap_or_else(|| crate::TuiHiveInfo {
                    id: id.clone(),
                    name: id.clone(),
                    ..Default::default()
                });
            let hive_active = is_hive_active(state, &hive.id, &hive.name, &hive.members);
            let plasma_spans = PlasmaIndicator::new(&hive.id, 6).render_spans(
                state.tick_count,
                hive_active,
                state.reduced_motion,
            );
            let mut row0 = vec![Span::styled(
                format!("Hive · {}", hive.name),
                Style::default()
                    .fg(theme.accent)
                    .add_modifier(Modifier::BOLD),
            )];
            if !plasma_spans.is_empty() {
                row0.push(Span::raw("  "));
                row0.extend(plasma_spans);
            }
            row0.push(Span::styled(
                format!("  ·  {} · /new · /sessions", state.session_id),
                Style::default().fg(theme.text_muted),
            ));
            if state.active_entity_removed {
                row0.push(Span::styled(
                    "  [removed]",
                    Style::default()
                        .fg(theme.error)
                        .add_modifier(Modifier::BOLD),
                ));
            }
            lines.push(Line::from(row0));

            if !hive.description.trim().is_empty() {
                lines.push(Line::from(Span::styled(
                    truncate_str(hive.description.trim(), max_w),
                    Style::default().fg(theme.text_muted),
                )));
            }

            if !hive.members.is_empty() {
                let mut chip_spans = Vec::new();
                let mut used = 0usize;
                for (idx, (m_name, m_kind)) in hive.members.iter().enumerate() {
                    let norm_kind = if m_kind.eq_ignore_ascii_case("subagent") {
                        "agent".to_owned()
                    } else {
                        m_kind.replace("subagent", "agent")
                    };
                    let (m_act, _) = if norm_kind.starts_with("bot") {
                        resolve_bot_activity(state, m_name)
                    } else {
                        resolve_agent_activity(state, m_name, m_name)
                    };
                    let spin = ClaudeSpinner::frame_for_tick(
                        state.tick_count,
                        m_act.is_active(),
                        state.reduced_motion,
                    );
                    let chip = if let Some(g) = spin {
                        format!("{g} @{m_name} · {norm_kind} · {}", m_act.label())
                    } else {
                        format!("@{m_name} · {norm_kind} · {}", m_act.label())
                    };
                    let gap = usize::from(idx > 0) * 2;
                    if used + gap + chip.width() > max_w {
                        break;
                    }
                    if idx > 0 {
                        chip_spans.push(Span::raw("  "));
                        used += 2;
                    }
                    let fg = if m_act.is_active() {
                        theme.primary
                    } else if norm_kind.starts_with("bot") {
                        theme.secondary
                    } else {
                        theme.info
                    };
                    chip_spans.push(Span::styled(
                        chip.clone(),
                        Style::default().fg(fg).bg(theme.bg_element),
                    ));
                    used += chip.width();
                }
                if !chip_spans.is_empty() {
                    lines.push(Line::from(chip_spans));
                }
            }
        }
    }

    lines.push(Line::from(Span::styled(
        "─".repeat(max_w),
        Style::default().fg(theme.border),
    )));
    frame.render_widget(Paragraph::new(lines), area);
}

fn apply_sidebar_row_bg(
    line: Line<'static>,
    bg: Color,
    max_w: usize,
    preserve_plasma_bg: bool,
) -> Line<'static> {
    let mut used = 0usize;
    let mut spans: Vec<Span<'static>> = line
        .spans
        .into_iter()
        .map(|mut s| {
            used += s.content.width();
            if preserve_plasma_bg && s.style.bg == Some(crate::plasma::PLASMA_BG) {
                s
            } else {
                s.style = s.style.bg(bg);
                s
            }
        })
        .collect();
    if used < max_w {
        spans.push(Span::styled(
            " ".repeat(max_w - used),
            Style::default().bg(bg),
        ));
    }
    Line::from(spans)
}

fn sidebar_row_highlight(state: &TuiState, target: &SidebarHitTarget) -> Option<Color> {
    let is_selected = match (&state.active_entity, target) {
        (WorkspaceEntity::Agent { id: a }, SidebarHitTarget::Agent { id: b, .. }) => a == b,
        (WorkspaceEntity::Bot { id: a }, SidebarHitTarget::Bot { id: b, .. }) => {
            a.eq_ignore_ascii_case(b)
        }
        (WorkspaceEntity::Hive { id: a }, SidebarHitTarget::Hive { id: b, .. }) => {
            a == b || a.eq_ignore_ascii_case(b)
        }
        _ => false,
    };
    if is_selected {
        return Some(state.theme.action_focused_bg);
    }
    if state.hovered_sidebar.as_ref() == Some(target) {
        return Some(state.theme.bg_element);
    }
    None
}

fn is_main_coordinator_agent(
    entity_id: &str,
    display_name: &str,
    tabs: &[SessionTabState],
) -> bool {
    display_name.eq_ignore_ascii_case("vikram")
        || entity_id.starts_with("tui-")
        || entity_id.starts_with("ses-")
        || entity_id.starts_with("run-")
        || tabs.iter().any(|t| {
            matches!(t.entity, WorkspaceEntity::Session { .. }) && t.session_id == entity_id
        })
}

/// Builds the sidebar content rows paired with optional clickable [`SidebarHitTarget`] items.
pub(crate) fn build_sidebar_content(
    state: &TuiState,
    max_w: usize,
) -> Vec<(Line<'static>, Option<SidebarHitTarget>)> {
    let theme = &state.theme;
    let mut rows: Vec<(Line<'static>, Option<SidebarHitTarget>)> = Vec::new();
    let push = |rows: &mut Vec<(Line<'static>, Option<SidebarHitTarget>)>, line: Line<'static>| {
        rows.push((line, None));
    };
    let push_target = |rows: &mut Vec<(Line<'static>, Option<SidebarHitTarget>)>,
                       line: Line<'static>,
                       target: SidebarHitTarget,
                       preserve_plasma: bool| {
        let styled = if let Some(bg) = sidebar_row_highlight(state, &target) {
            apply_sidebar_row_bg(line, bg, max_w, preserve_plasma)
        } else {
            line
        };
        rows.push((styled, Some(target)));
    };

    // 1. AGENTS (dynamic spawned worker agents only; exclude main coordinator `vikram`)
    let mut agent_map: HashMap<String, (String, ActivityState, Option<String>)> = HashMap::new();
    for ev in state.entity_activities.values() {
        if ev.entity_type == EntityType::Agent
            && !is_main_coordinator_agent(&ev.entity_id, &ev.display_name, &state.tabs)
        {
            agent_map.insert(
                ev.entity_id.clone(),
                (ev.display_name.clone(), ev.activity, ev.task.clone()),
            );
        }
    }
    for belief in state.belief_snapshot.active_sessions.values() {
        let (etype, eid, mut dname) = classify_session_entity(&belief.session_id);
        if etype != EntityType::Agent {
            continue;
        }
        if agent_map.contains_key(&eid) {
            continue;
        }
        if is_idle_empty_session(belief) {
            continue;
        }
        let is_session_tab = state
            .tabs
            .iter()
            .any(|t| matches!(t.entity, WorkspaceEntity::Session { .. }) && t.session_id == eid);
        if dname == "vikram"
            && !eid.starts_with("tui-")
            && !eid.starts_with("ses-")
            && !eid.starts_with("run-")
            && !is_session_tab
        {
            dname = eid.clone();
        }
        if is_main_coordinator_agent(&eid, &dname, &state.tabs) {
            continue;
        }
        let act = activity_from_belief(belief, &dname);
        agent_map.insert(eid, (dname, act, belief.summary.clone()));
    }
    let mut agents: Vec<(String, String, ActivityState, Option<String>)> = agent_map
        .into_iter()
        .map(|(id, (name, act, task))| (id, name, act, task))
        .collect();
    agents.sort_by(|a, b| {
        let a_active = a.2.is_active();
        let b_active = b.2.is_active();
        b_active
            .cmp(&a_active)
            .then_with(|| a.1.cmp(&b.1))
            .then_with(|| a.0.cmp(&b.0))
    });

    if !agents.is_empty() {
        push(
            &mut rows,
            Line::from(Span::styled(
                "AGENTS",
                Style::default().fg(theme.text).add_modifier(Modifier::BOLD),
            )),
        );
        for (entity_id, display_name, activity, task) in agents.iter().take(8) {
            let active = activity.is_active();
            let act_color = activity_color(*activity, theme);
            let spinner =
                ClaudeSpinner::frame_for_tick(state.tick_count, active, state.reduced_motion);
            let target = SidebarHitTarget::Agent {
                id: entity_id.clone(),
                name: display_name.clone(),
            };
            let name_style = if active {
                Style::default().fg(theme.text)
            } else {
                Style::default().fg(theme.text_muted)
            };
            let name_spans = if let Some(glyph) = spinner {
                vec![
                    Span::styled(format!("{glyph} "), Style::default().fg(act_color)),
                    Span::styled(
                        truncate_str(display_name, max_w.saturating_sub(2)),
                        name_style,
                    ),
                ]
            } else {
                vec![
                    Span::raw("  "),
                    Span::styled(
                        truncate_str(display_name, max_w.saturating_sub(2)),
                        name_style,
                    ),
                ]
            };
            push_target(&mut rows, Line::from(name_spans), target.clone(), false);

            let detail = match task.as_deref().map(str::trim).filter(|t| !t.is_empty()) {
                Some(t) if active => format!("{} · {t}", activity.label()),
                _ => activity.label().to_owned(),
            };
            let status_color = if active {
                dim_color(act_color, 0.85)
            } else if matches!(activity, ActivityState::Standby) {
                theme.text_muted
            } else {
                act_color
            };
            push_target(
                &mut rows,
                Line::from(vec![
                    Span::styled("    -> ", Style::default().fg(theme.text_muted)),
                    Span::styled(
                        truncate_str(&detail, max_w.saturating_sub(7)),
                        Style::default().fg(status_color),
                    ),
                ]),
                target,
                false,
            );
        }
        push(&mut rows, Line::default());
    }

    // 2. BOTS (registered bots merged with live EntityType::Bot activity)
    let mut bot_names: Vec<String> = Vec::new();
    let mut seen_bots: HashSet<String> = HashSet::new();
    for b in &state.runtime_info.bot_details {
        let key = b.name.to_ascii_lowercase();
        if seen_bots.insert(key) {
            bot_names.push(b.name.clone());
        }
    }
    for (name, _) in &state.runtime_info.bots {
        let key = name.to_ascii_lowercase();
        if seen_bots.insert(key) {
            bot_names.push(name.clone());
        }
    }
    for ev in state.entity_activities.values() {
        if ev.entity_type == EntityType::Bot {
            let key = ev.display_name.to_ascii_lowercase();
            if seen_bots.insert(key) {
                bot_names.push(ev.display_name.clone());
            }
        }
    }
    for belief in state.belief_snapshot.active_sessions.values() {
        let (etype, eid, _) = classify_session_entity(&belief.session_id);
        if etype == EntityType::Bot {
            let base = strip_session_instance_suffix(&eid).to_owned();
            let key = base.to_ascii_lowercase();
            if seen_bots.insert(key) {
                bot_names.push(base);
            }
        }
    }

    let mut bot_entries: Vec<(String, ActivityState, Option<String>)> = bot_names
        .into_iter()
        .map(|name| {
            let (act, task) = resolve_bot_activity(state, &name);
            (name, act, task)
        })
        .collect();
    bot_entries.sort_by(|a, b| {
        b.1.is_active()
            .cmp(&a.1.is_active())
            .then_with(|| a.0.cmp(&b.0))
    });

    if !bot_entries.is_empty() {
        push(
            &mut rows,
            Line::from(Span::styled(
                "BOTS",
                Style::default().fg(theme.text).add_modifier(Modifier::BOLD),
            )),
        );
        for (bot_name, activity, task) in bot_entries.iter().take(8) {
            let active = activity.is_active();
            let act_color = activity_color(*activity, theme);
            let spinner =
                ClaudeSpinner::frame_for_tick(state.tick_count, active, state.reduced_motion);
            let target = SidebarHitTarget::Bot {
                id: bot_name.clone(),
                name: bot_name.clone(),
            };
            let name_style = if active {
                Style::default().fg(theme.text)
            } else {
                Style::default().fg(theme.text_muted)
            };
            let name_spans = if let Some(glyph) = spinner {
                vec![
                    Span::styled(format!("{glyph} "), Style::default().fg(act_color)),
                    Span::styled(truncate_str(bot_name, max_w.saturating_sub(2)), name_style),
                ]
            } else {
                vec![
                    Span::raw("  "),
                    Span::styled(truncate_str(bot_name, max_w.saturating_sub(2)), name_style),
                ]
            };
            push_target(&mut rows, Line::from(name_spans), target.clone(), false);

            let detail = match task.as_deref().map(str::trim).filter(|t| !t.is_empty()) {
                Some(t) if active => format!("{} · {t}", activity.label()),
                _ => activity.label().to_owned(),
            };
            let status_color = if active {
                dim_color(act_color, 0.85)
            } else {
                theme.text_muted
            };
            push_target(
                &mut rows,
                Line::from(vec![
                    Span::styled("    -> ", Style::default().fg(theme.text_muted)),
                    Span::styled(
                        truncate_str(&detail, max_w.saturating_sub(7)),
                        Style::default().fg(status_color),
                    ),
                ]),
                target,
                false,
            );
        }
        push(&mut rows, Line::default());
    }

    // 3. HIVES (Hive names ONLY on a single row; PlasmaIndicator beside name ONLY when active)
    struct SidebarHiveItem<'a> {
        id: &'a str,
        name: &'a str,
        members: &'a [(String, String)],
    }
    let mut hive_items: Vec<SidebarHiveItem<'_>> = Vec::new();
    let mut seen_hives: HashSet<String> = HashSet::new();
    for h in &state.runtime_info.hive_details {
        seen_hives.insert(h.name.to_ascii_lowercase());
        hive_items.push(SidebarHiveItem {
            id: &h.id,
            name: &h.name,
            members: &h.members,
        });
    }
    for (name, _) in &state.runtime_info.hives {
        if seen_hives.insert(name.to_ascii_lowercase()) {
            hive_items.push(SidebarHiveItem {
                id: name,
                name,
                members: &[],
            });
        }
    }

    if !hive_items.is_empty() {
        push(
            &mut rows,
            Line::from(Span::styled(
                "HIVES",
                Style::default().fg(theme.text).add_modifier(Modifier::BOLD),
            )),
        );
        for hive in hive_items.iter().take(8) {
            let active = is_hive_active(state, hive.id, hive.name, hive.members);
            let plasma_spans = PlasmaIndicator::new(hive.id, 6).render_spans(
                state.tick_count,
                active,
                state.reduced_motion,
            );
            let plasma_w = plasma_spans.len();
            let name_budget = if plasma_w > 0 {
                max_w.saturating_sub(2 + 1 + plasma_w)
            } else {
                max_w.saturating_sub(2)
            };
            let name_trunc = truncate_str(hive.name, name_budget);
            let mut spans = vec![
                Span::raw("  "),
                Span::styled(name_trunc.clone(), Style::default().fg(theme.text)),
            ];
            if plasma_w > 0 {
                let gap = max_w
                    .saturating_sub(2 + name_trunc.width() + plasma_w)
                    .max(1);
                spans.push(Span::raw(" ".repeat(gap)));
                spans.extend(plasma_spans);
            }
            push_target(
                &mut rows,
                Line::from(spans),
                SidebarHitTarget::Hive {
                    id: hive.id.to_owned(),
                    name: hive.name.to_owned(),
                },
                true,
            );
        }
        push(&mut rows, Line::default());
    }

    // 4. Session Summary & Context (secondary, below AGENTS / BOTS / HIVES)
    let my_belief = state.belief_snapshot.active_sessions.get(&state.session_id);

    let total_context_tokens = state.usage.prompt_tokens();
    let context_window = state.context_window.max(1);
    let pct = (total_context_tokens as f64 / context_window as f64) * 100.0;
    let cost_text = match estimate_cost_usd(&state.pricing, &state.model_label, &state.usage) {
        Some(cost) => format!("${cost:.4}"),
        None => "unpriced".to_owned(),
    };
    let stat_line = |label: &'static str, value: String, suffix: String| {
        Line::from(vec![
            Span::styled(label, Style::default().fg(theme.text_muted)),
            Span::styled(value, Style::default().fg(theme.text)),
            Span::styled(suffix, Style::default().fg(theme.text_muted)),
        ])
    };
    push(
        &mut rows,
        stat_line(
            "Context ",
            format!(
                "{}/{}",
                format_tokens(total_context_tokens),
                format_tokens(context_window)
            ),
            format!(" ({pct:.1}%)"),
        ),
    );
    push(
        &mut rows,
        Line::from(vec![
            Span::styled("In ", Style::default().fg(theme.text_muted)),
            Span::styled(
                format_tokens(state.usage.input_tokens),
                Style::default().fg(theme.text),
            ),
            Span::styled("  Out ", Style::default().fg(theme.text_muted)),
            Span::styled(
                format_tokens(state.usage.output_tokens),
                Style::default().fg(theme.text),
            ),
        ]),
    );
    push(
        &mut rows,
        stat_line(
            "Rsn ",
            format_tokens(state.usage.reasoning_tokens),
            format!("  Cache {:.1}%", state.usage.cache_read_rate_pct()),
        ),
    );
    push(
        &mut rows,
        stat_line(
            "Total ",
            format_tokens(state.usage.total_tokens()),
            format!("  Steps {}", state.steps),
        ),
    );
    push(&mut rows, stat_line("Cost ", cost_text, String::new()));
    let mut active_tools: Vec<String> = my_belief
        .map(|b| b.active_tools.clone())
        .unwrap_or_default();
    if active_tools.is_empty() {
        for row in &state.transcript {
            if let TranscriptRow::InlineTool {
                tool,
                status: ToolRowStatus::Running,
                ..
            } = row
            {
                active_tools.push(tool.clone());
            }
        }
    }
    if !active_tools.is_empty() {
        push(&mut rows, Line::default());
        push(
            &mut rows,
            Line::from(Span::styled(
                "Active Tools",
                Style::default().fg(theme.text).add_modifier(Modifier::BOLD),
            )),
        );
        let spin = ClaudeSpinner::frame_for_tick(state.tick_count, true, state.reduced_motion)
            .unwrap_or("✳");
        for t in active_tools.iter().take(2) {
            push(
                &mut rows,
                Line::from(vec![
                    Span::styled(format!("{spin} "), Style::default().fg(theme.primary)),
                    Span::styled(truncate_str(t, max_w - 2), Style::default().fg(theme.text)),
                ]),
            );
        }
    }
    push(&mut rows, Line::default());

    // 5. Awakeables badge
    let awk_count = state.belief_snapshot.pending_awakeables.len();
    if awk_count > 0 {
        push(
            &mut rows,
            Line::from(vec![
                Span::styled(
                    "Awakeables ",
                    Style::default().fg(theme.text).add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    format!(" {awk_count} "),
                    Style::default()
                        .fg(theme.bg_base)
                        .bg(theme.warning)
                        .add_modifier(Modifier::BOLD),
                ),
            ]),
        );
        for awk in state.belief_snapshot.pending_awakeables.iter().take(3) {
            let label = format!("⏳ {} ({})", awk.label, awk.awakeable_id);
            push(
                &mut rows,
                Line::from(Span::styled(
                    truncate_str(&label, max_w),
                    Style::default().fg(theme.text_muted),
                )),
            );
        }
        push(&mut rows, Line::default());
    }

    // 6. Live Viewport header / Extensions
    if let Some(vp) = &state.live_viewport {
        push_target(
            &mut rows,
            Line::from(vec![
                Span::styled(
                    format!("Live {} ", vp.kind.label()),
                    Style::default()
                        .fg(theme.accent)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    truncate_str(&vp.title, max_w.saturating_sub(14)),
                    Style::default().fg(theme.text),
                ),
            ]),
            SidebarHitTarget::LiveViewport,
            false,
        );
        let proto = state.viewport_gfx.protocol_label();
        let hint = if let Some((w, h)) = vp.source_dims {
            format!("{w}x{h} · {proto} · Ctrl+L zoom")
        } else {
            format!("{proto} · Ctrl+L zoom")
        };
        push_target(
            &mut rows,
            Line::from(Span::styled(
                truncate_str(&hint, max_w),
                Style::default().fg(theme.info),
            )),
            SidebarHitTarget::LiveViewport,
            false,
        );
        if !vp.action.is_empty() {
            push_target(
                &mut rows,
                Line::from(Span::styled(
                    truncate_str(&vp.action, max_w),
                    Style::default().fg(theme.text_muted),
                )),
                SidebarHitTarget::LiveViewport,
                false,
            );
        }
    } else {
        let info = &state.runtime_info;
        let has_ext = !info.skills.is_empty()
            || !info.plugins.is_empty()
            || !info.mcp_servers.is_empty()
            || !info.cron_jobs.is_empty();
        if has_ext {
            push(
                &mut rows,
                Line::from(Span::styled(
                    "Extensions",
                    Style::default().fg(theme.text).add_modifier(Modifier::BOLD),
                )),
            );
            push(
                &mut rows,
                Line::from(Span::styled(
                    format!(
                        "Skills {} · Plugins {} · MCP {} · Cron {}",
                        info.skills.len(),
                        info.plugins.len(),
                        info.mcp_servers.len(),
                        info.cron_jobs.len()
                    ),
                    Style::default().fg(theme.text_muted),
                )),
            );
        }
    }

    rows
}

/// Resolves terminal coordinates `(col, row)` inside the right sidebar to a clickable [`SidebarHitTarget`].
pub fn sidebar_click_target(
    state: &TuiState,
    col: u16,
    row: u16,
    viewport_width: u16,
    viewport_height: u16,
) -> Option<SidebarHitTarget> {
    if state.route != Route::Session || viewport_height < 2 || viewport_width < 6 {
        return None;
    }
    if let Some(vp_rect) = sidebar_viewport_image_rect(state, viewport_width, viewport_height)
        && col >= vp_rect.x
        && col < vp_rect.x + vp_rect.width
        && row >= vp_rect.y
        && row < vp_rect.y + vp_rect.height
    {
        return Some(SidebarHitTarget::LiveViewport);
    }
    let root_split = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(1), Constraint::Min(1)])
        .split(Rect::new(0, 0, viewport_width, viewport_height));
    let areas = compute_session_areas(root_split[1], state);
    let sb_area = areas.sidebar?;
    let inner = Rect {
        x: sb_area.x + 2,
        y: sb_area.y + 1,
        width: sb_area.width.saturating_sub(4),
        height: sb_area.height.saturating_sub(2),
    };
    if inner.width == 0 || inner.height == 0 {
        return None;
    }
    let body_h = inner.height.saturating_sub(2);
    if col < sb_area.x
        || col >= sb_area.x + sb_area.width
        || row < inner.y
        || row >= inner.y + body_h
    {
        return None;
    }

    let max_w = inner.width as usize;
    let items = build_sidebar_content(state, max_w);
    let max_text_lines = if state.live_viewport.is_some() {
        (items.len() as u16).min(body_h.saturating_sub(2)) as usize
    } else {
        body_h as usize
    };
    let line_idx = (row - inner.y) as usize;
    if line_idx >= max_text_lines {
        return None;
    }
    items.get(line_idx).and_then(|(_, target)| target.clone())
}

fn sidebar_viewport_rect_for_inner(inner: Rect, text_line_count: usize) -> Option<(u16, Rect)> {
    if inner.width == 0 || inner.height <= 2 {
        return None;
    }
    let body_h = inner.height.saturating_sub(2);
    let used_text_h = (text_line_count as u16).min(body_h.saturating_sub(2));
    let vp_h = body_h
        .saturating_sub(used_text_h)
        .min(LIVE_VIEWPORT_SIDEBAR_ROWS as u16);
    if vp_h == 0 {
        return None;
    }
    Some((
        used_text_h,
        Rect {
            x: inner.x,
            y: inner.y + used_text_h,
            width: inner.width,
            height: vp_h,
        },
    ))
}

pub(crate) fn sidebar_viewport_image_rect(
    state: &TuiState,
    viewport_width: u16,
    viewport_height: u16,
) -> Option<Rect> {
    if state.route != Route::Session || state.live_viewport.is_none() || state.dialog.is_some() {
        return None;
    }
    let root_split = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(1), Constraint::Min(1)])
        .split(Rect::new(0, 0, viewport_width, viewport_height));
    let areas = compute_session_areas(root_split[1], state);
    let sb_area = areas.sidebar?;
    let inner = Rect {
        x: sb_area.x + 2,
        y: sb_area.y + 1,
        width: sb_area.width.saturating_sub(4),
        height: sb_area.height.saturating_sub(2),
    };
    if inner.width == 0 || inner.height <= 2 {
        return None;
    }
    let text_line_count = build_sidebar_content(state, inner.width as usize).len();
    sidebar_viewport_rect_for_inner(inner, text_line_count).map(|(_, rect)| rect)
}

fn render_sidebar(frame: &mut Frame, area: Rect, state: &TuiState) {
    let theme = &state.theme;
    fill_rect(
        frame,
        area,
        Style::default().fg(theme.text).bg(theme.bg_panel),
    );

    let inner = Rect {
        x: area.x + 2,
        y: area.y + 1,
        width: area.width.saturating_sub(4),
        height: area.height.saturating_sub(2),
    };
    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let max_w = inner.width as usize;
    let mut lines: Vec<Line<'static>> = build_sidebar_content(state, max_w)
        .into_iter()
        .map(|(line, _)| line)
        .collect();

    // Reserve bottom 2 lines of sidebar for cwd + git branch footer.
    let body_h = inner.height.saturating_sub(2);
    let (max_text_lines, vp_rect_opt) = if state.live_viewport.is_some() {
        if let Some((used_text_h, vp_rect)) = sidebar_viewport_rect_for_inner(inner, lines.len()) {
            (used_text_h as usize, Some(vp_rect))
        } else {
            (
                (lines.len() as u16).min(body_h.saturating_sub(2)) as usize,
                None,
            )
        }
    } else {
        (body_h as usize, None)
    };
    lines.truncate(max_text_lines);
    let text_rect = Rect {
        x: inner.x,
        y: inner.y,
        width: inner.width,
        height: max_text_lines as u16,
    };
    frame.render_widget(Paragraph::new(lines), text_rect);

    if let Some(vp) = &state.live_viewport
        && let Some(vp_rect) = vp_rect_opt
        && state.dialog.is_none()
    {
        if let Some(proto) = state.viewport_gfx.cached_protocol(
            ViewportSlot::Sidebar,
            vp.frame_id,
            vp_rect.width,
            vp_rect.height,
        ) {
            frame.render_widget(TerminalImage::new(proto), vp_rect);
        } else {
            let vp_lines = render_live_viewport_lines(vp, max_w, vp_rect.height as usize);
            frame.render_widget(Paragraph::new(vp_lines), vp_rect);
        }
    }

    if inner.height >= 2 {
        let footer_rect = Rect {
            x: inner.x,
            y: inner.y + inner.height - 2,
            width: inner.width,
            height: 2,
        };
        let cwd = format_short_path(&state.workspace_root);
        let branch = state
            .git_branch
            .as_deref()
            .map(|b| format!("⎇ {b}"))
            .unwrap_or_else(|| "no git".to_string());
        let footer_lines = vec![
            Line::from(Span::styled(
                truncate_str(&cwd, max_w),
                Style::default().fg(theme.text_muted),
            )),
            Line::from(Span::styled(
                truncate_str(&branch, max_w),
                Style::default().fg(theme.info),
            )),
        ];
        frame.render_widget(Paragraph::new(footer_lines), footer_rect);
    }
}

fn composer_height(state: &TuiState, _width: u16) -> u16 {
    if let Some(perm) = &state.pending_approval {
        let base = 5u16; // top + header + tool/preview + pills + bottom lip
        if perm.reject_reason.is_some() {
            return base + 1;
        }
        return base;
    }
    let chips_row =
        u16::from(!state.prompt.pasted_chips.is_empty() || !state.pending_images.is_empty());
    let text_rows = state.prompt.lines.len().clamp(1, 5) as u16;
    // top pad (1) + chips (0|1) + text_rows + metadata row (1) + half-cell bottom lip (1)
    1 + chips_row + text_rows + 1 + 1
}

fn render_composer(frame: &mut Frame, area: Rect, state: &TuiState) {
    if area.width < 6 || area.height < 4 {
        return;
    }
    let theme = &state.theme;
    let accent = theme.primary;
    let bg = theme.bg_panel;

    // Paint panel area excluding bottom lip row.
    let body_h = area.height.saturating_sub(1);
    let panel_rect = Rect {
        x: area.x,
        y: area.y,
        width: area.width,
        height: body_h,
    };
    fill_rect(frame, panel_rect, Style::default().fg(theme.text).bg(bg));

    let mut row_y = area.y;

    // Row 0: top inner padding with ┃ accent.
    render_composer_gutter(frame, area.x, row_y, accent, bg);
    row_y += 1;

    // Optional chips row (pasted text + attached images).
    if (!state.prompt.pasted_chips.is_empty() || !state.pending_images.is_empty())
        && row_y < area.y + body_h - 1
    {
        render_composer_gutter(frame, area.x, row_y, accent, bg);
        let mut chips_text: Vec<Span<'static>> = state
            .prompt
            .pasted_chips
            .iter()
            .flat_map(|(label, _)| {
                vec![
                    Span::styled(
                        format!(" {label} "),
                        Style::default().fg(theme.info).bg(theme.bg_element),
                    ),
                    Span::styled(" ", Style::default().bg(bg)),
                ]
            })
            .collect();
        for (filename, _) in &state.pending_images {
            chips_text.push(Span::styled(
                format!(" [img: {filename}] "),
                Style::default().fg(theme.accent).bg(theme.bg_element),
            ));
            chips_text.push(Span::styled(" ", Style::default().bg(bg)));
        }
        frame.render_widget(
            Paragraph::new(Line::from(chips_text)),
            Rect {
                x: area.x + 3,
                y: row_y,
                width: area.width.saturating_sub(4),
                height: 1,
            },
        );
        row_y += 1;
    }

    // Prompt text rows.
    let meta_y = area.y + body_h - 1;
    let avail_text_rows = meta_y.saturating_sub(row_y) as usize;
    let cursor_row = state.prompt.cursor_row;
    let first_visible = if cursor_row >= avail_text_rows {
        cursor_row + 1 - avail_text_rows
    } else {
        0
    };

    let show_placeholder = state.prompt.is_empty() && !state.prompt.shell_mode;
    for vis_idx in 0..avail_text_rows {
        let y = row_y + vis_idx as u16;
        render_composer_gutter(frame, area.x, y, accent, bg);
        let line_idx = first_visible + vis_idx;
        if let Some(line_str) = state.prompt.lines.get(line_idx) {
            let prefix = if state.prompt.shell_mode && line_idx == 0 {
                "$ "
            } else {
                ""
            };
            let content_rect = Rect {
                x: area.x + 3,
                y,
                width: area.width.saturating_sub(4),
                height: 1,
            };
            if show_placeholder && line_idx == 0 {
                frame.render_widget(
                    Paragraph::new(Span::styled(
                        "Ask anything... \"@\" for files, \"/\" for commands",
                        Style::default().fg(theme.text_muted).bg(bg),
                    )),
                    content_rect,
                );
            } else {
                let mut spans = Vec::new();
                if !prefix.is_empty() {
                    spans.push(Span::styled(
                        prefix,
                        Style::default()
                            .fg(theme.warning)
                            .bg(bg)
                            .add_modifier(Modifier::BOLD),
                    ));
                }
                spans.push(Span::styled(
                    line_str.clone(),
                    Style::default().fg(theme.text).bg(bg),
                ));
                frame.render_widget(Paragraph::new(Line::from(spans)), content_rect);
            }

            if line_idx == cursor_row && state.dialog.is_none() && state.pending_approval.is_none()
            {
                let before: String = line_str.chars().take(state.prompt.cursor_col).collect();
                let cx = area.x + 3 + prefix.width() as u16 + before.width() as u16;
                let clamped_cx = cx.min(area.x + area.width.saturating_sub(2));
                frame.set_cursor_position((clamped_cx, y));
            }
        }
    }

    // PromptMetadataRow: `<Permissions> · <model> <provider>`
    render_composer_gutter(frame, area.x, meta_y, accent, bg);
    let mut meta_spans = vec![
        Span::styled(
            state.permission_posture.label(),
            Style::default()
                .fg(accent)
                .bg(bg)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(" · ", Style::default().fg(theme.text_muted).bg(bg)),
        Span::styled(
            state.model_label.clone(),
            Style::default().fg(theme.text).bg(bg),
        ),
        Span::styled(
            format!(" {}", state.provider_label),
            Style::default().fg(theme.text_muted).bg(bg),
        ),
    ];
    if state.prompt.shell_mode {
        meta_spans.push(Span::styled(
            " · SHELL",
            Style::default()
                .fg(theme.warning)
                .bg(bg)
                .add_modifier(Modifier::BOLD),
        ));
    }
    frame.render_widget(
        Paragraph::new(Line::from(meta_spans)),
        Rect {
            x: area.x + 3,
            y: meta_y,
            width: area.width.saturating_sub(4),
            height: 1,
        },
    );

    // Bottom half-cell lip `╹▀▀▀...`
    render_half_cell_lip(
        frame,
        area.x,
        area.y + area.height - 1,
        area.width,
        accent,
        bg,
        theme.bg_base,
    );
}

fn render_composer_gutter(frame: &mut Frame, x: u16, y: u16, accent: Color, bg: Color) {
    let buf = frame.buffer_mut();
    if let Some(cell) = buf.cell_mut((x, y)) {
        cell.set_char('┃').set_fg(accent).set_bg(bg);
    }
}

fn render_half_cell_lip(
    frame: &mut Frame,
    x: u16,
    y: u16,
    width: u16,
    accent: Color,
    panel_bg: Color,
    base_bg: Color,
) {
    let buf = frame.buffer_mut();
    if let Some(cell) = buf.cell_mut((x, y)) {
        cell.set_char('╹').set_fg(accent).set_bg(base_bg);
    }
    for dx in 1..width {
        if let Some(cell) = buf.cell_mut((x + dx, y)) {
            cell.set_char('▀').set_fg(panel_bg).set_bg(base_bg);
        }
    }
}

fn render_permission_prompt(
    frame: &mut Frame,
    area: Rect,
    state: &TuiState,
    perm: &InlinePermissionState,
) {
    if area.width < 12 || area.height < 5 {
        return;
    }
    let theme = &state.theme;
    let bg = theme.bg_panel;
    let accent = theme.warning;
    let body_h = area.height.saturating_sub(1);
    fill_rect(
        frame,
        Rect {
            x: area.x,
            y: area.y,
            width: area.width,
            height: body_h,
        },
        Style::default().fg(theme.text).bg(bg),
    );

    for dy in 0..body_h {
        render_composer_gutter(frame, area.x, area.y + dy, accent, bg);
    }

    let inner_w = area.width.saturating_sub(4);
    let content_x = area.x + 3;

    // Row 0: △ Permission required
    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled(
                "△ Permission required",
                Style::default()
                    .fg(theme.warning)
                    .bg(bg)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!("  ·  {}", perm.tool),
                Style::default()
                    .fg(theme.text)
                    .bg(bg)
                    .add_modifier(Modifier::BOLD),
            ),
        ])),
        Rect {
            x: content_x,
            y: area.y,
            width: inner_w,
            height: 1,
        },
    );

    // Row 1: Preview
    frame.render_widget(
        Paragraph::new(Span::styled(
            truncate_str(&perm.preview.replace('\n', " "), inner_w as usize),
            Style::default().fg(theme.text_muted).bg(bg),
        )),
        Rect {
            x: content_x,
            y: area.y + 1,
            width: inner_w,
            height: 1,
        },
    );

    // Row 2: [ Allow once ]  [ Allow session ]  [ Reject ]  [ Always allow ] pills
    let pill_labels = ["Allow once", "Allow session", "Reject", "Always allow"];
    let mut pill_spans = Vec::new();
    for (idx, label) in pill_labels.iter().enumerate() {
        if idx > 0 {
            pill_spans.push(Span::styled("  ", Style::default().bg(bg)));
        }
        let selected = perm.selected_pill == idx;
        let (fg, pbg) = if selected {
            let fg_col = if idx == 2 { theme.error } else { theme.primary };
            (fg_col, theme.action_focused_bg)
        } else {
            (theme.text_muted, theme.bg_element)
        };
        let mut style = Style::default().fg(fg).bg(pbg);
        if selected {
            style = style.add_modifier(Modifier::BOLD);
        }
        pill_spans.push(Span::styled(format!("[ {label} ]"), style));
    }
    frame.render_widget(
        Paragraph::new(Line::from(pill_spans)),
        Rect {
            x: content_x,
            y: area.y + 2,
            width: inner_w,
            height: 1,
        },
    );

    // Row 3: Optional rejection feedback input or hint row
    if let Some(reason) = &perm.reject_reason {
        let prompt_str = format!("Reason (enter to deny): {reason}");
        frame.render_widget(
            Paragraph::new(Span::styled(
                truncate_str(&prompt_str, inner_w as usize),
                Style::default().fg(theme.error).bg(bg),
            )),
            Rect {
                x: content_x,
                y: area.y + 3,
                width: inner_w,
                height: 1,
            },
        );
        if state.dialog.is_none() {
            let cx =
                (content_x + "Reason (enter to deny): ".width() as u16 + reason.width() as u16)
                    .min(area.x + area.width.saturating_sub(2));
            frame.set_cursor_position((cx, area.y + 3));
        }
    } else if body_h >= 4 {
        frame.render_widget(
            Paragraph::new(Span::styled(
                truncate_str(
                    "←/→ select  enter confirm  1 once  2 session  3 reject  4 always",
                    inner_w as usize,
                ),
                Style::default().fg(theme.text_muted).bg(bg),
            )),
            Rect {
                x: content_x,
                y: area.y + 3,
                width: inner_w,
                height: 1,
            },
        );
    }

    render_half_cell_lip(
        frame,
        area.x,
        area.y + area.height - 1,
        area.width,
        accent,
        bg,
        theme.bg_base,
    );
}

fn autocomplete_popup_rect(anchor: Rect, item_count: usize) -> Option<Rect> {
    let max_visible = 10usize.min(anchor.y as usize);
    if max_visible == 0 || anchor.width < 12 {
        return None;
    }
    let visible_count = if item_count == 0 {
        1
    } else {
        item_count.min(max_visible)
    };
    let popup_h = visible_count as u16;
    Some(Rect {
        x: anchor.x,
        y: anchor.y - popup_h,
        width: anchor.width,
        height: popup_h,
    })
}

/// Resolves a terminal click `(col, row)` inside an active autocomplete popup into its item index.
pub fn autocomplete_click_target(
    state: &TuiState,
    col: u16,
    row: u16,
    viewport_width: u16,
    viewport_height: u16,
) -> Option<usize> {
    let popup = state.prompt.autocomplete.as_ref()?;
    if popup.items.is_empty() {
        return None;
    }
    let full = Rect::new(0, 0, viewport_width, viewport_height);
    let content_area = if full.height >= 2 {
        Rect::new(0, 1, full.width, full.height - 1)
    } else {
        full
    };
    let anchor = match state.route {
        Route::Home => home_prompt_rect(content_area, state),
        Route::Session => compute_session_areas(content_area, state).composer,
    };
    let popup_rect = autocomplete_popup_rect(anchor, popup.items.len())?;
    if col < popup_rect.x
        || col >= popup_rect.x + popup_rect.width
        || row < popup_rect.y
        || row >= popup_rect.y + popup_rect.height
    {
        return None;
    }
    let visible_count = popup_rect.height as usize;
    let selected = popup.selected.min(popup.items.len().saturating_sub(1));
    let window_start = (selected + 1).saturating_sub(visible_count);
    let idx = window_start + (row - popup_rect.y) as usize;
    (idx < popup.items.len()).then_some(idx)
}

fn render_autocomplete_popup(frame: &mut Frame, anchor: Rect, state: &TuiState) {
    let Some(popup) = &state.prompt.autocomplete else {
        return;
    };
    let Some(popup_rect) = autocomplete_popup_rect(anchor, popup.items.len()) else {
        return;
    };
    let theme = &state.theme;

    frame.render_widget(Clear, popup_rect);
    let max_w = popup_rect.width as usize;

    if popup.items.is_empty() {
        let msg = match popup.kind {
            AutocompleteKind::Command => "No matching commands",
            AutocompleteKind::File => "No matching files or skills",
        };
        let row_bg = theme.bg_raised_max;
        let msg_trunc = truncate_str(msg, max_w.saturating_sub(4));
        let pad = max_w.saturating_sub(3 + msg_trunc.width());
        let line = Line::from(vec![
            Span::styled("┃", Style::default().fg(theme.border).bg(row_bg)),
            Span::styled(" ", Style::default().bg(row_bg)),
            Span::styled(msg_trunc, Style::default().fg(theme.text_muted).bg(row_bg)),
            Span::styled(" ".repeat(pad), Style::default().bg(row_bg)),
            Span::styled("┃", Style::default().fg(theme.border).bg(theme.bg_base)),
        ]);
        frame.render_widget(Paragraph::new(vec![line]), popup_rect);
        return;
    }

    let visible_count = popup_rect.height as usize;
    let selected_idx = popup.selected.min(popup.items.len().saturating_sub(1));
    let window_start = (selected_idx + 1).saturating_sub(visible_count);

    let visible_items: Vec<(usize, &crate::state::AutocompleteItem)> = popup
        .items
        .iter()
        .enumerate()
        .skip(window_start)
        .take(visible_count)
        .collect();
    let label_col_w = visible_items
        .iter()
        .map(|(_, item)| item.label.width())
        .max()
        .unwrap_or(10)
        .min(max_w.saturating_sub(12) / 2)
        .saturating_add(2);

    let mut lines = Vec::with_capacity(visible_count);
    for (idx, item) in visible_items {
        let selected = idx == selected_idx;
        let row_bg = if selected {
            theme.action_focused_bg
        } else {
            theme.bg_raised_max
        };
        let rail_fg = if selected {
            theme.primary
        } else {
            theme.border
        };
        let label_style = if selected {
            Style::default()
                .fg(theme.text)
                .bg(row_bg)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(theme.text).bg(row_bg)
        };

        // `┃ ` (2) + aligned label column + detail + right pad + right `┃` (1)
        let inner_w = max_w.saturating_sub(3);
        let label = truncate_str(&item.label, label_col_w.min(inner_w));
        let col_gap = label_col_w
            .saturating_sub(label.width())
            .min(inner_w.saturating_sub(label.width()));
        let detail_budget = inner_w.saturating_sub(label.width() + col_gap + 1);
        let detail = if detail_budget >= 4 && !item.detail.is_empty() {
            truncate_str(&item.detail, detail_budget)
        } else {
            String::new()
        };
        let used = label.width() + col_gap + detail.width();
        let right_pad = inner_w.saturating_sub(used);

        let mut spans = vec![
            Span::styled("┃", Style::default().fg(rail_fg).bg(row_bg)),
            Span::styled(" ", Style::default().bg(row_bg)),
            Span::styled(label, label_style),
            Span::styled(" ".repeat(col_gap), Style::default().bg(row_bg)),
        ];
        if !detail.is_empty() {
            spans.push(Span::styled(
                detail,
                Style::default().fg(theme.text_muted).bg(row_bg),
            ));
        }
        spans.push(Span::styled(
            " ".repeat(right_pad),
            Style::default().bg(row_bg),
        ));
        spans.push(Span::styled(
            "┃",
            Style::default().fg(theme.border).bg(theme.bg_base),
        ));
        lines.push(Line::from(spans));
    }
    frame.render_widget(Paragraph::new(lines), popup_rect);
}

fn render_footer(frame: &mut Frame, area: Rect, state: &TuiState) {
    let theme = &state.theme;
    fill_rect(frame, area, Style::default().bg(theme.bg_base));

    let mode_color = theme.primary;
    let has_running_tool = state.transcript.iter().any(|r| {
        matches!(
            r,
            TranscriptRow::InlineTool {
                status: ToolRowStatus::Running,
                ..
            }
        )
    });

    let mut left_spans = vec![Span::raw(" ")];

    if state.is_running || has_running_tool {
        // 8-cell Knight Rider scanner with bloom alpha trail.
        for cell_idx in 0..SCANNER_CELLS {
            let dist = cell_idx.abs_diff(state.scanner_phase);
            let (glyph, color) = match dist {
                0 => ('■', mode_color),
                1 => ('■', dim_color(mode_color, 0.72)),
                2 => ('■', dim_color(mode_color, 0.36)),
                _ => ('⬝', dim_color(theme.text_muted, 0.45)),
            };
            left_spans.push(Span::styled(glyph.to_string(), Style::default().fg(color)));
        }
        left_spans.push(Span::raw(" "));
    }

    if state.esc_interrupt_armed() {
        left_spans.push(Span::styled(
            "esc again to interrupt",
            Style::default()
                .fg(theme.warning)
                .add_modifier(Modifier::BOLD),
        ));
    } else if state.is_running {
        left_spans.push(Span::styled(
            "ctrl+b bg   esc interrupt",
            Style::default().fg(theme.text_muted),
        ));
    }

    if state.leader_active() {
        left_spans.push(Span::styled(
            "  ^X leader [b/c/t/m/n/q]",
            Style::default()
                .fg(theme.accent)
                .add_modifier(Modifier::BOLD),
        ));
    }

    let hints_text = "ctrl+o hide thinking  tab permissions  ctrl+tab switch  ctrl+p commands ";
    let right_text = hints_text;

    let left_w: usize = left_spans.iter().map(|s| s.content.width()).sum();
    let right_w = right_text.width();
    let pad = (area.width as usize).saturating_sub(left_w + right_w);

    let mut all_spans = left_spans;
    all_spans.push(Span::raw(" ".repeat(pad)));
    all_spans.push(Span::styled(
        hints_text,
        Style::default().fg(theme.text_muted),
    ));

    frame.render_widget(Paragraph::new(Line::from(all_spans)), area);
}

fn apply_modal_scrim(frame: &mut Frame, area: Rect, theme: &ThemePalette) {
    let black = Color::Rgb(0, 0, 0);
    let scrim_bg_fallback = if theme.bg_base == Color::Reset {
        Color::Rgb(0x0d, 0x0f, 0x16)
    } else {
        theme.bg_base
    };
    let buf = frame.buffer_mut();
    for y in area.y..area.y + area.height {
        for x in area.x..area.x + area.width {
            if let Some(cell) = buf.cell_mut((x, y)) {
                let fg = match cell.fg {
                    Color::Reset => theme.text,
                    other => other,
                };
                let bg = match cell.bg {
                    Color::Reset => scrim_bg_fallback,
                    other => other,
                };
                cell.set_fg(rgb_tint(fg, black, 0.59))
                    .set_bg(rgb_tint(bg, black, 0.59));
            }
        }
    }
}

fn live_viewport_modal_outer_rect(area: Rect) -> Rect {
    let width = ((area.width as usize * 96) / 100)
        .max(36)
        .min(area.width.saturating_sub(2) as usize) as u16;
    let height = ((area.height as usize * 94) / 100)
        .max(12)
        .min(area.height.saturating_sub(2) as usize) as u16;
    Rect {
        x: area.x + area.width.saturating_sub(width) / 2,
        y: area.y + area.height.saturating_sub(height) / 2,
        width,
        height,
    }
}

pub(crate) fn live_viewport_modal_image_rect(
    viewport_width: u16,
    viewport_height: u16,
) -> Option<Rect> {
    if viewport_width < 10 || viewport_height < 8 {
        return None;
    }
    let rect = live_viewport_modal_outer_rect(Rect::new(0, 0, viewport_width, viewport_height));
    let inner = Rect {
        x: rect.x + 1,
        y: rect.y + 2,
        width: rect.width.saturating_sub(2),
        height: rect.height.saturating_sub(3),
    };
    if inner.width == 0 || inner.height == 0 {
        return None;
    }
    Some(inner)
}

fn render_dialog(frame: &mut Frame, area: Rect, state: &TuiState, dialog: &DialogState) {
    let theme = &state.theme;
    if let DialogState::LiveViewportModal {
        title,
        subtitle,
        image_path: _,
    } = dialog
    {
        let rect = live_viewport_modal_outer_rect(area);
        frame.render_widget(Clear, rect);
        fill_rect(
            frame,
            rect,
            Style::default().fg(theme.text).bg(theme.bg_panel),
        );
        if rect.width < 10 || rect.height < 8 {
            return;
        }
        let max_w = rect.width.saturating_sub(2) as usize;
        let proto_label = state.viewport_gfx.protocol_label();
        let zoom_suffix = if state.viewport_zoom > 1 {
            format!(" · {}x", state.viewport_zoom)
        } else {
            String::new()
        };
        let pause_suffix = if state.media_stream_paused {
            " · PAUSED"
        } else {
            ""
        };
        let dims_badge = state
            .live_viewport
            .as_ref()
            .and_then(|vp| vp.source_dims)
            .map(|(w, h)| format!("{w}x{h}{zoom_suffix} · {proto_label}{pause_suffix}"))
            .unwrap_or_else(|| format!("{proto_label}{zoom_suffix}{pause_suffix}"));
        let header_budget = max_w.saturating_sub(dims_badge.width() + 2);
        let title_trunc = truncate_str(title, header_budget);
        let header_line = Line::from(vec![
            Span::styled(" ", Style::default().bg(theme.bg_panel)),
            Span::styled(
                title_trunc,
                Style::default()
                    .fg(theme.accent)
                    .bg(theme.bg_panel)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled("  ", Style::default().bg(theme.bg_panel)),
            Span::styled(
                dims_badge,
                Style::default().fg(theme.info).bg(theme.bg_panel),
            ),
            Span::styled(" ", Style::default().bg(theme.bg_panel)),
        ]);
        let sub_line = Line::from(vec![
            Span::styled(" ", Style::default().bg(theme.bg_panel)),
            Span::styled(
                truncate_str(subtitle, max_w),
                Style::default().fg(theme.text_muted).bg(theme.bg_panel),
            ),
        ]);
        frame.render_widget(
            Paragraph::new(vec![header_line, sub_line]),
            Rect {
                x: rect.x,
                y: rect.y,
                width: rect.width,
                height: 2,
            },
        );

        let img_rect = Rect {
            x: rect.x + 1,
            y: rect.y + 2,
            width: rect.width.saturating_sub(2),
            height: rect.height.saturating_sub(3),
        };
        if let Some(vp) = &state.live_viewport
            && img_rect.width > 0
            && img_rect.height > 0
        {
            if let Some(proto) = state.viewport_gfx.cached_protocol_zoomed(
                ViewportSlot::Modal,
                vp.frame_id,
                img_rect.width,
                img_rect.height,
                state.viewport_zoom,
                state.viewport_pan_x,
                state.viewport_pan_y,
            ) {
                let ps = proto.size();
                let render_rect = Rect {
                    x: img_rect.x + img_rect.width.saturating_sub(ps.width) / 2,
                    y: img_rect.y + img_rect.height.saturating_sub(ps.height) / 2,
                    width: ps.width.min(img_rect.width),
                    height: ps.height.min(img_rect.height),
                };
                frame.render_widget(TerminalImage::new(proto), render_rect);
            } else {
                let half_lines = render_live_viewport_lines(
                    vp,
                    img_rect.width as usize,
                    img_rect.height as usize,
                );
                if half_lines.is_empty() {
                    frame.render_widget(
                        Paragraph::new(Line::from(Span::styled(
                            "Rendering image...",
                            Style::default().fg(theme.text_muted).bg(theme.bg_panel),
                        ))),
                        img_rect,
                    );
                } else {
                    frame.render_widget(Paragraph::new(half_lines), img_rect);
                }
            }
        }

        let footer_rect = Rect {
            x: rect.x,
            y: rect.y + rect.height - 1,
            width: rect.width,
            height: 1,
        };
        let footer_text = if state.media_stream_active {
            "Esc close · Space pause/resume · s stop · +/- zoom · p protocol · o open"
        } else {
            "Esc close · +/- zoom · arrows/hjkl pan · p protocol · o open"
        };
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled(" ", Style::default().bg(theme.bg_panel)),
                Span::styled(
                    truncate_str(footer_text, max_w),
                    Style::default().fg(theme.text_muted).bg(theme.bg_panel),
                ),
            ])),
            footer_rect,
        );
        return;
    }

    let is_hive_chat = matches!(dialog, DialogState::HiveChat { .. });
    let is_diff_viewer = matches!(dialog, DialogState::DiffViewer { .. });
    let is_ask_user = matches!(dialog, DialogState::AskUser { .. });
    let is_task_manager = matches!(dialog, DialogState::TaskManager { .. });
    let is_doctor_panel = matches!(dialog, DialogState::DoctorPanel { .. });
    let is_runtime_inspector = matches!(dialog, DialogState::RuntimeInspector { .. });
    let is_palette = matches!(
        dialog,
        DialogState::ActionPalette(_) | DialogState::BotManager(_) | DialogState::HiveManager(_)
    );
    let width = if is_diff_viewer {
        area.width.saturating_sub(4).clamp(44, 100).min(area.width)
    } else if is_hive_chat
        || is_ask_user
        || is_task_manager
        || is_palette
        || is_doctor_panel
        || is_runtime_inspector
    {
        area.width.saturating_sub(6).clamp(40, 76).min(area.width)
    } else {
        area.width.saturating_sub(4).clamp(32, 60).min(area.width)
    };
    let height = if is_diff_viewer {
        area.height.saturating_sub(4).clamp(12, 32).min(area.height)
    } else if is_hive_chat || is_palette {
        area.height.saturating_sub(4).clamp(12, 24).min(area.height)
    } else if is_ask_user {
        area.height.saturating_sub(4).clamp(10, 22).min(area.height)
    } else if is_runtime_inspector {
        area.height.saturating_sub(4).clamp(16, 32).min(area.height)
    } else if is_task_manager || is_doctor_panel {
        area.height.saturating_sub(4).clamp(10, 20).min(area.height)
    } else {
        area.height.saturating_sub(4).clamp(8, 15).min(area.height)
    };
    let rect = Rect {
        x: area.x + area.width.saturating_sub(width) / 2,
        y: area.y + area.height.saturating_sub(height) / 2,
        width,
        height,
    };

    frame.render_widget(Clear, rect);
    fill_rect(
        frame,
        rect,
        Style::default().fg(theme.text).bg(theme.bg_panel),
    );
    if rect.width < 6 || rect.height < 4 {
        return;
    }

    let inner = Rect {
        x: rect.x,
        y: rect.y + 1,
        width: rect.width,
        height: rect.height.saturating_sub(2),
    };
    let max_w = inner.width as usize;

    let (header_text, header_is_query) = match dialog {
        DialogState::ActionPalette(pal) => {
            if pal.filterable && !pal.query.is_empty() {
                (pal.query.clone(), true)
            } else {
                (pal.title.clone(), false)
            }
        }
        DialogState::BotManager(mgr) => {
            let base = match mgr.mode {
                BotManagerMode::List => {
                    format!("Specialist Bots ({})", state.runtime_info.bots.len())
                }
                BotManagerMode::CreateName => "New Bot · Name".to_owned(),
                BotManagerMode::CreateRole => "New Bot · Role".to_owned(),
                BotManagerMode::Rename => "Rename Bot".to_owned(),
                BotManagerMode::EditRole => "Edit Bot Role".to_owned(),
                BotManagerMode::ConfirmDelete => "Delete Bot".to_owned(),
            };
            (base, false)
        }
        DialogState::HiveManager(mgr) => {
            let base = match mgr.mode {
                HiveManagerMode::List => {
                    format!(
                        "Collaborative Hives ({})",
                        state.runtime_info.hive_details.len()
                    )
                }
                HiveManagerMode::CreateName => "New Hive · Name".to_owned(),
                HiveManagerMode::CreateDescription => "New Hive · Description".to_owned(),
                HiveManagerMode::CreateMembers => "New Hive · Members".to_owned(),
                HiveManagerMode::Rename => "Rename Hive".to_owned(),
                HiveManagerMode::EditDescription => "Edit Hive Description".to_owned(),
                HiveManagerMode::ConfirmDelete => "Delete Hive".to_owned(),
            };
            (base, false)
        }
        DialogState::CommandPalette { query, .. } => {
            if query.is_empty() {
                ("Command Palette".to_owned(), false)
            } else {
                (query.clone(), true)
            }
        }
        DialogState::ThemePicker { .. } => ("Select Theme".to_owned(), false),
        DialogState::PermissionPicker { .. } => ("Select Permission Posture".to_owned(), false),
        DialogState::ReasoningPicker { .. } => ("Select Thinking / Effort".to_owned(), false),
        DialogState::SessionPicker { query, .. } => {
            let label = match &state.active_entity {
                WorkspaceEntity::Bot { id } => format!("Bot Sessions · {id}"),
                WorkspaceEntity::Hive { id } => format!("Hive Sessions · {id}"),
                _ => "Resume Past Session".to_owned(),
            };
            if query.is_empty() {
                (label, false)
            } else {
                (query.clone(), true)
            }
        }
        DialogState::ProviderPicker { query, connect, .. } => {
            let title = if *connect {
                "Connect Provider"
            } else {
                "Switch Provider"
            };
            if query.is_empty() {
                (title.to_owned(), false)
            } else {
                (query.clone(), true)
            }
        }
        DialogState::ModelPicker { query, .. } => {
            if query.is_empty() {
                ("Select Model".to_owned(), false)
            } else {
                (query.clone(), true)
            }
        }
        DialogState::ApiKeyInput { provider_name, .. } => {
            (format!("Connect {provider_name}"), false)
        }
        DialogState::DiffViewer { title, .. } => {
            let label = if title.trim().is_empty() {
                "Git Diff".to_owned()
            } else {
                title.clone()
            };
            (label, false)
        }
        DialogState::LiveViewportModal { title, .. } => (title.clone(), false),
        DialogState::CheckpointPicker { items, .. } => {
            (format!("Restore Checkpoint ({})", items.len()), false)
        }
        DialogState::HiveChat {
            hive_name, members, ..
        } => (
            format!("✳ Hive · {hive_name} ({} members)", members.len()),
            false,
        ),
        DialogState::AskUser { .. } => ("Question".to_owned(), false),
        DialogState::TaskManager { items, .. } => {
            if items.is_empty() {
                ("Background Tasks".to_owned(), false)
            } else {
                (format!("Background Tasks ({})", items.len()), false)
            }
        }
        DialogState::DoctorPanel { checks, .. } => {
            if checks.is_empty() {
                ("Doctor".to_owned(), false)
            } else {
                (format!("Doctor ({})", checks.len()), false)
            }
        }
        DialogState::RuntimeInspector { entries, .. } => {
            if entries.is_empty() {
                ("Runtime Inspector".to_owned(), false)
            } else {
                (format!("Runtime Inspector ({})", entries.len()), false)
            }
        }
        DialogState::Queue { mode, .. } => {
            let label = match mode {
                QueueDialogMode::List => format!("Queue ({})", state.queued_messages.len()),
                QueueDialogMode::Add => "Queue · Add".to_owned(),
                QueueDialogMode::Edit => "Queue · Edit".to_owned(),
            };
            (label, false)
        }
    };

    let esc_hint = "esc  ";
    let header_budget = max_w.saturating_sub(2 + esc_hint.width() + 1);
    let header_trunc = truncate_str(&header_text, header_budget);
    let header_pad = max_w.saturating_sub(2 + header_trunc.width() + esc_hint.width());
    let header_style = if is_hive_chat || is_ask_user {
        Style::default()
            .fg(theme.accent)
            .bg(theme.bg_panel)
            .add_modifier(Modifier::BOLD)
    } else if header_is_query {
        Style::default().fg(theme.text).bg(theme.bg_panel)
    } else {
        Style::default()
            .fg(theme.text_muted)
            .bg(theme.bg_panel)
            .add_modifier(Modifier::BOLD)
    };

    let mut lines: Vec<Line<'static>> = vec![Line::from(vec![
        Span::styled("  ", Style::default().bg(theme.bg_panel)),
        Span::styled(header_trunc, header_style),
        Span::styled(" ".repeat(header_pad), Style::default().bg(theme.bg_panel)),
        Span::styled(
            esc_hint,
            Style::default().fg(theme.text_muted).bg(theme.bg_panel),
        ),
    ])];

    if !is_hive_chat && !is_ask_user {
        lines.push(Line::from(Span::styled(
            " ".repeat(max_w),
            Style::default().bg(theme.bg_panel),
        )));
    }

    let list_cap = inner.height.saturating_sub(2) as usize;
    match dialog {
        DialogState::ActionPalette(pal) => {
            let items = state.filtered_action_items();
            let body_cap = list_cap.saturating_sub(1).max(1);
            if items.is_empty() {
                let empty_text = if pal.query.trim().is_empty() {
                    pal.empty.clone()
                } else {
                    format!("No matches for `{}`", pal.query.trim())
                };
                for line in empty_text.lines().take(body_cap) {
                    lines.push(Line::from(Span::styled(
                        format!("  {}", truncate_str(line, max_w.saturating_sub(4))),
                        Style::default().fg(theme.text_muted).bg(theme.bg_panel),
                    )));
                }
            } else {
                let offset = (pal.selected + 1).saturating_sub(body_cap);
                for (idx, item) in items.iter().enumerate().skip(offset).take(body_cap) {
                    lines.push(dialog_select_row(
                        &item.label,
                        &item.detail,
                        idx == pal.selected,
                        false,
                        max_w,
                        theme,
                    ));
                }
            }
            if lines.len() < inner.height as usize {
                lines.push(Line::from(Span::styled(
                    truncate_str(&format!("  {}", pal.hint), max_w),
                    Style::default().fg(theme.text_muted).bg(theme.bg_panel),
                )));
            }
        }
        DialogState::BotManager(mgr) => {
            let body_cap = list_cap.saturating_sub(1).max(1);
            let rows: Vec<(String, String)> = if !state.runtime_info.bot_details.is_empty() {
                state
                    .runtime_info
                    .bot_details
                    .iter()
                    .map(|b| (b.name.clone(), b.role.clone()))
                    .collect()
            } else {
                state.runtime_info.bots.clone()
            };
            match mgr.mode {
                BotManagerMode::List => {
                    if rows.is_empty() {
                        lines.push(Line::from(Span::styled(
                            "  No saved specialist bots. Press n to create one.",
                            Style::default().fg(theme.text_muted).bg(theme.bg_panel),
                        )));
                    } else {
                        let offset = (mgr.selected + 1).saturating_sub(body_cap);
                        for (idx, (name, role)) in
                            rows.iter().enumerate().skip(offset).take(body_cap)
                        {
                            lines.push(dialog_select_row(
                                name,
                                role,
                                idx == mgr.selected,
                                matches!(&state.active_entity, WorkspaceEntity::Bot { id } if id.eq_ignore_ascii_case(name)),
                                max_w,
                                theme,
                            ));
                        }
                    }
                    push_manager_hint(
                        &mut lines,
                        "  ↑/↓ select · Enter chat · n new · r rename · e role · d delete · Esc close",
                        inner,
                        max_w,
                        theme,
                    );
                }
                BotManagerMode::CreateName
                | BotManagerMode::CreateRole
                | BotManagerMode::Rename
                | BotManagerMode::EditRole => {
                    let label = match mgr.mode {
                        BotManagerMode::CreateName => "Bot name",
                        BotManagerMode::CreateRole => "Bot role",
                        BotManagerMode::Rename => "New name",
                        _ => "Role",
                    };
                    if let Some(target) = &mgr.target {
                        lines.push(Line::from(Span::styled(
                            format!("  target: {target}"),
                            Style::default().fg(theme.text_muted).bg(theme.bg_panel),
                        )));
                    }
                    if let Some(draft) = &mgr.draft_name {
                        lines.push(Line::from(Span::styled(
                            format!("  name: {draft}"),
                            Style::default().fg(theme.text_muted).bg(theme.bg_panel),
                        )));
                    }
                    lines.push(Line::from(Span::styled(
                        format!("  {label}"),
                        Style::default()
                            .fg(theme.text)
                            .bg(theme.bg_panel)
                            .add_modifier(Modifier::BOLD),
                    )));
                    lines.push(Line::from(vec![
                        Span::styled(
                            "  > ",
                            Style::default()
                                .fg(theme.accent)
                                .bg(theme.bg_element)
                                .add_modifier(Modifier::BOLD),
                        ),
                        Span::styled(
                            truncate_str(&mgr.input, max_w.saturating_sub(8)),
                            Style::default().fg(theme.text).bg(theme.bg_element),
                        ),
                        Span::styled("_", Style::default().fg(theme.primary).bg(theme.bg_element)),
                    ]));
                    if let Some(err) = &mgr.error {
                        lines.push(Line::from(Span::styled(
                            format!("  {err}"),
                            Style::default().fg(theme.error).bg(theme.bg_panel),
                        )));
                    }
                    push_manager_hint(&mut lines, "  Enter save · Esc back", inner, max_w, theme);
                }
                BotManagerMode::ConfirmDelete => {
                    lines.push(Line::from(Span::styled(
                        format!(
                            "  Delete bot `{}`? Existing tabs will close.",
                            mgr.target.as_deref().unwrap_or("?")
                        ),
                        Style::default()
                            .fg(theme.error)
                            .bg(theme.bg_panel)
                            .add_modifier(Modifier::BOLD),
                    )));
                    push_manager_hint(
                        &mut lines,
                        "  y confirm · n/Esc cancel",
                        inner,
                        max_w,
                        theme,
                    );
                }
            }
        }
        DialogState::HiveManager(mgr) => {
            let body_cap = list_cap.saturating_sub(1).max(1);
            let rows: Vec<(String, String, String)> = if !state.runtime_info.hive_details.is_empty()
            {
                state
                    .runtime_info
                    .hive_details
                    .iter()
                    .map(|h| {
                        (
                            h.id.clone(),
                            h.name.clone(),
                            format!("{} member(s) · {}", h.members.len(), h.description),
                        )
                    })
                    .collect()
            } else {
                state
                    .runtime_info
                    .hives
                    .iter()
                    .map(|(name, members)| {
                        (name.clone(), name.clone(), format!("{members} member(s)"))
                    })
                    .collect()
            };
            match mgr.mode {
                HiveManagerMode::List => {
                    if rows.is_empty() {
                        lines.push(Line::from(Span::styled(
                            "  No saved hives. Press n to create one.",
                            Style::default().fg(theme.text_muted).bg(theme.bg_panel),
                        )));
                    } else {
                        let offset = (mgr.selected + 1).saturating_sub(body_cap);
                        for (idx, (_id, name, detail)) in
                            rows.iter().enumerate().skip(offset).take(body_cap)
                        {
                            lines.push(dialog_select_row(
                                name,
                                detail,
                                idx == mgr.selected,
                                false,
                                max_w,
                                theme,
                            ));
                        }
                    }
                    push_manager_hint(
                        &mut lines,
                        "  ↑/↓ select · Enter chat · o open tab · n new · r rename · e desc · d delete · Esc close",
                        inner,
                        max_w,
                        theme,
                    );
                }
                HiveManagerMode::CreateName
                | HiveManagerMode::CreateDescription
                | HiveManagerMode::CreateMembers
                | HiveManagerMode::Rename
                | HiveManagerMode::EditDescription => {
                    let label = match mgr.mode {
                        HiveManagerMode::CreateName => "Hive name",
                        HiveManagerMode::CreateDescription => "Description (optional)",
                        HiveManagerMode::CreateMembers => {
                            "Members (comma-separated bots or bot:<name>:<role>)"
                        }
                        HiveManagerMode::Rename => "New name",
                        _ => "Description",
                    };
                    if let Some(target) = &mgr.target_name {
                        lines.push(Line::from(Span::styled(
                            format!("  target: {target}"),
                            Style::default().fg(theme.text_muted).bg(theme.bg_panel),
                        )));
                    }
                    if let Some(draft) = &mgr.draft_name {
                        lines.push(Line::from(Span::styled(
                            format!("  name: {draft}"),
                            Style::default().fg(theme.text_muted).bg(theme.bg_panel),
                        )));
                    }
                    lines.push(Line::from(Span::styled(
                        format!("  {label}"),
                        Style::default()
                            .fg(theme.text)
                            .bg(theme.bg_panel)
                            .add_modifier(Modifier::BOLD),
                    )));
                    lines.push(Line::from(vec![
                        Span::styled(
                            "  > ",
                            Style::default()
                                .fg(theme.accent)
                                .bg(theme.bg_element)
                                .add_modifier(Modifier::BOLD),
                        ),
                        Span::styled(
                            truncate_str(&mgr.input, max_w.saturating_sub(8)),
                            Style::default().fg(theme.text).bg(theme.bg_element),
                        ),
                        Span::styled("_", Style::default().fg(theme.primary).bg(theme.bg_element)),
                    ]));
                    if let Some(err) = &mgr.error {
                        lines.push(Line::from(Span::styled(
                            format!("  {err}"),
                            Style::default().fg(theme.error).bg(theme.bg_panel),
                        )));
                    }
                    push_manager_hint(&mut lines, "  Enter save · Esc back", inner, max_w, theme);
                }
                HiveManagerMode::ConfirmDelete => {
                    lines.push(Line::from(Span::styled(
                        format!(
                            "  Delete hive `{}`?",
                            mgr.target_name.as_deref().unwrap_or("?")
                        ),
                        Style::default()
                            .fg(theme.error)
                            .bg(theme.bg_panel)
                            .add_modifier(Modifier::BOLD),
                    )));
                    push_manager_hint(
                        &mut lines,
                        "  y confirm · n/Esc cancel",
                        inner,
                        max_w,
                        theme,
                    );
                }
            }
        }
        DialogState::CommandPalette { selected, .. } => {
            let cmds = state.filtered_palette_commands();
            let offset = (*selected + 1).saturating_sub(list_cap);
            for (idx, cmd) in cmds.iter().enumerate().skip(offset).take(list_cap) {
                lines.push(dialog_select_row(
                    cmd.label(),
                    cmd.shortcut(),
                    idx == *selected,
                    false,
                    max_w,
                    theme,
                ));
            }
        }
        DialogState::ThemePicker { selected } => {
            let offset = (*selected + 1).saturating_sub(list_cap);
            for (idx, &t) in ThemeName::all()
                .iter()
                .enumerate()
                .skip(offset)
                .take(list_cap)
            {
                lines.push(dialog_select_row(
                    t.label(),
                    t.id(),
                    idx == *selected,
                    t == state.theme.name,
                    max_w,
                    theme,
                ));
            }
        }
        DialogState::PermissionPicker { selected } => {
            let offset = (*selected + 1).saturating_sub(list_cap);
            for (idx, &posture) in TuiPermissionPosture::ALL
                .iter()
                .enumerate()
                .skip(offset)
                .take(list_cap)
            {
                lines.push(dialog_select_row(
                    posture.label(),
                    posture.description(),
                    idx == *selected,
                    posture == state.permission_posture,
                    max_w,
                    theme,
                ));
            }
        }
        DialogState::ReasoningPicker { selected } => {
            let offset = (*selected + 1).saturating_sub(list_cap);
            for (idx, &mode) in TuiReasoningMode::ALL
                .iter()
                .enumerate()
                .skip(offset)
                .take(list_cap)
            {
                lines.push(dialog_select_row(
                    mode.label(),
                    mode.description(),
                    idx == *selected,
                    mode == state.reasoning_mode,
                    max_w,
                    theme,
                ));
            }
        }
        DialogState::SessionPicker { selected, .. } => {
            let sessions = state.filtered_sessions();
            let has_new = state.session_picker_has_new_option();
            let total = sessions.len() + usize::from(has_new);
            if total == 0 {
                lines.push(Line::from(Span::styled(
                    "  No recorded SQLite sessions found.",
                    Style::default().fg(theme.text_muted).bg(theme.bg_panel),
                )));
            } else {
                let offset = (*selected + 1).saturating_sub(list_cap);
                for idx in offset..(offset + list_cap).min(total) {
                    if let Some(s) = sessions.get(idx) {
                        let detail = format!("{} · {} ev", s.preview, s.event_count);
                        lines.push(dialog_select_row(
                            &s.session_id,
                            &detail,
                            idx == *selected,
                            s.session_id == state.session_id,
                            max_w,
                            theme,
                        ));
                    } else if has_new && idx == sessions.len() {
                        lines.push(dialog_select_row(
                            "+ New session",
                            "Start a fresh session for this entity",
                            idx == *selected,
                            false,
                            max_w,
                            theme,
                        ));
                    }
                }
            }
        }
        DialogState::ProviderPicker { selected, .. } => {
            let providers = state.filtered_providers();
            if providers.is_empty() {
                lines.push(Line::from(Span::styled(
                    "  No matching providers found.",
                    Style::default().fg(theme.text_muted).bg(theme.bg_panel),
                )));
            } else {
                let offset = (*selected + 1).saturating_sub(list_cap);
                for (idx, p) in providers.iter().enumerate().skip(offset).take(list_cap) {
                    let model_str = if p.model.is_empty() { "-" } else { &p.model };
                    let detail = format!("[{}] {}", p.key_status, model_str);
                    lines.push(dialog_select_row(
                        &p.id,
                        &detail,
                        idx == *selected,
                        p.id.eq_ignore_ascii_case(&state.provider_label),
                        max_w,
                        theme,
                    ));
                }
            }
        }
        DialogState::ModelPicker { selected, note, .. } => {
            let models = state.filtered_models();
            if let Some(note) = note {
                lines.push(Line::from(Span::styled(
                    format!("  {note}"),
                    Style::default().fg(theme.text_muted).bg(theme.bg_panel),
                )));
            } else if models.is_empty() {
                lines.push(Line::from(Span::styled(
                    "  No matching models found.",
                    Style::default().fg(theme.text_muted).bg(theme.bg_panel),
                )));
            } else {
                let offset = (*selected + 1).saturating_sub(list_cap);
                for (idx, m) in models.iter().enumerate().skip(offset).take(list_cap) {
                    lines.push(dialog_select_row(
                        m,
                        "",
                        idx == *selected,
                        m.eq_ignore_ascii_case(&state.model_label),
                        max_w,
                        theme,
                    ));
                }
            }
        }
        DialogState::ApiKeyInput {
            env_name,
            input,
            error,
            ..
        } => {
            lines.push(Line::from(Span::styled(
                format!("  API key for {env_name}:"),
                Style::default().fg(theme.text).bg(theme.bg_panel),
            )));
            let masked = "•".repeat(input.chars().count());
            lines.push(Line::from(vec![
                Span::styled("  ", Style::default().bg(theme.bg_panel)),
                Span::styled(masked, Style::default().fg(theme.text).bg(theme.bg_panel)),
                Span::styled("▌", Style::default().fg(theme.accent).bg(theme.bg_panel)),
            ]));
            lines.push(Line::from(Span::styled(
                "  Stored in $VIKRAM_HOME/.env (0600) — never committed.",
                Style::default().fg(theme.text_muted).bg(theme.bg_panel),
            )));
            if let Some(err) = error {
                lines.push(Line::from(Span::styled(
                    format!("  {err}"),
                    Style::default().fg(theme.error).bg(theme.bg_panel),
                )));
            }
        }
        DialogState::DiffViewer {
            lines: diff_lines,
            scroll,
            ..
        } => {
            if diff_lines.is_empty() {
                lines.push(Line::from(Span::styled(
                    "  Working tree clean",
                    Style::default().fg(theme.text_muted).bg(theme.bg_panel),
                )));
            } else {
                let max_scroll = diff_lines.len().saturating_sub(list_cap.max(1));
                let start = (*scroll).min(max_scroll);
                let content_w = max_w.saturating_sub(4);
                for raw_line in diff_lines.iter().skip(start).take(list_cap) {
                    let clipped = truncate_str(raw_line, content_w);
                    let style = if raw_line.starts_with("diff --git") {
                        Style::default()
                            .fg(theme.text)
                            .bg(theme.bg_panel)
                            .add_modifier(Modifier::BOLD)
                    } else if raw_line.starts_with("@@") {
                        Style::default().fg(theme.info).bg(theme.bg_panel)
                    } else if raw_line.starts_with('+') {
                        Style::default().fg(theme.accent).bg(theme.bg_panel)
                    } else if raw_line.starts_with('-') {
                        Style::default().fg(theme.error).bg(theme.bg_panel)
                    } else {
                        Style::default().fg(theme.text).bg(theme.bg_panel)
                    };
                    let pad = max_w.saturating_sub(2 + clipped.width());
                    lines.push(Line::from(vec![
                        Span::styled("  ", Style::default().bg(theme.bg_panel)),
                        Span::styled(clipped, style),
                        Span::styled(" ".repeat(pad), Style::default().bg(theme.bg_panel)),
                    ]));
                }
            }
        }
        DialogState::LiveViewportModal { .. } => {}
        DialogState::CheckpointPicker { items, selected } => {
            if items.is_empty() {
                lines.push(Line::from(Span::styled(
                    "  No file checkpoints recorded yet.",
                    Style::default().fg(theme.text_muted).bg(theme.bg_panel),
                )));
            } else {
                let offset = (*selected + 1).saturating_sub(list_cap);
                for (idx, item) in items.iter().enumerate().skip(offset).take(list_cap) {
                    let detail = if item.existed_before {
                        format!("{} · {} B", item.action, item.byte_len)
                    } else {
                        format!("{} · new file", item.action)
                    };
                    lines.push(dialog_select_row(
                        &item.path,
                        &detail,
                        idx == *selected,
                        false,
                        max_w,
                        theme,
                    ));
                }
            }
        }
        DialogState::HiveChat {
            description,
            members,
            messages,
            input,
            scroll,
            ..
        } => {
            if !description.trim().is_empty() {
                lines.push(Line::from(Span::styled(
                    format!(
                        "  {}",
                        truncate_str(description.trim(), max_w.saturating_sub(4))
                    ),
                    Style::default().fg(theme.text_muted).bg(theme.bg_panel),
                )));
            }
            if !members.is_empty() {
                let mut badge_spans = vec![Span::styled("  ", Style::default().bg(theme.bg_panel))];
                let mut used = 2usize;
                for (idx, (m_name, m_kind)) in members.iter().enumerate() {
                    let norm_kind = if m_kind.eq_ignore_ascii_case("subagent") {
                        "agent"
                    } else {
                        m_kind.as_str()
                    };
                    let badge = format!("@{m_name} · {norm_kind}");
                    let gap = usize::from(idx > 0) * 2;
                    if used + gap + badge.width() + 2 > max_w {
                        break;
                    }
                    if idx > 0 {
                        badge_spans.push(Span::styled("  ", Style::default().bg(theme.bg_panel)));
                        used += 2;
                    }
                    let kind_color = if norm_kind == "bot" {
                        theme.secondary
                    } else {
                        theme.info
                    };
                    badge_spans.push(Span::styled(
                        badge.clone(),
                        Style::default().fg(kind_color).bg(theme.bg_element),
                    ));
                    used += badge.width();
                }
                lines.push(Line::from(badge_spans));
            }
            lines.push(Line::from(Span::styled(
                format!("  {}", "─".repeat(max_w.saturating_sub(4))),
                Style::default().fg(theme.border).bg(theme.bg_panel),
            )));

            // Reserve 1 row at bottom for inline compose bar (`> <input>_` + `enter send`).
            let top_rows = lines.len();
            let msg_cap = (inner.height as usize).saturating_sub(top_rows + 1);
            let mut msg_lines: Vec<Line<'static>> = Vec::new();
            if messages.is_empty() {
                msg_lines.push(Line::from(Span::styled(
                    "  No messages yet. Type below to message the hive.",
                    Style::default().fg(theme.text_muted).bg(theme.bg_panel),
                )));
            } else {
                let body_w = max_w.saturating_sub(6).max(10);
                for msg in messages {
                    let target = msg
                        .to_member
                        .as_deref()
                        .map(|t| format!("@{t}"))
                        .unwrap_or_else(|| "@all".to_owned());
                    let sender_color = if msg.from_member == "user" {
                        theme.primary
                    } else {
                        theme.accent
                    };
                    msg_lines.push(Line::from(vec![
                        Span::styled("  ", Style::default().bg(theme.bg_panel)),
                        Span::styled(
                            msg.from_member.clone(),
                            Style::default()
                                .fg(sender_color)
                                .bg(theme.bg_panel)
                                .add_modifier(Modifier::BOLD),
                        ),
                        Span::styled(
                            format!(" -> {target}"),
                            Style::default().fg(theme.text_muted).bg(theme.bg_panel),
                        ),
                    ]));
                    for raw in msg.body.lines() {
                        for wrapped in wrap_text(raw, body_w) {
                            msg_lines.push(Line::from(vec![
                                Span::styled("    ", Style::default().bg(theme.bg_panel)),
                                Span::styled(
                                    wrapped,
                                    Style::default().fg(theme.text).bg(theme.bg_panel),
                                ),
                            ]));
                        }
                    }
                }
            }

            let total_msgs = msg_lines.len();
            let max_scroll = total_msgs.saturating_sub(msg_cap);
            let scroll_back = (*scroll).min(max_scroll);
            let end = total_msgs.saturating_sub(scroll_back);
            let start = end.saturating_sub(msg_cap);
            lines.extend(msg_lines[start..end].iter().cloned());
            while lines.len() < top_rows + msg_cap {
                lines.push(Line::from(Span::styled(
                    " ".repeat(max_w),
                    Style::default().bg(theme.bg_panel),
                )));
            }

            let send_hint = "enter send  ";
            let prompt_prefix = "  > ";
            let input_budget = max_w.saturating_sub(prompt_prefix.width() + send_hint.width() + 2);
            let input_display = if input.width() > input_budget {
                let tail_chars: Vec<char> = input.chars().collect();
                let mut acc = String::new();
                let mut w = 0usize;
                for &ch in tail_chars.iter().rev() {
                    let cw = ch.width().unwrap_or(0);
                    if w + cw > input_budget {
                        break;
                    }
                    acc.insert(0, ch);
                    w += cw;
                }
                acc
            } else {
                input.clone()
            };
            let cursor_col_offset = prompt_prefix.width() + input_display.width();
            let used_left = cursor_col_offset + 1;
            let compose_pad = max_w.saturating_sub(used_left + send_hint.width());
            let compose_y = inner.y + lines.len() as u16;
            lines.push(Line::from(vec![
                Span::styled(
                    prompt_prefix,
                    Style::default()
                        .fg(theme.accent)
                        .bg(theme.bg_element)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    input_display,
                    Style::default().fg(theme.text).bg(theme.bg_element),
                ),
                Span::styled("_", Style::default().fg(theme.primary).bg(theme.bg_element)),
                Span::styled(
                    " ".repeat(compose_pad),
                    Style::default().bg(theme.bg_element),
                ),
                Span::styled(
                    send_hint,
                    Style::default().fg(theme.text_muted).bg(theme.bg_element),
                ),
            ]));
            if compose_y < inner.y + inner.height {
                let cx = (inner.x + cursor_col_offset as u16)
                    .min(inner.x + inner.width.saturating_sub(2));
                frame.set_cursor_position((cx, compose_y));
            }
        }
        DialogState::AskUser {
            question,
            choices,
            selected,
            input,
            ..
        } => {
            lines.push(Line::from(Span::styled(
                format!("  {}", "─".repeat(max_w.saturating_sub(4))),
                Style::default().fg(theme.border).bg(theme.bg_panel),
            )));
            let q_width = max_w.saturating_sub(4).max(10);
            let mut q_lines: Vec<String> = Vec::new();
            for raw in question.lines() {
                q_lines.extend(wrap_text(raw, q_width));
            }
            if q_lines.is_empty() {
                q_lines.push(String::new());
            }
            let max_q_lines = (inner.height as usize).saturating_sub(5).max(1);
            for ql in q_lines.into_iter().take(max_q_lines) {
                lines.push(Line::from(vec![
                    Span::styled("  ", Style::default().bg(theme.bg_panel)),
                    Span::styled(
                        ql,
                        Style::default()
                            .fg(theme.text)
                            .bg(theme.bg_panel)
                            .add_modifier(Modifier::BOLD),
                    ),
                ]));
            }
            lines.push(Line::from(Span::styled(
                " ".repeat(max_w),
                Style::default().bg(theme.bg_panel),
            )));

            let reserved_bottom = 2usize; // compose bar + hint/padding
            let choice_cap = (inner.height as usize).saturating_sub(lines.len() + reserved_bottom);
            if !choices.is_empty() && choice_cap > 0 {
                let offset = (*selected + 1).saturating_sub(choice_cap);
                for (idx, choice) in choices.iter().enumerate().skip(offset).take(choice_cap) {
                    let label = format!("{}. {choice}", idx + 1);
                    lines.push(dialog_select_row(
                        &label,
                        "",
                        idx == *selected && input.is_empty(),
                        false,
                        max_w,
                        theme,
                    ));
                }
            }

            while lines.len() < (inner.height as usize).saturating_sub(2) {
                lines.push(Line::from(Span::styled(
                    " ".repeat(max_w),
                    Style::default().bg(theme.bg_panel),
                )));
            }

            let submit_hint = if choices.is_empty() {
                "enter submit  "
            } else {
                "enter submit · 1-9 pick  "
            };
            let prompt_prefix = "  > ";
            let input_budget =
                max_w.saturating_sub(prompt_prefix.width() + submit_hint.width() + 2);
            let input_display = if input.width() > input_budget {
                let tail_chars: Vec<char> = input.chars().collect();
                let mut acc = String::new();
                let mut w = 0usize;
                for &ch in tail_chars.iter().rev() {
                    let cw = ch.width().unwrap_or(0);
                    if w + cw > input_budget {
                        break;
                    }
                    acc.insert(0, ch);
                    w += cw;
                }
                acc
            } else {
                input.clone()
            };
            let cursor_col_offset = prompt_prefix.width() + input_display.width();
            let used_left = cursor_col_offset + 1;
            let compose_pad = max_w.saturating_sub(used_left + submit_hint.width());
            let compose_y = inner.y + lines.len() as u16;
            lines.push(Line::from(vec![
                Span::styled(
                    prompt_prefix,
                    Style::default()
                        .fg(theme.accent)
                        .bg(theme.bg_element)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    input_display,
                    Style::default().fg(theme.text).bg(theme.bg_element),
                ),
                Span::styled("_", Style::default().fg(theme.primary).bg(theme.bg_element)),
                Span::styled(
                    " ".repeat(compose_pad),
                    Style::default().bg(theme.bg_element),
                ),
                Span::styled(
                    submit_hint,
                    Style::default().fg(theme.text_muted).bg(theme.bg_element),
                ),
            ]));
            if compose_y < inner.y + inner.height {
                let cx = (inner.x + cursor_col_offset as u16)
                    .min(inner.x + inner.width.saturating_sub(2));
                frame.set_cursor_position((cx, compose_y));
            }
            if lines.len() < inner.height as usize {
                let hint = if choices.is_empty() {
                    "  type answer · enter submit · esc cancel"
                } else {
                    "  ↑/↓ choose · type custom answer · enter submit · esc cancel"
                };
                lines.push(Line::from(Span::styled(
                    truncate_str(hint, max_w),
                    Style::default().fg(theme.text_muted).bg(theme.bg_panel),
                )));
            }
        }
        DialogState::Queue {
            selected,
            mode,
            input,
        } => match mode {
            QueueDialogMode::List => {
                if state.queued_messages.is_empty() {
                    lines.push(Line::from(Span::styled(
                        "  No queued messages",
                        Style::default().fg(theme.text_muted).bg(theme.bg_panel),
                    )));
                } else {
                    let queue_cap = (inner.height as usize).saturating_sub(3).max(1);
                    let offset = (*selected + 1).saturating_sub(queue_cap);
                    for (idx, message) in state
                        .queued_messages
                        .iter()
                        .enumerate()
                        .skip(offset)
                        .take(queue_cap)
                    {
                        let label = format!("{}. {}", idx + 1, message);
                        lines.push(dialog_select_row(
                            &label,
                            "",
                            idx == *selected,
                            false,
                            max_w,
                            theme,
                        ));
                    }
                }
                while lines.len() < (inner.height as usize).saturating_sub(1) {
                    lines.push(Line::from(Span::styled(
                        " ".repeat(max_w),
                        Style::default().bg(theme.bg_panel),
                    )));
                }
                if lines.len() < inner.height as usize {
                    let hint = "  a add · e edit · d remove · p steer · Esc close";
                    lines.push(Line::from(Span::styled(
                        truncate_str(hint, max_w),
                        Style::default().fg(theme.text_muted).bg(theme.bg_panel),
                    )));
                }
            }
            QueueDialogMode::Add | QueueDialogMode::Edit => {
                let label = if *mode == QueueDialogMode::Add {
                    "Add queued message"
                } else {
                    "Edit queued message"
                };
                lines.push(Line::from(Span::styled(
                    format!("  {label}"),
                    Style::default()
                        .fg(theme.text)
                        .bg(theme.bg_panel)
                        .add_modifier(Modifier::BOLD),
                )));
                lines.push(Line::from(Span::styled(
                    " ".repeat(max_w),
                    Style::default().bg(theme.bg_panel),
                )));
                let input_budget = max_w.saturating_sub(6);
                lines.push(Line::from(vec![
                    Span::styled(
                        "  > ",
                        Style::default()
                            .fg(theme.accent)
                            .bg(theme.bg_element)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        truncate_str(input, input_budget),
                        Style::default().fg(theme.text).bg(theme.bg_element),
                    ),
                    Span::styled("_", Style::default().fg(theme.primary).bg(theme.bg_element)),
                ]));
                if lines.len() < inner.height as usize {
                    let hint = "  Enter save · Esc cancel";
                    lines.push(Line::from(Span::styled(
                        truncate_str(hint, max_w),
                        Style::default().fg(theme.text_muted).bg(theme.bg_panel),
                    )));
                }
            }
        },
        DialogState::TaskManager { items, selected } => {
            let task_cap = (inner.height as usize).saturating_sub(3).max(1);
            if items.is_empty() {
                lines.push(Line::from(Span::styled(
                    "  No background processes",
                    Style::default().fg(theme.text_muted).bg(theme.bg_panel),
                )));
            } else {
                let offset = (*selected + 1).saturating_sub(task_cap);
                for (idx, item) in items.iter().enumerate().skip(offset).take(task_cap) {
                    let status = if item.running {
                        "[running]".to_owned()
                    } else {
                        match item.exit_code {
                            Some(code) => format!("[exit {code}]"),
                            None => "[exited]".to_owned(),
                        }
                    };
                    let cmd_clean = item
                        .command
                        .split_whitespace()
                        .collect::<Vec<_>>()
                        .join(" ");
                    let label = format!("{}  {}", item.id, cmd_clean);
                    lines.push(dialog_select_row(
                        &label,
                        &status,
                        idx == *selected,
                        item.running,
                        max_w,
                        theme,
                    ));
                }
            }
            while lines.len() < (inner.height as usize).saturating_sub(1) {
                lines.push(Line::from(Span::styled(
                    " ".repeat(max_w),
                    Style::default().bg(theme.bg_panel),
                )));
            }
            if lines.len() < inner.height as usize {
                let hint = "  ↑/↓ select · Enter output · k kill · r refresh · Esc close";
                lines.push(Line::from(Span::styled(
                    truncate_str(hint, max_w),
                    Style::default().fg(theme.text_muted).bg(theme.bg_panel),
                )));
            }
        }
        DialogState::DoctorPanel {
            checks,
            note,
            scroll,
        } => {
            let body_cap = (inner.height as usize).saturating_sub(3).max(1);
            if let Some(note) = note {
                let (text, color) = match note {
                    crate::state::DoctorPanelNote::Loading => {
                        ("loading doctor checks\u{2026}".to_owned(), theme.text_muted)
                    }
                    crate::state::DoctorPanelNote::Unavailable(message) => {
                        (message.clone(), theme.warning)
                    }
                };
                for line in text.lines().take(body_cap) {
                    lines.push(Line::from(Span::styled(
                        format!("  {}", truncate_str(line, max_w.saturating_sub(4))),
                        Style::default().fg(color).bg(theme.bg_panel),
                    )));
                }
            } else if checks.is_empty() {
                lines.push(Line::from(Span::styled(
                    "  No doctor checks reported",
                    Style::default().fg(theme.text_muted).bg(theme.bg_panel),
                )));
            } else {
                for check in checks.iter().skip(*scroll).take(body_cap) {
                    let color = match check.status {
                        crate::TuiDoctorStatus::Ok => theme.accent,
                        crate::TuiDoctorStatus::Warn => theme.warning,
                        crate::TuiDoctorStatus::Fail => theme.error,
                    };
                    let label = format!("[{}] {}", check.status.marker(), check.name);
                    let detail_str = truncate_str(check.detail.trim(), max_w / 2);
                    let label_budget = max_w.saturating_sub(4 + detail_str.width() + 1);
                    let label_str = truncate_str(&label, label_budget);
                    let pad = max_w.saturating_sub(4 + label_str.width() + detail_str.width());
                    lines.push(Line::from(vec![
                        Span::styled("  ", Style::default().fg(theme.bg_panel).bg(theme.bg_panel)),
                        Span::styled(
                            label_str,
                            Style::default()
                                .fg(color)
                                .bg(theme.bg_panel)
                                .add_modifier(Modifier::BOLD),
                        ),
                        Span::styled(" ".repeat(pad), Style::default().bg(theme.bg_panel)),
                        Span::styled(
                            detail_str,
                            Style::default().fg(theme.text_muted).bg(theme.bg_panel),
                        ),
                    ]));
                }
            }
            while lines.len() < (inner.height as usize).saturating_sub(1) {
                lines.push(Line::from(Span::styled(
                    " ".repeat(max_w),
                    Style::default().fg(theme.bg_panel).bg(theme.bg_panel),
                )));
            }
            if lines.len() < inner.height as usize {
                let hint = "  ↑/↓ scroll · Esc close · read-only";
                lines.push(Line::from(Span::styled(
                    truncate_str(hint, max_w),
                    Style::default().fg(theme.text_muted).bg(theme.bg_panel),
                )));
            }
        }
        DialogState::RuntimeInspector {
            entries,
            note,
            scroll,
        } => {
            let body_cap = (inner.height as usize).saturating_sub(3).max(1);
            if let Some(note) = note {
                let (text, color) = match note {
                    crate::state::RuntimeInspectorNote::Loading => (
                        "loading runtime inspector data\u{2026}".to_owned(),
                        theme.text_muted,
                    ),
                    crate::state::RuntimeInspectorNote::Unavailable(message) => {
                        (message.clone(), theme.warning)
                    }
                };
                for line in text.lines().take(body_cap) {
                    lines.push(Line::from(Span::styled(
                        format!("  {}", truncate_str(line, max_w.saturating_sub(4))),
                        Style::default().fg(color).bg(theme.bg_panel),
                    )));
                }
            } else {
                let mut body: Vec<Line<'static>> = Vec::new();
                for surface in crate::TuiRuntimeSurface::all() {
                    body.push(Line::from(Span::styled(
                        format!("  {}", surface.label()),
                        Style::default()
                            .fg(theme.primary)
                            .bg(theme.bg_panel)
                            .add_modifier(Modifier::BOLD),
                    )));
                    let surface_entries: Vec<&crate::TuiRuntimeInspectorEntry> = entries
                        .iter()
                        .filter(|entry| entry.surface == *surface)
                        .collect();
                    if surface_entries.is_empty() {
                        body.push(Line::from(Span::styled(
                            "    no entries".to_owned(),
                            Style::default().fg(theme.text_muted).bg(theme.bg_panel),
                        )));
                    } else {
                        for entry in surface_entries {
                            let color = match entry.status {
                                crate::TuiRuntimeInspectorStatus::Active => theme.accent,
                                crate::TuiRuntimeInspectorStatus::Waiting => theme.warning,
                                crate::TuiRuntimeInspectorStatus::Failed => theme.error,
                                crate::TuiRuntimeInspectorStatus::Idle => theme.text_muted,
                            };
                            let label = format!("[{}] {}", entry.status.marker(), entry.name);
                            let detail_str = truncate_str(entry.detail.trim(), max_w / 2);
                            let label_budget = max_w.saturating_sub(4 + detail_str.width() + 1);
                            let label_str = truncate_str(&label, label_budget);
                            let pad =
                                max_w.saturating_sub(4 + label_str.width() + detail_str.width());
                            body.push(Line::from(vec![
                                Span::styled(
                                    "    ",
                                    Style::default().fg(theme.bg_panel).bg(theme.bg_panel),
                                ),
                                Span::styled(
                                    label_str,
                                    Style::default()
                                        .fg(color)
                                        .bg(theme.bg_panel)
                                        .add_modifier(Modifier::BOLD),
                                ),
                                Span::styled(" ".repeat(pad), Style::default().bg(theme.bg_panel)),
                                Span::styled(
                                    detail_str,
                                    Style::default().fg(theme.text_muted).bg(theme.bg_panel),
                                ),
                            ]));
                        }
                    }
                }
                for line in body.iter().skip(*scroll).take(body_cap) {
                    lines.push(line.clone());
                }
            }
            while lines.len() < (inner.height as usize).saturating_sub(1) {
                lines.push(Line::from(Span::styled(
                    " ".repeat(max_w),
                    Style::default().bg(theme.bg_panel),
                )));
            }
            if lines.len() < inner.height as usize {
                let hint = "  ↑/↓ scroll · Esc close · read-only";
                lines.push(Line::from(Span::styled(
                    truncate_str(hint, max_w),
                    Style::default().fg(theme.text_muted).bg(theme.bg_panel),
                )));
            }
        }
    }

    frame.render_widget(Paragraph::new(lines), inner);
}

fn push_manager_hint(
    lines: &mut Vec<Line<'static>>,
    hint: &str,
    inner: Rect,
    max_w: usize,
    theme: &ThemePalette,
) {
    let target = (inner.height as usize).saturating_sub(1);
    while lines.len() < target {
        lines.push(Line::from(Span::styled(
            " ".repeat(max_w),
            Style::default().bg(theme.bg_panel),
        )));
    }
    if lines.len() < inner.height as usize {
        lines.push(Line::from(Span::styled(
            truncate_str(hint, max_w),
            Style::default().fg(theme.text_muted).bg(theme.bg_panel),
        )));
    }
}

fn dialog_select_row(
    label: &str,
    detail: &str,
    selected: bool,
    is_current: bool,
    max_w: usize,
    theme: &ThemePalette,
) -> Line<'static> {
    let row_bg = if selected {
        theme.action_focused_bg
    } else {
        theme.bg_panel
    };
    let bar = if selected { "┃ " } else { "  " };
    let current_mark = if is_current { "▪ " } else { "  " };
    let detail_str = truncate_str(detail, max_w / 2);
    let label_budget = max_w.saturating_sub(4 + detail_str.width() + 1);
    let label_str = truncate_str(label, label_budget);
    let pad = max_w.saturating_sub(4 + label_str.width() + detail_str.width());

    Line::from(vec![
        Span::styled(
            bar,
            Style::default()
                .fg(if selected { theme.primary } else { row_bg })
                .bg(row_bg),
        ),
        Span::styled(
            current_mark,
            Style::default()
                .fg(if is_current { theme.accent } else { row_bg })
                .bg(row_bg),
        ),
        Span::styled(label_str, Style::default().fg(theme.text).bg(row_bg)),
        Span::styled(" ".repeat(pad), Style::default().bg(row_bg)),
        Span::styled(detail_str, Style::default().fg(theme.text_muted).bg(row_bg)),
    ])
}

fn render_toasts(frame: &mut Frame, area: Rect, state: &TuiState) {
    if state.toasts.items.is_empty() || area.width < 16 || area.height < 3 {
        return;
    }
    let theme = &state.theme;
    let max_toast_w = area.width.saturating_sub(4).min(44) as usize;

    for (idx, toast) in state.toasts.items.iter().rev().take(3).enumerate() {
        let y = area.y + 1 + idx as u16;
        if y >= area.y + area.height - 1 {
            break;
        }
        let border_color = match toast.level {
            crate::state::ToastLevel::Info => theme.info,
            crate::state::ToastLevel::Success => theme.accent,
            crate::state::ToastLevel::Warning => theme.warning,
            crate::state::ToastLevel::Error => theme.error,
        };
        let msg = truncate_str(&toast.message, max_toast_w.saturating_sub(4));
        let box_w = (msg.width() + 4).min(max_toast_w) as u16;
        let x = area.x + area.width.saturating_sub(box_w + 1);
        let rect = Rect {
            x,
            y,
            width: box_w,
            height: 1,
        };
        let line = Line::from(vec![
            Span::styled(
                "┃",
                Style::default().fg(border_color).bg(theme.bg_raised_max),
            ),
            Span::styled(
                format!(" {msg} "),
                Style::default().fg(theme.text).bg(theme.bg_raised_max),
            ),
            Span::styled(
                "┃",
                Style::default().fg(border_color).bg(theme.bg_raised_max),
            ),
        ]);
        frame.render_widget(Paragraph::new(line), rect);
    }
}

pub(crate) fn fill_rect(frame: &mut Frame, area: Rect, style: Style) {
    let buf = frame.buffer_mut();
    for y in area.y..area.y + area.height {
        for x in area.x..area.x + area.width {
            if let Some(cell) = buf.cell_mut((x, y)) {
                cell.set_char(' ').set_style(style);
            }
        }
    }
}

pub(crate) fn wrap_text(input: &str, max_width: usize) -> Vec<String> {
    if max_width == 0 || input.is_empty() {
        return vec![String::new()];
    }
    let mut lines = Vec::new();
    let mut current = String::new();
    let mut cur_w = 0usize;
    let mut last_ws: Option<usize> = None;

    for ch in input.chars() {
        let ch_w = ch.width().unwrap_or(0);
        if cur_w + ch_w > max_width && !current.is_empty() {
            if ch.is_whitespace() {
                lines.push(std::mem::take(&mut current));
                cur_w = 0;
                last_ws = None;
                continue;
            }
            if let Some(ws_byte_idx) = last_ws.take() {
                let line_part = current[..ws_byte_idx].trim_end().to_string();
                let carry_start = current[ws_byte_idx..]
                    .char_indices()
                    .find(|&(_, c)| !c.is_whitespace())
                    .map(|(off, _)| ws_byte_idx + off)
                    .unwrap_or(current.len());
                let mut remainder = current[carry_start..].to_string();
                lines.push(line_part);
                remainder.push(ch);
                cur_w = remainder.width();
                current = remainder;
                continue;
            }
            lines.push(std::mem::take(&mut current));
            cur_w = 0;
        }
        if ch.is_whitespace() && !current.is_empty() {
            last_ws = Some(current.len());
        }
        current.push(ch);
        cur_w += ch_w;
    }
    if !current.is_empty() || lines.is_empty() {
        lines.push(current);
    }
    lines
}

fn truncate_str(s: &str, max_width: usize) -> String {
    if max_width == 0 {
        return String::new();
    }
    if s.width() <= max_width {
        return s.to_string();
    }
    let mut out = String::new();
    let mut w = 0usize;
    let budget = max_width.saturating_sub(1);
    for ch in s.chars() {
        let cw = ch.width().unwrap_or(0);
        if w + cw > budget {
            break;
        }
        out.push(ch);
        w += cw;
    }
    out.push('…');
    out
}

fn format_short_path(path: &std::path::Path) -> String {
    let raw = path.to_string_lossy();
    if let Ok(home) = std::env::var("HOME")
        && !home.is_empty()
        && let Some(rest) = raw.strip_prefix(&home)
    {
        return format!("~{rest}");
    }
    raw.into_owned()
}

fn format_tokens(n: u64) -> String {
    if n >= 1_000_000 {
        format!("{:.1}M", n as f64 / 1_000_000.0)
    } else if n >= 1_000 {
        format!("{:.1}k", n as f64 / 1_000.0)
    } else {
        n.to_string()
    }
}

fn render_live_viewport_lines(
    vp: &LiveViewportFrame,
    max_w: usize,
    max_rows: usize,
) -> Vec<Line<'static>> {
    if vp.width == 0 || vp.height == 0 || vp.pixels.is_empty() || max_w == 0 || max_rows == 0 {
        return Vec::new();
    }
    let cols = vp.width.min(max_w);
    let term_rows = vp.height.div_ceil(2).min(max_rows);
    let mut out = Vec::with_capacity(term_rows);
    for row_pair in 0..term_rows {
        let py_top = row_pair * 2;
        let py_bot = py_top + 1;
        let mut spans = Vec::with_capacity(cols);
        for x in 0..cols {
            let sx = (x * vp.width) / cols;
            let sy_top = (py_top * vp.height) / (term_rows * 2);
            let sy_bot = (py_bot * vp.height) / (term_rows * 2);
            let top = vp
                .pixels
                .get(sy_top.min(vp.height - 1) * vp.width + sx.min(vp.width - 1))
                .copied()
                .unwrap_or([0, 0, 0]);
            let bot = vp
                .pixels
                .get(sy_bot.min(vp.height - 1) * vp.width + sx.min(vp.width - 1))
                .copied()
                .unwrap_or(top);
            let is_cursor = vp.cursor.is_some_and(|(cx, cy)| {
                let mapped_cx = (cx * cols) / vp.width.max(1);
                let mapped_cy = (cy * (term_rows * 2)) / vp.height.max(1);
                mapped_cx == x && (mapped_cy == py_top || mapped_cy == py_bot)
            });
            if is_cursor {
                spans.push(Span::styled(
                    "┼",
                    Style::default()
                        .fg(Color::Rgb(255, 240, 64))
                        .bg(Color::Rgb(bot[0], bot[1], bot[2])),
                ));
            } else {
                spans.push(Span::styled(
                    "▀",
                    Style::default()
                        .fg(Color::Rgb(top[0], top[1], top[2]))
                        .bg(Color::Rgb(bot[0], bot[1], bot[2])),
                ));
            }
        }
        out.push(Line::from(spans));
    }
    out
}

fn compact_artifact_uri(uri: &str) -> String {
    if let Some(rest) = uri.strip_prefix("cas://")
        && rest.chars().count() > 10
    {
        let prefix: String = rest.chars().take(10).collect();
        return format!("cas://{prefix}…");
    }
    uri.to_owned()
}

fn normalize_selection(sel: TextSelection, area: Rect) -> ((u16, u16), (u16, u16)) {
    let max_x = area.x + area.width.saturating_sub(1);
    let max_y = area.y + area.height.saturating_sub(1);
    let (a, b) = if (sel.anchor.1, sel.anchor.0) <= (sel.cursor.1, sel.cursor.0) {
        (sel.anchor, sel.cursor)
    } else {
        (sel.cursor, sel.anchor)
    };
    let x0 = a.0.clamp(area.x, max_x);
    let y0 = a.1.clamp(area.y, max_y);
    let x1 = b.0.clamp(area.x, max_x);
    let y1 = b.1.clamp(area.y, max_y);
    ((x0, y0), (x1, y1))
}

fn apply_text_selection_highlight(
    frame: &mut Frame,
    area: Rect,
    sel: TextSelection,
    theme: &ThemePalette,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let ((x0, y0), (x1, y1)) = normalize_selection(sel, area);
    let buf = frame.buffer_mut();
    let max_x = area.x + area.width - 1;
    for y in y0..=y1 {
        let start_x = if y == y0 { x0 } else { area.x };
        let end_x = if y == y1 { x1 } else { max_x };
        for x in start_x..=end_x {
            if let Some(cell) = buf.cell_mut((x, y)) {
                cell.set_bg(theme.action_focused_bg).set_fg(theme.text);
            }
        }
    }
}

/// Extract exact rendered text within `sel` from the current TUI frame.
pub(crate) fn extract_selected_text(
    state: &TuiState,
    width: u16,
    height: u16,
    sel: TextSelection,
) -> String {
    if width == 0 || height == 0 || sel.anchor == sel.cursor {
        return String::new();
    }
    let mut scratch = state.clone();
    scratch.selection = None;
    let backend = ratatui::backend::TestBackend::new(width, height);
    let Ok(mut terminal) = ratatui::Terminal::new(backend);
    let _ = terminal.draw(|frame| render_tui(frame, &scratch));
    let area = Rect::new(0, 0, width, height);
    let ((x0, y0), (x1, y1)) = normalize_selection(sel, area);
    let buf = terminal.backend().buffer();
    let max_x = width - 1;
    let mut lines = Vec::with_capacity((y1 - y0 + 1) as usize);
    for y in y0..=y1 {
        let start_x = if y == y0 { x0 } else { 0 };
        let end_x = if y == y1 { x1 } else { max_x };
        let mut line = String::new();
        for x in start_x..=end_x {
            if let Some(cell) = buf.cell((x, y)) {
                line.push_str(cell.symbol());
            }
        }
        lines.push(line.trim_end().to_owned());
    }
    let joined = lines.join("\n");
    if joined.trim().is_empty() {
        String::new()
    } else {
        joined
    }
}
