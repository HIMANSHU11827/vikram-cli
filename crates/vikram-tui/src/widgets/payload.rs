//! What a tool row shows once it is opened: the receipt for one call.
//!
//! A row is one line while it is shut and a labelled block while it is open, built only from the
//! payload the runtime reported for that call. Nothing here invents content: when the runtime sent
//! nothing, the row says so in those words.

use ratatui::style::Style;
use ratatui::text::{Line, Span};
use serde_json::Value;
use unicode_width::UnicodeWidthStr;

use crate::app::{Payload, SessionView, ThoughtKey};
use crate::theme::Theme;
use crate::widgets::indent;

/// A click target: the row it sits on, the last column of its label, the fold it toggles, and
/// whether that fold lives in the tool key space.
pub type Mark = (usize, u16, ThoughtKey, bool);

/// Nested sections fold in their own key space, so opening one never opens the row it lives in.
pub const ACTIVITY_SECTION: usize = usize::MAX - 2;

/// Section folds pack `position * SECTION_SLOTS + index`; the activity drain slides them by the
/// same stride, so a row may not mint more sections than fit in one stride.
const SECTION_SLOTS: usize = 8;

/// Missing text, in the words the transcript uses for it wherever a body is gone.
pub const MISSING: &str = "Deleted content unavailable";

/// How many lines of a long body survive before the row counts the rest instead of printing it.
const BODY_CAP: usize = 20;

/// How many search results a single row will list.
const RESULT_CAP: usize = 8;

/// One row on screen, with everything the body needs to draw itself.
pub struct Row<'a> {
    pub payload: &'a Payload,
    pub key: ThoughtKey,
    /// The fold that opens the rest of this row's body. The caller owns it, so it can be keyed by
    /// the call the payload belongs to rather than by where the row happens to be drawn.
    pub fold: ThoughtKey,
    /// Where this row sits in the activity list; nested folds derive their keys from it.
    pub position: usize,
    pub open: bool,
    /// `None` while the call is still out.
    pub ok: Option<bool>,
    pub waiting: bool,
    pub width: usize,
    pub session: &'a SessionView,
    pub theme: &'a Theme,
}

/// What kind of work the call was, which decides both its label and its body.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Wrote,
    Edited,
    Read,
    Deleted,
    Moved,
    Copied,
    Appended,
    Found,
    Ran,
    Terminal,
    Search,
    Delegated,
    Skill,
    Mcp,
    Plugin,
    Other,
}

pub fn kind_of(name: &str) -> Kind {
    match name {
        "fs.write" => Kind::Wrote,
        "fs.edit" => Kind::Edited,
        "fs.read" | "fs.list" => Kind::Read,
        "fs.delete" => Kind::Deleted,
        "fs.move" => Kind::Moved,
        "fs.copy" => Kind::Copied,
        "fs.append" => Kind::Appended,
        "fs.glob" => Kind::Found,
        "shell.run" | "test.run" | "build.run" | "git" => Kind::Ran,
        "terminal" => Kind::Terminal,
        "web.search" | "web_search" | "search.text" => Kind::Search,
        "team.delegate" | "hive.delegate" => Kind::Delegated,
        name if name.starts_with("skill") => Kind::Skill,
        name if name.starts_with("plugin") => Kind::Plugin,
        name if name.starts_with("mcp") => Kind::Mcp,
        _ => Kind::Other,
    }
}

/// How long a call took, when the runtime timed it. A call that reported no duration says nothing
/// rather than claiming `0.0s`, which would read as instant.
pub fn duration_text(ms: u64) -> Option<String> {
    (ms > 0).then(|| format!("{:.1}s", ms as f64 / 1000.0))
}

/// What a finished call amounts to, in the words that fit on its own row.
///
/// A row that failed has to say so where the operator is already reading. A failure that hides
/// behind a click is a failure found a turn too late, after the answer above it has been believed.
pub fn outcome_receipt(kind: Kind, content: &str, ok: bool, theme: &Theme) -> Option<String> {
    match kind {
        Kind::Search => return Some(results_word(parse_search(content).len())),
        Kind::Ran | Kind::Terminal => {
            if let Some(exit) = parse_shell(content).exit {
                return Some(format!("exit {exit}"));
            }
        }
        _ => {}
    }
    if !ok {
        return Some(match first_line(content, theme) {
            Some(reason) => format!("failed: {reason}"),
            None => "failed".to_owned(),
        });
    }
    content.trim().is_empty().then(|| "no output".to_owned())
}

/// The separator between two facts on one row: a middle dot, or the dash an ASCII terminal has.
fn middot(theme: &Theme) -> &'static str {
    if theme.ascii { " - " } else { " · " }
}

/// The break inside a label — `files — read` — where the terminal can draw an em dash.
fn emdash(theme: &Theme) -> &'static str {
    if theme.ascii { " - " } else { " — " }
}

fn results_word(count: usize) -> String {
    match count {
        0 => "0 results".to_owned(),
        1 => "1 result".to_owned(),
        count => format!("{count} results"),
    }
}

/// How many paths a listing matched, in the words that fit under it.
fn matches_word(count: usize) -> String {
    match count {
        0 => "0 matches".to_owned(),
        1 => "1 match".to_owned(),
        count => format!("{count} matches"),
    }
}

/// A byte count the way a write reports it: one byte is still a byte.
fn bytes_word(count: usize) -> String {
    match count {
        1 => "1 byte".to_owned(),
        count => format!("{count} bytes"),
    }
}

/// The first line of a failure, without the runtime's own prefix and clipped to what a row holds.
/// A failure is usually one sentence; the rest is detail the opened row already has.
fn first_line(content: &str, theme: &Theme) -> Option<String> {
    let line = content
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())?;
    let line = line
        .strip_prefix("error: ")
        .or_else(|| line.strip_prefix("failed: "))
        .unwrap_or(line);
    Some(clip(line, 40, theme))
}

