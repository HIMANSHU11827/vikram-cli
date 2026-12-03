//! The chrome around the transcript: session tabs, the BOTS roster, the activity strip, the status
//! bar, the shortcut hints, and the modal overlays.
//!
//! Every panel is a pure function of [`App`]. None of them reads a clock, emits a command, or
//! invents state: the BOTS panel lists exactly what `app.bots` already holds, and a panel with
//! nothing to show says so instead of drawing a plausible placeholder.

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Padding, Paragraph};

use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};
use vikram_runtime::types::{BotState, NoticeLevel, TaskState};

use crate::app::{
    ActivityKind, App, BotClick, Focus, InspectorKind, Overlay, Selection, SessionView, TabHit,
};
use crate::theme::{StatusSegment, Theme};

use super::preview;

/// A tab is a reminder of what exists, not a synopsis of the session.
const TAB_TITLE_CAP: usize = 22;
const AGENT_NAME_CAP: usize = 14;
const DIALOG_WIDTH: u16 = 62;
/// Rows the docked approvals panel may take: a full preview, the question, and its answers.
const APPROVAL_PANEL_MAX: u16 = 32;
/// The column a request's body starts at, so a preview reads as part of the question above it.
const APPROVAL_INDENT: &str = "   ";

const HELP_ROWS: [(&str, &str); 30] = [
    ("Enter", "send the message"),
    ("Shift+Enter", "insert a newline"),
    ("Ctrl+N", "new session"),
    ("Ctrl+Tab", "next session"),
    ("Ctrl+B", "toggle the BOTS panel"),
    ("Ctrl+T", "show or fold the thinking"),
    ("Ctrl+Shift+T", "fold or restore every tool payload"),
    ("Ctrl+O", "approvals"),
    ("Ctrl+J", "show or hide the desktop companion"),
    ("Ctrl+R", "reverse-search input history"),
    ("Ctrl+P", "command palette"),
    ("Ctrl+G", "dictation"),
    ("Ctrl+V", "paste from the clipboard"),
    ("Ctrl+Y", "copy the last assistant reply"),
    ("Ctrl+Shift+C", "copy the selected text"),
    ("Ctrl+U", "clear the input"),
    ("r", "resume the selected bot (BOTS pane focused)"),
    ("F2", "background tasks"),
    ("F3", "MCP servers"),
    ("F4", "plugins"),
    ("F5", "sub-bots"),
    ("F6", "context usage"),
    ("F7", "model and throughput"),
    ("F8", "skills browser"),
    ("PgUp / PgDn", "scroll the transcript"),
    ("Esc", "cancel the running turn"),
    ("F1 / ?", "this help"),
    ("Ctrl+E", "focus the transcript pane"),
    ("Alt+B", "focus the BOTS pane"),
    ("Tab / Esc", "next pane / back to the input"),
];

pub fn session_tabs(frame: &mut Frame, area: Rect, app: &mut App, theme: &Theme) {
    if area.height == 0 || area.width == 0 {
        return;
    }

    app.tab_hits.clear();
    app.new_session_x = None;

    let mut spans: Vec<Span> = Vec::new();
    let mut x: u16 = area.x;

    if app.sessions.is_empty() {
        let label = " no sessions";
        spans.push(Span::styled(label, theme.secondary()));
        x += label.width() as u16;
        let hint = "   Ctrl+N starts one   ";
        spans.push(Span::styled(hint, theme.muted()));
        x += hint.width() as u16;
        // + New control, drawn as a control: one filled band, the same block the open tab wears, so
        // the one thing on this row you can click looks clickable.
        let start = x;
        let text = " + New ";
        spans.push(Span::styled(text.to_owned(), theme.button()));
        x += text.width() as u16;
        app.new_session_x = Some((area.y, start, x));
        frame.render_widget(Paragraph::new(Line::from(spans)), area);
        return;
    }

    // Read once, before the loop borrows `app.sessions`: a tab that is working turns the dot into the
    // same spinner the transcript uses, so the one glyph says which of several sessions is moving
    // without the operator opening any of them.
    let spin = app.thinking_frame();

    let mut hidden = 0usize;
    for (index, session) in app.sessions.iter().enumerate() {
        let active = index == app.active;
        // The tab wears the same asterisks the transcript uses for thinking, so the tab bar and the
        // conversation are one vocabulary: a filled star is a session that is here, a light one is a
        // session that is not, and the set cycles while one of them works.
        let glyph = if session.is_busy() {
            spin
        } else if active {
            if theme.ascii { "*" } else { "✳" }
        } else if theme.ascii {
            "+"
        } else {
            "✢"
        };
        let style = if active {
            Style::default()
                .fg(theme.accent)
                .add_modifier(Modifier::BOLD)
        } else if session.is_busy() {
            Style::default().fg(theme.dim)
        } else {
            theme.muted()
        };
        // The open tab carries a band, the way the row under the cursor does in a chooser: the
        // selected surface is one filled rectangle, not a brighter word. Square corners, no gap
        // between its parts, so it reads as a tab and not as coloured text.
        let band = if active { Some(theme.selection) } else { None };
        let on_band = |s: Style| match band {
            Some(bg) => s.bg(bg),
            None => s,
        };
        let title = clip(&session.title, TAB_TITLE_CAP, theme.ascii);
        let tab_text = format!(" {glyph} {title}");
        let tab_w = tab_text.width() as u16;
        let queued = (session.queued > 0).then(|| format!(" +{}", session.queued));
        let unread = (session.unread > 0).then(|| format!(" ({})", session.unread));
        // A tab and its close box are one unit: half a tab whose `×` sits past the edge cannot be
        // closed, and a bar that runs off the right edge hides the rest of the sessions without
        // saying so. So the row stops a whole tab short and says how many it left out.
        let close_label = if theme.ascii { " x " } else { " × " };
        let close_w = close_label.width() as u16;
        let gap = if spans.is_empty() {
            0
        } else {
            format!(" {} ", theme.separator()).width() as u16
        };
        let span = gap
            + tab_w
            + queued.as_ref().map_or(0, |q| q.width() as u16)
            + unread.as_ref().map_or(0, |u| u.width() as u16)
            + close_w;
        if x + span > area.width {
            hidden = app.sessions.len() - index;
            break;
        }
        if gap > 0 {
            spans.push(Span::styled(
                format!(" {} ", theme.separator()),
                theme.frame(),
            ));
            x += gap;
        }
        let tab_start = x;
        spans.push(Span::styled(tab_text.clone(), on_band(style)));
        x += tab_w;
        if let Some(q) = queued {
            let qw = q.width() as u16;
            spans.push(Span::styled(q, on_band(Style::default().fg(theme.warn))));
            x += qw;
        }
        if let Some(u) = unread {
            let uw = u.width() as u16;
            spans.push(Span::styled(
                u,
                on_band(Style::default().fg(theme.accent_dim)),
            ));
            x += uw;
        }
        // close button
        let close_start = x;
        spans.push(Span::styled(close_label, on_band(theme.muted())));
        x += close_w;
        let tab_end = x;
        app.tab_hits.push(TabHit {
            session: session.id.clone(),
            row: area.y,
            tab_x_start: tab_start,
            tab_x_end: tab_end,
            close_x_start: close_start,
            close_x_end: close_start + close_w,
        });
    }

    if hidden > 0 {
        let more = if theme.ascii {
            format!(" ... +{hidden} ")
        } else {
            format!(" … +{hidden} ")
        };
        x += more.width() as u16;
        spans.push(Span::styled(more, theme.muted()));
    }

    // + New control, but only where it fits: a control clipped by the edge is one the operator
    // cannot press, and drawing it anyway promised a click nothing would answer.
    let sep = "  ";
    let text = " + New ";
    if x + sep.width() as u16 + text.width() as u16 <= area.width {
        spans.push(Span::styled(sep, theme.frame()));
        x += sep.width() as u16;
        let start = x;
        spans.push(Span::styled(text.to_owned(), theme.button()));
        x += text.width() as u16;
        app.new_session_x = Some((area.y, start, x));
    }

    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

pub fn hive_panel(frame: &mut Frame, area: Rect, app: &App, theme: &Theme) {
    if area.width < 6 || area.height < 3 {
        return;
    }

    let border = theme.border;
    let title = " HIVE ";
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(border))
        .title(Line::from(Span::styled(
            title,
            Style::default()
                .fg(theme.accent_dim)
                .add_modifier(Modifier::BOLD),
        )));
    let inner = block.inner(area);
    frame.render_widget(block, area);

    if inner.height == 0 || inner.width == 0 {
        return;
    }

    let mut lines: Vec<Line> = Vec::new();
    if app.rosters.is_empty() {
        lines.push(Line::styled(" no hives", theme.muted()));
    } else {
        for roster in &app.rosters {
            let name = clip(
                &roster.name,
                (inner.width as usize).saturating_sub(12),
                theme.ascii,
            );
            let mut spans = vec![
                Span::styled(
                    if theme.ascii { ">" } else { "◈" },
                    Style::default().fg(theme.accent),
                ),
                Span::raw(" "),
                Span::styled(name, Style::default().fg(theme.text)),
            ];
            // Independent activity indicator - only when roster is working and not paused
            if roster.working && !roster.paused {
                let pulse = if theme.ascii {
                    "*"
                } else {
                    "░▒▓█▓▒░"
                };
                // Pad to right-align
                let used: usize = spans.iter().map(|s| s.content.width()).sum();
                let pulse_w = pulse.width();
                let filler = (inner.width as usize).saturating_sub(used + pulse_w);
                if filler > 0 {
                    spans.push(Span::raw(" ".repeat(filler)));
                }
                spans.push(Span::styled(pulse, Style::default().fg(theme.accent)));
            }
            lines.push(Line::from(spans));
        }
    }

    let visible = inner.height as usize;
    lines.truncate(visible);
    frame.render_widget(Paragraph::new(lines), inner);
}

pub fn bots_panel(frame: &mut Frame, area: Rect, app: &mut App, theme: &Theme) {
    app.bot_hits.clear();
    if area.width < 6 || area.height < 3 {
        return;
    }

    let focused = app.focus == Focus::Bots;
    let title = Line::from(Span::styled(
        if focused {
            " BOTS · focused "
        } else {
            " BOTS "
        },
        Style::default()
            .fg(theme.accent)
            .add_modifier(Modifier::BOLD),
    ));
    let block = panel_frame(title, theme);
    let inner = block.inner(area);
    // Paint the whole rect first. A block only styles the cells it draws, so any cell a previous
    // frame filled — a selection band, a row that used to be wider — survives the diff and shows up
    // as a lighter slab inside an otherwise dark panel.
    frame.buffer_mut().set_style(area, theme.dialog());
    frame.render_widget(block, area);

    if inner.height == 0 || inner.width == 0 {
        return;
    }

    let mut lines: Vec<Line> = Vec::new();
    // Which line belongs to which agent, so a click on either row of a bot opens that bot.
    let mut row_lines: Vec<(u16, usize)> = Vec::new();
    if app.bots.is_empty() {
        lines.push(Line::styled(" no bots", theme.muted()));
        lines.push(Line::styled(" `vikram bots` lists them", theme.muted()));
    } else {
        for (index, agent) in app.bots.iter().enumerate() {
            let selected = focused && index == app.bot_selection;
            let marker = if selected { theme.chevron() } else { " " };
            // Only a working bot turns. The mark itself is the app's own — never a borrowed dot — so
            // it stays the same shape when the bot is idle, parked on the set's first glyph, and it
            // is drawn in the accent so the row is identifiable at a glance. State still colours the
            // status line underneath.
            let glyph = if agent.state.is_active() {
                app.bot_frame()
            } else {
                app.bot_mark()
            };
            let name_style = if selected {
                Style::default()
                    .fg(theme.accent)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(theme.text)
            };
            let task_desc = agent.current_task.as_deref().unwrap_or("");
            // Line 1: marker, name, tags, then the work.
            //
            // Widths are tracked while the spans are built so the task text is clipped to what is
            // actually left of the row. Clipping it to a fixed cap let it run past the panel edge and
            // be cut mid-word — a 44-column sidebar read `— porting the sto`.
            let mut header = vec![
                Span::styled(
                    format!("{marker}{glyph} "),
                    Style::default().fg(theme.accent),
                ),
                Span::styled(
                    clip(&agent.profile.name, AGENT_NAME_CAP, theme.ascii),
                    name_style,
                ),
            ];
            let mut used: u16 = header
                .iter()
                .map(|span| UnicodeWidthStr::width(span.content.as_ref()) as u16)
                .sum();
            // Tags next: they are the words the operator gave this bot, written the way the panel
            // reads a row — `name — tag, tag`. A bot with no tag prints nothing at all, so a
            // resting row never shows a dangling separator, and the list is clipped because the
            // operator may type as many tags as they like.
            let tags: Vec<&str> = agent
                .profile
                .role
                .split(',')
                .map(str::trim)
                .filter(|tag| !tag.is_empty())
                .collect();
            if !tags.is_empty() {
                let text = format!(
                    " — {}",
                    clip(&tags.join(", "), AGENT_NAME_CAP * 2, theme.ascii)
                );
                used += UnicodeWidthStr::width(text.as_str()) as u16;
                header.push(Span::styled(text, Style::default().fg(theme.dim)));
            }
            if !task_desc.is_empty() && used + 3 < inner.width {
                let room = inner.width.saturating_sub(used + 3) as usize;
                let text = clip(task_desc, room, theme.ascii);
                header.push(Span::styled(format!(" — {text}"), theme.secondary()));
            }
            // The state rides on the same line as the name. A second line under every bot put a gap
            // between neighbours — two resting bots still read as pairs — and a panel this narrow
            // needs one line per bot so the list itself stays scannable. A resting bot prints
            // nothing, the marker already says it exists; a working one appends its state where the
            // row still has room.
            if agent.state != BotState::Idle {
                let status = app.agent_state_label(agent.state);
                let spinner = if agent.state.is_active() {
                    format!("{} ", app.thinking_frame())
                } else {
                    String::new()
                };
                let text = format!("  {spinner}· {status}");
                let fits = UnicodeWidthStr::width(text.as_str()) as u16;
                if used + fits + 2 < inner.width {
                    header.push(Span::styled(text, theme.agent_style(agent.state)));
                }
            }
            lines.push(Line::from(header));
            row_lines.push(((lines.len() - 1) as u16, index));
        }
    }

    // The list is the panel. Every row selects the bot it names; the controls live on the keyboard
    // (ctrl+n, ctrl+r, ctrl+c and friends), where they cost the list no rows at all.
    for (line, index) in row_lines {
        app.bot_hits.push((
            inner.y + line,
            inner.x,
            inner.x + inner.width,
            BotClick::Row(index),
        ));
    }

    lines.truncate(inner.height as usize);
    frame.render_widget(Paragraph::new(lines), inner);
}

