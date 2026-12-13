//! The session details column: context, MCP, and token usage, beside the transcript.

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::app::App;
use crate::theme::Theme;

pub fn details_panel(frame: &mut Frame, area: Rect, app: &App, theme: &Theme) {
    if area.width < 16 || area.height < 4 {
        return;
    }
    frame
        .buffer_mut()
        .set_style(area, Style::default().bg(theme.surface));
    let inner = Rect {
        x: area.x + 2,
        y: area.y,
        width: area.width.saturating_sub(4),
        height: area.height,
    };
    let width = inner.width as usize;
    let session = app.display_session();
    let mut lines: Vec<Line<'static>> = Vec::new();

    let title = session
        .map(|session| session.title.as_str())
        .unwrap_or("Session");
    lines.push(Line::from(Span::styled(
        clip(title, width),
        Style::default().fg(theme.text).add_modifier(Modifier::BOLD),
    )));
    lines.push(Line::from(""));

    lines.push(section("Context", theme));
    let (used, window) = context(app, session);
    lines.push(kv("Tokens", count(used), width, theme));
    if let Some(window) = window.filter(|window| *window > 0) {
        lines.push(kv("Window", count(window), width, theme));
        lines.push(kv(
            "Used",
            format!("{:.0}%", used as f64 / window as f64 * 100.0),
            width,
            theme,
        ));
    }
    lines.push(Line::from(""));

    lines.push(section("MCP", theme));
    lines.push(kv(
        "Connected",
        app.metrics.mcp_connected.to_string(),
        width,
        theme,
    ));
    lines.push(kv(
        "Configured",
        app.metrics.mcp_configured.to_string(),
        width,
        theme,
    ));
    lines.push(Line::from(""));

    lines.push(section("Token Usage", theme));
    if let Some(session) = session {
        let tokens = &session.tokens;
        let input = tokens.reported_in.unwrap_or(tokens.estimated_in);
        let output = tokens.reported_out.unwrap_or(tokens.estimated_out);
        lines.push(kv("Input", count(input), width, theme));
        lines.push(kv("Output", count(output), width, theme));
        lines.push(kv("Calls", tokens.calls.to_string(), width, theme));
        lines.push(kv(
            "Steps",
            session.activity.len().to_string(),
            width,
            theme,
        ));
        lines.push(kv("Total", count(input + output), width, theme));
    } else {
        lines.push(kv("Input", "--", width, theme));
        lines.push(kv("Output", "--", width, theme));
    }
    lines.push(kv(
        "TPS",
        app.metrics
            .tokens_per_sec
            .map(|rate| format!("{rate:.1}"))
            .unwrap_or_else(|| "--".to_owned()),
        width,
        theme,
    ));
    lines.push(kv("Run", duration(app.metrics.elapsed_ms), width, theme));
    lines.push(Line::from(""));

    lines.push(section("Model", theme));
    lines.push(kv(
        "Provider",
        app.metrics.provider.as_deref().unwrap_or("unset"),
        width,
        theme,
    ));
    let model = app
        .metrics
        .model
        .as_deref()
        .or_else(|| session.and_then(|session| session.model.as_deref()))
        .unwrap_or("unset");
    lines.push(kv(
        "Model",
        clip(model, width.saturating_sub(8)),
        width,
        theme,
    ));

    lines.truncate(inner.height as usize);
    frame.render_widget(Paragraph::new(lines), inner);
}

fn section(title: &str, theme: &Theme) -> Line<'static> {
    Line::from(Span::styled(
        title.to_owned(),
        Style::default()
            .fg(theme.accent)
            .add_modifier(Modifier::BOLD),
    ))
}