/// Draw one row, shut or open.
pub fn push_row(lines: &mut Vec<Line<'static>>, marks: &mut Vec<Mark>, row: Row<'_>) {
    let theme = row.theme;
    let args = arguments(row.payload);
    let kind = kind_of(&row.payload.name);
    let (label, detail) = label_for(kind, row.payload, &args, row.ok, theme);
    let glyph = glyph_for(row.ok, row.waiting, theme);
    let arrow = pointing(theme, row.open);

    let head = format!("{glyph} {label}");
    // The row hangs one step under the turn that ran it, and its body steps in once from there:
    // the same two columns every other row renderer takes from `indent`.
    draw_head(
        lines,
        marks,
        &row,
        &head,
        detail.as_deref(),
        arrow,
        glyph,
        indent::row(indent::TURN),
    );

    if !row.open {
        return;
    }
    let mut ctx = Ctx {
        lines,
        marks,
        theme,
        session: row.session,
        position: row.position,
        width: row.width,
        body: indent::spaces(indent::nested(indent::TURN)),
        fold: row.fold,
    };
    match kind {
        Kind::Wrote => ctx.file(&args, true, row.payload),
        Kind::Read => ctx.numbered(&row.payload.content),
        Kind::Edited => ctx.diff(&args, row.payload),
        Kind::Deleted => ctx.deleted(&row.payload.content),
        Kind::Moved | Kind::Copied => ctx.transfer(&args, row.payload),
        Kind::Appended => ctx.append(&args, row.payload),
        Kind::Found => ctx.glob(&args, row.payload),
        Kind::Ran | Kind::Terminal => ctx.shell(&args, &row),
        Kind::Search => ctx.search(&row.payload.content),
        Kind::Delegated => ctx.delegated(&args, &row.payload.content),
        Kind::Skill => ctx.skill(&args, &row.payload.content),
        Kind::Mcp => ctx.mcp(&args, &row.payload.content),
        Kind::Plugin => ctx.plugin(&args, &row.payload.content),
        Kind::Other => {
            ctx.field("Tool", &row.payload.name);
            if !row.payload.resource.is_empty() {
                ctx.field("Target", &row.payload.resource);
            }
            ctx.tail(&row.payload.content, ctx.theme.body());
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_head(
    lines: &mut Vec<Line<'static>>,
    marks: &mut Vec<Mark>,
    row: &Row<'_>,
    head: &str,
    detail: Option<&str>,
    arrow: &'static str,
    glyph: &'static str,
    lead: usize,
) {
    let theme = row.theme;
    let style = match row.ok {
        Some(true) => Style::default().fg(theme.tool),
        Some(false) => Style::default().fg(theme.error),
        None if row.waiting => Style::default().fg(theme.accent),
        None => theme.secondary(),
    };
    // The receipt rides on the row, not in the body: how long the call took and what came back.
    // Opening a row is for detail; whether it worked is not detail.
    let receipt = row.ok.and_then(|ok| {
        let mut parts: Vec<String> = Vec::new();
        if let Some(duration) = duration_text(row.payload.duration_ms) {
            parts.push(duration);
        }
        if let Some(outcome) =
            outcome_receipt(kind_of(&row.payload.name), &row.payload.content, ok, theme)
        {
            parts.push(outcome);
        }
        (!parts.is_empty()).then(|| (parts.join(middot(theme)), ok))
    });
    let mut spans = vec![
        Span::raw(indent::spaces(lead)),
        Span::styled(format!("{glyph} "), style),
        Span::styled(
            head.trim_start_matches(glyph).trim_start().to_string(),
            Style::default().fg(theme.text),
        ),
    ];
    let labelled = lead + UnicodeWidthStr::width(head);
    let mut used = labelled;
    // The arrow is the row's only affordance, so the detail gives way to it and never the other way
    // round: a head that spills past the edge loses the one mark that says the row opens.
    let reserved = UnicodeWidthStr::width(arrow)
        + receipt
            .as_ref()
            .map(|(text, _)| UnicodeWidthStr::width(text.as_str()) + 2)
            .unwrap_or(0);
    let room = row.width.saturating_sub(labelled + reserved + 2 * 3);
    if let Some(detail) = detail
        && !detail.is_empty()
        && room >= 6
    {
        let detail = truncate(&redact(detail), room, theme);
        let detail_width = UnicodeWidthStr::width(detail.as_str());
        spans.push(Span::raw("  "));
        spans.push(Span::styled(detail, theme.muted()));
        used += 2 + detail_width;
    }
    if let Some((text, ok)) = receipt {
        // A failure reason is long by nature. It is clipped to the cells left before the arrow,
        // not appended whole: an unclipped receipt used to push the fold mark off the row.
        let room = row
            .width
            .saturating_sub(used + 4 + UnicodeWidthStr::width(arrow));
        let text = clip_exact(&text, room, theme);
        if !text.is_empty() {
            spans.push(Span::raw("  "));
            spans.push(Span::styled(
                text,
                if ok {
                    Style::default().fg(theme.faint)
                } else {
                    Style::default().fg(theme.error)
                },
            ));
        }
    }
    // The arrow sits right after the label instead of being pushed to the right edge: a right-aligned
    // arrow has to be measured against the drawable width, and one column of error clips it.
    spans.push(Span::raw("  "));
    spans.push(Span::styled(arrow, theme.muted()));

    let mark_width = spans
        .iter()
        .map(|span| UnicodeWidthStr::width(span.content.as_ref()))
        .sum::<usize>()
        .min(row.width) as u16;
    // The clickable mark covers the whole row because the row ends by inviting a click. Marking
    // only the label left every character to the right of it dead, including the words `· click`.
    marks.push((lines.len(), mark_width, row.key, true));
    lines.push(Line::from(spans));
}

fn glyph_for(ok: Option<bool>, waiting: bool, theme: &Theme) -> &'static str {
    match (ok, waiting) {
        (Some(true), _) => theme.check(),
        (Some(false), _) => theme.cross(),
        (None, true) => {
            if theme.ascii {
                "!"
            } else {
                "⏸"
            }
        }
        (None, false) => {
            if theme.ascii {
                "->"
            } else {
                "→"
            }
        }
    }
}

fn pointing(theme: &Theme, open: bool) -> &'static str {
    match (theme.ascii, open) {
        (true, true) => "v",
        (true, false) => ">",
        (false, true) => "▼",
        (false, false) => "▶",
    }
}

fn label_for(
    kind: Kind,
    payload: &Payload,
    args: &Value,
    ok: Option<bool>,
    theme: &Theme,
) -> (String, Option<String>) {
    let path = || path_of(args, payload);
    let pair = |name: &str, detail: String| (name.to_string(), Some(detail));
    match kind {
        Kind::Wrote => pair("Wrote", path()),
        Kind::Read => pair("Read", path()),
        Kind::Deleted => pair("Deleted", path()),
        Kind::Edited => {
            let counts = edit_counts(args)
                .map(|(added, removed)| format!("  (+{added} -{removed})"))
                .unwrap_or_default();
            pair("Edited", format!("{}{counts}", path()))
        }
        Kind::Moved | Kind::Copied => {
            let (from, to) = transfer_ends(args, payload);
            let name = if kind == Kind::Moved {
                "Moved"
            } else {
                "Copied"
            };
            pair(name, transfer_detail(&from, &to, theme))
        }
        Kind::Appended => {
            let file = path();
            // Bytes are only claimed for a call that succeeded: a refusal appends nothing, and a
            // count would read as the one thing it did.
            let added = match ok {
                Some(true) => appended_bytes(&payload.content)
                    .or_else(|| string(args, &["content", "text"]).map(|text| text.len())),
                _ => None,
            };
            let detail = match added {
                Some(bytes) => format!("{file}  (+{})", bytes_word(bytes)),
                None => file,
            };
            pair("Appended", detail)
        }
        Kind::Found => {
            let pattern = truncate(&pattern_of(args, payload), 36, theme);
            let matched = match ok {
                Some(true) => Some(glob_count(&payload.content)),
                _ => None,
            };
            let detail = match matched {
                Some(count) => format!("{pattern}  ({})", matches_word(count)),
                None => pattern,
            };
            pair("Found", detail)
        }
        Kind::Ran => pair(
            "Ran",
            string(args, &["command", "cmd"]).unwrap_or_else(|| payload.resource.clone()),
        ),
        Kind::Terminal => pair("Terminal", terminal_detail(args, payload, theme)),
        Kind::Search => {
            let query = string(args, &["query", "q"]).unwrap_or_else(|| payload.resource.clone());
            pair("Web Search", format!("\"{}\"", truncate(&query, 60, theme)))
        }
        Kind::Delegated => {
            let task =
                string(args, &["task", "prompt", "goal"]).unwrap_or_else(|| "delegate".into());
            let agent = string(args, &["agent", "to", "assignee"]);
            let detail = match agent {
                Some(agent) => format!("{} to {}", truncate(&task, 44, theme), agent),
                None => truncate(&task, 52, theme),
            };
            pair("Delegated", detail)
        }
        Kind::Skill => pair(
            "Skill",
            string(args, &["name", "skill", "id"]).unwrap_or_else(|| "skill".into()),
        ),
        Kind::Mcp => {
            let server = string(args, &["server", "mcp"]).unwrap_or_else(|| "mcp".into());
            let action = string(args, &["action", "tool", "method"]).unwrap_or_default();
            let detail = if action.is_empty() {
                server
            } else {
                format!("{server}{}{action}", emdash(theme))
            };
            pair("MCP", detail)
        }
        Kind::Plugin => {
            let plugin = string(args, &["plugin", "name"]).unwrap_or_else(|| "plugin".into());
            let action = string(args, &["action", "command"]).unwrap_or_default();
            let detail = if action.is_empty() {
                plugin
            } else {
                format!("{plugin}{}{action}", emdash(theme))
            };
            pair("Plugin", detail)
        }
        Kind::Other => {
            let _ = theme;
            (humanize(&payload.name), None)
        }
    }
}

fn terminal_detail(args: &Value, payload: &Payload, theme: &Theme) -> String {
    let command = string(args, &["command"]);
    if payload.cwd.is_empty() {
        command.unwrap_or_else(|| payload.resource.clone())
    } else if let Some(command) = command {
        format!("{command}{}{}", middot(theme), payload.cwd)
    } else {
        payload.cwd.clone()
    }
}

/// How a body is drawn, one row's worth of state at a time.
struct Ctx<'a> {
    lines: &'a mut Vec<Line<'static>>,
    marks: &'a mut Vec<Mark>,
    theme: &'a Theme,
    session: &'a SessionView,
    position: usize,
    width: usize,
    /// What every line inside the row is indented by, so the row's own line stays the only header.
    body: String,
    /// The row's one "show the rest" fold, shared by every body in it.
    fold: ThoughtKey,
}