pub fn plasma(frame: &mut Frame, area: Rect, app: &App, theme: &Theme) {
    if area.height == 0 || area.width == 0 {
        return;
    }

    let width = area.width as usize;
    let busy = app.sessions.iter().any(|session| session.is_busy());
    let pulse = if busy {
        format!(" {} ", app.plasma_frame())
    } else {
        format!(" {} ", theme.separator())
    };
    let pulse_style = if busy {
        Style::default().fg(theme.accent)
    } else {
        theme.frame()
    };

    let running_tool = app.display_session().and_then(|session| {
        session
            .activity
            .iter()
            .rev()
            .find(|activity| activity.kind == ActivityKind::Tool && activity.ok.is_none())
    });

    let (text, style) = if let Some(tool) = running_tool {
        (tool.text.clone(), Style::default().fg(theme.tool))
    } else if let Some(notice) = app
        .live_notice()
        .filter(|notice| matches!(notice.level, NoticeLevel::Warn | NoticeLevel::Error))
    {
        // A warning or an error outranks the stream: "retrying in 2.0s" and "rate limited" are the
        // answer to why the clock is moving with nothing in the pane, and burying them under
        // "receiving" leaves the operator with no explanation at all.
        (notice.text.clone(), theme.notice_style(notice.level))
    } else if app.display_session().is_some_and(|s| s.streaming.is_some()) {
        (
            format!("{} receiving", app.thinking_frame()),
            Style::default().fg(theme.accent),
        )
    } else if let Some(notice) = app.live_notice() {
        (notice.text.clone(), theme.notice_style(notice.level))
    } else {
        ("ready".to_owned(), theme.muted())
    };

    let budget = width.saturating_sub(pulse.width() + 2);
    let text = clip(&text, budget, theme.ascii);
    let filler = width.saturating_sub(pulse.width() + text.width());

    let mut spans = vec![Span::styled(pulse, pulse_style), Span::styled(text, style)];
    if filler > 1 {
        spans.push(Span::styled(
            format!(" {}", theme.separator().repeat(filler - 1)),
            theme.frame(),
        ));
    }

    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

/// The plan, as one row: what the agent says it is doing right now. `None` when the session has no
/// plan, which is what lets a session that never planned keep every row it had.
pub fn plan_lines(session: &SessionView, theme: &Theme, ascii: bool) -> Option<Line<'static>> {
    let plan = session.plan.as_ref()?;
    if plan.steps.is_empty() {
        return None;
    }
    let (glyph, separator) = if ascii { (">", ".") } else { ("▸", "·") };
    // A plan with nothing left says so instead of naming a step that is already done.
    let step = plan.current().unwrap_or("done");
    Some(Line::from(vec![
        Span::raw(" "),
        Span::styled(format!("{glyph} "), Style::default().fg(theme.accent)),
        Span::styled(
            format!("plan {}/{}", plan.done(), plan.steps.len()),
            Style::default()
                .fg(theme.accent_dim)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(format!(" {separator} "), theme.muted()),
        Span::styled(step.to_owned(), theme.secondary()),
    ]))
}

/// Draw the plan row in the one row the layout lent it. Nothing is drawn when there is no plan.
pub fn plan_strip(frame: &mut Frame, area: Rect, app: &App, theme: &Theme) {
    if area.height == 0 || area.width == 0 {
        return;
    }
    let Some(session) = app.display_session() else {
        return;
    };
    let Some(line) = plan_lines(session, theme, theme.ascii) else {
        return;
    };
    frame.render_widget(Paragraph::new(line), area);
}

/// Which colour band the context meter belongs in. The thresholds are display thresholds, not
/// runtime ones: they exist so a nearly full window reads as pressure before the provider refuses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ContextPressure {
    Normal,
    Warning,
    Error,
}

fn context_pressure(ratio: f32) -> ContextPressure {
    if ratio >= 0.85 {
        ContextPressure::Error
    } else if ratio >= 0.6 {
        ContextPressure::Warning
    } else {
        ContextPressure::Normal
    }
}

fn context_style(pressure: ContextPressure, theme: &Theme) -> Style {
    match pressure {
        ContextPressure::Normal => theme.status_style(StatusSegment::Value),
        // `Theme` names its warning colour `warn`; that is the warning role the band asks for.
        ContextPressure::Warning => Style::default().fg(theme.warn),
        ContextPressure::Error => Style::default().fg(theme.error),
    }
}

/// The one-line steer/queue strip that sits on the composer's spare row, immediately above the
/// status bar. The text is clipped to the terminal width and the clip marks itself, so a long
/// instruction can never be mistaken for the whole of one.
fn pending_strip(frame: &mut Frame, area: Rect, app: &App, theme: &Theme) {
    // A status line at the very top of the screen has no composer row above it, and a budget of
    // zero says nothing useful.
    if area.width == 0 || area.y == 0 {
        return;
    }
    let Some(session) = app.display_session() else {
        return;
    };
    // The composer's height is `line_count + 2`, capped at ten. At the cap there is no spare row;
    // drawing there would overwrite the draft's last visible line.
    if session.editor.line_count() >= 10 {
        return;
    }
    let flat = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
    let steering = session
        .steer_text
        .as_deref()
        .map(flat)
        .filter(|text| !text.is_empty());
    let queued = session
        .queue_text
        .as_deref()
        .map(flat)
        .filter(|text| !text.is_empty());
    let mut parts: Vec<String> = Vec::new();
    if let Some(text) = steering {
        parts.push(format!("steering: {text}"));
    }
    if let Some(text) = queued {
        parts.push(format!("queued: {text}"));
    }
    if parts.is_empty() {
        return;
    }
    let joined = parts.join(if theme.ascii { " | " } else { " · " });
    let text = clip(&format!(" {joined}"), area.width as usize, theme.ascii);
    let row = Rect::new(area.x, area.y - 1, area.width, 1);
    let band = if app.focus == Focus::Input {
        theme.prompt_band
    } else {
        theme.surface
    };
    frame.buffer_mut().set_style(row, Style::default().bg(band));
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            text,
            Style::default().fg(theme.accent_dim),
        ))),
        row,
    );
}

pub fn status_bar(frame: &mut Frame, area: Rect, app: &App, theme: &Theme) {
    if area.height == 0 || area.width == 0 {
        return;
    }

    // The status line is the top row of the bottom bar, so it wears the bar's surface rather than
    // the app background. Without this the composer, the facts and the hints stack as three tones
    // and the bottom of the screen reads as three separate strips.
    frame
        .buffer_mut()
        .set_style(area, Style::default().bg(theme.surface));

    // steer/queue — drawn on the spare row inside the composer band, directly above the status
    // line. The composer owns the rows above this one; the facts line owns the rows below, so this
    // is where a second line can be added without moving any region or stealing the draft's row.
    pending_strip(frame, area, app, theme);

    let sep = if theme.ascii { " . " } else { " · " };
    let pipe = if theme.ascii { " | " } else { " │ " };

    // Left group: model/runtime metrics.
    let mut left: Vec<Span> = Vec::new();

    // ☤ Active model
    let model_glyph = if theme.ascii { "@" } else { "☤" };
    let model = app
        .metrics
        .model
        .clone()
        .or_else(|| app.display_session().and_then(|s| s.model.clone()))
        .unwrap_or_else(|| "unset".to_owned());
    // The whole identifier is shown wherever it fits: `nvidia/nemotron-3.5` is not the name of
    // anything, and the vendor prefix is the first thing an operator reads. The line as a whole is
    // still clipped to the terminal below, so a narrow window drops segments instead of wrapping.
    left.push(Span::styled(
        format!("{model_glyph} {}", clip(&model, 40, theme.ascii)),
        theme.status_style(StatusSegment::Value),
    ));

    // Voice mode is a standing state, not an event: an operator glancing at the bar must be able
    // to tell whether the microphone is open. Nothing is drawn when it is off.
    if app.voice_mode {
        let mic = if theme.ascii { "mic" } else { "◉" };
        left.push(Span::raw(sep.to_owned()));
        left.push(Span::styled(
            format!("{mic} voice"),
            theme.status_style(StatusSegment::Label),
        ));
    }

    // Sleep is drawn for the same reason and for a sharper one: a quiet assistant and a broken one
    // look identical from the outside, so the bar has to say which of the two this is. Awake draws
    // nothing — the absence of the segment is the normal state, not a missing signal.
    if let Some(state) = app.presence.as_deref() {
        let (glyph, word) = match state {
            "asleep" if theme.ascii => ("zzz", "asleep"),
            "asleep" => ("◌", "asleep"),
            "dozing" if theme.ascii => ("nap", "dozing"),
            "dozing" => ("◐", "dozing"),
            _ => ("", ""),
        };
        if !glyph.is_empty() {
            left.push(Span::raw(sep.to_owned()));
            left.push(Span::styled(
                format!("{glyph} {word}"),
                theme.status_style(StatusSegment::Label),
            ));
        }
    }

    // A worker still holding work is the one thing the bar must show: its turn can end and its
    // report arrive later, so the panel is not where an operator would notice it first. Finished
    // workers draw nothing.
    let busy_workers = app
        .workers
        .iter()
        .filter(|worker| worker.status == "running" || worker.status == "partial")
        .count();
    if busy_workers > 0 {
        let glyph = if theme.ascii { "w" } else { "⚙" };
        left.push(Span::raw(sep.to_owned()));
        left.push(Span::styled(
            format!("{glyph} {busy_workers} worker"),
            theme.status_style(StatusSegment::Label),
        ));
    }

    // ctx — the boxed meter is drawn in every state, because the shape is what an operator reads at
    // a glance: how full, and how close to full. What changes behind it is the figure. A window the
    // provider reported gets a percentage; a window nobody reported gets the measured count instead,
    // since a share of an invented denominator would be a number with no meaning. A tilde says the
    // count is the estimator's, an asterisk says the window itself was assumed.
    // A fresh session has no transcript of its own; its "context" is the static tool/system
    // baseline, and showing 14k tokens before the operator has typed anything reads as waste.
    // The meter appears with the first message (or a running turn).
    let show_context = app
        .display_session()
        .is_some_and(|session| !session.messages.is_empty())
        || app.metrics.turn_elapsed_ms.is_some();
    if show_context {
        if let Some(ratio) = app.metrics.context_ratio() {
            let bar = context_bar(ratio, 10, theme);
            let approx = if app.metrics.context_measured {
                ""
            } else {
                "~"
            };
            let assumed = if app.metrics.context_limit_assumed {
                "*"
            } else {
                ""
            };
            let figure = if app.metrics.context_limit_assumed {
                format!("{}{assumed}", human(app.metrics.context_used))
            } else {
                let pct = (f64::from(ratio) * 100.0).round() as u64;
                format!("{approx}{pct}%{assumed}")
            };
            let pressure = context_pressure(ratio);
            let style = context_style(pressure, theme);
            let label_style = if pressure == ContextPressure::Normal {
                theme.status_style(StatusSegment::Label)
            } else {
                style
            };
            left.push(Span::raw(sep.to_owned()));
            left.push(Span::styled("ctx ", label_style));
            left.push(Span::styled(format!("[{bar}] {figure}"), style));
        } else if app.metrics.context_used > 0 {
            // Nothing to fill the box with, not even an assumed window, so it is not drawn: an empty
            // frame beside a real figure would read as zero usage rather than as an unknown window.
            left.push(Span::raw(sep.to_owned()));
            left.push(Span::styled(
                "ctx ",
                theme.status_style(StatusSegment::Label),
            ));
            left.push(Span::styled(
                format!("{} tok", human(app.metrics.context_used)),
                theme.status_style(StatusSegment::Value),
            ));
        }
    }

    // ◷ the turn timer. It exists only while a turn is running, and that is the point: a second
    // clock beside it that also ran between turns would make two numbers move at once and neither
    // would say which question it answers.
    if let Some(turn) = app.metrics.turn_elapsed_ms {
        let turn_glyph = if theme.ascii { "o" } else { "◷" };
        left.push(Span::raw(sep.to_owned()));
        left.push(Span::styled(
            format!("{turn_glyph} {}", duration(turn)),
            theme.status_style(StatusSegment::Value),
        ));
    }

    // ⏱ the session clock — drawn in every state, because a segment that appears and disappears
    // makes the whole line jump and an operator cannot tell at a glance whether the machine is idle
    // or the number is missing. It measures the session, not the turn, so it never resets on send.
    left.push(Span::raw(sep.to_owned()));
    let t_glyph = if theme.ascii { "T" } else { "⏱" };
    left.push(Span::styled(
        format!("{t_glyph} {}", duration(app.metrics.elapsed_ms)),
        theme.status_style(StatusSegment::Value),
    ));

    // ↑ throughput — same rule. Before a turn has produced a rate the segment says so instead of
    // leaving a gap, so the line keeps its shape and the figure is never invented.
    left.push(Span::raw(sep.to_owned()));
    let up_glyph = if theme.ascii { "^" } else { "↑" };
    let rate = app
        .metrics
        .tokens_per_sec
        .map(|rate| format!("{up_glyph} {rate:.0} t/s"))
        .unwrap_or_else(|| format!("{up_glyph} -- t/s"));
    left.push(Span::styled(rate, theme.status_style(StatusSegment::Value)));

    // Everything above this line is the sentence about this session and it is not negotiable: a
    // clock that vanishes when the terminal narrows is worse than no clock, because the operator
    // reads its absence as stillness. What gives way is the totals column on the right, which
    // survives in the status bar's other forms and is the one thing nobody reads mid-turn.

    // Right group: system counts.
    let mut right: Vec<Span> = Vec::new();
    let bg_glyph = if theme.ascii { ">" } else { "⏵" };
    right.push(Span::styled(
        format!("{bg_glyph} Background {}", app.active_task_count()),
        theme.status_style(StatusSegment::Value),
    ));
    right.push(Span::raw(sep.to_owned()));
    let mcp_glyph = if theme.ascii { "#" } else { "⌘" };
    right.push(Span::styled(
        format!("{mcp_glyph} MCP {}", app.metrics.mcp_connected),
        theme.status_style(StatusSegment::Value),
    ));
    right.push(Span::raw(sep.to_owned()));
    let plug_glyph = if theme.ascii { "+" } else { "⧉" };
    right.push(Span::styled(
        format!("{plug_glyph} Plugins {}", app.metrics.plugins_loaded),
        theme.status_style(StatusSegment::Value),
    ));
    right.push(Span::raw(sep.to_owned()));
    // The bot count wears the same marker the panel does. `◇` was a borrowed diamond: it said
    // nothing about bots, and it changed shape the moment one existed versus none. The turning set
    // is the mark this app uses for its own work, so the status bar and the panel agree.
    let agent_glyph = app.bot_mark();
    right.push(Span::styled(
        format!("{agent_glyph} Bots {}", app.bots.len()),
        theme.status_style(StatusSegment::Value),
    ));

    // The line opens with the posture and never with a message. A notice sat here for a while and
    // every segment after it shifted whenever one arrived — a status line that changes shape is one
    // the eye has to find again on each frame, and the message outranked the facts the row exists to
    // report. Notices are still recorded; they are simply not this row's business.
    let mut spans: Vec<Span> = Vec::new();
    // The permission method, early in the line so a narrow terminal still shows it: an operator must
    // be able to see that something is approving without asking. The label is the readable name; the
    // config spelling stays inside `as_str` where the settings file and journal keep it.
    let shield = if theme.ascii { "!" } else { "⛨" };
    spans.push(Span::styled(
        format!("{shield} {}", app.mode.label()),
        theme.status_style(if app.mode.auto_approves() {
            StatusSegment::Accent
        } else {
            StatusSegment::Value
        }),
    ));
    // Counts give way before the sentence does. The column stays when there is room for it, and
    // when there is not, whole segments drop from the right end rather than letting the sentence
    // that describes the session be cut in the middle.
    let fixed_w: usize = spans.iter().map(|span| span.content.width()).sum::<usize>() + sep.width();
    let left_w: usize = left.iter().map(|span| span.content.width()).sum();
    while !right.is_empty() {
        let right_w: usize = right.iter().map(|span| span.content.width()).sum();
        if fixed_w + left_w + right_w + 3 <= area.width as usize {
            break;
        }
        right.truncate(right.len().saturating_sub(2));
    }
    let right_w: usize = right.iter().map(|span| span.content.width()).sum();

    spans.push(Span::raw(sep.to_owned()));
    spans.extend(left);
    // The counts belong on the right margin: they are totals, not part of the sentence about what
    // this session is doing. Pinned to the edge they land in the same place on every frame, so the
    // eye stops having to hunt for them. When the line is too narrow to give them their own column,
    // they follow the sentence behind a pipe instead.
    let lead_w: usize = spans.iter().map(|span| span.content.width()).sum();
    let pad = (area.width as usize)
        .saturating_sub(lead_w)
        .saturating_sub(right_w);
    if pad >= 3 {
        spans.push(Span::raw(" ".repeat(pad)));
        spans.extend(right);
    } else {
        spans.push(Span::styled(pipe, theme.frame()));
        spans.extend(right);
    }

    // Clip to width (single logical line).
    let mut used = 0usize;
    let mut out: Vec<Span> = Vec::new();
    for span in spans {
        let w = span.content.width();
        if used + w > area.width as usize {
            break;
        }
        used += w;
        out.push(span);
    }
    frame.render_widget(Paragraph::new(Line::from(out)), area);
}

