//! The landing screen for an empty session: wordmark, prompt, and the current posture.

use std::path::{Path, PathBuf};

use ratatui::Frame;
use ratatui::layout::{Alignment, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Paragraph};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};
use vikram_runtime::types::{RuntimeStatus, TurnState};

use crate::app::{App, Focus};
use crate::theme::Theme;

/// The Vikram mark, sampled to 52×38 pixels and reduced to the palette below. Each terminal row
/// carries two pixel rows: `▀` paints the upper pixel as the foreground and the lower one as the
/// background, which keeps the mark's height without stretching it.
const LOGO_WIDTH: u16 = 52;
const LOGO_HEIGHT: u16 = 19;
const LOGO_ROWS: [&str; 38] = [
    "...............................................gggww",
    "..........................................ggwwWWWWWg",
    "....................................ggwwWWWWWWWWWWw.",
    "..............................gggwWWWWWWWWWWWWWWWW..",
    ".........................ggwWWWWWWWWWWWWWWWWWWWWWg..",
    "....................gwwWWWWWWWWWWWWWWWWWWWWWWWWWw...",
    "..................gWWWWWWWWWWWWWWWWWWWWWWWWWWWWW....",
    ".................wWWWWWWWWWWWWWWWWWWWWWWWWWWWWWg....",
    "................gWWWWWWWWWWWWWWWWWWWWWWWWWWWWWw.....",
    "................WWWWWWWWWWWWWWWWWWWWWWWWWWWWWW......",
    "...............gWWWWWWWWWWWWWWWWWWWWWWWWWWWWWg......",
    "...............WWWWWWWWWWWWWWWWWgg...WWWWWWWw.......",
    "..............wWWWWWWWWWWWWWgg.......wWWWWWW........",
    ".............gWWWWWWWWWWgg...........wWWWWWg........",
    ".............WWWWWWWWg...............wWWWWw.........",
    "............gWWWWWWWw................wWWWW..........",
    "...........gWWWWWWWWg...pbp..........wWWWg..........",
    "...........wWWWWWWWWg.....bclp.......wWWw...........",
    "..........gWWWWWWWWWg.......lcclb....gWW............",
    "..........WWWWWWWWWWg........pclclb..gWg............",
    ".........gWWWWWWWWWWg.........lllllb.ww.............",
    ".........WWWWWWWWWWWg.........llllllpg..............",
    "........wWWWWWWWWWWWg.........llllllb...............",
    ".......gWWWWWWWWWWWWg.........lllllbbp..............",
    ".......WWWWWWWWWWWWWg.........lllbbbbp..............",
    "......gWWWWWWWWWWWWg..........lllbbbbb..............",
    "......WWWWWWWWWWWg...ppppppp..blbbbbbbp.............",
    ".....wWWWWWWWWWg...pbbbbbbbb..bbbbbbbbp.............",
    "....gWWWWWWWWw....pbpppppppp..bbbbbbpppp............",
    "....WWWWWWWwg.................bbbbbppppp............",
    "...gWWWWWWg...pbbbpppppppp....bbbbppppppp...........",
    "...WWWWWg...pblbbbbbbbbbb.....bbbpppppppp...........",
    "..gWWWg....pbbppppppppppp.....bbppppppppp...........",
    "..WWw.........................pppppppppppp..........",
    ".wWg...pbbbbbbbbbbbpppp.......pppppppppppp..........",
    "gg...pllllllbbbbbbbbbbp.......ppppppppppppp.........",
    "...plclllllllbbbbbbbbp........ppppppppppppp.........",
    "..lcclllllllllbbbbbbb.........pppppppppppppp........",
];

