//! The landing screen for an empty session: wordmark, prompt, and the current posture.

use std::path::{Path, PathBuf};

use ratatui::Frame;
use ratatui::layout::{Alignment, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Paragraph};
use vikram_runtime::types::{RuntimeStatus, TurnState};

use crate::app::{App, Focus};
use crate::theme::Theme;

const GLYPHS: [[&str; 7]; 6] = [
    [
        "█   █",
        "█   █",
        "█   █",
        "█   █",
        " █ █ ",
        " █ █ ",
        "  █  ",
    ],
    ["███", " █ ", " █ ", " █ ", " █ ", " █ ", "███"],
    [
        "█   █",
        "█  █ ",
        "█ █  ",
        "██   ",
        "█ █  ",
        "█  █ ",
        "█   █",
    ],
    [
        "████ ",
        "█   █",
        "█   █",
        "████ ",
        "█  █ ",
        "█   █",
        "█   █",
    ],
    [
        " ███ ",
        "█   █",
        "█   █",
        "█████",
        "█   █",
        "█   █",
        "█   █",
    ],
    [
        "█   █",
        "██ ██",
        "█ █ █",
        "█   █",
        "█   █",
        "█   █",
        "█   █",
    ],
];

const MASCOT: [&str; 7] = [
    "    ██████████████    ",
    "    ██  ██████  ██    ",
    "  ██████████████████  ",
    "██████████████████████",
    "  ██████████████████  ",
    "      ████  ████      ",
    "      ████  ████      ",
];

const MASCOT_COLOR: Color = Color::Rgb(217, 119, 87);

const WORDMARK_WIDTH: u16 = 38;
const WORDMARK_HEIGHT: u16 = 8;

/// The landing screen is for a session that has not started a turn: no messages, no activity, no
/// plan, and no panel already asking for an answer. The draft is allowed: the landing prompt is the
/// input, the way OpenCode's is, so typing keeps the screen up.
pub fn is_welcome(app: &App) -> bool {
    if app.suggestions.is_some() || app.overlay.is_some() {
        return false;
    }
    match app.display_session() {
        Some(session) => {
            session.messages.is_empty()
                && session.activity.is_empty()
                && session.plan.is_none()
                && session.turn == TurnState::Idle
                && session.queued == 0
        }
        None => app.pending_input.is_empty(),
    }
}

pub fn fits(area: Rect, app: &App) -> bool {
    area.width >= 52 && area.height >= layout_height(app)
}

pub fn render(frame: &mut Frame, area: Rect, app: &App, theme: &Theme) {
    if theme.ascii {
        render_ascii(frame, area, app, theme);
        return;
    }
    if !fits(area, app) {
        return;
    }
    let width = area.width.saturating_sub(4).min(88);
    let content_x = area.x + (area.width - width) / 2;
    let total = layout_height(app);
    let mut y = area.y + (area.height - total) / 2;

    let mascot_width = MASCOT
        .iter()
        .map(|row| row.chars().count())
        .max()
        .unwrap_or(0) as u16;
    let mascot_area = Rect {
        x: area.x + (area.width.saturating_sub(mascot_width)) / 2,
        y,
        width: mascot_width,
        height: MASCOT.len() as u16,
    };
    frame.render_widget(Paragraph::new(mascot_lines(theme)), mascot_area);
    y += MASCOT.len() as u16 + 1;

    let wordmark = wordmark_lines(theme);
    let wordmark_area = Rect {
        x: area.x + (area.width.saturating_sub(WORDMARK_WIDTH)) / 2,
        y,
        width: WORDMARK_WIDTH,
        height: WORDMARK_HEIGHT,
    };
    frame.render_widget(Paragraph::new(wordmark), wordmark_area);
    y += WORDMARK_HEIGHT + 1;

    let prompt_width = width.min(78);
    let prompt_height = draft_lines(app) + 1;
    let prompt_area = Rect {
        x: area.x + (area.width - prompt_width) / 2,
        y,
        width: prompt_width,
        height: prompt_height,
    };
    let block = Block::default()
        .borders(Borders::LEFT)
        .border_type(BorderType::Thick)
        .border_style(Style::default().fg(theme.accent))
        .style(Style::default().bg(theme.surface));
    let (lines, cursor) = prompt_lines(app, theme, prompt_width);
    frame.render_widget(Paragraph::new(lines).block(block), prompt_area);
    if let Some((cursor_x, cursor_y)) = cursor
        && app.focus == Focus::Input
    {
        frame.set_cursor_position((prompt_area.x + 1 + cursor_x, prompt_area.y + cursor_y));
    }
    y += prompt_height + 1;

    let footer = Rect {
        x: content_x,
        y,
        width,
        height: 1,
    };
    let directory = app
        .display_session()
        .map(|session| session.cwd.clone())
        .unwrap_or_else(|| app.workspace_root.clone());
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            display_path(&directory),
            theme.muted(),
        ))),
        footer,
    );
    frame.render_widget(
        Paragraph::new(shortcuts(theme)).alignment(Alignment::Right),
        footer,
    );
}