fn context_bar(ratio: f32, width: usize, theme: &Theme) -> String {
    let filled = ((ratio.clamp(0.0, 1.0) * width as f32).round() as usize).min(width);
    let (full, empty) = if theme.ascii {
        ('#', '-')
    } else {
        ('█', '░')
    };
    let mut out = String::with_capacity(width);
    for index in 0..width {
        out.push(if index < filled { full } else { empty });
    }
    out
}

pub fn suggestions_popup(frame: &mut Frame, anchor: Rect, app: &mut App, theme: &Theme) {
    // The rows are recorded for the mouse, so the popup's items are cloned up front: borrowing
    // `app.suggestions` through the draw loop would hold an immutable borrow over the writes.
    let Some(popup) = app.suggestions.clone() else {
        return;
    };
    let items = popup.items;
    let selected = popup.selected;
    if items.is_empty() || anchor.width < 20 || anchor.y < 5 {
        return;
    }

    // The list borrows rows from the transcript directly above the input, so it is capped, and it
    // never opens over the box it is filling in: the input keeps its own rows whatever the list
    // length. A footer is drawn only when there is a row to spare for it.
    let space = anchor.y.saturating_sub(1);
    let wanted = items.len() as u16 + 2;
    let footer = wanted < 12 && wanted < space;
    let height = (if footer { wanted + 1 } else { wanted })
        .min(12)
        .min(space);
    if height < 4 {
        return;
    }

    // The list is the width of the box it fills in, so the two edges are the same edge and the eye
    // reads one surface rather than a small panel hovering over a large one.
    let width = anchor.width.saturating_sub(2);
    let rect = Rect::new(anchor.x + 1, anchor.y - height, width, height);
    frame.render_widget(Clear, rect);

    // Same ring, same body and same title-on-the-edge as every other panel, so the list an operator
    // types into reads as a surface of the interface rather than as a second, thinner vocabulary.
    let title = match items.first().map(|item| item.category.as_str()) {
        Some("shell") => " shell ",
        Some("command") | Some("custom") => " commands ",
        _ => " files ",
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Thick)
        .border_style(Style::default().fg(theme.accent))
        .style(theme.dialog())
        .padding(Padding::new(1, 1, 0, 0))
        .title(Line::from(Span::styled(
            title,
            Style::default()
                .fg(theme.accent)
                .add_modifier(Modifier::BOLD),
        )));
    let inner = block.inner(rect);
    frame.render_widget(block, rect);

    let rows = (if footer {
        inner.height.saturating_sub(1)
    } else {
        inner.height
    }) as usize;
    if rows == 0 || inner.width < 8 {
        return;
    }

    // The cursor row stays on screen when the list is longer than the popup: the window scrolls
    // under the selection instead of running off the bottom of it.
    let offset = selected.saturating_sub(rows.saturating_sub(1));
    let name_col = (inner.width.saturating_sub(14) as usize).clamp(10, 26);

    for (row, item) in items.iter().skip(offset).take(rows).enumerate() {
        let is_selected = offset + row == selected;
        let marker = if is_selected {
            if theme.ascii { ">" } else { "›" }
        } else {
            " "
        };
        let name = clip(&item.text, name_col, theme.ascii);
        let pad = " ".repeat(name_col.saturating_sub(name.width()));
        let desc_room = (inner.width as usize).saturating_sub(5 + name_col);
        let line = Line::from(vec![
            Span::styled(
                format!(" {marker} "),
                if is_selected {
                    Style::default().fg(theme.accent)
                } else {
                    theme.muted()
                },
            ),
            Span::styled(
                format!("{name}{pad}"),
                if is_selected {
                    Style::default()
                        .fg(theme.accent)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(theme.text)
                },
            ),
            Span::raw("  "),
            Span::styled(
                clip(&item.description, desc_room, theme.ascii),
                theme.muted(),
            ),
        ]);
        let style = if is_selected {
            theme.selected()
        } else {
            Style::default()
        };
        let area = Rect::new(inner.x, inner.y + row as u16, inner.width, 1);
        frame.render_widget(Paragraph::new(line).style(style), area);
        app.suggestion_rows
            .push((area.y, area.x, area.x + area.width, offset + row));
    }

    if footer {
        let mut spans = vec![Span::raw(" ")];
        for (index, (key, action)) in [("tab", "fill"), ("↑↓", "move")].iter().enumerate() {
            if index > 0 {
                spans.push(Span::styled(
                    if theme.ascii { "  |  " } else { "  ·  " },
                    theme.frame(),
                ));
            }
            spans.push(Span::styled(*key, Style::default().fg(theme.text)));
            spans.push(Span::raw(" "));
            spans.push(Span::styled(*action, theme.muted()));
        }
        frame.render_widget(
            Paragraph::new(Line::from(spans)),
            Rect::new(
                inner.x,
                inner.y + inner.height.saturating_sub(1),
                inner.width,
                1,
            ),
        );
    }
}