// Palette codes used by `LOGO_ROWS`; `.` is the landing screen's own background.
const LOGO_WHITE: Color = Color::Rgb(249, 245, 244);
const LOGO_WHITE_EDGE: Color = Color::Rgb(207, 201, 199);
const LOGO_GREY: Color = Color::Rgb(164, 162, 162);
const LOGO_CYAN: Color = Color::Rgb(99, 181, 241);
const LOGO_LIGHT_BLUE: Color = Color::Rgb(86, 148, 248);
const LOGO_BLUE: Color = Color::Rgb(86, 96, 249);
const LOGO_PURPLE: Color = Color::Rgb(77, 44, 235);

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

    let logo_area = Rect {
        x: area.x + (area.width.saturating_sub(LOGO_WIDTH)) / 2,
        y,
        width: LOGO_WIDTH,
        height: LOGO_HEIGHT,
    };
    frame.render_widget(Paragraph::new(logo_lines(theme)), logo_area);
    y += LOGO_HEIGHT + 1;

    let wordmark_area = Rect {
        x: content_x,
        y,
        width,
        height: 1,
    };
    frame.render_widget(
        Paragraph::new(wordmark()).alignment(Alignment::Center),
        wordmark_area,
    );
    y += 2;

    let prompt_width = width;
    let prompt_h = prompt_height(app);
    let prompt_area = Rect {
        x: area.x + (area.width - prompt_width) / 2,
        y,
        width: prompt_width,
        height: prompt_h,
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
    y += prompt_h + 1;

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
    LOGO_HEIGHT + 1 + 1 + 1 + prompt_height(app) + 1 + 1
}

fn draft_lines(app: &App) -> u16 {
    let lines = app
        .display_session()
        .map(|session| session.editor.line_count())
        .unwrap_or(1);
    lines.clamp(1, 5) as u16
}

fn prompt_height(app: &App) -> u16 {
    draft_lines(app) + 3
}

fn prompt_lines(
    app: &App,
    theme: &Theme,
    prompt_width: u16,
) -> (Vec<Line<'static>>, Option<(u16, u16)>) {
    let inner_width = prompt_width.saturating_sub(1) as usize;
    let text_room = inner_width.saturating_sub(3);
    let mut lines = vec![Line::from("")];
    let Some(session) = app.display_session() else {
        lines.push(placeholder(theme));
        lines.push(metadata(app, theme, text_room));
        lines.push(Line::from(""));
        return (lines, Some((3, 1)));
    };
    let editor = &session.editor;
    if editor.is_empty() {
        lines.push(placeholder(theme));
        lines.push(metadata(app, theme, text_room));
        lines.push(Line::from(""));
        return (lines, Some((3, 1)));
    }
    let visible = editor.line_count().clamp(1, 5);
    let (cursor_row, _) = editor.cursor();
    let start = cursor_row.saturating_sub(visible.saturating_sub(1));
    for row in start..(start + visible).min(editor.line_count()) {
        let text = editor.line(row).unwrap_or("");
        let clipped = clip_cells(text, text_room);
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
    lines.push(Line::from(""));
    let cursor_x = (3 + editor.cursor_x()).min(inner_width.saturating_sub(1));
    let cursor_y = 1 + cursor_row.saturating_sub(start);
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
        Span::styled("Ask Vikram anything... ", Style::default().fg(theme.text)),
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

/// One palette code from `LOGO_ROWS`, or the landing screen's background for an empty pixel.
fn logo_color(code: char, background: Color) -> Color {
    match code {
        'W' => LOGO_WHITE,
        'w' => LOGO_WHITE_EDGE,
        'g' => LOGO_GREY,
        'c' => LOGO_CYAN,
        'l' => LOGO_LIGHT_BLUE,
        'b' => LOGO_BLUE,
        'p' => LOGO_PURPLE,
        _ => background,
    }
}

fn logo_lines(theme: &Theme) -> Vec<Line<'static>> {
    let background = theme.bg;
    LOGO_ROWS
        .chunks(2)
        .map(|rows| {
            let upper = rows[0].chars();
            let lower = rows[1].chars();
            let mut spans: Vec<Span<'static>> = Vec::new();
            let mut run: Option<(Color, Color, usize)> = None;
            for (top, bottom) in upper.zip(lower) {
                let top = logo_color(top, background);
                let bottom = logo_color(bottom, background);
                match run {
                    Some((last_top, last_bottom, count))
                        if last_top == top && last_bottom == bottom =>
                    {
                        run = Some((last_top, last_bottom, count + 1));
                    }
                    Some((last_top, last_bottom, count)) => {
                        spans.push(half_block(last_top, last_bottom, count));
                        run = Some((top, bottom, 1));
                    }
                    None => run = Some((top, bottom, 1)),
                }
            }
            if let Some((top, bottom, count)) = run {
                spans.push(half_block(top, bottom, count));
            }
            Line::from(spans)
        })
        .collect()
}

fn half_block(top: Color, bottom: Color, count: usize) -> Span<'static> {
    Span::styled("▀".repeat(count), Style::default().fg(top).bg(bottom))
}