impl Ctx<'_> {
    fn line(&mut self, text: impl Into<String>, style: Style) {
        let text = text.into();
        self.lines.push(Line::from(Span::styled(
            format!("{}{text}", self.body),
            style,
        )));
    }

    /// Whether the operator asked for this row's body in full.
    fn payload_open(&self) -> bool {
        self.session.tool_expanded(self.fold)
    }

    /// How many of a body's lines survive while the door is shut.
    fn held(&self, total: usize, cap: usize) -> usize {
        if self.payload_open() {
            total
        } else {
            cap.min(total)
        }
    }

    /// The door under a body that did not fit: where the dead `(N more lines)` note used to sit.
    ///
    /// The note answered "how much is hidden" and could do nothing about it; the door answers the
    /// same question and opens. Its mark covers the whole row, because that is the row the operator
    /// will aim at, and its key is the one the caller gave the row rather than its place on screen.
    fn door(&mut self, total: usize, shown: usize, noun: &str) {
        let open = self.payload_open();
        let arrow = pointing(self.theme, open);
        let label = if open {
            format!("{arrow} ({total} {noun})")
        } else {
            format!("{arrow} ({} more {noun})", total.saturating_sub(shown))
        };
        let width = (self.body.len() + UnicodeWidthStr::width(label.as_str())) as u16;
        self.marks.push((self.lines.len(), width, self.fold, true));
        self.lines.push(Line::from(Span::styled(
            format!("{}{label}", self.body),
            self.theme.muted(),
        )));
    }

    /// A labelled field: the name in the muted style, the value in the body style.
    fn field(&mut self, name: &str, value: &str) {
        if value.trim().is_empty() {
            return;
        }
        let value = clip(
            &redact(value),
            self.width.saturating_sub(self.body.len() + name.len() + 2),
            self.theme,
        );
        let theme = self.theme;
        self.lines.push(Line::from(vec![
            Span::styled(format!("{}{name}  ", self.body), theme.muted()),
            Span::styled(value, theme.body()),
        ]));
    }

    /// The tail of a body: printed whole when it is short, counted when it is not.
    fn tail(&mut self, text: &str, style: Style) {
        let text = redact(text);
        let lines: Vec<&str> = text.lines().collect();
        let shown = self.held(lines.len(), BODY_CAP);
        for line in lines.iter().take(shown) {
            self.line(
                clip(line, self.width.saturating_sub(self.body.len()), self.theme),
                style,
            );
        }
        if lines.len() > BODY_CAP {
            self.door(lines.len(), shown, "lines");
        }
    }

    /// File content with a line-number gutter, so a body reads as the file it came from.
    fn numbered(&mut self, text: &str) {
        let text = redact(text);
        if text.trim().is_empty() {
            self.line(MISSING.to_string(), self.theme.muted());
            return;
        }
        let all: Vec<&str> = text.lines().collect();
        let numbers = all.len().to_string().len();
        let style = self.theme.body();
        let shown = self.held(all.len(), BODY_CAP);
        for (offset, line) in all.iter().take(shown).enumerate() {
            self.line(
                format!(
                    "{:>numbers$}  {}",
                    offset + 1,
                    clip(
                        line,
                        self.width.saturating_sub(numbers + self.body.len() + 2),
                        self.theme
                    ),
                    numbers = numbers
                ),
                style,
            );
        }
        if all.len() > BODY_CAP {
            self.door(all.len(), shown, "lines");
        }
    }

    fn file(&mut self, args: &Value, numbered: bool, payload: &Payload) {
        self.field("File", &path_of(args, payload));
        match string(args, &["content", "text"]) {
            Some(content) if numbered => self.numbered(&content),
            _ => self.tail(&payload.content, self.theme.body()),
        }
    }

    fn diff(&mut self, args: &Value, payload: &Payload) {
        self.field("File", &path_of(args, payload));
        let old = string(args, &["old_string", "old", "before"]);
        let new = string(args, &["new_string", "new", "after"]);
        match (old, new) {
            (Some(old), Some(new)) => {
                let removed: Vec<&str> = old.lines().collect();
                let added: Vec<&str> = new.lines().collect();
                let total = removed.len() + added.len();
                let shown = self.held(total, BODY_CAP);
                let mut emitted = 0;
                for line in removed.iter().take(shown) {
                    self.line(
                        clip(
                            &format!("- {line}"),
                            self.width.saturating_sub(self.body.len()),
                            self.theme,
                        ),
                        Style::default().fg(self.theme.error),
                    );
                    emitted += 1;
                }
                for line in added.iter().take(shown.saturating_sub(emitted)) {
                    self.line(
                        clip(
                            &format!("+ {line}"),
                            self.width.saturating_sub(self.body.len()),
                            self.theme,
                        ),
                        Style::default().fg(self.theme.tool),
                    );
                    emitted += 1;
                }
                if emitted == 0 {
                    self.line(MISSING.to_string(), self.theme.muted());
                } else if total > BODY_CAP {
                    // A diff is the payload people open a row for, so the cut is a door and not a
                    // count: the hunk they came to read is often the one past the cap.
                    self.door(total, shown, "lines");
                }
            }
            // A write reports what it wrote; an edit whose arguments are gone still has a summary.
            _ => self.tail(&payload.content, self.theme.body()),
        }
    }

    fn deleted(&mut self, content: &str) {
        let marker = "--- deleted content ---";
        let body = content
            .split_once(marker)
            .map(|(_, body)| body)
            .unwrap_or("");
        if body.trim().is_empty() {
            self.line(MISSING.to_string(), self.theme.muted());
            return;
        }
        self.numbered(body);
    }

    /// A move and a copy are the same receipt read in two directions of trust: both name the two
    /// ends, and only the verb says which one now exists.
    fn transfer(&mut self, args: &Value, payload: &Payload) {
        let (from, to) = transfer_ends(args, payload);
        self.field("From", &from);
        self.field("To", &to);
        self.tail(&payload.content, self.theme.body());
    }

    fn append(&mut self, args: &Value, payload: &Payload) {
        self.field("File", &path_of(args, payload));
        if let Some(bytes) = appended_bytes(&payload.content) {
            self.field("Added", &bytes_word(bytes));
        }
        self.tail(&payload.content, self.theme.body());
    }

    fn glob(&mut self, args: &Value, payload: &Payload) {
        let content = payload.content.as_str();
        self.field("Pattern", &pattern_of(args, payload));
        if let Some(directory) = string(args, &["path"]) {
            self.field("Directory", &directory);
        }
        let paths = glob_paths(content);
        self.line(matches_word(glob_count(content)), self.theme.muted());
        if paths.is_empty() {
            // Nothing matched: the runtime's own sentence is the whole body.
            self.tail(content, self.theme.muted());
            return;
        }
        let width = self.width.saturating_sub(self.body.len());
        let shown = self.held(paths.len(), RESULT_CAP);
        for path in paths.iter().take(shown) {
            self.line(
                clip(path, width, self.theme),
                Style::default().fg(self.theme.text),
            );
        }
        if paths.len() > shown {
            self.door(paths.len(), shown, "matches");
        }
        // The listing's own footer is where the runtime says what it left out, so it is printed in
        // its own words rather than folded into the count above it.
        if let Some(footer) = content
            .lines()
            .map(str::trim)
            .find(|line| line.starts_with('…'))
        {
            self.line(clip(footer, width, self.theme), self.theme.muted());
        }
    }

    fn shell(&mut self, args: &Value, row: &Row<'_>) {
        let payload = row.payload;
        if let Some(command) = string(args, &["command", "cmd"]) {
            self.field("Command", &command);
        }
        self.field("Directory", &payload.cwd);
        let shell = parse_shell(&payload.content);
        if let Some(exit) = shell.exit {
            let verdict = if exit == 0 { "Success" } else { "Failed" };
            self.field(
                "Exit code",
                &format!("{exit}{}{verdict}", middot(self.theme)),
            );
        }
        if payload.duration_ms > 0 {
            self.field(
                "Duration",
                &format!("{:.1}s", payload.duration_ms as f64 / 1000.0),
            );
        }
        if !shell.stdout.trim().is_empty() {
            self.section(1, "Stdout", &shell.stdout);
        }
        if !shell.stderr.trim().is_empty() {
            // A failure is the reason the row was opened, so its stderr does not wait for a second
            // click: it prints where the eye already is. Successes still fold it away.
            if row.ok == Some(false) {
                self.line("Stderr", Style::default().fg(self.theme.error));
                self.tail(&shell.stderr, Style::default().fg(self.theme.error));
            } else {
                self.section(2, "Stderr", &shell.stderr);
            }
        }
        if shell.stdout.trim().is_empty() && shell.stderr.trim().is_empty() {
            self.line("(no output)", self.theme.muted());
        }
    }

    fn search(&mut self, content: &str) {
        let results = parse_search(content);
        if results.is_empty() {
            self.line("0 results", self.theme.muted());
            self.tail(content, self.theme.muted());
            return;
        }
        self.line(format!("{} results", results.len()), self.theme.muted());
        let shown = self.held(results.len(), RESULT_CAP);
        for (index, result) in results.iter().take(shown).enumerate() {
            self.line(
                format!(
                    "{}. {}",
                    index + 1,
                    clip(&result.title, self.width.saturating_sub(6), self.theme)
                ),
                Style::default().fg(self.theme.text),
            );
            if !result.url.is_empty() {
                self.line(
                    clip(
                        &result.url,
                        self.width.saturating_sub(self.body.len()),
                        self.theme,
                    ),
                    Style::default().fg(self.theme.accent),
                );
            }
            if !result.snippet.is_empty() {
                let body = format!("{}\n{}", result.title, result.snippet);
                if index < SECTION_SLOTS {
                    self.section(index, "Details", &body);
                } else {
                    self.tail(&body, self.theme.body());
                }
            }
        }
        if results.len() > RESULT_CAP {
            self.door(results.len(), shown, "results");
        }
    }

    fn delegated(&mut self, args: &Value, content: &str) {
        let task = string(args, &["task", "prompt", "goal"]).unwrap_or_default();
        let agent = string(args, &["agent", "to", "assignee"]).unwrap_or_default();
        self.field(
            "Agent",
            if agent.is_empty() {
                "unassigned"
            } else {
                &agent
            },
        );
        self.field("Task", &task);
        self.field("Assigned by", "VIKRAM");
        let status = if content.trim().is_empty() {
            "Working"
        } else {
            "Reported"
        };
        self.field("Status", status);
        if let Some(instructions) = string(args, &["instructions", "context", "shared_context"]) {
            self.section(1, "Instructions", &instructions);
        }
        if !content.trim().is_empty() {
            self.section(2, "Response", content);
        }
    }

    fn skill(&mut self, args: &Value, content: &str) {
        let name = string(args, &["name", "skill", "id"]).unwrap_or_default();
        self.field("Name", &name);
        if let Some(description) = content.lines().next() {
            self.field("Description", description);
        }
        self.field("State", "loaded");
        self.tail(content, self.theme.body());
    }

    fn mcp(&mut self, args: &Value, content: &str) {
        self.field(
            "Server",
            &string(args, &["server", "mcp"]).unwrap_or_else(|| "mcp".into()),
        );
        self.field(
            "Action",
            &string(args, &["action", "tool", "method"]).unwrap_or_default(),
        );
        self.field(
            "Target",
            &string(args, &["target", "path", "resource"]).unwrap_or_default(),
        );
        if let Some(status) = content.lines().next() {
            self.field("Status", status);
        }
        self.tail(content, self.theme.body());
    }

    fn plugin(&mut self, args: &Value, content: &str) {
        self.field(
            "Plugin",
            &string(args, &["plugin", "name"]).unwrap_or_else(|| "plugin".into()),
        );
        self.field(
            "Action",
            &string(args, &["action", "command"]).unwrap_or_default(),
        );
        self.field(
            "Repository",
            &string(args, &["repository", "repo", "target"]).unwrap_or_default(),
        );
        if let Some(result) = content.lines().find(|line| !line.trim().is_empty()) {
            self.field("Result", result);
        }
        self.tail(content, self.theme.body());
    }

    /// A nested fold: its own line, its own click, and its body only when it is open.
    fn section(&mut self, index: usize, title: &str, body: &str) {
        let key: ThoughtKey = (ACTIVITY_SECTION, self.position * SECTION_SLOTS + index);
        let open = self.session.tool_expanded(key);
        let arrow = pointing(self.theme, open);
        let head = format!("{title} {arrow}");
        self.marks.push((
            self.lines.len(),
            (self.body.len() + head.width()) as u16,
            key,
            true,
        ));
        self.lines.push(Line::from(vec![
            Span::styled(format!("{}{title} ", self.body), self.theme.muted()),
            Span::styled(arrow, self.theme.muted()),
        ]));
        if open {
            self.tail(body, self.theme.body());
        }
    }
}