pub fn shortcuts(frame: &mut Frame, area: Rect, app: &App, theme: &Theme) {
    if area.height == 0 || area.width == 0 {
        return;
    }

    // The row is chrome, not a sentence, so it sits on the same quiet band as the composer rather
    // than floating on the app background. Key and action still carry different weights: the key is
    // what the hand has to find, the action is what the head reads once it has found it. Hints drop
    // whole, never clipped mid-word.
    frame
        .buffer_mut()
        .set_style(area, Style::default().bg(theme.surface));

    let hints: &[(&str, &str)] = if app.overlay.is_some() {
        &[("Esc", "close"), ("Enter", "confirm")]
    } else {
        &[
            ("Enter", "send"),
            // Tab flips between queue and steer, so the hint names both. Printing one of them
            // promised a switch in that direction, which the key never does.
            ("Tab", "queue/steer"),
            ("Esc", "interrupt"),
            ("Ctrl+C", "stop"),
        ]
    };

    let mut spans: Vec<Span> = vec![Span::raw(" ")];
    let mut used = 1usize;
    for (index, (key, action)) in hints.iter().enumerate() {
        let separator = if index == 0 { 0 } else { 3 };
        // A key is a word in this row, not a box on it: the accent and the weight are enough to
        // find it, and a filled chip beside a filled composer reads as two buttons competing.
        let needs = separator + key.width() + 1 + action.width();
        if used + needs > area.width as usize {
            break;
        }
        if separator > 0 {
            spans.push(Span::styled(
                if theme.ascii { " | " } else { " · " },
                theme.frame(),
            ));
            used += separator;
        }
        spans.push(Span::styled(
            *key,
            Style::default()
                .fg(theme.accent)
                .add_modifier(Modifier::BOLD),
        ));
        spans.push(Span::raw(" "));
        spans.push(Span::styled(*action, theme.muted()));
        used += key.width() + 1 + action.width();
    }

    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

fn panel_frame(title: Line<'static>, theme: &Theme) -> Block<'static> {
    // A frame is a boundary, not a highlight. The accent belongs to the title that names the panel,
    // never to the outline of a whole region: a thick orange box around a list reads as an alert,
    // and a roster is not one.
    Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(theme.border))
        .style(theme.dialog())
        .padding(Padding::new(1, 1, 1, 0))
        .title(title)
}

pub fn overlay(frame: &mut Frame, area: Rect, app: &mut App, theme: &Theme) {
    // The overlay is cloned for the frame so the draw can write the click regions back into the
    // same `App` it is reading. A panel is small; a borrow that outlives the draw is not.
    let Some(current) = app.overlay.clone() else {
        app.picker_rows.clear();
        app.picker_x = None;
        app.picker_verbs.clear();
        app.overlay_clicks.clear();
        app.overlay_rect = None;
        return;
    };
    app.picker_rows.clear();
    app.picker_x = None;
    app.picker_verbs.clear();
    app.overlay_clicks.clear();
    app.overlay_rect = None;

    if let Overlay::Autocomplete {
        candidates,
        selected,
    } = current
    {
        // Render autocomplete dropdown
        let height = (candidates.len() as u16 + 2).min(area.height).min(12);
        let width = 40u16.min(area.width);
        let rect = Rect::new(
            area.x + 2,
            area.y + area.height.saturating_sub(height),
            width,
            height,
        );
        frame.render_widget(Clear, rect);
        let block = Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(theme.accent));
        let inner = block.inner(rect);
        frame.render_widget(block, rect);
        let lines: Vec<Line> = candidates
            .iter()
            .enumerate()
            .map(|(i, c)| {
                let style = if i == selected {
                    Style::default()
                        .fg(theme.accent)
                        .add_modifier(Modifier::BOLD)
                } else {
                    theme.secondary()
                };
                Line::from(Span::styled(format!("  {}", c), style))
            })
            .collect();
        frame.render_widget(Paragraph::new(lines), inner);
        // The dropdown highlights a row, so it has to answer a press on one too.
        for (index, _) in candidates.iter().enumerate() {
            let y = inner.y + index as u16;
            if y < inner.y + inner.height {
                app.overlay_clicks.push((
                    y,
                    inner.x,
                    inner.x + inner.width,
                    OverlayClick::AutocompleteRow(index),
                ));
            }
        }
        return;
    }

    if let Overlay::Picker(picker) = &current {
        // A chooser is a full-width sheet above the composer, the way OpenCode draws one: a title,
        // the filter with its count, the rows, and the keys. No frame and no fixed width: a model
        // name and its detail get the columns they need instead of being clipped to a dialog.
        let title = match picker.kind {
            crate::widgets::PickerKind::Model => "Search models",
            crate::widgets::PickerKind::Command => "Commands",
            crate::widgets::PickerKind::Provider => "Search providers",
            crate::widgets::PickerKind::Mcp => "Search integrations",
            _ => picker.title.as_str(),
        };
        let width = area.width;
        let body = crate::widgets::picker_body(picker, theme, width);
        let height = (body.lines.len() as u16 + 1).min(area.height);
        let rect = Rect {
            x: area.x,
            y: area.y + area.height.saturating_sub(height),
            width,
            height,
        };
        frame.render_widget(Clear, rect);
        frame
            .buffer_mut()
            .set_style(rect, Style::default().bg(theme.surface));
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                format!(" {title}"),
                Style::default()
                    .fg(theme.accent)
                    .add_modifier(Modifier::BOLD),
            ))),
            Rect { height: 1, ..rect },
        );
        let inner = Rect {
            y: rect.y + 1,
            height: rect.height.saturating_sub(1),
            ..rect
        };
        frame.render_widget(Paragraph::new(body.lines), inner);

        // The rows, so a click can name one. `first_row` is the only thing that knows where the
        // header ended, and `row_positions` carries the visible index each drawn row stands for —
        // without it a click on a scrolled list selects the wrong row. A pseudo-row ("nothing to
        // choose yet") has no position, so it gets no hit.
        for (position, visible) in body.row_positions.iter().enumerate() {
            let y = inner.y + body.first_row as u16 + position as u16;
            if y >= inner.y && y < inner.y + inner.height {
                app.picker_rows.push((y, *visible));
            }
        }
        app.picker_x = Some((rect.x, rect.x + rect.width));
        // The footer buttons, so a press can name one. Coordinates are absolute, because that is
        // what the mouse reports; the body only knows its columns inside the frame.
        for chip in &body.verbs {
            let y = inner.y + chip.line as u16;
            if y >= inner.y && y < inner.y + inner.height {
                app.picker_verbs
                    .push((y, inner.x + chip.start, inner.x + chip.end, chip.verb));
            }
        }
        app.overlay_rect = Some((rect.x, rect.y, rect.width, rect.height));
        return;
    }

    // Every panel that draws a scrolling body carries its offset in the overlay; the rest sit at
    // the top. The render clamps the offset against the room actually drawn.
    let scroll = current.scroll_offset().unwrap_or(0);
    let (title, lines, clicks) = overlay_content(&*app, &current, theme);
    // A panel is as wide as the widest line it has to show, up to the region. Sixty-two columns is
    // the floor, not the ceiling: an inspector or a doctor report that wraps at the floor hides the
    // one column that explains the row.
    let widest = lines
        .iter()
        .map(|line| {
            line.spans
                .iter()
                .map(|span| UnicodeWidthStr::width(span.content.as_ref()))
                .sum::<usize>()
        })
        .max()
        .unwrap_or(0);
    let width = ((widest as u16).saturating_add(8))
        .max(DIALOG_WIDTH)
        .min(area.width);
    let height = (lines.len() as u16 + 3).min(area.height);
    let rect = docked(area, width, height);
    frame.render_widget(Clear, rect);
    let block = panel_frame(
        Line::from(Span::styled(
            format!(" {title} "),
            Style::default()
                .fg(theme.accent)
                .add_modifier(Modifier::BOLD),
        )),
        theme,
    );
    let inner = block.inner(rect);
    frame.render_widget(block, rect);
    // The stored offset can overshoot — End asks for the bottom without knowing the height — so
    // the render is where it becomes the largest value that still fills the panel, and the
    // clamped value is written back or the next PageUp would subtract from a number that was
    // never real.
    let max_scroll = lines.len().saturating_sub(inner.height as usize);
    let scroll = scroll.min(max_scroll);
    if let Some(slot) = app.overlay.as_mut().and_then(Overlay::scroll_offset_mut) {
        *slot = scroll;
    }
    frame.render_widget(
        Paragraph::new(lines).scroll((u16::try_from(scroll).unwrap_or(u16::MAX), 0)),
        inner,
    );

    // The buttons and rows this panel drew, in screen coordinates. A scrolled line sits that many
    // rows higher; one above the window drew nothing, so it gets no hit either.
    for hit in clicks {
        let Some(shifted) = (hit.line as i64).checked_sub(scroll as i64) else {
            continue;
        };
        if shifted < 0 {
            continue;
        }
        let y = inner.y + shifted as u16;
        if y >= inner.y && y < inner.y + inner.height {
            let (start, end) = hit
                .columns
                .map_or((inner.x, inner.x + inner.width), |(s, e)| {
                    (inner.x + s, inner.x + e)
                });
            app.overlay_clicks.push((y, start, end, hit.click));
        }
    }
    app.overlay_rect = Some((rect.x, rect.y, rect.width, rect.height));
}

fn overlay_content(
    app: &App,
    overlay: &Overlay,
    theme: &Theme,
) -> (String, Vec<Line<'static>>, Vec<OverlayHit>) {
    match overlay {
        Overlay::Help { .. } => {
            let mut lines: Vec<Line<'static>> = HELP_ROWS
                .iter()
                .map(|(key, description)| {
                    Line::from(vec![
                        Span::styled(format!("  {key:<14}"), Style::default().fg(theme.accent)),
                        Span::styled((*description).to_owned(), theme.secondary()),
                    ])
                })
                .collect();
            let clicks = push_chips(
                &mut lines,
                theme,
                &[("esc close", OverlayClick::PromptCancel)],
            );
            ("Keys".to_owned(), lines, clicks)
        }
        Overlay::Approvals { .. } => {
            let (title, lines, action_rows, request_rows) = approval_lines(app, theme);
            let mut clicks: Vec<OverlayHit> = request_rows
                .into_iter()
                .map(|(line, index)| OverlayHit {
                    line,
                    columns: None,
                    click: OverlayClick::ApprovalRequest(index),
                })
                .collect();
            clicks.extend(
                action_rows
                    .into_iter()
                    .enumerate()
                    .map(|(index, line)| OverlayHit {
                        line,
                        columns: None,
                        click: OverlayClick::ApprovalAction(index),
                    }),
            );
            (title, lines, clicks)
        }
        Overlay::Inspector { kind, .. } => {
            let mut lines = inspector_lines(app, kind, theme);
            let clicks = push_chips(
                &mut lines,
                theme,
                &[("esc close", OverlayClick::PromptCancel)],
            );
            (inspector_title(kind).to_owned(), lines, clicks)
        }
        Overlay::AddBot { selected } => {
            let (title, mut lines) = add_agent_lines(app, *selected, theme);
            let mut clicks: Vec<OverlayHit> = (0..app.bots.len())
                .map(|index| OverlayHit {
                    line: index * 2,
                    columns: None,
                    click: OverlayClick::AddBotRow(index),
                })
                .collect();
            clicks.extend(push_chips(
                &mut lines,
                theme,
                &[
                    ("enter chat", OverlayClick::AddBotSpawn),
                    ("esc close", OverlayClick::PromptCancel),
                ],
            ));
            (title, lines, clicks)
        }
        Overlay::RenameSession { editor, .. } => {
            let (title, mut lines) = rename_lines(app, editor, theme);
            let clicks = push_chips(
                &mut lines,
                theme,
                &[
                    ("enter save", OverlayClick::PromptSubmit),
                    ("esc cancel", OverlayClick::PromptCancel),
                ],
            );
            (title, lines, clicks)
        }
        Overlay::HistorySearch {
            query, selected, ..
        } => {
            let matches = crate::input::history_matches(app, query);
            let selected = *selected;
            let mut lines: Vec<Line<'static>> = Vec::new();
            lines.push(Line::from(vec![
                Span::styled("  query ", theme.muted()),
                Span::styled(
                    query.clone(),
                    Style::default()
                        .fg(theme.accent)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled("▌", theme.muted()),
            ]));
            if matches.is_empty() {
                lines.push(Line::from(Span::styled("  no matches", theme.secondary())));
            } else {
                for (i, entry) in matches.iter().enumerate() {
                    let style = if i == selected {
                        Style::default()
                            .fg(theme.accent)
                            .add_modifier(Modifier::BOLD)
                    } else {
                        theme.secondary()
                    };
                    lines.push(Line::from(Span::styled(format!("  {}", entry), style)));
                }
            }
            // The query sits on line 0, so match `i` is body line `i + 1`. Highlighted rows that
            // ignore a press are the same lie as a dead chip.
            let mut clicks: Vec<OverlayHit> = matches
                .iter()
                .enumerate()
                .map(|(i, _)| OverlayHit {
                    line: i + 1,
                    columns: None,
                    click: OverlayClick::HistoryMatch(i),
                })
                .collect();
            clicks.extend(push_chips(
                &mut lines,
                theme,
                &[("esc close", OverlayClick::PromptCancel)],
            ));
            ("Reverse search".to_owned(), lines, clicks)
        }
        Overlay::Autocomplete { .. } => ("Autocomplete".to_owned(), vec![], Vec::new()),
        Overlay::Skills { .. } => {
            let (title, mut lines) = skills_lines(app, theme);
            let clicks = push_chips(
                &mut lines,
                theme,
                &[("esc close", OverlayClick::PromptCancel)],
            );
            (title, lines, clicks)
        }
        Overlay::Info { title, lines, .. } => {
            let mut rendered = info_lines(lines, theme);
            let clicks = push_chips(
                &mut rendered,
                theme,
                &[("esc close", OverlayClick::PromptCancel)],
            );
            (title.clone(), rendered, clicks)
        }
        Overlay::Prompt {
            title,
            hint,
            editor,
            action,
        } => {
            // A secret is typed blind: its digits are what the operator may be shoulder-surfed
            // for, and the panel is often on a shared screen.
            let shown = match action {
                crate::app::PromptAction::SetApiKey { .. } => {
                    "•".repeat(editor.text().chars().count())
                }
                _ => editor.text().to_owned(),
            };
            let mut lines = vec![Line::from(Span::styled(format!("  {hint}"), theme.muted()))];
            lines.push(Line::from(vec![
                Span::styled("  › ", theme.accent),
                Span::styled(
                    shown,
                    Style::default()
                        .fg(theme.accent)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled("▌", theme.muted()),
            ]));
            let clicks = push_chips(
                &mut lines,
                theme,
                &[
                    ("enter save", OverlayClick::PromptSubmit),
                    ("esc cancel", OverlayClick::PromptCancel),
                ],
            );
            (title.clone(), lines, clicks)
        }
        Overlay::Confirm { title, lines, .. } => {
            let mut rendered = info_lines(lines, theme);
            let clicks = push_chips(
                &mut rendered,
                theme,
                &[
                    ("enter confirm", OverlayClick::ConfirmYes),
                    ("esc keep as is", OverlayClick::ConfirmNo),
                ],
            );
            (title.clone(), rendered, clicks)
        }
        // Drawn by `overlay` before this point; the arm exists so the match stays total.
        Overlay::Picker(_) => ("Choose".to_owned(), Vec::new(), Vec::new()),
    }
}

/// Append a blank separator and a row of buttons, rewriting the line indices into the body.
fn push_chips(
    lines: &mut Vec<Line<'static>>,
    theme: &Theme,
    chips: &[(&str, OverlayClick)],
) -> Vec<OverlayHit> {
    lines.push(Line::from(""));
    let (row, hits) = chip_row(theme, chips);
    let line = lines.len();
    lines.push(row);
    hits.into_iter()
        .map(|(start, end, click)| OverlayHit {
            line,
            columns: Some((start, end)),
            click,
        })
        .collect()
}

fn info_lines(lines: &[String], theme: &Theme) -> Vec<Line<'static>> {
    lines
        .iter()
        .map(|line| {
            if let Some(rest) = line.strip_prefix("! ") {
                Line::from(Span::styled(format!("  {rest}"), theme.muted()))
            } else {
                Line::from(Span::styled(format!("  {line}"), theme.secondary()))
            }
        })
        .collect()
}

/// The three answers the approval panel offers, in the order it draws them.
pub const APPROVAL_ACTIONS: [&str; 4] = [
    "Approve",
    "Deny",
    "Add to the allow list",
    "Approve and add to the allow list",
];

/// A press target inside a non-picker overlay. Every panel that can be answered is answerable with
/// the mouse too, so no dialog is keyboard-only.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OverlayClick {
    /// One row of the spawn-a-bot list, by its index in `App::bots`.
    AddBotRow(usize),
    /// Spawn the bot the spawn list has selected.
    AddBotSpawn,
    /// One of [`APPROVAL_ACTIONS`], by index.
    ApprovalAction(usize),
    /// One pending request's header row, by index — a click selects it like ↑/↓.
    ApprovalRequest(usize),
    /// Commit whatever the open text field holds.
    PromptSubmit,
    /// Leave the open text field (or the spawn list) as it was.
    PromptCancel,
    /// Answer a confirmation with yes.
    ConfirmYes,
    /// Answer a confirmation with no.
    ConfirmNo,
    /// One candidate of the autocomplete dropdown, by index — a click accepts it like Enter.
    AutocompleteRow(usize),
    /// One match row of the history/reverse search, by index — a click accepts it like Enter.
    HistoryMatch(usize),
}