pub fn status(frame: &mut Frame, area: Rect, app: &App, theme: &Theme) {
    if area.height == 0 {
        return;
    }
    let (label, color) = match &app.status {
        RuntimeStatus::Initializing => ("initializing", theme.warn),
        RuntimeStatus::Active => ("active", theme.ok),
        RuntimeStatus::Idle => ("idle", theme.ok),
        RuntimeStatus::Stopping => ("stopping", theme.warn),
        RuntimeStatus::Error(_) => ("error", theme.error),
    };
    let left = Line::from(vec![
        Span::styled("● ", Style::default().fg(color)),
        Span::styled(format!("Vikram Runtime: {label}"), theme.muted()),
        Span::raw("   "),
        Span::styled(format!("{} MCP", app.metrics.mcp_connected), theme.muted()),
    ]);
    let right = Line::from(Span::styled(
        format!("v{}", env!("CARGO_PKG_VERSION")),
        Style::default().fg(theme.faint),
    ));
    frame.render_widget(Paragraph::new(left), area);
    frame.render_widget(Paragraph::new(right).alignment(Alignment::Right), area);
}

fn layout_height(app: &App) -> u16 {
    MASCOT.len() as u16 + 1 + WORDMARK_HEIGHT + 1 + draft_lines(app) + 1 + 1 + 1
}

fn draft_lines(app: &App) -> u16 {
    let lines = app
        .display_session()
        .map(|session| session.editor.line_count())
        .unwrap_or(1);
    lines.clamp(1, 5) as u16
}

fn prompt_lines(
    app: &App,
    theme: &Theme,
    prompt_width: u16,
) -> (Vec<Line<'static>>, Option<(u16, u16)>) {
    let inner_width = prompt_width.saturating_sub(1) as usize;
    let text_room = inner_width.saturating_sub(3);
    let Some(session) = app.display_session() else {
        return (
            vec![placeholder(theme), metadata(app, theme, text_room)],
            Some((3, 0)),
        );
    };
    let editor = &session.editor;
    if editor.is_empty() {
        return (
            vec![placeholder(theme), metadata(app, theme, text_room)],
            Some((3, 0)),
        );
    }
    let visible = editor.line_count().clamp(1, 5);
    let (cursor_row, _) = editor.cursor();
    let start = cursor_row.saturating_sub(visible.saturating_sub(1));
    let mut lines = Vec::new();
    for row in start..(start + visible).min(editor.line_count()) {
        let text = editor.line(row).unwrap_or("");
        let clipped: String = text.chars().take(text_room).collect();
        let prefix = if row == 0 { " ❯ " } else { "   " };
        lines.push(Line::from(vec![
            Span::styled(
                prefix,
                Style::default()
                    .fg(theme.accent)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(clipped, Style::default().fg(theme.text)),
        ]));
    }
    lines.push(metadata(app, theme, text_room));
    let cursor_x = (3 + editor.cursor_x()).min(inner_width.saturating_sub(1));
    let cursor_y = cursor_row.saturating_sub(start);
    (lines, Some((cursor_x as u16, cursor_y as u16)))
}

fn placeholder(theme: &Theme) -> Line<'static> {
    Line::from(vec![
        Span::styled(
            " ❯ ",
            Style::default()
                .fg(theme.accent)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(" Ask Vikram anything... ", Style::default().fg(theme.text)),
        Span::styled("\"Fix broken tests\"", theme.muted()),
    ])
}

fn metadata(app: &App, theme: &Theme, room: usize) -> Line<'static> {
    let provider = app.metrics.provider.as_deref().unwrap_or("unset");
    let model = app
        .metrics
        .model
        .as_deref()
        .or_else(|| {
            app.display_session()
                .and_then(|session| session.model.as_deref())
        })
        .unwrap_or("unset");
    let text = if provider == "unset" && model == "unset" {
        format!("{} · model unset", app.mode.label())
    } else {
        format!("{} · {} {}", app.mode.label(), provider, model)
    };
    Line::from(vec![
        Span::raw("   "),
        Span::styled(clip(&text, room), theme.muted()),
    ])
}

fn shortcuts(theme: &Theme) -> Line<'static> {
    let key = Style::default()
        .fg(theme.accent)
        .add_modifier(Modifier::BOLD);
    let label = theme.muted();
    Line::from(vec![
        Span::styled("shift+tab", key),
        Span::styled(" agents", label),
        Span::raw("   "),
        Span::styled("ctrl+p", key),
        Span::styled(" commands", label),
    ])
}

fn mascot_lines(_theme: &Theme) -> Vec<Line<'static>> {
    let body = Style::default()
        .fg(MASCOT_COLOR)
        .add_modifier(Modifier::BOLD);
    MASCOT
        .iter()
        .map(|row| Line::from(Span::styled(row.to_string(), body)))
        .collect()
}