/// One search result, recovered from the renderer's text.
struct Result {
    title: String,
    url: String,
    snippet: String,
}

fn parse_search(content: &str) -> Vec<Result> {
    let mut results: Vec<Result> = Vec::new();
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let numbered = trimmed
            .split_once(". ")
            .filter(|(head, _)| head.chars().all(|c| c.is_ascii_digit()))
            .map(|(_, rest)| rest.to_string());
        if let Some(title) = numbered {
            results.push(Result {
                title,
                url: String::new(),
                snippet: String::new(),
            });
            continue;
        }
        let Some(current) = results.last_mut() else {
            continue;
        };
        if let Some(url) = trimmed.strip_prefix("URL:") {
            current.url = url.trim().to_string();
        } else if current.snippet.is_empty() {
            current.snippet = trimmed.to_string();
        } else {
            current.snippet.push(' ');
            current.snippet.push_str(trimmed);
        }
    }
    results
}

struct Shell {
    stdout: String,
    stderr: String,
    exit: Option<i32>,
}

/// The shell tool folds its exit code and its stderr into the same body, so the row has to take
/// them apart again to label them.
fn parse_shell(content: &str) -> Shell {
    let mut body = content;
    let mut exit = None;
    if let Some((head, tail)) = content.rsplit_once("[exit ")
        && let Ok(code) = tail.trim().trim_end_matches(']').parse::<i32>()
    {
        exit = Some(code);
        body = head;
    }
    let (stdout, stderr) = match body.split_once("[stderr]\n") {
        Some((out, err)) => (out, err),
        None => (body, ""),
    };
    Shell {
        stdout: stdout.trim_end().to_string(),
        stderr: stderr.trim_end().to_string(),
        exit,
    }
}