/// One press target in a panel body, before the draw turns its line into a screen row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OverlayHit {
    /// Index into the body's lines.
    pub line: usize,
    /// Columns inside the body when the target is one button among several on a shared line.
    /// `None` means the whole row is the target.
    pub columns: Option<(u16, u16)>,
    pub click: OverlayClick,
}

/// A row of bracketed buttons, with the columns each one occupies. The same shape as the picker's
/// footer, so a button looks and behaves the same wherever it appears.
fn chip_row(
    theme: &Theme,
    chips: &[(&str, OverlayClick)],
) -> (Line<'static>, Vec<(u16, u16, OverlayClick)>) {
    let mut spans: Vec<Span<'static>> = vec![Span::styled("  ".to_owned(), theme.muted())];
    let mut hits: Vec<(u16, u16, OverlayClick)> = Vec::new();
    let mut col: u16 = 2;
    for (label, click) in chips {
        let text = format!(" {label} ");
        let width = UnicodeWidthStr::width(text.as_str()) as u16;
        hits.push((col, col + width, *click));
        spans.push(Span::styled(text, theme.button()));
        spans.push(Span::styled(" ".to_owned(), theme.muted()));
        col += width + 1;
    }
    (Line::from(spans), hits)
}

/// How many rows the approvals panel needs when it is docked under the transcript.
///
/// The caller reserves exactly this many rows so the question never covers the rows it is asking
/// about: the transcript is laid out above the reserved strip and stays readable behind it. The
/// ceiling leaves room for a full preview plus the answers; the caller still halves it against the
/// transcript, so a preview cannot take the screen.
pub fn approval_panel_height(app: &App, theme: &Theme) -> u16 {
    let (_, lines, _, _) = approval_lines(app, theme);
    (lines.len() as u16 + 2).clamp(3, APPROVAL_PANEL_MAX)
}

/// The panel body plus the line each request header and answer button sits on, so a press can
/// name either: a request row selects it, an answer row answers the selected request.
type ApprovalBody = (String, Vec<Line<'static>>, Vec<usize>, Vec<(usize, usize)>);

fn approval_lines(app: &App, theme: &Theme) -> ApprovalBody {
    let mut lines: Vec<Line> = Vec::new();
    let mut action_rows: Vec<usize> = Vec::new();
    let mut request_rows: Vec<(usize, usize)> = Vec::new();
    if app.approvals.is_empty() {
        lines.push(Line::styled("  nothing is waiting", theme.secondary()));
    } else {
        for (index, approval) in app.approvals.iter().enumerate() {
            let selected = index == app.approval_selection;
            let marker = if selected { theme.chevron() } else { " " };
            let style = if selected {
                Style::default()
                    .fg(theme.accent)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(theme.text)
            };
            request_rows.push((lines.len(), index));
            lines.push(Line::from(vec![
                Span::styled(format!("{marker} {} ", theme.filled_dot()), style),
                Span::styled(format!("{} {}", approval.verb, approval.resource), style),
            ]));
            lines.push(Line::styled(
                format!("   {}", clip(&approval.reason, 56, theme.ascii)),
                theme.muted(),
            ));
            if let Some(amendment) = &approval.amendment {
                lines.push(Line::styled(
                    format!("   proposed: {}", clip(amendment, 48, theme.ascii)),
                    Style::default().fg(theme.ok),
                ));
            }
            // What the call will change, under the question it belongs to. A tool that cannot
            // describe its effect carries no preview, and then the panel says exactly what it said
            // before previews existed.
            if let Some(preview) = &approval.preview {
                for line in preview::preview_lines(preview, theme, preview::PREVIEW_LINES) {
                    lines.push(indent(line, APPROVAL_INDENT));
                }
            }
        }
    }
    lines.push(Line::from(""));
    // One button per answer, laid out so the arrow keys and the mouse can land on any of them.
    for (index, label) in APPROVAL_ACTIONS.iter().enumerate() {
        let selected = index == app.approval_action;
        let marker = if selected { theme.chevron() } else { " " };
        let marker_style = if selected {
            Style::default()
                .fg(theme.accent)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(theme.text)
        };
        // Every answer is a band, so the row reads as a set of buttons; the chosen one is the lit
        // band, the rest sit on the panel's raised surface. A bracketed label read as text.
        let button_style = if selected {
            theme.button()
        } else {
            Style::default().bg(theme.surface).fg(theme.text)
        };
        action_rows.push(lines.len());
        lines.push(Line::from(vec![
            Span::styled(format!("{marker} "), marker_style),
            Span::styled(format!(" {label} "), button_style),
        ]));
    }
    lines.push(Line::styled(
        "  ↑↓ choose · enter confirm · a approve · d deny · p add",
        theme.muted(),
    ));
    (
        format!("Permissions {}", app.approvals.len()),
        lines,
        action_rows,
        request_rows,
    )
}

fn inspector_title(kind: &InspectorKind) -> &'static str {
    match kind {
        InspectorKind::Background => "Background tasks",
        InspectorKind::Mcp => "MCP servers",
        InspectorKind::Plugins => "Plugins",
        InspectorKind::SubAgents => "Sub-bots",
        InspectorKind::Context => "Context",
        InspectorKind::Model => "Model",
    }
}

fn inspector_lines(app: &App, kind: &InspectorKind, theme: &Theme) -> Vec<Line<'static>> {
    let mut lines: Vec<Line> = Vec::new();
    match kind {
        InspectorKind::Background => {
            if app.tasks.is_empty() {
                lines.push(Line::styled("  nothing is running", theme.secondary()));
            } else {
                for task in &app.tasks {
                    lines.push(Line::from(vec![
                        Span::styled(format!("  {} ", theme.bullet()), theme.muted()),
                        Span::styled(clip(&task.name, 32, theme.ascii), theme.secondary()),
                        Span::styled(
                            format!("  {}", task_state_label(task.state)),
                            task_state_style(task.state, theme),
                        ),
                    ]));
                }
            }
        }
        InspectorKind::Mcp => {
            lines.push(kv(
                "connected",
                app.metrics.mcp_connected.to_string(),
                theme,
            ));
            lines.push(kv(
                "configured",
                app.metrics.mcp_configured.to_string(),
                theme,
            ));
            lines.push(Line::from(""));
            lines.push(Line::styled(
                "  edit `mcp.json` in the runtime home to add servers",
                theme.muted(),
            ));
        }
        InspectorKind::Plugins => {
            lines.push(kv("loaded", app.metrics.plugins_loaded.to_string(), theme));
            lines.push(kv(
                "installed",
                app.metrics.plugins_installed.to_string(),
                theme,
            ));
        }
        InspectorKind::SubAgents => {
            let spawned: Vec<_> = app
                .bots
                .iter()
                .filter(|agent| agent.session.is_some() || agent.state.is_active())
                .collect();
            if spawned.is_empty() {
                lines.push(Line::styled("  none spawned", theme.secondary()));
                lines.push(Line::from(""));
                lines.push(Line::styled(
                    "  bots work in a session; a sub-agent is only created when you ask for one",
                    theme.muted(),
                ));
            } else {
                for agent in spawned {
                    lines.push(Line::from(vec![
                        Span::styled(format!("  {} ", theme.bullet()), theme.muted()),
                        Span::styled(
                            clip(&agent.profile.name, AGENT_NAME_CAP, theme.ascii),
                            Style::default().fg(theme.text),
                        ),
                        Span::styled(
                            format!("  {}", app.agent_state_label(agent.state).to_lowercase()),
                            theme.agent_style(agent.state),
                        ),
                    ]));
                    if let Some(task) = &agent.current_task {
                        lines.push(Line::styled(
                            format!("     {}", clip(task, 48, theme.ascii)),
                            theme.muted(),
                        ));
                    }
                }
            }
        }
        InspectorKind::Context => {
            // The meter is the request that was actually sent, so it beats the summary figures:
            // one says what the model was given, the other says what the runtime last totals.
            let detail = app
                .context_detail
                .as_ref()
                .filter(|(id, _)| app.display_session().is_some_and(|s| s.id == *id))
                .cloned()
                .map(|(_, meter)| meter);
            let (window, usable, used, measured, assumed) = match &detail {
                Some(meter) => (
                    meter.window,
                    meter.usable,
                    meter.used,
                    meter.measured,
                    meter.limits_assumed,
                ),
                None => (
                    app.metrics.context_window.unwrap_or(0),
                    app.metrics.context_usable,
                    app.metrics.context_used,
                    app.metrics.context_measured,
                    app.metrics.context_limit_assumed,
                ),
            };
            if window == 0 {
                lines.push(Line::styled(
                    "  no live session has a context window yet",
                    theme.secondary(),
                ));
            } else {
                lines.push(kv("used", human(used), theme));
                lines.push(kv("window", human(window), theme));
                lines.push(kv(
                    "usable",
                    format!("{} (after reply reserve, schemas, margin)", human(usable)),
                    theme,
                ));
                lines.push(kv("left", human(usable.saturating_sub(used)), theme));
                lines.push(kv(
                    "counting",
                    if measured {
                        "measured, newest tail estimated".to_owned()
                    } else {
                        "estimated and self-calibrated".to_owned()
                    },
                    theme,
                ));
                lines.push(kv(
                    "limit from",
                    if assumed {
                        "assumed floor: nothing advertised one"
                    } else {
                        "config, provider, or model registry"
                    }
                    .to_owned(),
                    theme,
                ));
                lines.push(kv(
                    "folds",
                    format!(
                        "{} (older turns summarised; originals stay in the journal)",
                        app.metrics.context_compactions
                    ),
                    theme,
                ));
                if let Some(meter) = &detail {
                    let fill = used_ratio(used, usable);
                    lines.push(Line::from(""));
                    lines.push(Line::styled(
                        format!("  {}", ratio_bar(fill, 40, theme)),
                        Style::default().fg(ratio_colour(fill, theme)),
                    ));
                    lines.push(Line::styled("  in the last request", theme.muted()));
                    for part in &meter.parts {
                        lines.push(kv(part.label.as_str(), human(part.tokens), theme));
                    }
                } else {
                    lines.push(Line::from(""));
                    lines.push(Line::styled(
                        format!("  {}", ratio_bar(used_ratio(used, window), 40, theme)),
                        Style::default().fg(ratio_colour(used_ratio(used, window), theme)),
                    ));
                    lines.push(Line::styled(
                        "  ! no request has gone out yet: these are totals, not one prompt"
                            .to_owned(),
                        theme.muted(),
                    ));
                }
            }
        }
        InspectorKind::Model => {
            lines.push(kv(
                "model",
                app.metrics
                    .model
                    .clone()
                    .unwrap_or_else(|| "unset".to_owned()),
                theme,
            ));
            lines.push(kv(
                "provider",
                app.metrics
                    .provider
                    .clone()
                    .unwrap_or_else(|| "unset".to_owned()),
                theme,
            ));
            let throughput = app
                .metrics
                .tokens_per_sec
                .map(|rate| format!("{rate:.1} tok/s"))
                .unwrap_or_else(|| "not measured".to_owned());
            lines.push(kv("throughput", throughput, theme));
            let turn = app
                .metrics
                .turn_elapsed_ms
                .map(|ms| format!("{:.1}s", ms as f64 / 1000.0))
                .unwrap_or_else(|| "not measured".to_owned());
            lines.push(kv("turn", turn, theme));
            lines.push(kv("uptime", human(app.metrics.elapsed_ms / 1000), theme));
        }
    }
    lines
}

