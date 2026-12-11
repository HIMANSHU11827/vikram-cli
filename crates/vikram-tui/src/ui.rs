//! Rendering entry point. Widgets live in [`crate::widgets`].

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph};
use unicode_width::UnicodeWidthStr;

use crate::app::{App, Focus, Overlay};
use crate::layout;
use crate::theme::Theme;
use crate::widgets;

pub fn draw(frame: &mut Frame, app: &mut App) {
    let theme = app.theme.unwrap_or_else(|| Theme::new(app.ascii));
    let area = frame.area();
    app.thought_hits.clear();
    // Every hit region is rewritten by the widget that draws it, and only when that widget draws.
    // A panel that is not on screen this frame — closed overlay, hidden bots pane, a terminal too
    // small to lay out — must not leave the last frame's rectangles answering clicks.
    app.tab_hits.clear();
    app.new_session_x = None;
    app.picker_rows.clear();
    app.suggestion_rows.clear();
    app.picker_x = None;
    app.picker_verbs.clear();
    app.overlay_clicks.clear();
    app.overlay_rect = None;
    app.bot_hits.clear();
    app.bots_rect = None;
    app.conversation_rect = None;

    // Painted once, over the whole window, before anything is drawn on it. Every widget after this
    // writes a foreground and leaves the background alone, so one pass is enough — and a second
    // pass at the end would flatten every band the widgets painted on purpose. The tiny-terminal
    // branch paints its own, since it never reaches this line.
    paint_background(frame, area, &theme);

    if area.width < 24 || area.height < 6 {
        let message =
            Paragraph::new(Line::styled("terminal too small", theme.secondary())).centered();
        frame.render_widget(message, area);
        return;
    }

    let show_hive = !app.rosters.is_empty();
    let show_bots = app.show_bots && !app.bots.is_empty();
    let input_lines = app
        .display_session()
        .map(|s| s.editor.line_count())
        .unwrap_or(1);
    // A notice is feedback the operator asked for by pressing something. It gets a row of its own
    // directly above the input so it can never be confused with the transcript or the status line.
    // Only warnings and errors arrive here; informational notes live in the transcript.
    let has_notice = app.live_notice().is_some();
    // The plasma pulse already lives in the status row under the composer. Repeating the same
    // "receiving" state in a second row above the composer reads as two competing status lines.
    let show_notice = has_notice;
    let welcome_state = widgets::welcome::is_welcome(app);
    let show_details = app
        .display_session()
        .is_some_and(|session| !session.messages.is_empty() || !session.activity.is_empty());
    let regions = layout::layout_with_details(
        area,
        &app.layout,
        show_hive,
        show_bots,
        show_details,
        input_lines,
        show_notice,
    );
    app.bots_rect = regions.bots.map(|r| (r.x, r.y, r.width, r.height));

    widgets::session_tabs(frame, regions.tabs, app, &theme);

    // While a tool waits for yes/no, the question is docked in rows reserved below the transcript.
    // Without the reservation the panel clears the rows it is asking about, which is exactly what
    // the operator needs to read.
    let approvals_open = matches!(app.overlay, Some(Overlay::Approvals { .. }));

    // The plan strip is one row the transcript lends, directly above the composer: what the agent
    // intends belongs beside the input, not buried in the scrollback. A session with no plan keeps
    // every row, and a question that needs an answer outranks the plan, so the strip yields to it.
    let mut transcript = regions.conversation;
    let plan_area = if approvals_open || transcript.height < 2 {
        None
    } else {
        match app.display_session() {
            Some(session) if widgets::panels::plan_lines(session, &theme, app.ascii).is_some() => {
                let rect = Rect {
                    y: transcript.y + transcript.height - 1,
                    height: 1,
                    ..transcript
                };
                transcript.height -= 1;
                Some(rect)
            }
            _ => None,
        }
    };

    let reserved = if approvals_open {
        widgets::approval_panel_height(app, &theme)
            .min(transcript.height / 2)
            .min(transcript.height.saturating_sub(3))
    } else {
        0
    };
    let conversation = Rect {
        height: transcript.height.saturating_sub(reserved),
        ..transcript
    };
    let question = Rect {
        y: transcript.y + conversation.height,
        height: reserved,
        ..transcript
    };
    app.conversation_rect = Some((
        conversation.x,
        conversation.y,
        conversation.width,
        conversation.height,
    ));

    let welcome_area = if welcome_state {
        let bottom = regions.input.y + regions.input.height;
        Rect {
            y: regions.conversation.y,
            height: bottom.saturating_sub(regions.conversation.y),
            ..regions.conversation
        }
    } else {
        conversation
    };
    let welcome = welcome_state && widgets::welcome::fits(welcome_area, app);

    let thought_hits = match app.display_session() {
        // A session that has not said anything yet is the same state as no session at all from the
        // operator's side: an empty area with a cursor in the input. Both get the card. Activity is
        // checked as well as messages, because a session can be all tool rows and no prose.
        Some(session) if !(session.messages.is_empty() && session.activity.is_empty()) => {
            widgets::conversation(frame, conversation, app, session, &theme)
        }
        _ => {
            // The card is for an empty box. The moment a prefix opens its list the operator is
            // already working, and two surfaces fighting over the same rows read as a drawing bug.
            if app.suggestions.is_none() {
                if welcome {
                    widgets::welcome::render(frame, welcome_area, app, &theme);
                } else if app.overlay.is_none()
                    && app
                        .display_session()
                        .is_none_or(|session| session.editor.is_empty())
                {
                    render_empty(frame, conversation, &theme);
                }
            }
            Vec::new()
        }
    };
    app.thought_hits = thought_hits;

    if let Some(plan_area) = plan_area {
        widgets::panels::plan_strip(frame, plan_area, app, &theme);
    }

    if let Some(hive_area) = regions.hive {
        widgets::hive_panel(frame, hive_area, app, &theme);
    }
    if let Some(bots_area) = regions.bots {
        widgets::bots_panel(frame, bots_area, app, &theme);
    }
    if let Some(details_area) = regions.details {
        widgets::details_panel(frame, details_area, app, &theme);
    }

    if let Some(notice_area) = regions.notice {
        widgets::notice_toast(frame, notice_area, app, &theme);
    }

    if !welcome {
        render_input(frame, regions.input, app, &theme);
    }
    if app.suggestions.is_some() {
        widgets::suggestions_popup(frame, regions.input, app, &theme);
    }
    if welcome {
        widgets::welcome::status(frame, regions.status, app, &theme);
    } else {
        widgets::status_bar(frame, regions.status, app, &theme);
    }

    if app.overlay.is_some() {
        // Panels dock onto the last rows of the transcript, directly above the input box, so the
        // conversation they act on stays readable while they are open. The approvals panel gets
        // only the reserved strip, so it cannot cover the transcript at all.
        let area = if approvals_open && reserved > 0 {
            question
        } else {
            regions.conversation
        };
        widgets::overlay(frame, area, app, &theme);
    }

    if let Some(selection) = app.selection {
        widgets::selection_overlay(frame, selection);
    }
}