/// How many lines an edit added and removed: the number on the row has to match the diff under it.
fn edit_counts(args: &Value) -> Option<(usize, usize)> {
    let old = string(args, &["old_string", "old", "before"])?;
    let new = string(args, &["new_string", "new", "after"])?;
    Some((new.lines().count(), old.lines().count()))
}

fn arguments(payload: &Payload) -> Value {
    serde_json::from_str(&payload.arguments).unwrap_or(Value::Null)
}

fn string(args: &Value, keys: &[&str]) -> Option<String> {
    let object = args.as_object()?;
    for key in keys {
        if let Some(value) = object.get(*key).and_then(Value::as_str)
            && !value.trim().is_empty()
        {
            return Some(value.to_string());
        }
    }
    None
}

fn path_of(args: &Value, payload: &Payload) -> String {
    string(args, &["path", "file", "filename", "target"])
        .or_else(|| {
            if payload.resource.is_empty() {
                None
            } else {
                Some(payload.resource.clone())
            }
        })
        .unwrap_or_else(|| "(unknown file)".into())
}

/// What a search asked for: the pattern the call named, the resource it was filed under, and only
/// then the words that say the row knows nothing.
fn pattern_of(args: &Value, payload: &Payload) -> String {
    string(args, &["pattern", "glob"])
        .or_else(|| {
            if payload.resource.is_empty() {
                None
            } else {
                Some(payload.resource.clone())
            }
        })
        .unwrap_or_else(|| "(unknown pattern)".into())
}

/// The two ends of a move or copy: the arguments when they survived, the result's own
/// `moved a -> b` line when they did not, and the resource the call was filed under as a last
/// resort. An old transcript keeps its row even after its arguments are gone.
fn transfer_ends(args: &Value, payload: &Payload) -> (String, String) {
    let line = payload.content.lines().next().unwrap_or_default().trim();
    let (reported_from, reported_to) = match line.split_once(" -> ") {
        Some((head, to)) => (
            head.split_once(char::is_whitespace)
                .map(|(_, rest)| rest.trim())
                .filter(|rest| !rest.is_empty()),
            Some(to.trim()).filter(|to| !to.is_empty()),
        ),
        None => (None, None),
    };
    let from = string(args, &["path", "from", "source"])
        .or_else(|| reported_from.map(str::to_owned))
        .or_else(|| (!payload.resource.is_empty()).then(|| payload.resource.clone()))
        .unwrap_or_else(|| "(unknown file)".into());
    let to = string(args, &["to", "dest", "destination"])
        .or_else(|| reported_to.map(str::to_owned))
        .unwrap_or_else(|| "(unknown destination)".into());
    (from, to)
}

/// How a move or copy reads on one line: the source, the direction, the destination. Each end is
/// cut on its own so a deep path cannot eat the whole row and hide where the file went.
fn transfer_detail(from: &str, to: &str, theme: &Theme) -> String {
    let arrow = if theme.ascii { " -> " } else { " → " };
    format!(
        "{}{arrow}{}",
        truncate(from, 36, theme),
        truncate(to, 36, theme)
    )
}

/// How many bytes an append added, as the result states it: `appended 4 bytes to f (now 8 bytes)`.
fn appended_bytes(content: &str) -> Option<usize> {
    let line = content.lines().next()?.trim();
    let rest = line.strip_prefix("appended ")?;
    let (count, _) = rest.split_once(' ')?;
    count.parse().ok()
}

/// The paths a glob listing printed: one per line, with the runtime's footer and its "nothing
/// matched" sentence left out, since neither is a path.
fn glob_paths(content: &str) -> Vec<&str> {
    content
        .lines()
        .map(str::trim)
        .filter(|line| {
            !line.is_empty() && !line.starts_with('…') && !line.starts_with("no paths match")
        })
        .collect()
}

/// How many paths matched, as the listing states it: its footer when it counted more than it
/// printed, the printed paths themselves otherwise.
fn glob_count(content: &str) -> usize {
    let listed = glob_paths(content).len();
    content
        .lines()
        .map(str::trim)
        .find_map(|line| {
            let rest = line.strip_prefix("… ")?;
            let (shown, tail) = rest.split_once(" of ")?;
            let (total, _) = tail.split_once(' ')?;
            let shown = shown.parse::<usize>().ok()?;
            // The footer is about this listing only when what it says it printed is what is here.
            (shown <= listed).then(|| total.parse().ok())?
        })
        .unwrap_or(listed)
}

fn humanize(name: &str) -> String {
    let spaced = name.replace(['.', '_'], " ");
    let mut chars = spaced.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
        None => String::new(),
    }
}

/// Cut a line to the width the row can draw without wrapping into the next screen line.
fn clip(text: &str, width: usize, theme: &Theme) -> String {
    let width = width.max(4);
    if UnicodeWidthStr::width(text) <= width {
        return text.to_string();
    }
    let mark = if theme.ascii { "..." } else { "…" };
    let mark_width = UnicodeWidthStr::width(mark);
    let mut out = String::new();
    let mut used = 0;
    for ch in text.chars() {
        let w = UnicodeWidthStr::width(ch.to_string().as_str());
        if used + w + mark_width > width {
            break;
        }
        out.push(ch);
        used += w;
    }
    out.push_str(mark);
    out
}

fn truncate(text: &str, width: usize, theme: &Theme) -> String {
    clip(text, width.max(4), theme)
}

/// Clip to exactly `width` cells, with no minimum: used where the cells left are the budget, so a
/// four-cell floor would itself overflow the row.
fn clip_exact(text: &str, width: usize, theme: &Theme) -> String {
    if width == 0 {
        return String::new();
    }
    if UnicodeWidthStr::width(text) <= width {
        return text.to_string();
    }
    let mark = if theme.ascii { "..." } else { "…" };
    let mark_width = UnicodeWidthStr::width(mark);
    if width <= mark_width {
        let mut out = String::new();
        let mut used = 0;
        for ch in text.chars() {
            let w = UnicodeWidthStr::width(ch.to_string().as_str());
            if used + w > width {
                break;
            }
            out.push(ch);
            used += w;
        }
        return out;
    }
    let mut out = String::new();
    let mut used = 0;
    for ch in text.chars() {
        let w = UnicodeWidthStr::width(ch.to_string().as_str());
        if used + w + mark_width > width {
            break;
        }
        out.push(ch);
        used += w;
    }
    out.push_str(mark);
    out
}