fn add_agent_lines(app: &App, selected: usize, theme: &Theme) -> (String, Vec<Line<'static>>) {
    let mut lines: Vec<Line> = Vec::new();
    if app.bots.is_empty() {
        lines.push(Line::styled("  no bot profiles", theme.secondary()));
    } else {
        for (index, agent) in app.bots.iter().enumerate() {
            let active = index == selected;
            let marker = if active { theme.chevron() } else { " " };
            let style = if active {
                Style::default()
                    .fg(theme.accent)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(theme.text)
            };
            lines.push(Line::from(vec![
                Span::styled(format!("{marker} "), style),
                Span::styled(
                    clip(&agent.profile.name, AGENT_NAME_CAP, theme.ascii),
                    style,
                ),
                Span::styled(
                    format!("  {}", agent.profile.role),
                    theme.status_style(StatusSegment::Label),
                ),
            ]));
            lines.push(Line::styled(
                format!("   {}", clip(&agent.profile.description, 54, theme.ascii)),
                theme.muted(),
            ));
        }
    }
    lines.push(Line::from(""));
    ("Open a bot".to_owned(), lines)
}

fn rename_lines(
    app: &App,
    editor: &crate::editor::Editor,
    theme: &Theme,
) -> (String, Vec<Line<'static>>) {
    let mut lines: Vec<Line> = Vec::new();
    if let Some(session) = app.display_session() {
        lines.push(Line::styled(
            format!("  now: {}", clip(&session.title, 50, theme.ascii)),
            theme.muted(),
        ));
    }
    let text = editor.text();
    if text.is_empty() {
        lines.push(Line::from(vec![
            Span::styled(
                format!("  {} ", theme.prompt()),
                Style::default().fg(theme.accent),
            ),
            Span::styled("new title", theme.muted()),
        ]));
    } else {
        for index in 0..editor.line_count() {
            let Some(line) = editor.line(index) else {
                continue;
            };
            let prefix = if index == 0 {
                Span::styled(
                    format!("  {} ", theme.prompt()),
                    Style::default().fg(theme.accent),
                )
            } else {
                Span::raw("    ")
            };
            lines.push(Line::from(vec![
                prefix,
                Span::styled(line.to_owned(), Style::default().fg(theme.text)),
            ]));
        }
    }
    lines.push(Line::from(""));
    ("Rename session".to_owned(), lines)
}

fn kv(key: &str, value: String, theme: &Theme) -> Line<'static> {
    Line::from(vec![
        Span::styled(format!("  {key:<12}"), theme.muted()),
        Span::styled(value, Style::default().fg(theme.text)),
    ])
}

fn task_state_label(state: TaskState) -> &'static str {
    match state {
        TaskState::Running => "running",
        TaskState::Completed => "done",
        TaskState::Failed => "failed",
        TaskState::Cancelled => "cancelled",
    }
}

fn task_state_style(state: TaskState, theme: &Theme) -> Style {
    match state {
        TaskState::Running => Style::default().fg(theme.accent),
        TaskState::Completed => Style::default().fg(theme.ok),
        TaskState::Failed => Style::default().fg(theme.error),
        TaskState::Cancelled => Style::default().fg(theme.warn),
    }
}

fn ratio_colour(ratio: f32, theme: &Theme) -> ratatui::style::Color {
    if ratio >= 0.9 {
        theme.error
    } else if ratio >= 0.7 {
        theme.warn
    } else {
        theme.accent
    }
}

/// How full a budget is, as a fraction. A zero denominator reads as empty, not as infinite.
fn used_ratio(used: u64, of: u64) -> f32 {
    if of == 0 {
        0.0
    } else {
        (used as f32 / of as f32).clamp(0.0, 1.0)
    }
}

fn ratio_bar(ratio: f32, width: usize, theme: &Theme) -> String {
    let filled = ((ratio.clamp(0.0, 1.0) * width as f32).round() as usize).min(width);
    let (full, empty) = if theme.ascii {
        ('#', '-')
    } else {
        ('█', '░')
    };
    let mut out = String::with_capacity(width);
    for index in 0..width {
        out.push(if index < filled { full } else { empty });
    }
    out
}

fn human(value: u64) -> String {
    if value < 1_000 {
        return value.to_string();
    }
    if value < 1_000_000 {
        return format!("{:.1}k", value as f64 / 1_000.0);
    }
    format!("{:.1}M", value as f64 / 1_000_000.0)
}

/// A span of time at the resolution a status line can use: seconds under a minute, then minutes
/// and seconds, then hours and minutes. The unit is always named, because `5` beside a box tells
/// nobody whether the machine has been up for five seconds or five hours.
fn duration(ms: u64) -> String {
    let total = ms / 1000;
    let (hours, minutes, seconds) = (total / 3600, (total % 3600) / 60, total % 60);
    if hours > 0 {
        format!("{hours}h{minutes:02}m")
    } else if minutes > 0 {
        format!("{minutes}m{seconds:02}s")
    } else {
        format!("{seconds}s")
    }
}