/// The wordmark takes the mark's own palette left to right, so the name reads as part of the logo
/// rather than a caption under it.
fn wordmark() -> Line<'static> {
    let letters = [
        ('V', LOGO_WHITE),
        ('I', LOGO_WHITE),
        ('K', LOGO_CYAN),
        ('R', LOGO_LIGHT_BLUE),
        ('A', LOGO_BLUE),
        ('M', LOGO_PURPLE),
    ];
    let mut spans: Vec<Span<'static>> = Vec::new();
    for (index, (letter, colour)) in letters.into_iter().enumerate() {
        if index > 0 {
            spans.push(Span::raw("   "));
        }
        spans.push(Span::styled(
            letter.to_string(),
            Style::default().fg(colour).add_modifier(Modifier::BOLD),
        ));
    }
    Line::from(spans)
}

fn render_ascii(frame: &mut Frame, area: Rect, app: &App, theme: &Theme) {
    let session = app.display_session();
    let (prompt, cursor_offset) = match session {
        Some(session) if !session.editor.is_empty() => {
            let (row, col) = session.editor.cursor();
            let line = session.editor.line(row).unwrap_or("");
            let before: String = line.chars().take(col).collect();
            let offset = 2 + UnicodeWidthStr::width(before.as_str());
            (format!("> {line}"), offset)
        }
        _ => ("> type a message and press Enter".to_owned(), 2),
    };
    let prompt_width = UnicodeWidthStr::width(prompt.as_str());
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
    if app.focus == Focus::Input && area.width > 0 {
        let visible = prompt_width.min(area.width as usize);
        let start = area.width.saturating_sub(visible as u16).saturating_div(2);
        let offset = u16::try_from(cursor_offset).unwrap_or(u16::MAX);
        let x = (rect.x + start + offset).min(area.x + area.width - 1);
        frame.set_cursor_position((x, rect.y + 2));
    }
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

fn clip_cells(text: &str, max: usize) -> String {
    let mut out = String::new();
    let mut used = 0;
    for ch in text.chars() {
        let width = UnicodeWidthChar::width(ch).unwrap_or(0);
        if used + width > max {
            break;
        }
        out.push(ch);
        used += width;
    }
    out
}

fn clip(text: &str, max: usize) -> String {
    let flat: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if UnicodeWidthStr::width(flat.as_str()) <= max {
        return flat;
    }
    if max == 0 {
        return String::new();
    }
    let mut out = String::new();
    let mut used = 0;
    for ch in flat.chars() {
        let width = UnicodeWidthChar::width(ch).unwrap_or(0);
        if used + width + 1 > max {
            break;
        }
        out.push(ch);
        used += width;
    }
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::SessionView;
    use ratatui::Terminal;
    use ratatui::backend::{Backend, TestBackend};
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

    #[test]
    fn the_landing_screen_fits_in_exactly_the_height_it_lays_out() {
        let mut app = App::new(false);
        empty(&mut app);
        let height = layout_height(&app);
        assert!(fits(Rect::new(0, 0, 100, height), &app));
        assert!(!fits(Rect::new(0, 0, 100, height - 1), &app));
    }

    #[test]
    fn ascii_mode_still_places_the_terminal_cursor_on_the_prompt() {
        let mut app = App::new(false);
        empty(&mut app);
        let mut terminal = Terminal::new(TestBackend::new(100, 32)).expect("terminal");
        terminal
            .draw(|frame| render(frame, frame.area(), &app, &Theme::new(true)))
            .expect("draw");
        let position = terminal
            .backend_mut()
            .get_cursor_position()
            .expect("cursor");
        assert_eq!(position.y, 16);
        assert!(position.x > 0);
    }

    #[test]
    fn ascii_mode_places_the_cursor_inside_the_draft() {
        let mut app = App::new(false);
        empty(&mut app);
        app.sessions[0].editor.set_text("ab");
        app.sessions[0].editor.move_left();
        let mut terminal = Terminal::new(TestBackend::new(100, 32)).expect("terminal");
        terminal
            .draw(|frame| render(frame, frame.area(), &app, &Theme::new(true)))
            .expect("draw");
        let position = terminal
            .backend_mut()
            .get_cursor_position()
            .expect("cursor");
        // `> ab` is centred in 100 columns: it starts at 48, and the cursor before `b` is
        // three cells in (`> ` plus `a`).
        assert_eq!((position.x, position.y), (51, 16));
    }
}