/// Replace anything that looks like a credential before it can reach the screen. The renderer
/// redacts, not the runtime: the runtime keeps what it needs, and the screen keeps nothing.
pub fn redact(text: &str) -> String {
    // Split into alternating word and whitespace runs, so a header can be judged together with the
    // word that carries its secret. `Authorization: Bearer abc` names the secret in one word and
    // puts it in the next, and redacting only the name would leave the value in the open.
    let mut words: Vec<&str> = Vec::new();
    let mut gaps: Vec<&str> = Vec::new();
    let mut rest = text;
    while !rest.is_empty() {
        let split = rest.find(char::is_whitespace).unwrap_or(rest.len());
        words.push(&rest[..split]);
        rest = &rest[split..];
        let split = rest
            .find(|c: char| !c.is_whitespace())
            .unwrap_or(rest.len());
        gaps.push(&rest[..split]);
        rest = &rest[split..];
    }

    let mut out = String::with_capacity(text.len());
    // How many of the words that follow are the value of a name already written out.
    let mut swallow = 0usize;
    for (index, word) in words.iter().enumerate() {
        if swallow > 0 {
            // The marker lands where the value ends, so `Authorization: Bearer abc` becomes
            // `Authorization: [redacted]` rather than leaving a space where the value was.
            let last = swallow == 1 || index + 1 == words.len();
            if last {
                out.push_str("[redacted]");
                if let Some(gap) = gaps.get(index) {
                    out.push_str(gap);
                }
            }
            swallow -= 1;
            continue;
        }
        let rendered = redact_token(word);
        if rendered == *word && names_only(word) {
            swallow = 2;
        }
        out.push_str(&rendered);
        if let Some(gap) = gaps.get(index) {
            out.push_str(gap);
        }
    }
    out
}

/// A word that names a secret without carrying it: `Authorization:`, `--token`, `key=`.
fn names_only(word: &str) -> bool {
    let trimmed = word.trim_end_matches([':', '=']);
    trimmed.len() < word.len() && sensitive(trimmed)
}

fn redact_token(token: &str) -> String {
    if token.is_empty() {
        return String::new();
    }
    // `key=value` and `key: value` both carry secrets under a name that says so.
    for separator in ['=', ':'] {
        if let Some((key, value)) = token.split_once(separator) {
            if sensitive(key) && !value.is_empty() {
                return format!("{key}{separator}[redacted]");
            }
            if is_secret(value) {
                return format!("{key}{separator}[redacted]");
            }
        }
    }
    if is_secret(token) {
        return "[redacted]".into();
    }
    token.to_string()
}

fn sensitive(key: &str) -> bool {
    let key = key
        .trim_matches(|c: char| !c.is_alphanumeric() && c != '_' && c != '-')
        .to_ascii_lowercase();
    matches!(
        key.as_str(),
        "key"
            | "apikey"
            | "api_key"
            | "token"
            | "access_token"
            | "refresh_token"
            | "secret"
            | "client_secret"
            | "password"
            | "passwd"
            | "authorization"
            | "bearer"
            | "private_key"
            | "signing_key"
    )
}