fn indent(line: Line<'static>, prefix: &str) -> Line<'static> {
    let mut spans = line.spans;
    spans.insert(0, Span::raw(prefix.to_owned()));
    Line::from(spans)
}

fn clip(text: &str, width: usize, ascii: bool) -> String {
    if width == 0 {
        return String::new();
    }
    if text.width() <= width {
        return text.to_owned();
    }
    let marker = if ascii { '>' } else { '…' };
    let budget = width.saturating_sub(1);
    let mut out = String::new();
    let mut used = 0usize;
    for ch in text.chars() {
        let advance = ch.width().unwrap_or(0);
        if used + advance > budget {
            break;
        }
        out.push(ch);
        used += advance;
    }
    out.push(marker);
    out
}

fn docked(area: Rect, width: u16, height: u16) -> Rect {
    let width = width.min(area.width);
    let height = height.min(area.height);
    // Hug the bottom-left corner of the region: the transcript stays readable above and to the
    // right, which is where the answer keeps appearing while a panel waits for an answer.
    Rect::new(
        area.x,
        area.y + area.height.saturating_sub(height),
        width,
        height,
    )
}

#[cfg(test)]
mod dock_tests {
    use super::*;

    #[test]
    fn a_panel_sits_on_the_last_rows_of_its_region() {
        let region = Rect::new(0, 1, 100, 20);
        let rect = docked(region, 72, 6);

        assert_eq!(rect.y + rect.height, region.y + region.height);
        assert_eq!(rect.y, 15, "a docked panel hangs from the bottom edge");
        assert_eq!(rect.x, region.x, "and sits against the left edge");
        assert_eq!(rect.width, 72);
    }

    #[test]
    fn a_panel_larger_than_its_region_is_clipped_to_it() {
        let region = Rect::new(0, 0, 40, 5);
        let rect = docked(region, 72, 30);

        assert_eq!(rect.height, 5);
        assert_eq!(rect.width, 40);
        assert_eq!(rect.y, 0);
    }
}

/// Paint the drag that is selecting text. Reversing the cells is the terminal's own way of marking
/// a selection, so no colour is invented and the text stays readable under any theme.
pub fn selection_overlay(frame: &mut Frame, selection: Selection) {
    if selection.is_click() {
        return;
    }
    let buffer = frame.buffer_mut();
    let area = buffer.area;
    let ((_, sy), (_, ey)) = selection.ordered();
    let last_row = area.y + area.height.saturating_sub(1);
    let last_col = area.x + area.width.saturating_sub(1);
    for row in sy.max(area.y)..=ey.min(last_row) {
        let Some((start, end)) = selection.span(row) else {
            continue;
        };
        let start = start.max(area.x);
        let end = end.min(last_col);
        if start > end {
            continue;
        }
        for x in start..=end {
            let cell = &mut buffer[(x, row)];
            cell.set_style(cell.style().add_modifier(Modifier::REVERSED));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::Activity;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use vikram_contracts::{ApprovalId, BotId, Message, SessionId};
    use vikram_runtime::types::{
        ApprovalPreview, ApprovalPrompt, BackgroundTask, BotProfile, BotSnapshot, BotState,
        ContextMeter, ContextPart, Metrics, NoticeLevel, RuntimeStatus, SessionSnapshot, TurnState,
    };

    fn draw(width: u16, height: u16, render: impl FnOnce(&mut Frame)) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("terminal");
        terminal.draw(|frame| render(frame)).expect("draw");
        let buffer = terminal.backend().buffer().clone();
        buffer.content().iter().map(|cell| cell.symbol()).collect()
    }

    fn session(title: &str) -> SessionSnapshot {
        SessionSnapshot {
            id: SessionId::generate(),
            title: title.to_owned(),
            cwd: "/work".into(),
            model: None,
            messages: vec![Message::user("hi")],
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
        }
    }

    fn bot(name: &str, role: &str, state: BotState) -> BotSnapshot {
        BotSnapshot {
            profile: BotProfile {
                id: BotId::generate(),
                name: name.to_owned(),
                role: role.to_owned(),
                description: format!("{role} bot"),
                icon: None,
                created_ms: 0,
                soul: String::new(),
            },
            state,
            current_task: None,
            progress: None,
            session: None,
            unread: 0,
        }
    }

    fn app_with_default_bots() -> App {
        let mut app = App::new(false);
        app.sessions
            .push(crate::app::SessionView::from_snapshot(session("First")));
        app.bots = vec![
            bot("Rudra", "tag-one", BotState::Idle),
            bot("Karma", "tag-two", BotState::Idle),
            bot("Verifier", "Verifier", BotState::Idle),
        ];
        app
    }

    #[test]
    fn tabs_name_every_session_and_mark_the_active_one() {
        let mut app = app_with_default_bots();
        app.sessions
            .push(crate::app::SessionView::from_snapshot(session("Second")));

        let rendered = draw(60, 1, |frame| {
            session_tabs(frame, frame.area(), &mut app, &Theme::new(false))
        });
        assert!(rendered.contains("First"), "first tab missing: {rendered}");
        assert!(
            rendered.contains("Second"),
            "second tab missing: {rendered}"
        );
    }

    #[test]
    fn a_working_tab_spins_where_an_idle_tab_shows_the_star() {
        let mut app = app_with_default_bots();
        app.sessions[0].turn = vikram_runtime::types::TurnState::Streaming;
        let busy = draw(40, 1, |frame| {
            session_tabs(frame, frame.area(), &mut app, &Theme::new(false))
        });
        assert!(
            crate::app::THINKING_FRAMES
                .iter()
                .any(|frame| busy.contains(&format!(" {frame} "))),
            "a working tab shows no spinner: {busy}"
        );
        app.tick = app.tick.wrapping_add(2);
        let busy_next = draw(40, 1, |frame| {
            session_tabs(frame, frame.area(), &mut app, &Theme::new(false))
        });
        assert_ne!(
            busy, busy_next,
            "a working tab stopped animating between ticks"
        );

        app.sessions[0].turn = vikram_runtime::types::TurnState::Idle;
        let idle = draw(40, 1, |frame| {
            session_tabs(frame, frame.area(), &mut app, &Theme::new(false))
        });
        assert!(idle.contains(" ✳ "), "an idle tab lost its star: {idle}");
        app.tick = app.tick.wrapping_add(2);
        let idle_next = draw(40, 1, |frame| {
            session_tabs(frame, frame.area(), &mut app, &Theme::new(false))
        });
        assert_eq!(idle, idle_next, "an idle tab kept animating");
    }

    #[test]
    fn tabs_are_honest_when_no_session_exists() {
        let mut app = App::new(false);
        let rendered = draw(60, 1, |frame| {
            session_tabs(frame, frame.area(), &mut app, &Theme::new(false))
        });
        assert!(rendered.contains("no sessions"), "got {rendered}");
        assert!(rendered.contains("Ctrl+N"), "got {rendered}");
    }

    #[test]
    fn bots_panel_lists_the_profile_names_and_state() {
        let mut app = app_with_default_bots();
        app.bots[0].state = BotState::Running;
        app.bots[0].current_task = Some("porting the store".to_owned());

        // 64 columns, not 32: a tagged bot needs the width to show a task without clipping it.
        // This test is about the rows the panel lists, not about how it degrades in a sliver.
        let rendered = draw(64, 12, |frame| {
            bots_panel(frame, frame.area(), &mut app, &Theme::new(false))
        });
        for name in ["Rudra", "Karma", "Verifier"] {
            assert!(rendered.contains(name), "{name} missing: {rendered}");
        }
        assert!(rendered.contains("Working"), "state missing: {rendered}");
        assert!(
            rendered.contains("porting the store"),
            "task missing: {rendered}"
        );
    }

    #[test]
    fn the_bots_panel_writes_a_hit_for_every_row() {
        let mut app = app_with_default_bots();
        draw(120, 12, |frame| {
            bots_panel(frame, frame.area(), &mut app, &Theme::new(false))
        });
        let rows = app
            .bot_hits
            .iter()
            .filter(|(_, _, _, click)| matches!(click, BotClick::Row(_)))
            .count();
        // One hit per drawn line. An idle bot draws only its header — the status line is printed
        // only when the bot has something to report — so the old `len * 2` was counting a line that
        // no longer exists.
        let expected: usize = app
            .bots
            .iter()
            .map(|agent| 1 + usize::from(agent.state != BotState::Idle))
            .sum();
        assert_eq!(
            rows, expected,
            "every drawn line of a bot must select it: {:?}",
            app.bot_hits
        );
    }

    #[test]
    fn bots_panel_says_so_when_there_are_no_profiles() {
        let mut app = App::new(false);
        let rendered = draw(32, 10, |frame| {
            bots_panel(frame, frame.area(), &mut app, &Theme::new(false))
        });
        assert!(rendered.contains("no bots"), "got {rendered}");
    }

    #[test]
    fn bots_panel_never_exceeds_its_area() {
        let mut app = app_with_default_bots();
        app.bots
            .extend((0..12).map(|index| bot(&format!("bot {index}"), "tag-two", BotState::Idle)));
        let rendered = draw(30, 5, |frame| {
            bots_panel(frame, frame.area(), &mut app, &Theme::new(false))
        });
        assert_eq!(rendered.chars().count(), 30 * 5);
    }

    #[test]
    fn plasma_reports_the_running_tool_then_falls_back() {
        let mut app = app_with_default_bots();
        app.sessions[0].activity.push(Activity {
            kind: ActivityKind::Tool,
            text: "shell · cargo test".to_owned(),
            call: None,
            ok: None,
            expanded: false,
        });
        let theme = Theme::new(false);
        let rendered = draw(50, 1, |frame| plasma(frame, frame.area(), &app, &theme));
        assert!(rendered.contains("cargo test"), "got {rendered}");

        app.sessions[0].activity[0].ok = Some(true);
        let rendered = draw(50, 1, |frame| plasma(frame, frame.area(), &app, &theme));
        assert!(rendered.contains("ready"), "got {rendered}");
    }

    #[test]
    fn plasma_surfaces_the_latest_notice() {
        let mut app = app_with_default_bots();
        app.push_notice(NoticeLevel::Warn, "approval pending");
        let rendered = draw(50, 1, |frame| {
            plasma(frame, frame.area(), &app, &Theme::new(false))
        });
        assert!(rendered.contains("approval pending"), "got {rendered}");
    }

    #[test]
    fn the_context_band_changes_colour_at_its_thresholds() {
        assert_eq!(context_pressure(0.0), ContextPressure::Normal);
        assert_eq!(context_pressure(0.59), ContextPressure::Normal);
        assert_eq!(context_pressure(0.6), ContextPressure::Warning);
        assert_eq!(context_pressure(0.84), ContextPressure::Warning);
        assert_eq!(context_pressure(0.85), ContextPressure::Error);
        assert_eq!(context_pressure(1.2), ContextPressure::Error);
    }

    #[test]
    fn steer_and_queue_text_get_a_clipped_strip_above_the_status_line() {
        let mut app = app_with_default_bots();
        app.sessions[0].steer_text = Some("focus\non the tests".to_owned());
        app.sessions[0].queue_text = Some("then ship it".to_owned());
        let rendered = draw(80, 2, |frame| {
            status_bar(frame, Rect::new(0, 1, 80, 1), &app, &Theme::new(false))
        });
        assert!(
            rendered.contains("steering: focus on the tests"),
            "the steer text must survive flattening and reach the strip: {rendered}"
        );
        assert!(
            rendered.contains("queued: then ship it"),
            "the queued text must reach the strip: {rendered}"
        );

        app.sessions[0].queue_text = None;
        app.sessions[0].steer_text = Some("x".repeat(200));
        let clipped = draw(40, 2, |frame| {
            status_bar(frame, Rect::new(0, 1, 40, 1), &app, &Theme::new(false))
        });
        assert!(
            clipped.contains('…'),
            "a clipped strip has to mark the cut: {clipped}"
        );
    }

    #[test]
    fn status_bar_labels_the_permission_method_in_force() {
        let mut app = app_with_default_bots();
        app.mode = vikram_contracts::PermissionMode::Ask;
        let asked = draw(130, 1, |frame| {
            status_bar(frame, frame.area(), &app, &Theme::new(false))
        });
        assert!(
            asked.contains("Ask"),
            "the row must name the readable method, not the config spelling: {asked}"
        );
        app.mode = vikram_contracts::PermissionMode::Bypass;
        let bypassed = draw(130, 1, |frame| {
            status_bar(frame, frame.area(), &app, &Theme::new(false))
        });
        assert!(
            bypassed.contains("Bypass"),
            "a method that approves without asking is still labelled: {bypassed}"
        );
        // Narrow enough that segments are dropped: the permission method is one of the things that
        // survives.
        let tight = draw(46, 1, |frame| {
            status_bar(frame, frame.area(), &app, &Theme::new(false))
        });
        assert!(tight.contains("Bypass"), "got {tight}");
    }

    #[test]
    fn status_bar_reports_the_model_context_and_bot_count() {
        let mut app = app_with_default_bots();
        app.status = RuntimeStatus::Active;
        app.metrics = Metrics {
            model: Some("gpt-5-codex".to_owned()),
            context_used: 60_000,
            context_window: Some(120_000),
            mcp_connected: 1,
            mcp_configured: 2,
            plugins_loaded: 1,
            plugins_installed: 1,
            ..Metrics::default()
        };
        // 150 columns, not a narrow terminal: the totals column yields to the session sentence when
        // the line runs out, so a width that cannot hold both would test the yielding rather than
        // the reporting this test is named for.
        let rendered = draw(150, 1, |frame| {
            status_bar(frame, frame.area(), &app, &Theme::new(false))
        });
        // The row opens with the permission method and carries no runtime label and no notice: a
        // leading message shifted every segment after it, so the line no longer has one.
        assert!(
            rendered.starts_with("⛨ Accept edit"),
            "the line opens with the permission method: {rendered}"
        );
        assert!(
            !rendered.contains("Runtime"),
            "the runtime label left this row: {rendered}"
        );
        assert!(rendered.contains("gpt-5-codex"), "got {rendered}");
        assert!(rendered.contains("50%"), "got {rendered}");
        assert!(rendered.contains("Background"), "got {rendered}");
        assert!(rendered.contains("MCP"), "got {rendered}");
        assert!(rendered.contains("Plugins"), "got {rendered}");
        assert!(rendered.contains("Bots"), "got {rendered}");
    }

    #[test]
    fn the_status_bar_names_the_whole_model_identifier_when_it_fits() {
        let mut app = app_with_default_bots();
        app.metrics = Metrics {
            model: Some("nvidia/nemotron-3.5-super-vl:free".to_owned()),
            ..Metrics::default()
        };
        let rendered = draw(160, 1, |frame| {
            status_bar(frame, frame.area(), &app, &Theme::new(false))
        });
        assert!(
            rendered.contains("nvidia/nemotron-3.5-super-vl:free"),
            "a clipped model name does not say which model is running: {rendered}"
        );
    }

    #[test]
    fn status_bar_drops_segments_instead_of_wrapping() {
        let mut app = app_with_default_bots();
        app.metrics = Metrics {
            model: Some("a-very-long-model-identifier".to_owned()),
            context_used: 10,
            context_window: Some(100),
            ..Metrics::default()
        };
        let rendered = draw(24, 1, |frame| {
            status_bar(frame, frame.area(), &app, &Theme::new(false))
        });
        assert_eq!(rendered.chars().count(), 24);
    }

    #[test]
    fn status_bar_keeps_the_clock_and_throughput_segments_when_idle() {
        let mut app = app_with_default_bots();
        app.metrics = Metrics {
            model: Some("gpt-5-codex".to_owned()),
            elapsed_ms: 65_000,
            ..Metrics::default()
        };
        let rendered = draw(140, 1, |frame| {
            status_bar(frame, frame.area(), &app, &Theme::new(false))
        });
        assert!(
            rendered.contains("1m05s"),
            "the session clock is missing: {rendered}"
        );
        assert!(
            rendered.contains("↑ -- t/s"),
            "an unmeasured rate has to say so rather than vanish: {rendered}"
        );
        assert!(
            !rendered.contains('◷'),
            "the turn timer belongs to a running turn only: {rendered}"
        );
    }

    #[test]
    fn the_turn_timer_appears_beside_the_session_clock_only_while_a_turn_runs() {
        let mut app = app_with_default_bots();
        app.metrics = Metrics {
            model: Some("gpt-5-codex".to_owned()),
            elapsed_ms: 65_000,
            turn_elapsed_ms: Some(9_400),
            tokens_per_sec: Some(13.0),
            ..Metrics::default()
        };
        let rendered = draw(140, 1, |frame| {
            status_bar(frame, frame.area(), &app, &Theme::new(false))
        });
        assert!(rendered.contains("◷ 9s"), "turn timer missing: {rendered}");
        assert!(
            rendered.contains("⏱ 1m05s"),
            "session clock missing: {rendered}"
        );
        assert!(rendered.contains("↑ 13 t/s"), "rate missing: {rendered}");
    }

    #[test]
    fn duration_names_its_unit() {
        assert_eq!(duration(5_000), "5s");
        assert_eq!(duration(65_000), "1m05s");
        assert_eq!(duration(3_720_000), "1h02m");
    }

    #[test]
    fn shortcuts_show_the_approved_line() {
        let app = app_with_default_bots();
        let rendered = draw(80, 1, |frame| {
            shortcuts(frame, frame.area(), &app, &Theme::new(false))
        });
        // The key and the action are separate spans, so the row reads at two speeds: the key is what
        // the hand looks for, the action is what the head reads.
        for (key, action) in [
            ("Enter", "send"),
            ("Tab", "queue/steer"),
            ("Esc", "interrupt"),
            ("Ctrl+C", "stop"),
        ] {
            assert!(rendered.contains(key), "missing `{key}` in {rendered}");
            assert!(
                rendered.contains(action),
                "missing `{action}` in {rendered}"
            );
        }
    }

    #[test]
    fn help_overlay_lists_real_bindings() {
        let mut app = app_with_default_bots();
        app.overlay = Some(Overlay::Help { scroll: 0 });
        let rendered = draw(80, 24, |frame| {
            overlay(frame, frame.area(), &mut app, &Theme::new(false))
        });
        assert!(rendered.contains("Keys"), "got {rendered}");
        assert!(rendered.contains("Ctrl+O"), "got {rendered}");
        assert!(
            rendered.contains("reverse-search input history"),
            "got {rendered}"
        );
    }

    fn prompt(preview: Option<ApprovalPreview>) -> ApprovalPrompt {
        ApprovalPrompt {
            approval: ApprovalId::generate(),
            session: SessionId::generate(),
            verb: "fs.write".to_owned(),
            resource: "/etc/hosts".to_owned(),
            reason: "outside the workspace".to_owned(),
            amendment: None,
            preview,
        }
    }

    fn approval_text(app: &App, theme: &Theme) -> Vec<String> {
        approval_lines(app, theme)
            .1
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect()
            })
            .collect()
    }

    #[test]
    fn an_approval_without_a_preview_renders_exactly_as_before() {
        let mut app = app_with_default_bots();
        app.approvals.push(prompt(None));
        // Byte-for-byte what the panel drew before previews existed: the header, the reason, the
        // blank row, the four answers, and the key hint. Nothing is added for a tool that cannot
        // describe its effect. The caret sits on Deny, which is the default a fresh panel opens
        // with: the answers themselves are unchanged, only the safe one is under the cursor.
        assert_eq!(
            approval_text(&app, &Theme::new(true)),
            vec![
                "> * fs.write /etc/hosts",
                "   outside the workspace",
                "",
                "   Approve ",
                ">  Deny ",
                "   Add to the allow list ",
                "   Approve and add to the allow list ",
                "  ↑↓ choose · enter confirm · a approve · d deny · p add",
            ]
        );
    }

    #[test]
    fn a_diff_preview_is_drawn_under_the_request() {
        let mut app = app_with_default_bots();
        app.approvals.push(prompt(Some(ApprovalPreview::Diff {
            path: "src/main.rs".to_owned(),
            before: "let a = 1;\n".to_owned(),
            after: "let a = 2;\n".to_owned(),
        })));
        let lines = approval_text(&app, &Theme::new(false));
        assert_eq!(lines[2], "   src/main.rs", "{lines:#?}");
        assert_eq!(lines[3], "   -let a = 1;", "{lines:#?}");
        assert_eq!(lines[4], "   +let a = 2;", "{lines:#?}");
        // The question still comes last, so the answers are never pushed off by the preview.
        assert!(lines.iter().any(|line| line.contains("Deny")), "{lines:#?}");
    }

    #[test]
    fn a_command_preview_shows_the_directory_and_the_command() {
        let mut app = app_with_default_bots();
        app.approvals.push(prompt(Some(ApprovalPreview::Command {
            program: "cargo".to_owned(),
            args: vec!["test".to_owned(), "-p".to_owned(), "vikram-tui".to_owned()],
            cwd: "/work".to_owned(),
        })));
        let lines = approval_text(&app, &Theme::new(false));
        assert_eq!(lines[2], "   $ /work", "{lines:#?}");
        assert_eq!(lines[3], "   cargo test -p vikram-tui", "{lines:#?}");
    }

    #[test]
    fn a_preview_never_takes_more_than_its_row_budget() {
        let mut app = app_with_default_bots();
        let side: String = (0..300).map(|line| format!("line {line}\n")).collect();
        app.approvals.push(prompt(Some(ApprovalPreview::Diff {
            path: "big.txt".to_owned(),
            before: side.clone(),
            after: side,
        })));
        let lines = approval_text(&app, &Theme::new(false));
        let preview_rows = lines
            .iter()
            .filter(|line| line.starts_with("   -") || line.starts_with("   +"))
            .count();
        assert!(
            preview_rows <= crate::widgets::PREVIEW_LINES,
            "{preview_rows} diff rows: {lines:#?}"
        );
    }

    #[test]
    fn approval_overlay_shows_the_amendment_and_the_keys() {
        let mut app = app_with_default_bots();
        app.approvals.push(ApprovalPrompt {
            approval: ApprovalId::generate(),
            session: app.sessions[0].id.clone(),
            verb: "fs.write".to_owned(),
            resource: "/etc/hosts".to_owned(),
            reason: "outside the workspace".to_owned(),
            amendment: Some("allow fs write resource=/etc/**".to_owned()),
            preview: None,
        });
        app.overlay = Some(Overlay::Approvals { scroll: 0 });
        let rendered = draw(80, 24, |frame| {
            overlay(frame, frame.area(), &mut app, &Theme::new(false))
        });
        assert!(rendered.contains("fs.write"), "got {rendered}");
        assert!(rendered.contains("/etc/**"), "got {rendered}");
        assert!(rendered.contains("Permissions 1"), "got {rendered}");
        assert!(
            rendered.contains("Approve and add to the allow list"),
            "got {rendered}"
        );
        assert!(rendered.contains("Add to the allow list"), "got {rendered}");
        assert!(rendered.contains("Deny"), "got {rendered}");
    }

    #[test]
    fn sub_agents_inspector_distinguishes_bots_from_spawned_work() {
        let mut app = app_with_default_bots();
        app.overlay = Some(Overlay::Inspector {
            kind: InspectorKind::SubAgents,
            scroll: 0,
        });
        let idle = draw(80, 24, |frame| {
            overlay(frame, frame.area(), &mut app, &Theme::new(false))
        });
        assert!(
            idle.contains("none spawned"),
            "default bots must not be reported as sub-bots: {idle}"
        );

        app.bots[1].session = Some(app.sessions[0].id.clone());
        app.bots[1].state = BotState::Running;
        app.bots[1].current_task = Some("review the diff".to_owned());
        let busy = draw(80, 24, |frame| {
            overlay(frame, frame.area(), &mut app, &Theme::new(false))
        });
        assert!(busy.contains("Karma"), "spawned agent missing: {busy}");
        assert!(busy.contains("review the diff"), "task missing: {busy}");
    }

    #[test]
    fn background_inspector_lists_tasks_with_their_state() {
        let mut app = app_with_default_bots();
        app.tasks.push(BackgroundTask {
            id: "t1".to_owned(),
            name: "cargo nextest".to_owned(),
            session: app.sessions[0].id.clone(),
            state: TaskState::Running,
            started_ms: 0,
        });
        app.overlay = Some(Overlay::Inspector {
            kind: InspectorKind::Background,
            scroll: 0,
        });
        let rendered = draw(80, 24, |frame| {
            overlay(frame, frame.area(), &mut app, &Theme::new(false))
        });
        assert!(rendered.contains("cargo nextest"), "got {rendered}");
        assert!(rendered.contains("running"), "got {rendered}");
    }

    #[test]
    fn context_inspector_reports_absent_windows_rather_than_guessing() {
        let mut app = app_with_default_bots();
        app.overlay = Some(Overlay::Inspector {
            kind: InspectorKind::Context,
            scroll: 0,
        });
        let rendered = draw(80, 24, |frame| {
            overlay(frame, frame.area(), &mut app, &Theme::new(false))
        });
        assert!(rendered.contains("no live session"), "got {rendered}");
        assert!(!rendered.contains(" 0% of"), "got {rendered}");
    }

    #[test]
    fn context_inspector_prices_the_last_request_part_by_part() {
        let mut app = app_with_default_bots();
        let id = app.sessions[0].id.clone();
        app.context_detail = Some((
            id,
            ContextMeter {
                window: 128_000,
                usable: 100_000,
                used: 42_000,
                measured: true,
                limits_assumed: false,
                output_reserve: 16_384,
                overhead: 12_000,
                parts: vec![
                    ContextPart::new("project instructions", 1_800),
                    ContextPart::new("tool schemas", 9_200),
                    ContextPart::new("conversation", 31_000),
                ],
            },
        ));
        app.overlay = Some(Overlay::Inspector {
            kind: InspectorKind::Context,
            scroll: 0,
        });
        let rendered = draw(80, 30, |frame| {
            overlay(frame, frame.area(), &mut app, &Theme::new(false))
        });
        for needle in [
            "project instructions",
            "tool schemas",
            "conversation",
            "measured",
            "in the last request",
        ] {
            assert!(rendered.contains(needle), "missing {needle}: {rendered}");
        }
    }

    #[test]
    fn status_bar_draws_the_context_meter_in_every_state() {
        let mut app = app_with_default_bots();
        app.metrics = Metrics {
            context_used: 50_000,
            context_window: Some(100_000),
            context_measured: false,
            context_limit_assumed: true,
            ..Metrics::default()
        };
        let assumed = draw(130, 1, |frame| {
            status_bar(frame, frame.area(), &app, &Theme::new(false))
        });
        // The box is the signal; only the figure behind it changes. An assumed window keeps its
        // meter but reports the measured count, because a share of an invented number says nothing.
        assert!(assumed.contains("ctx ["), "got {assumed}");
        assert!(assumed.contains("50.0k*"), "got {assumed}");
        assert!(
            !assumed.contains('%'),
            "an assumed window carries no percentage: {assumed}"
        );
        app.metrics.context_limit_assumed = false;
        let estimated = draw(130, 1, |frame| {
            status_bar(frame, frame.area(), &app, &Theme::new(false))
        });
        assert!(estimated.contains("ctx ["), "got {estimated}");
        assert!(estimated.contains("~50%"), "got {estimated}");
        app.metrics.context_measured = true;
        let measured = draw(130, 1, |frame| {
            status_bar(frame, frame.area(), &app, &Theme::new(false))
        });
        assert!(
            measured.contains("[") && measured.contains("50%"),
            "got {measured}"
        );
        assert!(
            !measured.contains("~50%"),
            "a measured figure carries no approximation mark: {measured}"
        );
    }

    #[test]
    fn add_agent_overlay_marks_the_selection() {
        let mut app = app_with_default_bots();
        app.overlay = Some(Overlay::AddBot { selected: 1 });
        let rendered = draw(80, 24, |frame| {
            overlay(frame, frame.area(), &mut app, &Theme::new(false))
        });
        assert!(rendered.contains("Open a bot"), "got {rendered}");
        for name in ["Rudra", "Karma", "Verifier"] {
            assert!(rendered.contains(name), "{name} missing: {rendered}");
        }
    }

    #[test]
    fn rename_overlay_prefills_the_current_title() {
        let mut app = app_with_default_bots();
        app.overlay = Some(Overlay::RenameSession {
            session: vikram_contracts::SessionId::generate(),
            editor: crate::editor::Editor::from_text("Renamed"),
        });
        let rendered = draw(80, 24, |frame| {
            overlay(frame, frame.area(), &mut app, &Theme::new(false))
        });
        assert!(rendered.contains("now: First"), "got {rendered}");
        assert!(rendered.contains("Renamed"), "got {rendered}");
        // The footer verb is a filled band now, so the label is padded instead of bracketed. Assert
        // the words, not the old bracket dressing.
        assert!(rendered.contains("enter save"), "got {rendered}");
    }

    #[test]
    fn ascii_mode_never_draws_wide_glyphs() {
        let mut app = app_with_default_bots();
        let theme = Theme::new(true);
        let rendered = draw(40, 8, |frame| {
            bots_panel(frame, frame.area(), &mut app, &theme)
        });
        for glyph in ['●', '○', '…', '▸', '█', '░'] {
            assert!(
                !rendered.contains(glyph),
                "ascii mode drew {glyph}: {rendered}"
            );
        }
    }

    #[test]
    fn human_readable_numbers() {
        assert_eq!(human(0), "0");
        assert_eq!(human(999), "999");
        assert_eq!(human(1_500), "1.5k");
        assert_eq!(human(2_400_000), "2.4M");
    }

    #[test]
    fn clip_never_exceeds_the_budget() {
        for width in 0..10 {
            let clipped = clip("abcdefghijklmnop", width, false);
            assert!(clipped.width() <= width, "{clipped:?} exceeds {width}");
        }
        assert_eq!(clip("short", 8, false), "short");
    }

    #[test]
    fn ratio_bar_fills_proportionally() {
        let theme = Theme::new(true);
        assert_eq!(ratio_bar(0.0, 4, &theme), "----");
        assert_eq!(ratio_bar(0.5, 4, &theme), "##--");
        assert_eq!(ratio_bar(1.0, 4, &theme), "####");
        assert_eq!(ratio_bar(2.0, 4, &theme), "####");
    }
}