fn wordmark_lines(theme: &Theme) -> Vec<Line<'static>> {
    let main = Style::default()
        .fg(theme.accent)
        .add_modifier(Modifier::BOLD);
    let shadow = Style::default().fg(theme.accent_dim);
    let rows: Vec<String> = (0..7)
        .map(|row| {
            GLYPHS
                .iter()
                .map(|glyph| glyph[row])
                .collect::<Vec<_>>()
                .join("  ")
        })
        .collect();
    let mut lines: Vec<Line<'static>> = rows
        .iter()
        .map(|row| Line::from(Span::styled(row.clone(), main)))
        .collect();
    if let Some(last) = rows.last() {
        lines.push(Line::from(Span::styled(last.clone(), shadow)));
    }
    lines
}

fn render_ascii(frame: &mut Frame, area: Rect, app: &App, theme: &Theme) {
    let draft = app
        .display_session()
        .map(|session| session.editor.text())
        .unwrap_or_default();
    let prompt = if draft.is_empty() {
        "> type a message and press Enter".to_owned()
    } else {
        format!("> {}", draft.lines().last().unwrap_or_default())
    };
    let directory = app
        .display_session()
        .map(|session| session.cwd.clone())
        .unwrap_or_else(|| app.workspace_root.clone());
    let lines = vec![
        Line::from(Span::styled(
            "V I K R A M",
            Style::default()
                .fg(theme.accent)
                .add_modifier(Modifier::BOLD),
        )),
        Line::from(""),
        Line::from(Span::styled(prompt, Style::default().fg(theme.text))),
        Line::from(Span::styled(
            format!(
                "{}    shift+tab agents   ctrl+p commands",
                display_path(&directory)
            ),
            theme.muted(),
        )),
    ];
    let height = lines.len() as u16;
    let rect = Rect {
        x: area.x,
        y: area.y + area.height.saturating_sub(height) / 2,
        width: area.width,
        height,
    };
    frame.render_widget(Paragraph::new(lines).alignment(Alignment::Center), rect);
}

fn display_path(path: &Path) -> String {
    let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else {
        return path.display().to_string();
    };
    match path.strip_prefix(&home) {
        Ok(rest) if rest.as_os_str().is_empty() => "~".to_owned(),
        Ok(rest) => format!("~/{}", rest.display()),
        Err(_) => path.display().to_string(),
    }
}

fn clip(text: &str, max: usize) -> String {
    let flat: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= max {
        return flat;
    }
    format!(
        "{}…",
        flat.chars().take(max.saturating_sub(1)).collect::<String>()
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::SessionView;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use vikram_contracts::SessionId;
    use vikram_runtime::types::SessionSnapshot;

    fn empty(app: &mut App) {
        app.sessions
            .push(SessionView::from_snapshot(SessionSnapshot {
                id: SessionId::generate(),
                title: "New Session".to_owned(),
                cwd: "/work".into(),
                model: None,
                messages: Vec::new(),
                turn: TurnState::Idle,
                outcome: None,
                tokens: Default::default(),
                created_ms: 0,
                updated_ms: 0,
                bot: None,
                queued: 0,
                queue: Vec::new(),
                steer_text: None,
                queue_text: None,
                project_id: None,
                status: "active".to_owned(),
                title_source: "generic".to_owned(),
                title_status: "pending".to_owned(),
                turn_times: Vec::new(),
            }));
    }

    fn drawn(app: &mut App) -> String {
        let mut terminal = Terminal::new(TestBackend::new(100, 32)).expect("terminal");
        terminal
            .draw(|frame| render(frame, frame.area(), app, &Theme::new(false)))
            .expect("draw");
        terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect()
    }

    #[test]
    fn an_untouched_session_is_the_landing_screen() {
        let mut app = App::new(false);
        empty(&mut app);
        assert!(is_welcome(&app));
        let text = drawn(&mut app);
        assert!(text.contains("Ask Vikram anything"), "{text}");
        assert!(text.contains("Accept edit"), "{text}");
        assert!(text.contains("shift+tab agents"), "{text}");
    }

    #[test]
    fn typing_stays_on_the_landing_screen() {
        let mut app = App::new(false);
        empty(&mut app);
        app.sessions[0].editor.insert_char('h');
        assert!(is_welcome(&app));
        let text = drawn(&mut app);
        assert!(text.contains("h"), "{text}");
        assert!(text.contains("Accept edit"), "{text}");
    }

    #[test]
    fn a_running_turn_leaves_the_landing_screen() {
        let mut app = App::new(false);
        empty(&mut app);
        app.sessions[0].turn = TurnState::Streaming;
        assert!(!is_welcome(&app));
    }

    #[test]
    fn a_message_or_activity_also_leaves_the_landing_screen() {
        let mut app = App::new(false);
        empty(&mut app);
        app.sessions[0]
            .messages
            .push(vikram_contracts::Message::user("hello"));
        assert!(!is_welcome(&app));
    }

    #[test]
    fn a_short_window_skips_the_landing_screen() {
        let mut app = App::new(false);
        empty(&mut app);
        assert!(!fits(Rect::new(0, 0, 40, 10), &app));
        assert!(fits(Rect::new(0, 0, 100, 32), &app));
    }
}