fn kv(label: &str, value: impl Into<String>, width: usize, theme: &Theme) -> Line<'static> {
    let value = value.into();
    let value = clip(
        &value,
        width.saturating_sub(UnicodeWidthStr::width(label) + 1),
    );
    if value.is_empty() {
        return Line::from(Span::styled(clip(label, width), theme.muted()));
    }
    let label_width = UnicodeWidthStr::width(label);
    let value_width = UnicodeWidthStr::width(value.as_str());
    let gap = width.saturating_sub(label_width + 1 + value_width);
    Line::from(vec![
        Span::styled(label.to_owned(), theme.muted()),
        Span::raw(" ".repeat(1 + gap)),
        Span::styled(value, Style::default().fg(theme.text)),
    ])
}

fn context(app: &App, session: Option<&crate::app::SessionView>) -> (u64, Option<u64>) {
    if let (Some(session), Some((id, meter))) = (session, app.context_detail.as_ref())
        && *id == session.id
    {
        return (meter.used, Some(meter.window));
    }
    (app.metrics.context_used, app.metrics.context_window)
}

fn count(value: u64) -> String {
    let digits = value.to_string();
    let mut out = String::new();
    for (index, digit) in digits.chars().rev().enumerate() {
        if index > 0 && index % 3 == 0 {
            out.push(',');
        }
        out.push(digit);
    }
    out.chars().rev().collect()
}

fn duration(ms: u64) -> String {
    let seconds = ms / 1000;
    if seconds >= 3600 {
        format!("{}h {}m", seconds / 3600, (seconds % 3600) / 60)
    } else if seconds >= 60 {
        format!("{}m {}s", seconds / 60, seconds % 60)
    } else {
        format!("{seconds}s")
    }
}

fn clip(text: &str, max: usize) -> String {
    if UnicodeWidthStr::width(text) <= max {
        return text.to_owned();
    }
    if max == 0 {
        return String::new();
    }
    let mut out = String::new();
    let mut used = 0;
    for ch in text.chars() {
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
    use ratatui::backend::TestBackend;
    use vikram_contracts::SessionId;
    use vikram_runtime::types::{SessionSnapshot, TurnState};

    fn app() -> App {
        let mut app = App::new(false);
        app.metrics.mcp_connected = 2;
        app.metrics.mcp_configured = 3;
        app.metrics.provider = Some("local".to_owned());
        app.metrics.model = Some("qwen3".to_owned());
        app.sessions
            .push(SessionView::from_snapshot(SessionSnapshot {
                id: SessionId::generate(),
                title: "Greeting".to_owned(),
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
        app
    }

    fn drawn(app: &App) -> String {
        let mut terminal = Terminal::new(TestBackend::new(40, 30)).expect("terminal");
        terminal
            .draw(|frame| details_panel(frame, frame.area(), app, &Theme::new(false)))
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
    fn the_column_names_the_session_and_its_counts() {
        let app = app();
        let text = drawn(&app);
        assert!(text.contains("Greeting"), "{text}");
        assert!(text.contains("Context"), "{text}");
        assert!(text.contains("MCP"), "{text}");
        assert!(text.contains("Token Usage"), "{text}");
        assert!(text.contains("local"), "{text}");
        assert!(text.contains("qwen3"), "{text}");
    }

    #[test]
    fn thousands_are_grouped() {
        assert_eq!(count(0), "0");
        assert_eq!(count(999), "999");
        assert_eq!(count(1_000), "1,000");
        assert_eq!(count(343_481), "343,481");
    }

    #[test]
    fn a_tight_row_still_shows_that_it_has_a_value() {
        let line = kv("Configured", "123", 12, &Theme::new(false));
        let text: String = line
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect();
        assert_eq!(text, "Configured …");
    }

    #[test]
    fn wide_characters_do_not_overflow_a_detail_row() {
        let line = kv("Model", "漢字abc", 10, &Theme::new(false));
        let width: usize = line
            .spans
            .iter()
            .map(|span| UnicodeWidthStr::width(span.content.as_ref()))
            .sum();
        assert!(width <= 10, "row is {width} columns");
    }
}