/// The skills under the workspace this session is working in.
///
/// The panel used to re-scan the process directory on every frame, so it listed whichever project
/// happened to be the shell's cwd rather than the one being worked on, and it counted the scan
/// afresh while the runtime was already counting skills itself. Both are answered from the session
/// now, and the root is printed so the list can be trusted without guessing where it came from.
fn skills_lines(app: &App, theme: &Theme) -> (String, Vec<Line<'static>>) {
    let mut lines: Vec<Line> = Vec::new();
    let root = if app.workspace_root.as_os_str().is_empty() {
        std::env::current_dir().unwrap_or_default()
    } else {
        app.workspace_root.clone()
    };
    let registry = vikram_runtime::SkillRegistry::for_workspace(&root);
    let skills = registry.list();
    let found = skills.len();
    if skills.is_empty() {
        lines.push(Line::styled("  no skills found", theme.secondary()));
    } else {
        for skill in &skills {
            lines.push(Line::from(vec![
                Span::styled(format!("  {} ", theme.bullet()), theme.muted()),
                Span::styled(clip(&skill.name, 24, theme.ascii), theme.secondary()),
                Span::styled(
                    format!("  {}", clip(&skill.description, 48, theme.ascii)),
                    theme.muted(),
                ),
            ]));
        }
    }
    lines.push(Line::from(""));
    lines.push(Line::styled(
        format!("  {}", clip(&root.display().to_string(), 64, theme.ascii)),
        theme.muted(),
    ));
    lines.push(Line::styled(
        "  F8 to close · bodies load on demand",
        theme.muted(),
    ));
    let discovered = app.metrics.skills_discovered.max(found);
    let loaded = app.metrics.skills_loaded.min(discovered);
    let title = if loaded == 0 {
        format!("Skills {discovered}")
    } else {
        format!("Skills {discovered} · {loaded} loaded")
    };
    (title, lines)
}

#[cfg(test)]
mod picker_panel_tests {
    use super::*;
    use crate::widgets::{Picker, PickerItem, PickerKind};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use vikram_contracts::Message;
    use vikram_runtime::types::{SessionSnapshot, TurnState};

    fn draw(width: u16, height: u16, render: impl FnOnce(&mut Frame)) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("terminal");
        terminal.draw(render).expect("draw");
        terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect()
    }

    fn app() -> App {
        let mut app = App::new(false);
        app.sessions
            .push(crate::app::SessionView::from_snapshot(SessionSnapshot {
                id: vikram_contracts::SessionId::generate(),
                title: "First".to_owned(),
                cwd: "/work".into(),
                model: Some("nvidia/nemotron-3.5-ultra-550b-a55b".to_owned()),
                messages: vec![Message::user("hi")],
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

    #[test]
    fn a_long_model_name_is_not_clipped_by_the_dialog_width() {
        let mut app = app();
        app.open_picker(Picker::new(
            PickerKind::Model,
            "Model",
            vec![
                PickerItem::new(
                    "nvidia/nemotron-3.5-ultra-550b-a55b",
                    "",
                    "nvidia/nemotron-3.5-ultra-550b-a55b",
                )
                .as_current(),
                PickerItem::new("qwen3-coder", "128k context", "qwen3-coder"),
            ],
        ));
        let rendered = draw(120, 30, |frame| {
            overlay(frame, frame.area(), &mut app, &Theme::new(false))
        });
        assert!(
            rendered.contains("nemotron-3.5-ultra-550b-a55b"),
            "the row the runtime acts on has to be readable: {rendered}"
        );
        assert!(rendered.contains("(current)"), "got {rendered}");
        assert!(rendered.contains("choose enter"), "got {rendered}");
        assert!(
            rendered.contains("type a name ctrl+t"),
            "the model panel has to advertise its own verb: {rendered}"
        );
    }

    #[test]
    fn an_info_panel_draws_what_the_host_read_from_the_runtime() {
        let mut app = app();
        app.open_info(
            "Context",
            vec![
                "used: 1024 tokens".to_owned(),
                "window: not known for this model".to_owned(),
            ],
        );
        let rendered = draw(90, 20, |frame| {
            overlay(frame, frame.area(), &mut app, &Theme::new(false))
        });
        assert!(rendered.contains("Context"), "got {rendered}");
        assert!(rendered.contains("1024"), "got {rendered}");
        assert!(rendered.contains("not known"), "got {rendered}");
    }

    #[test]
    fn a_confirm_panel_says_what_would_change_and_how_to_keep_it() {
        let mut app = app();
        app.open_confirm(
            "Forget a rule",
            vec!["allow fs write resource=src/**".to_owned()],
            crate::app::UiCommand::Unallow { index: 0 },
        );
        let rendered = draw(90, 20, |frame| {
            overlay(frame, frame.area(), &mut app, &Theme::new(false))
        });
        assert!(rendered.contains("fs write"), "got {rendered}");
        assert!(rendered.contains("enter confirm"), "got {rendered}");
        assert!(rendered.contains("esc keep as is"), "got {rendered}");
    }
}