/// Put the application's own surface behind everything that was drawn on it.
fn paint_background(frame: &mut Frame, area: Rect, theme: &Theme) {
    frame
        .buffer_mut()
        .set_style(area, Style::default().bg(theme.bg));
}

fn render_empty(frame: &mut Frame, area: Rect, theme: &Theme) {
    // An empty transcript is the one screen that can still teach. It is drawn as a card at the
    // transcript's border weight — not the accent weight the panels use — with square corners and
    // three real examples, so it reads as a surface waiting for content rather than as blank space
    // with a caption lost in the middle of it.
    if area.height < 6 || area.width < 30 {
        return;
    }
    let width = area.width.min(54);
    let height = 8.min(area.height);
    let rect = Rect::new(
        area.x + (area.width - width) / 2,
        area.y + (area.height - height) / 2,
        width,
        height,
    );
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(theme.border))
        .title(Line::from(Span::styled(
            " nothing said yet ",
            Style::default()
                .fg(theme.accent_dim)
                .add_modifier(Modifier::BOLD),
        )));
    let inner = block.inner(rect);
    frame.render_widget(block, rect);

    let mut lines: Vec<Line> = Vec::new();
    lines.push(Line::from(Span::styled(
        " Type a message and press Enter.",
        theme.secondary(),
    )));
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        " or start with one of these",
        theme.muted(),
    )));
    for (key, action) in [
        ("/", "browse every command"),
        ("@", "reference a workspace file"),
        ("!", "run a shell command"),
    ] {
        lines.push(Line::from(vec![
            Span::raw("   "),
            Span::styled(
                format!("{key} "),
                Style::default()
                    .fg(theme.accent)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(action, theme.secondary()),
        ]));
    }
    lines.truncate(inner.height as usize);
    frame.render_widget(Paragraph::new(lines), inner);
}