fn is_secret(token: &str) -> bool {
    let bare = token.trim_matches(|c: char| {
        !c.is_alphanumeric() && c != '_' && c != '-' && c != '.' && c != '/' && c != '+'
    });
    const PREFIXES: [&str; 11] = [
        "sk-",
        "sk_",
        "ghp_",
        "gho_",
        "github_pat_",
        "glpat-",
        "xoxb-",
        "xoxp-",
        "AKIA",
        "AIza",
        "eyJ",
    ];
    if PREFIXES.iter().any(|prefix| bare.starts_with(prefix)) {
        return true;
    }
    // A JWT is three base64url segments and no other shape is that long with two dots in it.
    let parts: Vec<&str> = bare.split('.').collect();
    parts.len() == 3
        && bare.len() >= 40
        && parts.iter().all(|part| {
            part.chars()
                .all(|c| c.is_alphanumeric() || c == '-' || c == '_')
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session() -> SessionView {
        use vikram_contracts::SessionId;
        use vikram_runtime::types::{SessionSnapshot, TurnState};
        SessionView::from_snapshot(SessionSnapshot {
            id: SessionId::generate(),
            title: "Session 1".into(),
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
        })
    }

    fn payload(name: &str, content: String, arguments: Value) -> Payload {
        Payload {
            name: name.to_owned(),
            resource: "big.rs".to_owned(),
            arguments: arguments.to_string(),
            content,
            cwd: "/work".into(),
            duration_ms: 5,
        }
    }

    fn body(tag: &str, lines: usize) -> String {
        (0..lines)
            .map(|index| format!("{tag} {index}"))
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn draw(payload: &Payload, session: &SessionView, width: usize) -> Vec<String> {
        draw_outcome(payload, session, width, true, false)
    }

    /// Draw one row with the outcome and the terminal the caller names, so a failure and an ASCII
    /// terminal can be put on screen as they really are.
    fn draw_outcome(
        payload: &Payload,
        session: &SessionView,
        width: usize,
        ok: bool,
        ascii: bool,
    ) -> Vec<String> {
        let theme = Theme::new(ascii);
        let fold: ThoughtKey = (ACTIVITY_SECTION - 1, 42);
        let mut lines = Vec::new();
        let mut marks = Vec::new();
        push_row(
            &mut lines,
            &mut marks,
            Row {
                payload,
                key: (0, 0),
                fold,
                position: 0,
                open: true,
                ok: Some(ok),
                waiting: false,
                width,
                session,
                theme: &theme,
            },
        );
        lines
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect::<String>()
            })
            .collect()
    }

    /// A raw argument object is never what a row prints: the values are, and the JSON around them
    /// is the transcript leaking its own plumbing onto the screen.
    fn assert_no_raw_json(rows: &[String]) {
        let all = rows.join("\n");
        assert!(
            !all.contains("{\"") && !all.contains("\":") && !all.contains("\"}"),
            "the row printed the raw arguments: {all:?}"
        );
    }

    #[test]
    fn a_body_over_the_cap_counts_what_it_hides_behind_a_door() {
        let payload = payload(
            "fs.read",
            body("line", 30),
            serde_json::json!({"path": "big.rs"}),
        );
        let session = session();
        let rows = draw(&payload, &session, 60);
        let all = rows.join("\n");

        assert!(
            rows.iter()
                .any(|row| row.contains('▶') && row.contains("(10 more lines)")),
            "the cap has to say what it is hiding and how to see it: {rows:#?}"
        );
        assert!(all.contains("line 19"), "the body stops at the cap: {all}");
        assert!(
            !all.contains("line 20"),
            "nothing past the cap leaks: {all}"
        );
    }

    #[test]
    fn opening_the_door_prints_the_whole_body() {
        let payload = payload(
            "fs.read",
            body("line", 30),
            serde_json::json!({"path": "big.rs"}),
        );
        let mut session = session();
        let fold: ThoughtKey = (ACTIVITY_SECTION - 1, 42);
        session.tool_folds.insert(fold, true);
        let rows = draw(&payload, &session, 60);
        let all = rows.join("\n");

        assert!(
            rows.iter()
                .any(|row| row.contains('▼') && row.contains("(30 lines)")),
            "an open body states its whole length: {rows:#?}"
        );
        assert!(
            all.contains("line 29"),
            "every line is printed when open: {all}"
        );
    }

    #[test]
    fn ascii_mode_draws_no_wide_glyph_in_a_row_or_its_body() {
        let theme = Theme::new(true);
        let payload = payload(
            "mcp.read",
            body("line", 30),
            serde_json::json!({"server": "files", "action": "read"}),
        );
        let session = session();
        let mut lines = Vec::new();
        let mut marks = Vec::new();
        push_row(
            &mut lines,
            &mut marks,
            Row {
                payload: &payload,
                key: (0, 0),
                fold: (ACTIVITY_SECTION - 1, 42),
                position: 0,
                open: true,
                ok: Some(true),
                waiting: false,
                width: 60,
                session: &session,
                theme: &theme,
            },
        );
        let all: String = lines
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");

        assert!(
            all.contains("files - read"),
            "the label keeps its shape without the em dash: {all}"
        );
        assert!(all.is_ascii(), "ascii mode leaked a wide glyph: {all:?}");
    }

    #[test]
    fn a_wide_row_keeps_its_fold_arrow_at_forty_columns() {
        let payload = payload(
            "shell.run",
            "done".into(),
            serde_json::json!({"command": "cargo test --all-targets and then some more words"}),
        );
        let session = session();
        let rows = draw(&payload, &session, 40);
        let head = rows.first().expect("a head row");

        assert!(
            UnicodeWidthStr::width(head.as_str()) <= 40,
            "a head that overflows loses its arrow off the edge: {head:?}"
        );
        assert!(
            head.contains('▼'),
            "the arrow that says which way the row folds must survive forty columns: {head:?}"
        );
    }

    #[test]
    fn a_search_row_says_how_many_results_came_back() {
        // The row has to answer "did this do anything" without being opened.
        assert_eq!(
            outcome_receipt(Kind::Search, "", false, &Theme::new(false)).as_deref(),
            Some("0 results")
        );
        assert_eq!(
            outcome_receipt(
                Kind::Search,
                "1. A headline\n2. Another headline\n",
                true,
                &Theme::new(false)
            )
            .as_deref(),
            Some("2 results")
        );
    }

    #[test]
    fn a_failure_carries_its_reason_and_a_success_stays_quiet() {
        assert_eq!(
            outcome_receipt(
                Kind::Read,
                "error: no such file: notes.md",
                false,
                &Theme::new(false)
            )
            .as_deref(),
            Some("failed: no such file: notes.md")
        );
        // Success with content has nothing to add; the row already shows the call.
        assert_eq!(
            outcome_receipt(Kind::Read, "some file body", true, &Theme::new(false)),
            None
        );
        assert_eq!(
            outcome_receipt(Kind::Read, "   ", true, &Theme::new(false)).as_deref(),
            Some("no output")
        );
    }

    #[test]
    fn a_failed_row_clips_its_reason_before_the_arrow() {
        let payload = payload(
            "fs.read",
            format!("error: {}", "x".repeat(200)),
            serde_json::json!({"path": "big.rs"}),
        );
        let session = session();
        let rows = draw_outcome(&payload, &session, 40, false, false);
        let head = rows.first().expect("a head row");

        assert!(
            UnicodeWidthStr::width(head.as_str()) <= 40,
            "a long failure reason pushed the row past its width: {head:?}"
        );
        assert!(head.contains('✕'), "the failure mark survives: {head:?}");
        assert!(head.contains('▼'), "the fold arrow survives: {head:?}");
        assert!(
            head.contains("failed:"),
            "the reason is still named: {head:?}"
        );
    }

    #[test]
    fn a_run_row_reports_its_exit_code() {
        assert_eq!(
            outcome_receipt(Kind::Ran, "all good\n[exit 2]", true, &Theme::new(false)).as_deref(),
            Some("exit 2")
        );
    }

    #[test]
    fn an_untimed_call_invents_no_duration() {
        assert_eq!(duration_text(0), None);
        assert_eq!(duration_text(1_900).as_deref(), Some("1.9s"));
    }

    #[test]
    fn a_keyed_secret_loses_its_value_but_keeps_its_name() {
        assert_eq!(redact("export API_KEY=abc123"), "export API_KEY=[redacted]");
        assert_eq!(
            redact("Authorization: Bearer abc"),
            "Authorization: [redacted]"
        );
    }

    #[test]
    fn a_bare_token_is_replaced_whole() {
        assert_eq!(redact("token sk-live-1234"), "token [redacted]");
        assert_eq!(redact("see ghp_abcdefghij"), "see [redacted]");
    }

    #[test]
    fn ordinary_words_survive_redaction() {
        assert_eq!(redact("cargo test --all"), "cargo test --all");
        assert_eq!(redact("src/api/jwt.rs"), "src/api/jwt.rs");
    }

    #[test]
    fn a_shell_body_tells_its_exit_code_apart() {
        let shell = parse_shell("done\n[stderr]\nwarn: x\n[exit 0]");
        assert_eq!(shell.exit, Some(0));
        assert_eq!(shell.stdout, "done");
        assert_eq!(shell.stderr, "warn: x");
    }

    #[test]
    fn a_shell_failure_keeps_its_code() {
        assert_eq!(parse_shell("boom\n[exit 101]").exit, Some(101));
    }

    #[test]
    fn an_exit_marker_that_is_not_a_code_is_still_output() {
        let shell = parse_shell("warn [exit soon]\nmore detail");
        assert_eq!(shell.exit, None);
        assert!(shell.stdout.contains("[exit soon]"));
        assert!(shell.stdout.contains("more detail"));
    }

    #[test]
    fn search_details_do_not_mint_section_keys_past_the_row_stride() {
        let mut content = String::new();
        for index in 0..10 {
            content.push_str(&format!(
                "{index}. Result {index}\n   URL: https://example.test/{index}\n   Snippet {index}\n"
            ));
        }
        let payload = payload(
            "web.search",
            content,
            serde_json::json!({"query": "vikram"}),
        );
        let mut session = session();
        let fold: ThoughtKey = (ACTIVITY_SECTION - 1, 42);
        session.tool_folds.insert(fold, true);
        let theme = Theme::new(false);
        let mut keys = Vec::new();
        for position in 0..2 {
            let mut lines = Vec::new();
            let mut marks = Vec::new();
            push_row(
                &mut lines,
                &mut marks,
                Row {
                    payload: &payload,
                    key: (0, position),
                    fold,
                    position,
                    open: true,
                    ok: Some(true),
                    waiting: false,
                    width: 80,
                    session: &session,
                    theme: &theme,
                },
            );
            for (_, _, key, _) in marks {
                if key.0 == ACTIVITY_SECTION {
                    keys.push((position, key.1));
                }
            }
        }
        assert_eq!(
            keys.len(),
            2 * SECTION_SLOTS,
            "the foldable details fit one stride per row: {keys:?}"
        );
        let mut seen = std::collections::HashSet::new();
        for (position, second) in keys {
            let start = position * SECTION_SLOTS;
            assert!(
                (start..start + SECTION_SLOTS).contains(&second),
                "row {position} minted section key {second}"
            );
            assert!(seen.insert(second), "section key {second} is shared");
        }
    }

    #[test]
    fn search_results_come_back_in_order_with_their_urls() {
        let body = "1. First\n   a snippet\n   URL: https://a.example\n2. Second\n   URL: https://b.example\n";
        let results = parse_search(body);
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].title, "First");
        assert_eq!(results[0].url, "https://a.example");
        assert_eq!(results[1].title, "Second");
    }

    #[test]
    fn an_edit_counts_the_lines_it_touched() {
        let args = serde_json::json!({"old_string": "a", "new_string": "a\nb"});
        assert_eq!(edit_counts(&args), Some((2, 1)));
    }

    #[test]
    fn a_move_row_names_where_it_came_from_and_where_it_went() {
        let payload = payload(
            "fs.move",
            "moved src/a.rs -> src/b.rs".into(),
            serde_json::json!({"path": "src/a.rs", "to": "src/b.rs"}),
        );
        let session = session();
        let rows = draw(&payload, &session, 80);
        let head = rows.first().expect("a head row");

        assert!(
            head.contains("Moved"),
            "a move is not a generic row: {head:?}"
        );
        assert!(
            head.contains("src/a.rs") && head.contains("src/b.rs"),
            "a move names both ends: {head:?}"
        );
        assert_no_raw_json(&rows);

        let narrow = draw(&payload, &session, 40);
        let narrow_head = narrow.first().expect("a head row");
        assert!(
            UnicodeWidthStr::width(narrow_head.as_str()) <= 40,
            "a move row overflows forty columns: {narrow_head:?}"
        );
        assert!(
            narrow_head.contains('▼'),
            "the fold arrow survives forty columns: {narrow_head:?}"
        );
    }

    #[test]
    fn a_move_row_keeps_its_direction_in_ascii_mode() {
        let payload = payload(
            "fs.move",
            "moved src/a.rs -> src/b.rs".into(),
            serde_json::json!({"path": "src/a.rs", "to": "src/b.rs"}),
        );
        let session = session();
        let rows = draw_outcome(&payload, &session, 80, true, true);
        let head = rows.first().expect("a head row");

        assert!(
            head.contains("src/a.rs -> src/b.rs"),
            "the arrow falls back to ASCII without changing the sentence: {head:?}"
        );
        assert!(
            rows.join("\n").is_ascii(),
            "ascii mode leaked a wide glyph: {rows:#?}"
        );
    }

    #[test]
    fn a_move_row_reads_the_ends_from_the_result_when_the_arguments_are_gone() {
        let payload = payload(
            "fs.move",
            "moved notes/old.md -> notes/new.md".into(),
            Value::Null,
        );
        let session = session();
        let head = draw(&payload, &session, 80)
            .first()
            .expect("a head row")
            .clone();

        assert!(
            head.contains("notes/old.md") && head.contains("notes/new.md"),
            "a transcript whose arguments were dropped still shows both ends: {head:?}"
        );
    }

    #[test]
    fn a_copy_row_names_where_it_came_from_and_where_it_went() {
        let payload = payload(
            "fs.copy",
            "copied tree/a.txt -> backup/a.txt (1 symlinks skipped, not followed)".into(),
            serde_json::json!({"path": "tree/a.txt", "to": "backup/a.txt", "recursive": true}),
        );
        let session = session();
        let rows = draw(&payload, &session, 80);
        let head = rows.first().expect("a head row");

        assert!(
            head.contains("Copied"),
            "a copy is not a generic row: {head:?}"
        );
        assert!(
            head.contains("tree/a.txt") && head.contains("backup/a.txt"),
            "a copy names both ends: {head:?}"
        );
        assert_no_raw_json(&rows);
    }

    #[test]
    fn an_append_row_states_the_path_and_the_bytes_it_added() {
        let payload = payload(
            "fs.append",
            "appended 4 bytes to logs/run.log (now 8 bytes)".into(),
            serde_json::json!({"path": "logs/run.log", "content": "one\n"}),
        );
        let session = session();
        let rows = draw(&payload, &session, 80);
        let head = rows.first().expect("a head row");

        assert!(
            head.contains("Appended"),
            "an append is not a generic row: {head:?}"
        );
        assert!(
            head.contains("logs/run.log") && head.contains("+4 bytes"),
            "an append names the file and what it grew by: {head:?}"
        );
        assert_no_raw_json(&rows);
    }

    #[test]
    fn a_glob_row_states_the_pattern_and_how_many_matches_it_found() {
        let payload = payload(
            "fs.glob",
            "src/deep/util.rs\nsrc/main.rs".into(),
            serde_json::json!({"pattern": "**/*.rs", "path": "src"}),
        );
        let session = session();
        let rows = draw(&payload, &session, 90);
        let head = rows.first().expect("a head row");

        assert!(
            head.contains("Found"),
            "a glob is not a generic row: {head:?}"
        );
        assert!(
            head.contains("**/*.rs") && head.contains("2 matches"),
            "a glob names the pattern and the count: {head:?}"
        );
        assert_no_raw_json(&rows);
    }

    #[test]
    fn a_capped_glob_row_states_the_total_its_result_reported() {
        let payload = payload(
            "fs.glob",
            "f0.txt\nf1.txt\n… 2 of 5 matches shown; raise max_results (hard cap 1000) or narrow the pattern"
                .into(),
            serde_json::json!({"pattern": "*.txt", "max_results": 2}),
        );
        let session = session();
        let head = draw(&payload, &session, 90)
            .first()
            .expect("a head row")
            .clone();

        assert!(
            head.contains("5 matches"),
            "the row counts what the result says matched, not what it printed: {head:?}"
        );
    }

    #[test]
    fn a_glob_that_matched_nothing_says_zero_instead_of_nothing() {
        let payload = payload(
            "fs.glob",
            "no paths match `**/*.rs` under `src`".into(),
            serde_json::json!({"pattern": "**/*.rs", "path": "src"}),
        );
        let session = session();
        let rows = draw(&payload, &session, 90);
        let head = rows.first().expect("a head row");

        assert!(
            head.contains("0 matches"),
            "an empty listing is a count, not a missing one: {head:?}"
        );
        assert!(
            rows.join("\n").contains("no paths match"),
            "the body keeps the runtime's own words: {rows:#?}"
        );
    }

    #[test]
    fn a_failed_file_verb_still_reads_as_a_failure() {
        let payload = payload(
            "fs.move",
            "cannot move `a.txt`: it does not exist".into(),
            serde_json::json!({"path": "a.txt", "to": "b.txt"}),
        );
        let session = session();
        let rows = draw_outcome(&payload, &session, 90, false, false);
        let head = rows.first().expect("a head row");

        assert!(head.contains('✕'), "a failure keeps its cross: {head:?}");
        assert!(
            head.contains("failed:"),
            "the row says the call failed where the operator is reading: {head:?}"
        );
        assert!(
            head.contains("a.txt"),
            "a failed move still names what it tried to move: {head:?}"
        );
        assert!(
            !head.contains("+0 bytes"),
            "a refused move never claims a byte count: {head:?}"
        );
    }

    #[test]
    fn every_row_kind_is_recognised_by_its_tool() {
        assert_eq!(kind_of("fs.write"), Kind::Wrote);
        assert_eq!(kind_of("fs.edit"), Kind::Edited);
        assert_eq!(kind_of("fs.read"), Kind::Read);
        assert_eq!(kind_of("fs.delete"), Kind::Deleted);
        assert_eq!(kind_of("fs.move"), Kind::Moved);
        assert_eq!(kind_of("fs.copy"), Kind::Copied);
        assert_eq!(kind_of("fs.append"), Kind::Appended);
        assert_eq!(kind_of("fs.glob"), Kind::Found);
        assert_eq!(kind_of("shell.run"), Kind::Ran);
        assert_eq!(kind_of("terminal"), Kind::Terminal);
        assert_eq!(kind_of("web.search"), Kind::Search);
        assert_eq!(kind_of("team.delegate"), Kind::Delegated);
        assert_eq!(kind_of("skill.load"), Kind::Skill);
        assert_eq!(kind_of("mcp.read"), Kind::Mcp);
        assert_eq!(kind_of("plugin.github"), Kind::Plugin);
    }
}