fn send_tag(app: &App, session: &crate::app::SessionView) -> Option<String> {
    if session.steer_text.is_some() {
        return Some("steer".to_owned());
    }
    if !session.is_busy() {
        return None;
    }
    let pending = session.queue.len().max(session.queued);
    Some(if pending > 0 {
        format!("{} {pending}", app.send_mode.label())
    } else {
        app.send_mode.label().to_owned()
    })
}

fn render_input(frame: &mut Frame, area: Rect, app: &App, theme: &Theme) {
    if area.width < 2 || area.height < 4 {
        return;
    }
    let focused = app.focus == Focus::Input;
    let band = if focused {
        theme.prompt_band
    } else {
        theme.surface
    };
    frame
        .buffer_mut()
        .set_style(area, Style::default().bg(band));

    let Some(session) = app.display_session() else {
        return;
    };
    let editor = &session.editor;

    // The accent stripe is the composer's only heavy edge; the top and bottom rules are quiet, so
    // the surface reads as one panel instead of a stack of bands.
    let stripe = if theme.ascii { "|" } else { "▌" };
    for y in area.y..area.y + area.height {
        if let Some(cell) = frame.buffer_mut().cell_mut((area.x, y)) {
            cell.set_symbol(stripe);
            cell.set_style(
                Style::default()
                    .fg(theme.accent)
                    .bg(band)
                    .add_modifier(Modifier::BOLD),
            );
        }
    }
    let rule = theme.separator();
    for y in [area.y, area.y + area.height - 1] {
        for x in area.x + 1..area.x + area.width {
            if let Some(cell) = frame.buffer_mut().cell_mut((x, y)) {
                cell.set_symbol(rule);
                cell.set_style(Style::default().fg(theme.border).bg(band));
            }
        }
    }

    let text_area = Rect {
        x: area.x + 1,
        y: area.y + 1,
        width: area.width - 1,
        height: area.height.saturating_sub(3),
    };
    let prefix: u16 = 3;
    let visible_rows = text_area.height.max(1) as usize;

    let tag = send_tag(app, session);
    let mut lines: Vec<Line> = Vec::new();
    let mut cursor_row: u16 = 0;
    let mut hscroll = 0usize;

    if editor.is_empty() {
        let placeholder = "Type your message...";
        let mut spans = vec![
            Span::styled(
                " ❯ ",
                Style::default()
                    .fg(theme.accent)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(placeholder, Style::default().fg(theme.faint)),
        ];
        if let Some(tag) = &tag {
            let used = prefix as usize + placeholder.width();
            let pad = (text_area.width as usize).saturating_sub(used + tag.width() + 2);
            if pad >= 1 {
                spans.push(Span::raw(" ".repeat(pad)));
                spans.push(Span::styled(
                    tag.clone(),
                    Style::default().fg(theme.accent_dim),
                ));
                spans.push(Span::raw(" "));
            }
        }
        lines.push(Line::from(spans));
    } else {
        let (row, _col) = editor.cursor();
        let cursor_x = editor.cursor_x();
        hscroll = (prefix as usize + cursor_x + 1).saturating_sub(text_area.width as usize);
        let top = row.saturating_sub(visible_rows.saturating_sub(1));
        let end = (top + visible_rows).min(editor.line_count());
        for index in top..end {
            let Some(text) = editor.line(index) else {
                continue;
            };
            let opener = lines.is_empty();
            let mut spans = if opener {
                vec![Span::styled(
                    " ❯ ",
                    Style::default()
                        .fg(theme.accent)
                        .add_modifier(Modifier::BOLD),
                )]
            } else {
                vec![Span::raw("   ")]
            };
            spans.push(Span::styled(
                text.to_owned(),
                Style::default().fg(theme.text),
            ));
            if opener && let Some(right) = tag.clone() {
                let used = prefix as usize + text.width();
                let pad = (text_area.width as usize).saturating_sub(used + right.width() + 2);
                if pad >= 1 {
                    spans.push(Span::raw(" ".repeat(pad)));
                    spans.push(Span::styled(right, Style::default().fg(theme.faint)));
                    spans.push(Span::raw(" "));
                }
            }
            lines.push(Line::from(spans));
            if index == row {
                cursor_row = (lines.len() - 1) as u16;
            }
        }
    }

    frame.render_widget(
        Paragraph::new(lines).scroll((0, u16::try_from(hscroll).unwrap_or(u16::MAX))),
        text_area,
    );

    // Identity line inside the composer, OpenCode-style: the posture that governs the turn, then
    // the model and the provider that will answer it.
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
    let shield = if theme.ascii { "!" } else { "⛨" };
    let mut meta = vec![
        Span::raw("  "),
        Span::styled(
            format!("{shield} {}", app.mode.label()),
            if app.mode.auto_approves() {
                Style::default().fg(theme.accent)
            } else {
                Style::default().fg(theme.text)
            },
        ),
        Span::styled(" · ", theme.frame()),
        Span::styled(model.to_owned(), Style::default().fg(theme.text)),
    ];
    if provider != "unset" {
        meta.push(Span::styled(" · ", theme.frame()));
        meta.push(Span::styled(provider.to_owned(), theme.muted()));
    }
    frame.render_widget(
        Paragraph::new(Line::from(meta)),
        Rect {
            x: text_area.x,
            y: area.y + area.height - 2,
            width: text_area.width,
            height: 1,
        },
    );

    let last_text_row = area.y + area.height.saturating_sub(3);
    let y = area
        .y
        .saturating_add(1)
        .saturating_add(cursor_row)
        .min(last_text_row);
    if focused && !editor.is_empty() {
        let x = (text_area.x as usize + prefix as usize + editor.cursor_x())
            .saturating_sub(hscroll)
            .min(area.x as usize + area.width as usize - 1) as u16;
        frame.set_cursor_position((x, y));
    } else if focused {
        frame.set_cursor_position((text_area.x + prefix, area.y + 1));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use vikram_contracts::{ApprovalId, Message, SessionId};
    use vikram_runtime::types::{ApprovalPrompt, SessionSnapshot, TurnState};

    fn snapshot(title: &str, message: &str) -> SessionSnapshot {
        SessionSnapshot {
            id: SessionId::generate(),
            title: title.to_owned(),
            cwd: "/work".into(),
            model: None,
            messages: vec![Message::user(message)],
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
            title_source: "manual".to_owned(),
            title_status: "ready".to_owned(),
            turn_times: Vec::new(),
        }
    }

    fn drawn(app: &mut App, width: u16, height: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("terminal");
        terminal.draw(|frame| draw(frame, app)).expect("draw");
        terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect()
    }

    fn plan_view() -> vikram_runtime::types::PlanView {
        vikram_runtime::types::PlanView {
            steps: vec![
                vikram_runtime::types::PlanStepView {
                    title: "read the failing test".to_owned(),
                    status: "done".to_owned(),
                },
                vikram_runtime::types::PlanStepView {
                    title: "fix the parser".to_owned(),
                    status: "in_progress".to_owned(),
                },
                vikram_runtime::types::PlanStepView {
                    title: "run the suite".to_owned(),
                    status: "pending".to_owned(),
                },
            ],
        }
    }

    fn app_with_plan(ascii: bool) -> App {
        let mut app = App::new(ascii);
        let mut view = crate::app::SessionView::from_snapshot(snapshot("Plan", "hello"));
        view.plan = Some(plan_view());
        app.sessions.push(view);
        app
    }

    #[test]
    fn the_composer_carries_the_posture_model_and_provider() {
        let mut app = App::new(false);
        app.sessions
            .push(crate::app::SessionView::from_snapshot(snapshot(
                "Presence", "hello",
            )));
        app.metrics.model = Some("glm-5.3-flash".to_owned());
        app.metrics.provider = Some("OpenCode Go".to_owned());
        let text = drawn(&mut app, 100, 30);
        assert!(
            text.contains("Accept edit · glm-5.3-flash · OpenCode Go"),
            "the identity line belongs inside the composer: {text}"
        );
        assert!(
            !text.contains("☤ glm-5.3-flash"),
            "the status row must not repeat the model: {text}"
        );
    }

    #[test]
    fn the_plan_strip_names_the_current_step_above_the_composer() {
        let mut app = app_with_plan(false);
        let text = drawn(&mut app, 100, 30);

        assert!(
            text.contains("▸ plan 1/3 · fix the parser"),
            "the strip must say what the agent is doing: {text}"
        );
        assert_eq!(
            app.conversation_rect,
            Some((0, 1, 100, 23)),
            "the strip takes one transcript row and nothing else"
        );
    }

    #[test]
    fn ascii_mode_draws_the_plan_without_glyphs() {
        let mut app = app_with_plan(true);
        let text = drawn(&mut app, 100, 30);

        assert!(
            text.contains("> plan 1/3 . fix the parser"),
            "ascii mode must use plain characters: {text}"
        );
        assert!(!text.contains('▸'), "no glyphs in ascii mode: {text}");
    }

    #[test]
    fn a_session_without_a_plan_keeps_every_row() {
        let mut app = App::new(false);
        app.sessions
            .push(crate::app::SessionView::from_snapshot(snapshot(
                "Plain", "hello",
            )));
        let text = drawn(&mut app, 100, 30);

        assert!(
            !text.contains("plan 1/3"),
            "there is no plan to draw: {text}"
        );
        assert_eq!(
            app.conversation_rect,
            Some((0, 1, 100, 24)),
            "a session that never planned renders exactly as it did before"
        );
    }

    #[test]
    fn adding_a_plan_changes_only_the_strip_row() {
        let mut app = App::new(false);
        app.sessions
            .push(crate::app::SessionView::from_snapshot(snapshot(
                "Plain", "hello",
            )));
        let before = drawn(&mut app, 100, 30);
        app.sessions[0].plan = Some(plan_view());
        let after = drawn(&mut app, 100, 30);

        let mut changed: Vec<usize> = before
            .chars()
            .zip(after.chars())
            .enumerate()
            .filter(|(_, (was, now))| was != now)
            .map(|(index, _)| index / 100)
            .collect();
        changed.dedup();
        assert_eq!(
            changed,
            vec![24],
            "the plan owns one row above the composer and no other"
        );
    }

    #[test]
    fn an_open_approval_question_does_not_cover_the_transcript() {
        let mut app = App::new(false);
        app.sessions
            .push(crate::app::SessionView::from_snapshot(snapshot(
                "Review",
                "TRANSCRIPT-MARKER: please keep this line readable",
            )));
        app.approvals.push(ApprovalPrompt {
            approval: ApprovalId::generate(),
            session: app.sessions[0].id.clone(),
            verb: "fs.write".to_owned(),
            resource: "/etc/hosts".to_owned(),
            reason: "outside the workspace".to_owned(),
            amendment: None,
            preview: None,
        });
        app.overlay = Some(Overlay::Approvals { scroll: 0 });

        let mut terminal = Terminal::new(TestBackend::new(100, 30)).expect("terminal");
        terminal.draw(|frame| draw(frame, &mut app)).expect("draw");
        let text: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect();

        assert!(
            text.contains("TRANSCRIPT-MARKER"),
            "the row the question is about must stay readable"
        );
        assert!(
            text.contains("fs.write"),
            "the question itself must be drawn"
        );
        assert!(
            text.contains("Permissions 1"),
            "the panel title must be drawn"
        );
    }

    fn app_with_tag_session() -> App {
        let mut app = App::new(false);
        app.sessions
            .push(crate::app::SessionView::from_snapshot(snapshot(
                "Tag", "hello",
            )));
        app
    }

    #[test]
    fn the_composer_tag_is_quiet_while_idle() {
        let app = app_with_tag_session();
        assert_eq!(send_tag(&app, &app.sessions[0]), None);
    }

    #[test]
    fn the_composer_tag_names_the_queue_count_while_busy() {
        let mut app = app_with_tag_session();
        app.sessions[0].turn = TurnState::Streaming;
        app.sessions[0].queue.push("later".to_owned());
        app.sessions[0].queued = 1;
        app.send_mode = crate::app::SendMode::Queue;
        assert_eq!(send_tag(&app, &app.sessions[0]).as_deref(), Some("queue 1"));
    }

    #[test]
    fn the_composer_tag_names_a_steer() {
        let mut app = app_with_tag_session();
        app.sessions[0].turn = TurnState::Streaming;
        app.sessions[0].steer_text = Some("focus".to_owned());
        assert_eq!(send_tag(&app, &app.sessions[0]).as_deref(), Some("steer"));
    }
}
