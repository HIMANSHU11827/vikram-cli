//! The conversation transcript.
//!
//! Rendering is a pure function of [`App`] and [`SessionView`]: it never mutates the view, emits a
//! command, or invents information. The one thing it writes is [`ConversationCache`], which holds
//! bodies it has already rendered — derived state, never a fact — so a redraw of an unchanged
//! transcript parses nothing. In particular there is no wall clock anywhere: a transcript line says
//! who spoke and what was said, never when. The throttle reads a monotonic instant only to decide
//! whether its last parse of the streaming buffer is still fresh enough to draw.

// Each renderer receives the same small set of layout inputs; threading them through a struct
// would add indirection to every call without making the call sites clearer.
#![allow(clippy::too_many_arguments)]

use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::time::Instant;

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};
use vikram_contracts::{Block, Message, Role, ToolCallId};

use crate::app::{
    Activity, ActivityKind, App, PendingQuestion, STREAMING_THOUGHT, SessionView, ThoughtHit,
    ThoughtKey,
};
use crate::theme::Theme;
use crate::widgets::{image, indent, markdown, payload};

/// A tool result longer than this is elided: the transcript is a summary, not a log file. The rest
/// is not lost — it sits behind the payload's own door, one keystroke or click away.
const TOOL_LINE_CAP: usize = 12;
/// A separator never spans a very wide terminal; it reads as a rule, not a border.
const SEPARATOR_CAP: usize = 72;
/// Argument summaries are compacted to one short line.
const ARGUMENT_CAP: usize = 80;

/// How long the streaming buffer may keep the last parse on screen while more text arrives. The
/// tick is 120ms, and runtime deltas can arrive several times between ticks; anything faster than
/// this is the same frame redrawn, so parsing it again buys nothing the next tick will not show.
pub(crate) const STREAM_REPARSE_INTERVAL_MS: u64 = 60;

/// Bodies kept before the oldest is dropped. A long session is read, not stored: the cache exists
/// so a redraw is cheap, not so history is kept out of the transcript.
const MARKDOWN_CACHE_CAP: usize = 512;

/// The rendered Markdown behind what the transcript shows, kept across frames.
///
/// The transcript is redrawn on every runtime event and on the 120ms tick, and rendering it used to
/// re-parse every visible body each time: O(buffer) work per frame, all of it producing the same
/// lines it produced the frame before. A body is now parsed once and reused until its text, width,
/// theme or tint changes — which, for every message but the one being streamed, is never.
///
/// The cache is keyed by what a body depends on, not by where it sits, so appending a message does
/// not invalidate the ones above it.
#[derive(Debug, Default)]
pub(crate) struct ConversationCache {
    inner: RefCell<CacheInner>,
}

#[derive(Debug, Default)]
struct CacheInner {
    bodies: HashMap<MarkdownKey, Vec<Line<'static>>>,
    /// Insertion order, so the oldest body is the one dropped when the cache is full.
    order: VecDeque<MarkdownKey>,
    /// The one body that may still be changing. It has its own slot so throttle state cannot leak
    /// into a committed message, and so partial parses never occupy the body map.
    stream: Option<StreamSlot>,
    parses: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct MarkdownKey {
    /// A cheap hash of the body's text, which stands in for the message's identity: a body moved
    /// to another index is still the same body and must still hit.
    fingerprint: u64,
    len: usize,
    width: usize,
    ascii: bool,
    accent: Color,
    background: Color,
    /// The base style a message is tinted with. Speech is untinted; a request, a system note and a
    /// tool payload are not, and the same words must not be served one for the other.
    tint: Option<Style>,
}

#[derive(Debug)]
struct StreamSlot {
    key: MarkdownKey,
    lines: Vec<Line<'static>>,
    parsed_at: Instant,
}

impl ConversationCache {
    fn key(text: &str, width: usize, theme: &Theme, tint: Option<Style>) -> MarkdownKey {
        MarkdownKey {
            fingerprint: fingerprint(text),
            len: text.len(),
            width,
            ascii: theme.ascii,
            accent: theme.accent,
            background: theme.bg,
            tint,
        }
    }

    /// The rendered body for `text`, parsed once and reused while the same text, width and theme
    /// come back. This is the fix for a redraw re-parsing history it has already rendered.
    pub(crate) fn markdown(
        &self,
        text: &str,
        width: usize,
        theme: &Theme,
        tint: Option<Style>,
    ) -> Vec<Line<'static>> {
        let key = Self::key(text, width, theme, tint);
        if let Some(hit) = self.inner.borrow().bodies.get(&key) {
            return hit.clone();
        }
        let lines = match tint {
            Some(tint) => markdown::markdown_lines_styled(text, width, theme, tint),
            None => markdown::markdown_lines(text, width, theme),
        };
        let mut inner = self.inner.borrow_mut();
        inner.parses += 1;
        while inner.bodies.len() >= MARKDOWN_CACHE_CAP {
            let Some(old) = inner.order.pop_front() else {
                break;
            };
            inner.bodies.remove(&old);
        }
        inner.order.push_back(key);
        inner.bodies.insert(key, lines.clone());
        lines
    }

    /// The body of the buffer that is still arriving. Text that changed inside the interval draws
    /// the previous parse: the operator loses at most one tick, and a burst of deltas costs one
    /// parse instead of one per delta. Text that did not change always hits.
    pub(crate) fn streaming(
        &self,
        text: &str,
        width: usize,
        theme: &Theme,
        now: Instant,
    ) -> Vec<Line<'static>> {
        let key = Self::key(text, width, theme, None);
        let previous = {
            let inner = self.inner.borrow();
            inner.stream.as_ref().map(|slot| {
                let due = now.saturating_duration_since(slot.parsed_at).as_millis()
                    >= u128::from(STREAM_REPARSE_INTERVAL_MS);
                (slot.key == key, due, slot.lines.clone())
            })
        };
        if let Some((hit, due, lines)) = previous
            && (hit || !due)
        {
            return lines;
        }
        let lines = markdown::markdown_lines(text, width, theme);
        let mut inner = self.inner.borrow_mut();
        inner.parses += 1;
        inner.stream = Some(StreamSlot {
            key,
            lines: lines.clone(),
            parsed_at: now,
        });
        lines
    }

    /// The turn stopped streaming. The next body is parsed whatever the clock says, so the final
    /// words are never the ones the throttle held back.
    pub(crate) fn end_stream(&self) {
        self.inner.borrow_mut().stream = None;
    }

    /// How many bodies were actually parsed. A redraw that parses nothing is the whole point, and
    /// this is how a test proves it without a terminal.
    #[allow(dead_code)]
    pub(crate) fn parse_count(&self) -> usize {
        self.inner.borrow().parses
    }
}

/// FNV-1a over the text: a fast fingerprint of a body, so the same words are found again without
/// holding a second copy of every message in the view.
fn fingerprint(text: &str) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for byte in text.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// A folding header: where it was drawn, how wide its label is, which block it folds, and whether
/// that block is a tool call or a thinking block. Both live in the same key space but fold
/// different maps, so the flag travels with the mark.
type Mark = (usize, u16, ThoughtKey, bool);

/// Activity rows fold in their own key space so a tool row and a thinking block never share a
/// fold. The first half of the key is a marker no message index can reach.
pub(crate) const ACTIVITY_TOOL: usize = usize::MAX - 1;

/// The payload's own fold, one level below the row that carries it: the row opens the payload, and
/// this opens the rest of the payload. A fourth marker again — after the tool row, the section and
/// the turn header — so the four folds never share a key.
pub(crate) const ACTIVITY_PAYLOAD: usize = usize::MAX - 4;

/// Where the "show every line" fold for one call lives.
///
/// The key is the call, not the row it landed on. A streaming reparse rebuilds the whole transcript
/// every frame, so a key taken from the draw order would re-bind to whatever row ends up at that
/// offset and a payload opened mid-turn would slam shut on the next token. `fingerprint` is the hash
/// the body cache already trusts for exactly this reason: a body that moves is still the same body.
pub(crate) fn payload_fold_key(call: &ToolCallId) -> ThoughtKey {
    (ACTIVITY_PAYLOAD, fingerprint(call.as_str()) as usize)
}

/// Where a turn's own work is folded away. The second half of the key is the turn's place in the
/// transcript: the request it starts at, so two turns never share a fold and clicking one header
/// leaves the other one open.
const ACTIVITY_TURN: usize = crate::app::TURN_HEADERS;

/// A turn with no request to hang on — a resumed transcript, or a turn whose message has not
/// landed yet. It still needs one header, and therefore one key.
const ORPHAN_TURN: ThoughtKey = (ACTIVITY_TURN, usize::MAX);

/// What the tool blocks already say, so a call and its result can be drawn as one row.
///
/// The runtime emits a call block, then a result block carrying the same id, then a `Role::Tool`
/// message that repeats it. Reading the transcript once up front is what makes one row per call
/// possible; without it every tool payload renders twice under a `tool` heading.
struct ToolIndex<'a> {
    results: HashMap<&'a ToolCallId, (&'a str, bool)>,
    called: HashSet<&'a ToolCallId>,
    /// The runtime reports a call through an activity row, not through a `ToolCall` block, so a
    /// result is only an orphan when neither names it.
    activity: HashMap<&'a ToolCallId, &'a Activity>,
    /// Where that report sits in the activity list, which is what its fold key is built from.
    positions: HashMap<&'a ToolCallId, usize>,
}

impl<'a> ToolIndex<'a> {
    fn scan(messages: &'a [Message], activity: &'a [Activity]) -> Self {
        let mut results = HashMap::new();
        let mut called = HashSet::new();
        let mut live = HashMap::new();
        let mut positions = HashMap::new();
        for (position, entry) in activity.iter().enumerate() {
            if let Some(call) = &entry.call {
                live.insert(call, entry);
                positions.insert(call, position);
            }
        }
        for message in messages {
            for block in &message.blocks {
                match block {
                    Block::ToolCall { call } => {
                        called.insert(&call.id);
                    }
                    Block::ToolResult {
                        call, content, ok, ..
                    } => {
                        results.insert(call, (content.as_str(), *ok));
                    }
                    _ => {}
                }
            }
        }
        Self {
            results,
            called,
            activity: live,
            positions,
        }
    }

    fn paired(&self, call: &ToolCallId) -> bool {
        self.called.contains(call)
    }

    fn outcome(&self, call: &ToolCallId) -> Option<(&'a str, bool)> {
        self.results.get(call).copied()
    }

    /// The activity list position of the call, so a message can ask for the row it belongs to.
    fn position(&self, call: &ToolCallId) -> Option<usize> {
        self.positions.get(call).copied()
    }

    fn result(&self, call: &ToolCallId) -> Option<(&'a str, bool)> {
        self.results.get(call).copied()
    }
}

/// Draw the transcript, and report where each folding header landed so the mouse can name the
/// block it was clicked on. Geometry is decided here because only the draw knows the scroll offset.
pub fn conversation(
    frame: &mut Frame,
    area: Rect,
    app: &App,
    session: &SessionView,
    theme: &Theme,
) -> Vec<ThoughtHit> {
    let width = area.width.saturating_sub(2) as usize;
    let (lines, marks) = conversation_lines_with_hits(app, session, width, theme);

    // A view that has stopped following has to say so. Output keeps arriving, the screen does not
    // move, and nothing on it explains why: the transcript reads as frozen rather than as parked.
    // The row is persistent and takes the last line of the viewport, so it never covers a line the
    // operator scrolled up to read, and it is the only thing drawn there.
    let notice = if session.follow || area.height <= 1 {
        None
    } else {
        Some(last_row(area))
    };
    let viewport = notice.map_or(area, |row| Rect {
        height: area.height - row.height,
        ..area
    });

    // A running turn draws exactly where a finished one does: its header sits under the request
    // that started it and the work grows beneath it. A header pinned to the top of the viewport
    // floated above the operator's own message and read as a second conversation starting.
    let total = clamp_u16(lines.len());
    let offset = if session.follow {
        total.saturating_sub(viewport.height)
    } else {
        total
            .saturating_sub(viewport.height)
            .saturating_sub(clamp_u16(session.scroll))
    };
    frame.render_widget(
        Paragraph::new(lines)
            .scroll((offset, 0))
            .style(theme.body()),
        viewport,
    );
    if notice.is_some() {
        frame.render_widget(
            Paragraph::new(follow_notice(area.width, theme)).style(theme.dialog()),
            last_row(area),
        );
    }

    marks
        .into_iter()
        .filter_map(|(line, label_width, key, tool)| {
            let rel = (line as i64) - (offset as i64);
            if rel < 0 || rel >= viewport.height as i64 {
                return None;
            }
            Some(ThoughtHit {
                row: area.y + rel as u16,
                x_start: area.x,
                x_end: area.x + label_width.saturating_sub(1),
                key,
                tool,
            })
        })
        .collect()
}

/// The last line of a viewport: where the "you are not at the bottom" row sits.
fn last_row(area: Rect) -> Rect {
    Rect {
        x: area.x,
        y: area.y + area.height.saturating_sub(1),
        width: area.width,
        height: 1,
    }
}

/// The one row a parked transcript shows instead of a dead screen.
fn follow_notice(width: u16, theme: &Theme) -> Line<'static> {
    let text = if theme.ascii {
        "v new output below - End to follow"
    } else {
        "↓ new output below · End to follow"
    };
    let text = truncate(text, width as usize, ellipsis(theme));
    let style = Style::default().bg(theme.panel).fg(theme.accent);
    let mut spans = vec![Span::styled(format!(" {text}"), style)];
    let gap = (width as usize).saturating_sub(text.width() + 1);
    if gap > 0 {
        spans.push(Span::styled(indent::spaces(gap), style));
    }
    Line::from(spans)
}

/// The transcript without hit marks, for tests. The draw keeps them via the `_with_hits` form.
#[cfg(test)]
fn conversation_lines(
    app: &App,
    session: &SessionView,
    width: usize,
    theme: &Theme,
) -> Vec<Line<'static>> {
    conversation_lines_with_hits(app, session, width, theme).0
}

/// The transcript and every folding header's line index and label width.
#[allow(clippy::type_complexity)]
fn conversation_lines_with_hits(
    app: &App,
    session: &SessionView,
    width: usize,
    theme: &Theme,
) -> (Vec<Line<'static>>, Vec<Mark>) {
    let width = width.max(4);
    let mut lines: Vec<Line<'static>> = Vec::new();
    let mut marks: Vec<Mark> = Vec::new();
    let cache = &app.conversation_cache;
    // A turn that is not streaming has no body that can still change. Clearing the throttle now
    // means the next turn's first frame is parsed at once instead of inheriting a stale slot.
    if session.streaming.is_none() {
        cache.end_stream();
    }
    let index = ToolIndex::scan(&session.messages, &session.activity);
    // A call with no result yet may be waiting on a permission answer; the row says so rather
    // than reading as a call that is still running.
    let waiting: HashSet<&str> = app
        .approvals
        .iter()
        .map(|approval| approval.verb.as_str())
        .collect();

    // An idle turn re-reports the same call twice: once when it is dispatched and once when it
    // returns. Only the last report of a call is drawn, so a search reads as one row.
    let mut latest_report: HashMap<String, usize> = HashMap::new();
    for (position, activity) in session.activity.iter().enumerate() {
        if activity.kind == ActivityKind::Tool {
            let key = activity
                .call
                .as_ref()
                .map(|call| call.to_string())
                .unwrap_or_else(|| activity.text.clone());
            latest_report.insert(key, position);
        }
    }
    let current: HashSet<usize> = latest_report.values().copied().collect();
    let activities: Vec<(usize, &Activity)> = session
        .activity
        .iter()
        .enumerate()
        .filter(|(position, activity)| {
            activity.kind != ActivityKind::Tool || current.contains(position)
        })
        .collect();

    // What the turn did belongs above what it answered, not piled under the transcript. The rows
    // go right after the request that started the turn.
    let turn_start = session
        .messages
        .iter()
        .rposition(|message| message.role == Role::User);
    // One key per turn, decided by where the turn starts, so folding one header cannot fold
    // another. A live turn and the same turn once committed share the key, so the fold survives.
    let turn_key = turn_start.map_or(ORPHAN_TURN, |start| (ACTIVITY_TURN, start));

    // An empty session renders nothing: the interface does not fabricate a greeting or sample
    // conversation. Real content arrives through the runtime's message stream.

    let mut drew_turn = false;
    for (message_index, message) in session.messages.iter().enumerate() {
        // Everything after the last request is that turn's own list, emitted below in one pass.
        if turn_start.is_some_and(|start| message_index > start) {
            break;
        }
        // A context fold is bookkeeping, not something either side said. Drawing its body made a
        // degraded internal summary look like a system message in the middle of the conversation.
        if vikram_runtime::compaction::is_compaction_summary(message) {
            push_context_fold(&mut lines, message, width, theme);
            continue;
        }
        match message.role {
            Role::User => push_user(
                &mut lines,
                message,
                message_index,
                session,
                &mut marks,
                width,
                theme,
                cache,
            ),
            Role::Assistant => push_assistant(
                &mut lines,
                message,
                message_index,
                session,
                &index,
                &waiting,
                &mut marks,
                width,
                theme,
                cache,
            ),
            Role::System => push_system(
                &mut lines,
                message,
                message_index,
                &index,
                session,
                &mut marks,
                width,
                theme,
                cache,
            ),
            Role::Tool => push_tool(
                &mut lines, message, &index, session, &mut marks, width, theme, cache,
            ),
        }

        if turn_start == Some(message_index) {
            let ctx = TurnCtx {
                session,
                waiting: &waiting,
                width,
                theme,
                // Filled in by `push_turn`, which is the only caller that knows where the turn ends.
                answer: None,
                inline_answer: false,
                inline_tail: None,
                cache,
            };
            drew_turn = push_turn(
                &mut lines,
                &mut marks,
                &ctx,
                &index,
                app,
                &activities,
                message_index,
            );
        }
    }

    // Reports with no request to hang on — a resumed transcript, or a turn whose message has not
    // landed yet. They still draw, once, under the same speaker line. A notice is not something
    // the speaker said, though: a session that holds only a runtime notice must not open with a
    // bare speaker marker over it, the same way a failed turn does not.
    if !drew_turn && !activities.is_empty() {
        if activities
            .iter()
            .any(|(_, activity)| activity.kind == ActivityKind::Tool)
        {
            push_turn_header(
                &mut lines, &mut marks, session, theme, width, None, "", turn_key, false,
            );
        }
        for (position, activity) in &activities {
            push_activity(
                &mut lines,
                app,
                activity,
                &index,
                session,
                &mut marks,
                width,
                theme,
                *position,
                session.selected_activity,
                cache,
            );
        }
    }

    // A turn that is in flight but has not written anything yet is still worth a row: the clock
    // beside the marker is the only thing telling the operator the request was received. The
    // buffers below are absent in that moment, so the gate cannot be the buffers alone.
    if session.streaming.is_some()
        || session.streaming_thought.is_some()
        || (!drew_turn && session.busy())
    {
        // The turn list above already named the speaker when it had rows; naming it again here
        // would read as a second agent joining.
        let said = session
            .streaming
            .as_ref()
            .is_some_and(|stream| !stream.text.trim().is_empty());
        let thought = session
            .streaming_thought
            .as_ref()
            .is_some_and(|thought| !thought.trim().is_empty());
        // A turn that has not said anything yet still has something to report: that it is running.
        // The clock is what makes the marker a statement rather than a stray glyph, so the header
        // appears as soon as the turn is in flight, not when the first word lands.
        if !drew_turn && (said || thought || session.busy()) {
            let clock = turn_clock(session);
            push_turn_header(
                &mut lines, &mut marks, session, theme, width, None, &clock, turn_key, true,
            );
        }
        if let Some(thought) = &session.streaming_thought {
            push_reasoning(
                &mut lines,
                thought,
                session.thought_expanded(STREAMING_THOUGHT),
                STREAMING_THOUGHT,
                &mut marks,
                width,
                theme,
                cache,
            );
        }
        if let Some(stream) = &session.streaming {
            // Words the model is saying right now, drawn under the header that already names the
            // speaker, so the operator sees VIKRAM talking the moment it starts talking. The body
            // is the only one on screen that may still change, so it is the only one throttled.
            push_streaming_speech(&mut lines, &stream.text, width, theme, cache);
        }
        // No status line down here: the header at the top of the turn already carries the state and
        // the clock, and a second "Working" at the foot of the screen reads as a second turn.
    }

    // Follow-ups waiting behind the running turn. A queued text is not a message yet — the runtime
    // commits it only when its turn starts — so without this row the operator types, presses Tab,
    // and the words leave the screen entirely.
    let queue_marker = if theme.ascii { ">" } else { "⏸" };
    let steer_marker = if theme.ascii { ">>" } else { "⇢" };
    let holding = session.queue.len();
    for (position, waiting) in session.queue.iter().enumerate() {
        let badge = if holding > 1 {
            format!("{}/{} queued", position + 1, holding)
        } else {
            "queued".to_owned()
        };
        push_waiting(
            &mut lines,
            queue_marker,
            badge,
            waiting,
            width,
            theme,
            cache,
        );
    }
    // A steer is held the same way, for a shorter and less visible wait: it is injected at the next
    // safe point, which can be several tool calls away, and until then it is written down nowhere.
    if let Some(steering) = &session.steer_text {
        push_waiting(
            &mut lines,
            steer_marker,
            "steering".to_owned(),
            steering,
            width,
            theme,
            cache,
        );
    }

    if let Some(pending) = &app.pending_question {
        push_question_prompt(&mut lines, pending, width, theme, cache);
    }

    (lines, marks)
}

/// A message the runtime is holding on the operator's behalf — a queued follow-up or a steer — drawn
/// at the foot of the transcript so the words that left the input box are still readable while they
/// wait.
fn push_waiting(
    lines: &mut Vec<Line<'static>>,
    marker: &str,
    badge: String,
    text: &str,
    width: usize,
    theme: &Theme,
    cache: &ConversationCache,
) {
    lines.push(Line::from(""));
    lines.push(Line::from(vec![
        Span::styled(format!("{} {marker} User", theme.prompt()), theme.muted()),
        Span::styled(format!("  {badge}"), Style::default().fg(theme.accent_dim)),
    ]));
    push_message_body(
        lines,
        text,
        width,
        theme,
        Some(Style::default().fg(theme.dim)),
        cache,
    );
}

/// A pending `ask_user` question, drawn at the foot of the transcript because the runtime is
/// blocked on it: what was asked, the choices it offered, and the answer being typed.
fn push_question_prompt(
    lines: &mut Vec<Line<'static>>,
    pending: &PendingQuestion,
    width: usize,
    theme: &Theme,
    cache: &ConversationCache,
) {
    lines.push(Line::from(""));
    lines.push(Line::styled("VIKRAM asks", theme.title()));
    lines.extend(cache.markdown(&pending.question, width, theme, None));
    if !pending.choices.is_empty() {
        let separator = format!(" {} ", theme.bullet());
        let choices = pending.choices.join(separator.as_str());
        for line in markdown::wrap_plain(&format!("choices: {choices}"), width, theme.muted()) {
            lines.push(line);
        }
    }
    lines.push(Line::from(vec![
        Span::styled("Answer: ", Style::default().fg(theme.accent)),
        Span::styled(pending.input.clone(), Style::default().fg(theme.text)),
    ]));
}

// ---------------------------------------------------------------------------
// roles
// ---------------------------------------------------------------------------

fn push_user(
    lines: &mut Vec<Line<'static>>,
    message: &Message,
    message_index: usize,
    session: &SessionView,
    marks: &mut Vec<Mark>,
    width: usize,
    theme: &Theme,
    cache: &ConversationCache,
) {
    let base = Style::default().fg(theme.user);
    lines.push(Line::from(""));
    let marker_row = lines.len();
    lines.push(Line::from(""));
    // The operator's words ride the prompt row itself — `░ ❯ what I typed ░` — so the transcript
    // opens with what was asked rather than with a name row and an indented copy of the same text.
    // Only the first line moves up: a long message continues on the rows it wrapped to.
    let mut first_body: Option<usize> = None;
    for (block_index, block) in message.blocks.iter().enumerate() {
        let key = (message_index, block_index);
        match block {
            Block::Text { text, .. } => {
                first_body.get_or_insert(lines.len());
                push_message_body(lines, text, width, theme, Some(base), cache);
            }
            Block::Reasoning { text, .. } => push_reasoning(
                lines,
                text,
                session.thought_expanded(key),
                key,
                marks,
                width,
                theme,
                cache,
            ),
            Block::ToolCall { call } => push_tool_call(lines, call, width, theme),
            Block::ToolResult { content, ok, .. } => {
                let style = if *ok {
                    base
                } else {
                    Style::default().fg(theme.error)
                };
                push_message_body(lines, content, width, theme, Some(style), cache);
            }
            Block::Image { source, .. } => lines.push(image::line(source, theme)),
        }
    }
    let body = first_body
        .filter(|row| *row < lines.len())
        .map(|row| std::mem::take(&mut lines[row]));
    let emptied = body.is_some();
    lines[marker_row] = compose_prompt_row(theme, width, body);
    if emptied
        && let Some(row) = first_body.filter(|row| *row < lines.len())
        && lines[row].spans.is_empty()
    {
        lines.remove(row);
    }
}

/// The operator's row: a banded strip carrying the prompt and the first line of what they said, run
/// edge to edge so the ask reads as one owned line.
fn compose_prompt_row(theme: &Theme, width: usize, body: Option<Line<'static>>) -> Line<'static> {
    let band = Style::default().bg(theme.prompt_band);
    let bar = if theme.ascii { "|" } else { "┃" };
    let mut spans = vec![
        Span::styled(" ", band),
        Span::styled(bar, band.fg(theme.accent).add_modifier(Modifier::BOLD)),
        Span::styled(" ", band),
        Span::styled(theme.prompt(), band.fg(theme.accent)),
        Span::styled(" ", band),
    ];
    if let Some(body) = body {
        let mut body_spans = body.spans;
        while body_spans
            .first()
            .is_some_and(|first| first.content.trim_start_matches(' ').is_empty())
        {
            body_spans.remove(0);
        }
        if let Some(first) = body_spans.first_mut() {
            let trimmed = first.content.trim_start_matches(' ').to_string();
            first.content = trimmed.into();
        }
        for span in &mut body_spans {
            span.style = span.style.bg(theme.prompt_band);
        }
        spans.extend(body_spans);
    }
    let used: usize = spans
        .iter()
        .map(|span| UnicodeWidthStr::width(span.content.as_ref()))
        .sum();
    let gap = width.saturating_sub(used);
    if gap > 0 {
        spans.push(Span::styled(" ".repeat(gap), band));
    }
    Line::from(spans)
}

/// The request that opened the turn `message_index` belongs to, and the index just past its last
/// message. `None` means an assistant message with no request above it.
fn turn_span(session: &SessionView, message_index: usize) -> (Option<usize>, usize) {
    let start = session.messages[..=message_index]
        .iter()
        .rposition(|message| message.role == Role::User);
    let end = session.messages[message_index + 1..]
        .iter()
        .position(|message| message.role == Role::User)
        .map(|offset| message_index + 1 + offset)
        .unwrap_or(session.messages.len());
    (start, end)
}

/// A turn's answer: its last spoken words, and only when no tool call follows them. Speech that a
/// call came after was progress, and progress keeps its own name row.
fn turn_answer(
    session: &SessionView,
    start: Option<usize>,
    message_index: usize,
    end: usize,
) -> Option<(usize, usize)> {
    let from = start.map_or(message_index, |start| start + 1);
    let blocks: Vec<(usize, usize, &Block)> = (from..end)
        .flat_map(|index| {
            session.messages[index]
                .blocks
                .iter()
                .enumerate()
                .map(move |(block_index, block)| (index, block_index, block))
        })
        .collect();
    let last = blocks.iter().rposition(
        |(_, _, block)| matches!(block, Block::Text { text, .. } if !text.trim().is_empty()),
    )?;
    if blocks[last + 1..]
        .iter()
        .any(|(_, _, block)| matches!(block, Block::ToolCall { .. }))
    {
        return None;
    }
    Some((blocks[last].0, blocks[last].1))
}

/// The receipt a finished turn pinned to the message it ended with.
fn turn_receipt(session: &SessionView, end: usize) -> String {
    end.checked_sub(1)
        .filter(|&index| session.messages[index].role == Role::Assistant)
        .and_then(|index| session.turn_time(index))
        .filter(|ms| *ms > 0)
        .map(worked_clock)
        .unwrap_or_default()
}

fn push_assistant(
    lines: &mut Vec<Line<'static>>,
    message: &Message,
    message_index: usize,
    session: &SessionView,
    index: &ToolIndex,
    waiting: &HashSet<&str>,
    marks: &mut Vec<Mark>,
    width: usize,
    theme: &Theme,
    cache: &ConversationCache,
) {
    let (turn_start, turn_end) = turn_span(session, message_index);
    // One turn, one header. Every later assistant step of the same turn is a continuation of that
    // block, so it draws no second marker: the answer a fold leaves behind does not depend on which
    // step happened to carry it.
    let first = turn_start.is_none_or(|start| {
        !session.messages[start + 1..message_index]
            .iter()
            .any(|message| message.role == Role::Assistant)
    });
    let answer = turn_answer(session, turn_start, message_index, turn_end);
    // A turn whose last words are missing has no answer to fold down to: a tool-only turn (the
    // model reasoned, called a tool, and stopped) would collapse to a bare name row. It opens
    // instead, so the work it did stays readable.
    let has_answer = answer.is_some();
    let key = turn_start.map_or(ORPHAN_TURN, |start| (ACTIVITY_TURN, start));
    // An answer that opens the message can start on the marker row, the way the ask does, so a
    // plain exchange reads as two owned lines instead of a name row above an indented copy. A
    // folded turn has hidden the work that came before the answer, so nothing blocks it there.
    let folded = turn_is_folded(session, key, !has_answer);
    // A finished turn keeps its own receipt: the duration was pinned to the message it ended with
    // when the turn settled, so scrolling back still shows what each turn cost.
    let clock = if first {
        turn_receipt(session, turn_end)
    } else {
        String::new()
    };
    let answer_here = answer.filter(|(answer_message, _)| *answer_message == message_index);
    let lead = if first {
        answer_here
            .filter(|(_, block_index)| {
                folded || message.blocks[..*block_index].iter().all(draws_nothing)
            })
            .and_then(|(_, block_index)| message.blocks.get(block_index))
            .and_then(|block| match block {
                Block::Text { text, .. } => lead_line(text, width, theme, &clock, cache),
                _ => None,
            })
    } else {
        None
    };
    let (lead, tail) = match lead {
        Some((lead, tail)) => (Some(lead), tail),
        None => (None, None),
    };
    let ctx = TurnCtx {
        session,
        waiting,
        width,
        theme,
        answer,
        inline_answer: lead.is_some(),
        inline_tail: tail,
        cache,
    };
    let has_lead = lead.is_some();
    let folded = turn_is_folded(session, key, !has_answer);
    if first {
        push_turn_header(
            lines,
            marks,
            session,
            theme,
            width,
            lead,
            &clock,
            key,
            !has_answer,
        );
    }
    if folded {
        // The fold hides the work, never the answer: the one sentence a turn is worth reading
        // survives it. A committed turn used to draw itself in full whatever the chevron said, so
        // clicking the header changed the arrow and nothing else.
        if let Some((_, block_index)) = answer_here
            && let Some(Block::Text { text, .. }) = message.blocks.get(block_index)
        {
            match &ctx.inline_tail {
                Some(rest) => push_speech_after(lines, text, rest.clone(), width, theme, cache),
                None => push_speech(lines, text, width, theme, false, has_lead, cache),
            }
        }
        if ends_turn(session, message_index, turn_end) {
            lines.push(separator_line(width, theme));
        }
        return;
    }
    push_blocks(lines, marks, &ctx, index, message, message_index);
    if ends_turn(session, message_index, turn_end) {
        lines.push(separator_line(width, theme));
    }
}

/// Whether this is the last assistant step of its turn, so the rule under the turn is drawn once.
fn ends_turn(session: &SessionView, message_index: usize, turn_end: usize) -> bool {
    !session.messages[message_index + 1..turn_end]
        .iter()
        .any(|message| message.role == Role::Assistant)
}

/// What every row of a turn needs that does not change between rows: whose transcript it is, which
/// permission answers are outstanding, and the geometry it must fit. Bundled so the row emitters
/// read as `(lines, marks, context, ...)` instead of ten positional arguments.
struct TurnCtx<'a> {
    session: &'a SessionView,
    waiting: &'a HashSet<&'a str>,
    width: usize,
    theme: &'a Theme,
    /// Rendered bodies, shared by every row of the turn so each is parsed once per frame at most.
    cache: &'a ConversationCache,
    /// The block that is the turn's answer, which is the last thing it said. Everything the turn
    /// said before that was progress, and progress is labelled with the speaker's name.
    answer: Option<(usize, usize)>,
    /// Whether the header already carries the answer's first line, in which case the body starts one
    /// line down rather than repeating it.
    inline_answer: bool,
    /// What was left of that first line when it had to be cut to fit beside the receipt. It opens
    /// the body so not one word of the answer falls between the two rows.
    inline_tail: Option<Line<'static>>,
}

/// The body of one assistant message: what it thought, what it ran, and what it said.
///
/// This is the only place a turn's rows come from, so the list a turn draws has one order: the
/// blocks in the order the runtime recorded them.
fn push_blocks(
    lines: &mut Vec<Line<'static>>,
    marks: &mut Vec<Mark>,
    ctx: &TurnCtx<'_>,
    index: &ToolIndex,
    message: &Message,
    message_index: usize,
) {
    let (width, theme) = (ctx.width, ctx.theme);
    for (block_index, block) in message.blocks.iter().enumerate() {
        let key = (message_index, block_index);
        match block {
            Block::Text { text, .. } => {
                // The turn's last words are its answer, and the header above them already says who
                // is speaking, so the answer is drawn without a second name.
                let answer = ctx.answer == Some(key);
                let inline = answer && ctx.inline_answer;
                // The answer sits directly under the header that names the speaker, so repeating
                // the name there reads as a second agent joining. Speech between two tool rows
                // still needs it: without a name it looks like part of the tool's own output.
                if inline && let Some(rest) = &ctx.inline_tail {
                    push_speech_after(lines, text, rest.clone(), width, theme, ctx.cache);
                } else {
                    push_speech(lines, text, width, theme, !answer, inline, ctx.cache);
                }
            }
            Block::Reasoning { text, .. } => push_reasoning(
                lines,
                text,
                ctx.session.thought_expanded(key),
                key,
                marks,
                width,
                theme,
                ctx.cache,
            ),
            Block::ToolCall { call } => push_tool_row(
                lines,
                call,
                index.outcome(&call.id),
                awaiting_answer(ctx.waiting, call),
                ctx.session.tool_expanded(key),
                key,
                ctx.session,
                marks,
                width,
                theme,
                ctx.cache,
            ),
            Block::ToolResult {
                call, content, ok, ..
            } => {
                // The row above already renders this result; a paired block adds nothing.
                if !index.paired(call) {
                    let fold = payload_fold_key(call);
                    push_tool_payload(
                        lines,
                        marks,
                        content,
                        *ok,
                        fold,
                        ctx.session.tool_expanded(fold),
                        width,
                        theme,
                        indent::nested(indent::TURN),
                        ctx.cache,
                    );
                }
            }
            Block::Image { source, .. } => lines.push(image::line(source, theme)),
        }
    }
}

/// One turn, one list.
///
/// A turn's rows used to come from two places: the reports were dumped at the request line and the
/// assistant message drew itself below them with a heading of its own, so a turn that spoke between
/// two tools read as two answers. They are emitted here instead, in one pass, under one speaker
/// line. Reports go first because an activity carries no position among messages: it belongs to
/// the work that produced the text below it.
///
/// Returns whether it drew the speaker line, so the live stream does not draw a second one.
fn push_turn(
    lines: &mut Vec<Line<'static>>,
    marks: &mut Vec<Mark>,
    ctx: &TurnCtx<'_>,
    index: &ToolIndex,
    app: &App,
    activities: &[(usize, &Activity)],
    start: usize,
) -> bool {
    let turn = &ctx.session.messages[start + 1..];
    let live = ctx.session.busy()
        || ctx.session.streaming.is_some()
        || ctx.session.streaming_thought.is_some();
    // A turn with nothing to show yet draws nothing at all. The marker is a signature on words, so
    // printing it over an empty turn leaves a stray glyph under the request while the model is
    // still thinking — the row appears when the first row it could head appears.
    if activities.is_empty() && turn.iter().all(|message| message.blocks.is_empty()) {
        return false;
    }
    // The turn's answer is its last words, and only when nothing follows them: speech that a tool
    // call came after was progress, and progress keeps its own name row.
    let blocks: Vec<(usize, usize, &Block)> = turn
        .iter()
        .enumerate()
        .flat_map(|(offset, message)| {
            message
                .blocks
                .iter()
                .enumerate()
                .map(move |(block_index, block)| (start + 1 + offset, block_index, block))
        })
        .collect();
    let answer = blocks
        .iter()
        .rposition(
            |(_, _, block)| matches!(block, Block::Text { text, .. } if !text.trim().is_empty()),
        )
        .filter(|index| {
            !blocks[*index + 1..]
                .iter()
                .any(|(_, _, block)| matches!(block, Block::ToolCall { .. }))
        })
        .map(|index| (blocks[index].0, blocks[index].1));
    // A turn with no answer text has nothing a fold could leave behind, so it opens by default
    // rather than collapsing to a name row with the work invisible.
    let has_answer = answer.is_some();
    // A turn that has already stopped keeps the duration it was pinned with, even after the next
    // turn starts and the session clock moves on. The receipt is pinned to the message the turn
    // ended with, so it is looked up there — the same index `push_assistant` reads for a turn
    // further up the transcript. This turn is the last one, so it never passes through
    // `push_assistant` and would otherwise lose its receipt the moment the view is rebuilt.
    let ended = start + turn.len();
    let receipt = ctx
        .session
        .messages
        .get(ended)
        .filter(|message| message.role == Role::Assistant)
        .and_then(|_| ctx.session.turn_time(ended));
    let clock = match receipt {
        Some(ms) if ms > 0 && !ctx.session.busy() => worked_clock(ms),
        _ => turn_clock(ctx.session),
    };
    let lead = answer
        .filter(|position| {
            turn_is_folded(
                ctx.session,
                (ACTIVITY_TURN, start),
                ctx.session.busy() || !has_answer,
            ) || blocks
                .iter()
                .take_while(|(message, block, _)| (*message, *block) != *position)
                .all(|(_, _, block)| draws_nothing(block))
        })
        .and_then(|(message_index, block_index)| {
            turn.get(message_index - start - 1)
                .and_then(|message| message.blocks.get(block_index))
        })
        .and_then(|block| match block {
            Block::Text { text, .. } => lead_line(text, ctx.width, ctx.theme, &clock, ctx.cache),
            _ => None,
        });
    let (lead, tail) = match lead {
        Some((lead, tail)) => (Some(lead), tail),
        None => (None, None),
    };
    let ctx = TurnCtx {
        session: ctx.session,
        waiting: ctx.waiting,
        width: ctx.width,
        theme: ctx.theme,
        cache: ctx.cache,
        answer,
        inline_answer: lead.is_some(),
        inline_tail: tail,
    };
    // An empty buffer counts as no buffer. `StreamStarted` gives every turn a streaming buffer
    // before the model has produced a single token, so requiring `is_none()` here meant this row
    // could never be drawn at all. Nothing is drawn for that state: the header's clock is the only
    // thing a turn shows before its first token, and a placeholder row under it is noise.
    let has_lead = lead.is_some();
    let folded = push_turn_header(
        lines,
        marks,
        ctx.session,
        ctx.theme,
        ctx.width,
        lead,
        &clock,
        (ACTIVITY_TURN, start),
        ctx.session.busy() || !has_answer,
    );
    if folded {
        // The fold hides the work, never the answer: the turn's last spoken block is the one line
        // that survives, and it survives in full.
        if let Some((text, message_index, block_index)) = turn
            .iter()
            .enumerate()
            .filter(|(_, message)| message.role == Role::Assistant)
            .flat_map(|(offset, message)| {
                message.blocks.iter().enumerate().filter_map(
                    move |(block_index, block)| match block {
                        Block::Text { text, .. } if !text.trim().is_empty() => {
                            Some((text.as_str(), start + 1 + offset, block_index))
                        }
                        _ => None,
                    },
                )
            })
            .next_back()
        {
            let _ = (message_index, block_index);
            match &ctx.inline_tail {
                Some(rest) => {
                    push_speech_after(lines, text, rest.clone(), ctx.width, ctx.theme, ctx.cache);
                }
                None => push_speech(
                    lines, text, ctx.width, ctx.theme, false, has_lead, ctx.cache,
                ),
            }
        }
        lines.push(separator_line(ctx.width, ctx.theme));
        return true;
    }
    let mut drawn: HashSet<usize> = HashSet::new();
    for (offset, message) in turn.iter().enumerate() {
        let message_index = start + 1 + offset;
        match message.role {
            Role::Assistant => {
                push_blocks(lines, marks, &ctx, index, message, message_index);
            }
            // A tool message is the moment its call returned, so the row naming that call belongs
            // here — between the sentences that came before and after it — instead of in a block
            // at the top of the turn. This is what makes a turn read in the order it happened.
            Role::Tool => {
                for block in &message.blocks {
                    let Block::ToolResult {
                        call, content, ok, ..
                    } = block
                    else {
                        continue;
                    };
                    let activity = index.position(call).and_then(|position| {
                        activities
                            .iter()
                            .find(|(at, _)| *at == position)
                            .map(|(at, activity)| (*at, *activity))
                    });
                    if let Some((position, activity)) = activity {
                        push_activity(
                            lines,
                            app,
                            activity,
                            index,
                            ctx.session,
                            marks,
                            ctx.width,
                            ctx.theme,
                            position,
                            ctx.session.selected_activity,
                            ctx.cache,
                        );
                        drawn.insert(position);
                        continue;
                    }
                    let fold = payload_fold_key(call);
                    push_tool_payload(
                        lines,
                        marks,
                        content,
                        *ok,
                        fold,
                        ctx.session.tool_expanded(fold),
                        ctx.width,
                        ctx.theme,
                        indent::nested(indent::TURN),
                        ctx.cache,
                    );
                }
            }
            Role::System => push_system(
                lines,
                message,
                message_index,
                index,
                ctx.session,
                marks,
                ctx.width,
                ctx.theme,
                ctx.cache,
            ),
            // A request cannot follow the last request: it would have been the turn's start.
            Role::User => {}
        }
    }
    // Reports with no message of their own — a call still running, or a notice that is not a tool
    // — close the list so nothing the runtime reported is lost.
    for (position, activity) in activities {
        if drawn.contains(position) {
            continue;
        }
        // A call that already returned has a result message in the transcript, where its row was
        // drawn under the request that ran it. Drawing it again here would move an old receipt
        // under a new request.
        if activity
            .call
            .as_ref()
            .is_some_and(|call| index.result(call).is_some())
        {
            continue;
        }
        push_activity(
            lines,
            app,
            activity,
            index,
            ctx.session,
            marks,
            ctx.width,
            ctx.theme,
            *position,
            ctx.session.selected_activity,
            ctx.cache,
        );
    }
    // A live turn that has said nothing yet keeps its header and nothing else. The clock there is
    // the receipt that the request is in flight.
    if !live {
        lines.push(separator_line(ctx.width, ctx.theme));
    }
    true
}

/// The state word the header carries: working with a clock while the turn is live, done with the
/// time it took once it is not, and nothing at all for a turn that was never timed. The turn state
/// lives on the header and nowhere else, so the bottom of the screen never repeats it.
fn turn_clock(session: &SessionView) -> String {
    if session.busy() {
        // Tenths, not seconds: a clock that only moves once a second cannot be told from a frozen
        // one, and the operator's question here is whether anything is happening at all.
        format!(
            "Working · {:.1}s",
            session.turn_elapsed_ms_live() as f64 / 1000.0
        )
    } else if matches!(
        session.outcome,
        Some(vikram_runtime::types::TurnOutcome::Failed)
            | Some(vikram_runtime::types::TurnOutcome::Indeterminate)
    ) {
        // A failed turn has no receipt to give. `Worked · 1.4s` beside a red error reads as a
        // success with bad news; the error row is the receipt.
        String::new()
    } else if session.turn_elapsed_ms > 0 {
        worked_clock(session.turn_elapsed_ms)
    } else {
        String::new()
    }
}

/// `Worked · 2.31s` — what a finished turn cost, measured rather than rounded to whole seconds so
/// two turns in the same second still read apart.
fn worked_clock(ms: u64) -> String {
    format!("Worked · {:.2}s", ms as f64 / 1000.0)
}

/// `✻ how are you   Worked · 2.31s` — the marker row a turn's body hangs from, and the click target
/// that folds the whole turn away. One per turn, never per message, and the clock on it is the
/// answer to "how long has this been going".
///
/// Returns whether the operator has folded the turn, in which case only the answer is drawn.
fn push_turn_header(
    lines: &mut Vec<Line<'static>>,
    marks: &mut Vec<Mark>,
    session: &SessionView,
    theme: &Theme,
    width: usize,
    lead: Option<Line<'static>>,
    clock: &str,
    key: ThoughtKey,
    live: bool,
) -> bool {
    // A turn opens while it works, because that is where the progress is, and closes once it is
    // done, because a finished turn is one answer the operator wants to read. Touching the header
    // overrides both.
    let folded = turn_is_folded(session, key, live);
    let has_lead = lead.is_some();

    // A settled turn that failed has nothing to hang a header on: no answer, no clock. Drawing the
    // lone marker would leave a `*` above the error as if the model had spoken. OpenCode shows the
    // error by itself, and so does this. `live` is not consulted: a no-answer turn is passed as
    // live by its caller, and that is exactly the case this has to catch.
    if lead.is_none()
        && clock.is_empty()
        && matches!(
            session.outcome,
            Some(vikram_runtime::types::TurnOutcome::Failed)
                | Some(vikram_runtime::types::TurnOutcome::Indeterminate)
        )
    {
        return false;
    }

    // The turn wears the same marker a speech row does, so a transcript has one shape: a glyph,
    // then the cost of the turn against the right edge, because the receipt belongs to the answer
    // it ends rather than to the name that opened it.
    let marker = format!("{} ", theme.assistant_marker());
    let mut used = UnicodeWidthStr::width(marker.as_str());
    let mut spans = vec![Span::styled(marker.clone(), theme.title())];
    if let Some(lead) = lead {
        used += lead.width();
        spans.extend(lead.spans);
    }
    // The click target is the whole row as drawn — the answer, the gap and the receipt — so the
    // receipt is a fold control in its own right instead of a label beside one.
    let mut row_width = used;
    if !clock.is_empty() && live && !has_lead && session.busy() {
        // Nothing has been said yet, so the clock is the whole row. It sits beside the marker, where
        // the words will be: right-aligning it across an empty middle makes the row read as a
        // finished turn whose answer is missing. Once the turn stops, the same clock becomes the
        // receipt and moves to the edge it belongs on.
        used += UnicodeWidthStr::width(clock);
        row_width = used;
        spans.push(Span::styled(clock.to_string(), theme.muted()));
    } else if !clock.is_empty() {
        used += UnicodeWidthStr::width(clock);
        let gap = width.saturating_sub(used + 2).max(3);
        row_width = used + gap;
        spans.push(Span::raw(" ".repeat(gap)));
        spans.push(Span::styled(clock.to_string(), theme.muted()));
    }

    lines.push(Line::from(""));
    let row = lines.len();
    lines.push(Line::from(spans));
    // `fold_at` treats this as an exclusive width and subtracts one itself; storing width-1 here
    // subtracted it twice and left the last column dead to the mouse.
    marks.push((row, row_width as u16, key, false));
    folded
}

/// The row's fold arrow: open, or shut. Named rather than spelled at each call site because the
/// ascii fallback has to stay in step with it.
fn ellipsis_pointing(theme: &Theme, open: bool) -> &'static str {
    match (theme.ascii, open) {
        (true, true) => "v",
        (true, false) => ">",
        (false, true) => "▼",
        (false, false) => "▶",
    }
}

/// What the agent says mid-work, as a person would say it: the marker, then short lines.
///
/// Speech is never folded — it is the part of a turn the operator is meant to read — and it is
/// not a thought: nothing here is hidden reasoning.
///
/// `speaker` puts the marker on the first line of the speech instead of on a row above it. A
/// signature is a mark, not a name to print: the transcript says who is talking with one glyph,
/// and a row spent on a name is a row the operator could have spent reading.
fn push_speech(
    lines: &mut Vec<Line<'static>>,
    text: &str,
    width: usize,
    theme: &Theme,
    speaker: bool,
    skip_first: bool,
    cache: &ConversationCache,
) {
    if text.trim().is_empty() {
        return;
    }
    let inner = width.saturating_sub(indent::row(indent::TURN)).max(1);
    let prefix = indent::row_prefix(indent::TURN);
    for (index, line) in cache
        .markdown(text, inner, theme, None)
        .into_iter()
        .enumerate()
    {
        if skip_first && index == 0 {
            continue;
        }
        if speaker && index == 0 {
            lines.push(signed(line, theme));
        } else {
            lines.push(indent_line(line, &prefix));
        }
    }
}

/// What the model is saying while it is still saying it.
///
/// This is the one body in the transcript that changes between frames. It is rendered through the
/// throttle in [`ConversationCache::streaming`], so a burst of deltas inside one interval draws the
/// previous parse and the next tick catches up. Every committed message around it is a cache hit.
fn push_streaming_speech(
    lines: &mut Vec<Line<'static>>,
    text: &str,
    width: usize,
    theme: &Theme,
    cache: &ConversationCache,
) {
    if text.trim().is_empty() {
        return;
    }
    let inner = width.saturating_sub(indent::row(indent::TURN)).max(1);
    let prefix = indent::row_prefix(indent::TURN);
    for line in cache.streaming(text, inner, theme, Instant::now()) {
        lines.push(indent_line(line, &prefix));
    }
}

/// The marker riding the first line of what it marks, so one row carries both the signature and
/// the words. The gap after it is the body's own indent, which keeps the wrapped rows aligned
/// under the text rather than under the mark.
fn signed(line: Line<'static>, theme: &Theme) -> Line<'static> {
    let mut spans: Vec<Span<'static>> = Vec::with_capacity(line.spans.len() + 1);
    spans.push(Span::styled(
        format!("{} ", theme.assistant_marker()),
        theme.title(),
    ));
    spans.extend(line.spans);
    Line::from(spans)
}

/// Whether a block leaves no row behind. Reasoning that never produced a token is still recorded,
/// and a turn whose answer follows one can still hang that answer off the marker row.
fn draws_nothing(block: &Block) -> bool {
    match block {
        Block::Text { text, .. } | Block::Reasoning { text, .. } => text.trim().is_empty(),
        _ => false,
    }
}

/// Whether the turn is currently collapsed to its answer. Shared by the header, which draws the
/// state, and the callers, which need it before they decide what the header can wear.
fn turn_is_folded(session: &SessionView, key: ThoughtKey, live: bool) -> bool {
    session.turn_fold(key).unwrap_or(!live)
}

/// What a header can wear of the answer: the opening row of its markdown, cut so the receipt still
/// fits beside it, and the tail of that row when the cut left words behind. `None` when the answer
/// renders nothing or cannot spare a word, in which case the body keeps every row.
fn lead_line(
    text: &str,
    width: usize,
    theme: &Theme,
    clock: &str,
    cache: &ConversationCache,
) -> Option<(Line<'static>, Option<Line<'static>>)> {
    let inner = width.saturating_sub(indent::row(indent::TURN)).max(1);
    let first = cache
        .markdown(text, inner, theme, None)
        .into_iter()
        .next()?;
    let room = fit_room(theme, clock, width);
    if room < 8 {
        return None;
    }
    if first.width() <= room {
        return Some((first, None));
    }
    split_row(first, room).map(|(head, rest)| (head, Some(rest)))
}

/// The columns an answer may use on a header row: the transcript less the marker, the receipt and a
/// gap between the two.
fn fit_room(theme: &Theme, clock: &str, width: usize) -> usize {
    let marker = UnicodeWidthStr::width(theme.assistant_marker()) + 1;
    width.saturating_sub(marker + UnicodeWidthStr::width(clock) + 3)
}

/// Speak a text whose opening row already rides the header, starting from the words the header had
/// to leave behind. The leftover row is short, so the next rendered row is folded into it and the
/// pair is wrapped afresh: the body keeps filling the width instead of leaving a stub line under the
/// header.
fn push_speech_after(
    lines: &mut Vec<Line<'static>>,
    text: &str,
    beyond: Line<'static>,
    width: usize,
    theme: &Theme,
    cache: &ConversationCache,
) {
    if text.trim().is_empty() {
        return;
    }
    let inner = width.saturating_sub(indent::row(indent::TURN)).max(1);
    let prefix = indent::row_prefix(indent::TURN);
    let mut rendered = cache.markdown(text, inner, theme, None).into_iter();
    rendered.next();
    let rest: Vec<Line<'static>> = rendered.collect();
    let mut cells = cells_of(beyond);
    let mut consumed = 0;
    match whole_paragraph(&rest) {
        Some((joined, rows)) => {
            if let Some((_, style)) = joined.first() {
                cells.push((' ', *style));
                cells.extend(joined);
            }
            consumed = rows;
        }
        None => {
            if let Some(next) = rest.first() {
                cells.push((' ', Style::default()));
                cells.extend(cells_of(next.clone()));
                consumed = 1;
            }
        }
    }
    for line in wrap_cells(&cells, inner) {
        lines.push(indent_line(line, &prefix));
    }
    for line in rest.iter().skip(consumed) {
        lines.push(indent_line(line.clone(), &prefix));
    }
}

/// The rest of a wrapped paragraph as one run of cells, up to the first blank row, together with
/// the number of rows that run used up. Rows that were wrapped apart have to be joined before they
/// are wrapped again, or every cut lands on a row already cut once and the body comes out ragged.
fn whole_paragraph(rest: &[Line<'static>]) -> Option<(Vec<(char, Style)>, usize)> {
    let mut cells: Vec<(char, Style)> = Vec::new();
    for (index, line) in rest.iter().enumerate() {
        let row: Vec<(char, Style)> = cells_of(line.clone())
            .into_iter()
            .skip_while(|(ch, _)| ch.is_whitespace())
            .collect();
        if row.is_empty() {
            if index == 0 {
                return None;
            }
            return Some((cells, index));
        }
        if let Some((_, style)) = cells.last() {
            cells.push((' ', *style));
        }
        cells.extend(row);
    }
    Some((cells, rest.len()))
}

/// A row flattened to one styled cell per character, so a wrap can be recomputed across spans.
fn cells_of(line: Line<'static>) -> Vec<(char, Style)> {
    line.spans
        .into_iter()
        .flat_map(|span| {
            let style = span.style;
            span.content
                .chars()
                .map(move |ch| (ch, style))
                .collect::<Vec<_>>()
        })
        .collect()
}

/// Wrap styled cells at `width` columns, breaking on spaces and keeping each stretch of one style a
/// single span.
fn wrap_cells(cells: &[(char, Style)], width: usize) -> Vec<Line<'static>> {
    let mut rows = Vec::new();
    let mut start = 0usize;
    while start < cells.len() {
        let mut used = 0usize;
        let mut end = cells.len();
        let mut space = None;
        for (offset, (ch, _)) in cells[start..].iter().enumerate() {
            let columns = UnicodeWidthChar::width(*ch).unwrap_or(0);
            if used + columns > width {
                end = start + offset;
                break;
            }
            used += columns;
            if *ch == ' ' {
                space = Some(start + offset);
            }
        }
        if end == cells.len() {
            rows.push(row_from(&cells[start..]));
            break;
        }
        let cut = match space {
            Some(space) if space > start => space,
            _ => end.max(start + 1),
        };
        rows.push(row_from(&cells[start..cut]));
        start = cells[cut..]
            .iter()
            .position(|(ch, _)| *ch != ' ')
            .map_or(cells.len(), |offset| cut + offset);
    }
    rows
}

/// Cut a row at `room` columns, back to the last whole word, and report what was left over. A row
/// too wide for the header is not dropped: its opening rides the header and the rest opens the
/// body, so a long answer still starts on the line its speaker is named on.
fn split_row(line: Line<'static>, room: usize) -> Option<(Line<'static>, Line<'static>)> {
    let cells = cells_of(line);
    let mut used = 0usize;
    let over = cells
        .iter()
        .position(|(ch, _)| {
            used += UnicodeWidthChar::width(*ch).unwrap_or(0);
            used > room
        })
        .unwrap_or(cells.len());
    let cut = cells[..over]
        .iter()
        .rposition(|(ch, _)| *ch == ' ')
        .unwrap_or(over);
    let rest = cells[cut..]
        .iter()
        .copied()
        .skip_while(|(ch, _)| *ch == ' ')
        .collect::<Vec<_>>();
    if cut == 0 || rest.is_empty() {
        return None;
    }
    Some((row_from(&cells[..cut]), row_from(&rest)))
}

/// Rebuild a row from styled cells, keeping each stretch of one style as one span.
fn row_from(cells: &[(char, Style)]) -> Line<'static> {
    let mut spans: Vec<Span<'static>> = Vec::new();
    for (ch, style) in cells {
        match spans.last_mut() {
            Some(span) if span.style == *style => span.content.to_mut().push(*ch),
            _ => spans.push(Span::styled(ch.to_string(), *style)),
        }
    }
    Line::from(spans)
}

fn push_system(
    lines: &mut Vec<Line<'static>>,
    message: &Message,
    message_index: usize,
    index: &ToolIndex,
    session: &SessionView,
    marks: &mut Vec<Mark>,
    width: usize,
    theme: &Theme,
    cache: &ConversationCache,
) {
    lines.push(Line::from(""));
    lines.push(Line::styled(dim_label(theme, "system"), theme.muted()));
    for (block_index, block) in message.blocks.iter().enumerate() {
        let key = (message_index, block_index);
        match block {
            Block::Text { text, .. } => {
                push_message_body(lines, text, width, theme, Some(theme.muted()), cache)
            }
            Block::Reasoning { text, .. } => {
                push_reasoning(lines, text, false, key, marks, width, theme, cache)
            }
            Block::ToolCall { call } => push_tool_row(
                lines,
                call,
                index.outcome(&call.id),
                false,
                false,
                key,
                session,
                marks,
                width,
                theme,
                cache,
            ),
            Block::ToolResult {
                call, content, ok, ..
            } => {
                if !index.paired(call) {
                    let fold = payload_fold_key(call);
                    push_tool_payload(
                        lines,
                        marks,
                        content,
                        *ok,
                        fold,
                        session.tool_expanded(fold),
                        width,
                        theme,
                        indent::nested(indent::TURN),
                        cache,
                    );
                }
            }
            Block::Image { source, .. } => lines.push(image::line(source, theme)),
        }
    }
}

/// Results the transcript has no call for — a resumed session, or a tool the runtime answered on
/// its own. They have no row to hang from, so each gets one line of its own.
fn push_tool(
    lines: &mut Vec<Line<'static>>,
    message: &Message,
    index: &ToolIndex,
    session: &SessionView,
    marks: &mut Vec<Mark>,
    width: usize,
    theme: &Theme,
    cache: &ConversationCache,
) {
    for block in &message.blocks {
        match block {
            Block::ToolResult {
                call, content, ok, ..
            } => {
                if index.paired(call) || index.activity.contains_key(call) {
                    continue;
                }
                let fold = payload_fold_key(call);
                push_tool_payload(
                    lines,
                    marks,
                    content,
                    *ok,
                    fold,
                    session.tool_expanded(fold),
                    width,
                    theme,
                    indent::nested(indent::TURN),
                    cache,
                );
            }
            Block::Text { text, .. } | Block::Reasoning { text, .. } => {
                if !text.trim().is_empty() {
                    push_message_body(lines, text, width, theme, Some(theme.muted()), cache);
                }
            }
            Block::Image { source, .. } => lines.push(image::line(source, theme)),
            Block::ToolCall { call } => {
                let label = tool_label(call, theme);
                lines.push(Line::from(vec![
                    Span::raw(indent::row_prefix(indent::TURN)),
                    Span::styled(format!("{} ", theme.chevron()), theme.secondary()),
                    Span::styled(label.name, Style::default().fg(theme.tool)),
                ]));
            }
        }
    }
}

/// A call whose answer has not come back yet but which the host is holding a permission question
/// for. The row says `waiting` instead of spinning forever.
fn awaiting_answer(waiting: &HashSet<&str>, call: &vikram_contracts::ToolCall) -> bool {
    waiting.contains(call.name.as_str())
}

/// What a tool call is called on screen, split from what it was called with.
struct ToolLabel {
    name: String,
    detail: Option<String>,
}

/// One row per call.
///
/// The runtime's punctuation is not what a person reads: `web.search {"query": "news"}` is a
/// search for the news, and `fs.read {"path": "Cargo.toml"}` is reading that file. The arguments
/// become the sentence and the payload is folded behind the row, so a turn with four tools is
/// four lines rather than four screens.
fn push_tool_row(
    lines: &mut Vec<Line<'static>>,
    call: &vikram_contracts::ToolCall,
    outcome: Option<(&str, bool)>,
    waiting: bool,
    expanded: bool,
    key: ThoughtKey,
    session: &SessionView,
    marks: &mut Vec<Mark>,
    width: usize,
    theme: &Theme,
    cache: &ConversationCache,
) {
    let (glyph, style) = match outcome {
        Some((_, true)) => (theme.check().to_owned(), Style::default().fg(theme.tool)),
        Some((_, false)) => (theme.cross().to_owned(), Style::default().fg(theme.error)),
        None if waiting => (
            if theme.ascii { "!" } else { "⏸" }.to_owned(),
            Style::default().fg(theme.accent),
        ),
        None => (
            if theme.ascii { "->" } else { "→" }.to_owned(),
            theme.secondary(),
        ),
    };
    let label = tool_label(call, theme);
    let arrow = format!("{}{}", dot(theme), ellipsis_pointing(theme, expanded));
    let receipt = outcome.and_then(|(content, ok)| {
        payload::outcome_receipt(payload::kind_of(&call.name), content, ok, theme)
    });

    let mut spans = vec![
        Span::raw(indent::row_prefix(indent::TURN)),
        Span::styled(format!("{glyph} "), style),
        Span::styled(label.name, Style::default().fg(theme.text)),
    ];
    // The detail is the only elastic part of the row, so it is the part that gives way: at forty
    // columns an eighty-character argument used to push the fold arrow off the edge, leaving a row
    // that opens with nothing on it saying so.
    let used = indent::row(indent::TURN)
        + glyph.width()
        + 1
        + UnicodeWidthStr::width(spans[2].content.as_ref());
    let reserved = UnicodeWidthStr::width(arrow.as_str())
        + receipt
            .as_ref()
            .map(|receipt| UnicodeWidthStr::width(receipt.as_str()) + 2)
            .unwrap_or(0);
    let room = width.saturating_sub(used + reserved + 2);
    if let Some(detail) = label.detail
        && room >= 6
    {
        spans.push(Span::styled(
            format!("  {}", truncate(&detail, room, ellipsis(theme))),
            theme.muted(),
        ));
    }
    if let Some(receipt) = receipt {
        spans.push(Span::styled(
            format!("  {receipt}"),
            if outcome.is_some_and(|(_, ok)| ok) {
                Style::default().fg(theme.faint)
            } else {
                Style::default().fg(theme.error)
            },
        ));
    }
    if outcome.is_some() {
        // The arrow, not the word "click": a row that folds says so with the same mark the thought
        // rows use, so the operator learns one sign for "this opens" instead of reading the tail of
        // every line to find out which ones do.
        spans.push(Span::styled(arrow, Style::default().fg(theme.faint)));
    }
    // The whole row folds, not just its first few characters. The row ends by showing the arrow
    // that opens it, so a click that lands on that very mark has to work; marking only the label
    // made the affordance a lie down the whole right-hand side of the line.
    let row_width = spans
        .iter()
        .map(|span| UnicodeWidthStr::width(span.content.as_ref()))
        .sum::<usize>()
        .min(width);
    marks.push((lines.len(), row_width as u16, key, true));
    lines.push(Line::from(spans));

    if expanded && let Some((content, ok)) = outcome {
        let fold = payload_fold_key(&call.id);
        push_tool_payload(
            lines,
            marks,
            content,
            ok,
            fold,
            session.tool_expanded(fold),
            width,
            theme,
            indent::nested(indent::TURN),
            cache,
        );
    }
}

/// A tool row drawn from an activity instead of a call block.
fn push_activity_tool_row(
    lines: &mut Vec<Line<'static>>,
    activity: &Activity,
    content: &str,
    ok: bool,
    waiting: bool,
    expanded: bool,
    fold: ThoughtKey,
    session: &SessionView,
    key: ThoughtKey,
    marks: &mut Vec<Mark>,
    width: usize,
    theme: &Theme,
    cache: &ConversationCache,
) {
    let (glyph, style) = match activity.ok {
        Some(true) => (theme.check().to_owned(), Style::default().fg(theme.tool)),
        Some(false) => (theme.cross().to_owned(), Style::default().fg(theme.error)),
        None if waiting => (
            if theme.ascii { "!" } else { "⏸" }.to_owned(),
            Style::default().fg(theme.accent),
        ),
        None => (
            if theme.ascii { "->" } else { "→" }.to_owned(),
            theme.secondary(),
        ),
    };
    let label = tool_label_from_text(&activity.text, theme);
    let arrow = format!("{}{}", dot(theme), ellipsis_pointing(theme, expanded));
    let receipt = payload::outcome_receipt(
        payload::kind_of(activity_first_word(&activity.text)),
        content,
        ok,
        theme,
    );
    let mut spans = vec![
        Span::raw(indent::row_prefix(indent::TURN)),
        Span::styled(format!("{glyph} "), style),
        Span::styled(label.name, Style::default().fg(theme.text)),
    ];
    let used = indent::row(indent::TURN)
        + glyph.width()
        + 1
        + UnicodeWidthStr::width(spans[2].content.as_ref());
    let reserved = UnicodeWidthStr::width(arrow.as_str())
        + receipt
            .as_ref()
            .map(|receipt| UnicodeWidthStr::width(receipt.as_str()) + 2)
            .unwrap_or(0);
    let room = width.saturating_sub(used + reserved + 2);
    if let Some(detail) = label.detail
        && room >= 6
    {
        spans.push(Span::styled(
            format!("  {}", truncate(&detail, room, ellipsis(theme))),
            theme.muted(),
        ));
    }
    if let Some(receipt) = receipt {
        spans.push(Span::styled(
            format!("  {receipt}"),
            if ok {
                Style::default().fg(theme.faint)
            } else {
                Style::default().fg(theme.error)
            },
        ));
    }
    if !content.trim().is_empty() {
        // The arrow, not the word "click": a row that folds says so with the same mark the thought
        // rows use, so the operator learns one sign for "this opens" instead of reading the tail of
        // every line to find out which ones do.
        spans.push(Span::styled(arrow, Style::default().fg(theme.faint)));
    }
    // The whole row folds, not only its label: the row invites a click at its right-hand end, so
    // that is where the click has to be recognised.
    let row_width = spans
        .iter()
        .map(|span| UnicodeWidthStr::width(span.content.as_ref()))
        .sum::<usize>()
        .min(width);
    marks.push((lines.len(), row_width as u16, key, true));
    lines.push(Line::from(spans));
    if expanded {
        push_tool_payload(
            lines,
            marks,
            content,
            ok,
            fold,
            session.tool_expanded(fold),
            width,
            theme,
            indent::nested(indent::TURN),
            cache,
        );
    }
}

fn activity_first_word(text: &str) -> &str {
    text.split_whitespace().next().unwrap_or_default()
}

/// The same sentence `tool_label` builds, recovered from the activity text, which holds the tool
/// name followed by its arguments as `key=value` pairs.
fn tool_label_from_text(text: &str, theme: &Theme) -> ToolLabel {
    let mut parts = text.splitn(2, char::is_whitespace);
    let name = parts.next().unwrap_or_default();
    let rest = parts.next().unwrap_or_default().trim();
    let friendly = match name {
        "web.search" | "web_search" => "Web search",
        "fs.read" | "read_file" => "Read",
        "fs.edit" | "fs.write" => "Edited",
        "fs.delete" => "Deleted",
        "shell.run" | "shell" => "Ran",
        "skill" => "Skill",
        "ask_user" => "Asked",
        other => {
            let detail = if rest.is_empty() {
                None
            } else {
                Some(truncate(rest, ARGUMENT_CAP, ellipsis(theme)))
            };
            return ToolLabel {
                name: humanize(other),
                detail,
            };
        }
    };
    let detail = ["query", "q", "path", "file", "command", "cmd", "name"]
        .iter()
        .find_map(|key| {
            let needle = format!("{key}=");
            rest.find(&needle)
                .map(|at| rest[at + needle.len()..].trim())
                .filter(|value| !value.is_empty())
                .map(|value| truncate(value, ARGUMENT_CAP, ellipsis(theme)))
        })
        .map(|value| {
            if name.starts_with("web") {
                format!("\"{value}\"")
            } else {
                value
            }
        });
    ToolLabel {
        name: friendly.to_owned(),
        detail,
    }
}

fn tool_label(call: &vikram_contracts::ToolCall, theme: &Theme) -> ToolLabel {
    let arg = |keys: &[&str]| string_arg(&call.arguments, keys, ARGUMENT_CAP, ellipsis(theme));
    let (name, detail) = match call.name.as_str() {
        "web.search" | "web_search" => (
            "Web search".to_owned(),
            arg(&["query", "q"]).map(|query| format!("\"{query}\"")),
        ),
        "fs.read" | "read_file" => ("Read".to_owned(), arg(&["path", "file", "filename"])),
        "fs.edit" | "fs.write" => ("Edited".to_owned(), arg(&["path", "file"])),
        "fs.delete" => ("Deleted".to_owned(), arg(&["path", "file"])),
        "shell.run" | "shell" => ("Ran".to_owned(), arg(&["command", "cmd"])),
        "skill" => ("Skill".to_owned(), arg(&["name", "skill"])),
        "ask_user" => ("Asked".to_owned(), arg(&["question"])),
        other => {
            let summary = argument_summary(&call.arguments, ARGUMENT_CAP, ellipsis(theme));
            let detail = if summary.is_empty() {
                None
            } else {
                Some(summary)
            };
            (humanize(other), detail)
        }
    };
    ToolLabel { name, detail }
}

fn string_arg(
    arguments: &serde_json::Value,
    keys: &[&str],
    max: usize,
    suffix: &str,
) -> Option<String> {
    keys.iter().find_map(|key| {
        arguments
            .get(*key)
            .and_then(|value| value.as_str())
            .map(|value| truncate(value, max, suffix))
    })
}

fn humanize(name: &str) -> String {
    let spaced = name.replace(['.', '_'], " ");
    let mut characters = spaced.chars();
    match characters.next() {
        Some(first) => first.to_uppercase().chain(characters).collect(),
        None => spaced,
    }
}

/// The payload behind a tool row, shown only when that row is opened.
///
/// `column` is where the body starts, which [`indent::nested`] decides for every row that has one:
/// a payload is a block inside the row, so it steps in once rather than lining up with the row's
/// text.
///
/// A payload longer than [`TOOL_LINE_CAP`] keeps its first lines as a preview and puts the count and
/// the way through in a header row above them — the same door a reasoning block draws, in the same
/// words, so the operator learns one sign for "there is more behind this".
fn push_tool_payload(
    lines: &mut Vec<Line<'static>>,
    marks: &mut Vec<Mark>,
    content: &str,
    ok: bool,
    fold: ThoughtKey,
    open: bool,
    width: usize,
    theme: &Theme,
    column: usize,
    cache: &ConversationCache,
) {
    let inner = width.saturating_sub(column).max(1);
    let style = if ok {
        Style::default().fg(theme.tool)
    } else {
        Style::default().fg(theme.error)
    };
    let body = cache.markdown(content, inner, theme, Some(style));
    let total = body.len();
    let prefix = indent::spaces(column);
    if total <= TOOL_LINE_CAP {
        for line in body {
            lines.push(indent_line(line, &prefix));
        }
        return;
    }
    // Folded, the header counts what is still hidden; open, it states the whole length. Either way
    // the arrow says which way the next press goes.
    let hidden = total - TOOL_LINE_CAP;
    let label = if open {
        format!(
            "{arrow} payload ({total} {noun})",
            arrow = ellipsis_pointing(theme, true),
            noun = line_noun(total)
        )
    } else {
        format!(
            "{arrow} payload ({hidden} more {noun})",
            arrow = ellipsis_pointing(theme, false),
            noun = line_noun(hidden)
        )
    };
    let row_width = (column + label.width()).min(width);
    marks.push((lines.len(), row_width as u16, fold, true));
    lines.push(Line::from(vec![
        Span::raw(prefix.clone()),
        Span::styled(label, Style::default().fg(theme.faint)),
    ]));
    for line in body
        .into_iter()
        .take(if open { total } else { TOOL_LINE_CAP })
    {
        lines.push(indent_line(line, &prefix));
    }
}

/// A thinking block, folded to the one row it should have taken in the first place.
///
/// Reasoning is the longest and least actionable text in a transcript, so it does not get to push
/// the answer off the screen. Folded, the row is `▶ Thinking` and nothing else; the body is one
/// keystroke (`Ctrl+T`) or one click away. OpenCode labels the same row Thinking, so the two
/// interfaces agree on what the dim line is. Nothing is discarded: the text stays on the message
/// either way.
fn push_reasoning(
    lines: &mut Vec<Line<'static>>,
    text: &str,
    expanded: bool,
    key: ThoughtKey,
    marks: &mut Vec<Mark>,
    width: usize,
    theme: &Theme,
    cache: &ConversationCache,
) {
    if text.trim().is_empty() {
        return;
    }
    let arrow = ellipsis_pointing(theme, expanded);
    let label = format!("{arrow} Thinking");
    // The whole row opens the block: a count is a door, and a door drawn narrower than the row it
    // sits on is a lie about where it can be pressed.
    let row_width = (indent::row(indent::TURN) + label.width()).min(width);
    marks.push((lines.len(), row_width as u16, key, false));
    lines.push(Line::from(vec![
        Span::raw(indent::row_prefix(indent::TURN)),
        Span::styled(label, Style::default().fg(theme.accent_dim)),
    ]));
    if expanded {
        let column = indent::body(indent::TURN, arrow);
        let prefix = indent::spaces(column);
        for line in cache.markdown(text, width.saturating_sub(column).max(1), theme, None) {
            lines.push(indent_line(line, &prefix));
        }
    }
}

fn push_tool_call(
    lines: &mut Vec<Line<'static>>,
    call: &vikram_contracts::ToolCall,
    width: usize,
    theme: &Theme,
) {
    let bullet = if theme.ascii { "-" } else { "·" };
    lines.push(Line::from(vec![
        Span::raw(indent::row_prefix(indent::TURN)),
        Span::styled(format!("{bullet} "), theme.muted()),
        Span::styled("tool call", theme.secondary()),
        Span::styled(format!("  {}", call.name), Style::default().fg(theme.tool)),
    ]));

    let summary = argument_summary(&call.arguments, ARGUMENT_CAP, ellipsis(theme));
    if !summary.is_empty() {
        let column = indent::body(indent::TURN, bullet);
        let prefix = indent::spaces(column);
        for line in
            markdown::wrap_plain(&summary, width.saturating_sub(column).max(1), theme.muted())
        {
            lines.push(indent_line(line, &prefix));
        }
    }
}

// ---------------------------------------------------------------------------
// activity
// ---------------------------------------------------------------------------

fn push_activity(
    lines: &mut Vec<Line<'static>>,
    app: &App,
    activity: &Activity,
    tool_index: &ToolIndex,
    session: &SessionView,
    marks: &mut Vec<Mark>,
    width: usize,
    theme: &Theme,
    position: usize,
    selected_activity: Option<usize>,
    cache: &ConversationCache,
) {
    // A tool that already has a call block in the transcript is drawn there, as one row. Its
    // activity line is the same event a second time, so it is dropped rather than repeated.
    if let Some(call) = &activity.call {
        if tool_index.paired(call) {
            return;
        }
        // The activity IS the call: the runtime never stores a `ToolCall` block, so this row is
        // the only place a real turn can say what ran. It draws once, with its payload folded.
        if activity.kind == ActivityKind::Tool {
            let key = (ACTIVITY_TOOL, position);
            // The row draws what the runtime actually reported for this call: its arguments, its
            // output, how long it took. When that report exists it is the whole row.
            if let Some(payload) = session.payload(Some(call)) {
                let waiting = app
                    .approvals
                    .iter()
                    .any(|prompt| prompt.verb == activity_first_word(&activity.text));
                payload::push_row(
                    lines,
                    marks,
                    payload::Row {
                        payload,
                        key,
                        fold: payload_fold_key(call),
                        position,
                        open: session.tool_expanded(key),
                        ok: activity.ok,
                        waiting,
                        width,
                        session,
                        theme,
                    },
                );
                return;
            }
            if let Some((content, ok)) = tool_index.result(call) {
                let key = (ACTIVITY_TOOL, position);
                let waiting = app
                    .approvals
                    .iter()
                    .any(|prompt| prompt.verb == activity_first_word(&activity.text));
                push_activity_tool_row(
                    lines,
                    activity,
                    content,
                    ok,
                    waiting,
                    session.tool_expanded(key),
                    payload_fold_key(call),
                    session,
                    key,
                    marks,
                    width,
                    theme,
                    cache,
                );
                return;
            }
        }
    }
    let selected = selected_activity == Some(position);
    let toggle = if activity.expanded {
        if theme.ascii { "v" } else { "▼" }
    } else {
        if theme.ascii { ">" } else { "▶" }
    };

    // Distinct rendering for file edits / deletes emitted as "fs.edit" / "fs.delete" tools.
    if activity.kind == ActivityKind::Tool
        && (activity.text.starts_with("fs.edit") || activity.text.starts_with("fs.delete"))
        && activity.ok != Some(false)
    {
        push_fs_activity(lines, app, activity, width, theme, toggle, selected);
        return;
    }

    // Tool activities render with a toggle indicator; other kinds keep their status glyph.
    let (glyph, style) = match activity.kind {
        ActivityKind::Tool => match activity.ok {
            // Running: the approved thinking animation, in the accent colour.
            None => (
                app.thinking_frame().to_owned(),
                Style::default().fg(theme.accent),
            ),
            Some(true) => (theme.check().to_owned(), theme.secondary()),
            Some(false) => (theme.cross().to_owned(), Style::default().fg(theme.error)),
        },
        ActivityKind::Notice => (theme.bullet().to_owned(), theme.secondary()),
        // A recovered error stays in the transcript as an error, but dimmed: the failure
        // happened, and the suffix on its text says it no longer stands.
        ActivityKind::Error if activity.recovered() => (theme.cross().to_owned(), theme.muted()),
        ActivityKind::Error => (theme.cross().to_owned(), Style::default().fg(theme.error)),
        ActivityKind::Agent => (theme.subagents_glyph().to_owned(), theme.secondary()),
    };

    // One row, one prefix. The fold mark that opens the row rides at the end of its first line —
    // where every other folding row in the transcript keeps it — so the glyph and the text after it
    // land in the same columns as a tool call's whether this row can fold or not. Leading the row
    // with the mark was what pushed activity rows two columns right of the tool rows beside them.
    let is_tool = activity.kind == ActivityKind::Tool;
    let column = indent::body(indent::TURN, &glyph);
    let mark = if is_tool {
        format!("  {toggle}")
    } else {
        String::new()
    };
    let inner = width.saturating_sub(column + mark.width()).max(1);
    let mut wrapped = markdown::wrap_plain(&activity.text, inner, style).into_iter();

    let mut spans = vec![
        Span::styled(row_gutter(selected), theme.muted()),
        Span::styled(glyph.clone(), style),
    ];
    match wrapped.next() {
        Some(first) => {
            spans.push(Span::raw(" "));
            spans.extend(first.spans);
            if !mark.is_empty() {
                spans.push(Span::styled(mark, Style::default().fg(theme.accent)));
            }
            lines.push(Line::from(spans));
        }
        None => {
            lines.push(Line::from(spans));
            return;
        }
    }

    // Collapsed: the glance stops at the first line. Expanded: reveal every wrapped line so the
    // toggle (▶/▼) actually changes what the operator sees, each one starting under the text of the
    // first so a wrapped row still reads as one row. An error is never folded: half a failure
    // message is worse than none, and the URL or cause usually lives on the second line.
    if activity.expanded || activity.kind == ActivityKind::Error {
        let prefix = indent::spaces(column);
        for line in wrapped {
            lines.push(indent_line(line, &prefix));
        }
    }
}

/// Render an `fs.edit` / `fs.delete` activity with a distinct first line.
fn push_fs_activity(
    lines: &mut Vec<Line<'static>>,
    _app: &App,
    activity: &Activity,
    width: usize,
    theme: &Theme,
    toggle: &str,
    selected: bool,
) {
    let is_edit = activity.text.starts_with("fs.edit");
    let label = if is_edit { "Edited" } else { "Deleted" };
    let path = extract_file_path(&activity.text).unwrap_or_default();

    let style = match activity.ok {
        None => Style::default().fg(theme.accent),
        Some(true) => theme.secondary(),
        Some(false) => Style::default().fg(theme.error),
    };

    // The same prefix every other row of the turn wears: the indent, then the glyph, then the text.
    // The fold mark trails the line so this row's glyph sits in the column of a tool call's.
    let glyph = fs_glyph(theme);
    let column = indent::body(indent::TURN, glyph);
    lines.push(Line::from(vec![
        Span::styled(row_gutter(selected), theme.muted()),
        Span::styled(format!("{glyph} "), style),
        Span::styled(format!("{label} {path}"), style),
        Span::styled(format!("  {toggle}"), Style::default().fg(theme.accent)),
    ]));

    // Expanded: show the full content (diff / deleted content).
    if !activity.expanded {
        return;
    }

    // The summary after the " · " separator.
    let summary = activity
        .text
        .split_once('·')
        .map(|(_, rest)| rest.trim().to_owned())
        .unwrap_or_default();
    let prefix = indent::spaces(column);

    if is_edit {
        if !summary.is_empty() {
            let inner = width.saturating_sub(column).max(1);
            for line in markdown::wrap_plain(&summary, inner, style) {
                lines.push(indent_line(line, &prefix));
            }
        }
    } else {
        // Extract the deleted content (after the "--- deleted content ---" marker).
        let content = if let Some(idx) = summary.find("--- deleted content ---") {
            let after = &summary[idx + "--- deleted content ---".len()..];
            after.trim_start_matches('\n').to_owned()
        } else {
            String::new()
        };
        let content_lines: Vec<&str> = content.lines().collect();
        let cap = 10usize;
        let total = content_lines.len();
        for line in content_lines.into_iter().take(cap) {
            lines.push(Line::styled(format!("{prefix}{line}"), style));
        }
        if total > cap {
            lines.push(Line::styled(
                format!("{prefix}{} ({} more lines)", ellipsis(theme), total - cap),
                theme.muted(),
            ));
        }
    }
}

// ---------------------------------------------------------------------------
// helpers
// ---------------------------------------------------------------------------

/// A message body: what a message says, drawn one step in from the label that names it.
///
/// `style` overrides the markdown renderer's own colours when the whole body is tinted — a system
/// note or a tool result — and is `None` for speech, whose inline styling is the markdown's.
fn push_message_body(
    lines: &mut Vec<Line<'static>>,
    text: &str,
    width: usize,
    theme: &Theme,
    style: Option<Style>,
    cache: &ConversationCache,
) {
    let column = indent::row(indent::TURN);
    let prefix = indent::spaces(column);
    let inner = width.saturating_sub(column).max(1);
    for line in cache.markdown(text, inner, theme, style) {
        lines.push(indent_line(line, &prefix));
    }
}

/// One quiet rule where the context was folded. The summary itself is the model's working note —
/// a human who wants the conversation it replaced reads `/history`, not the checkpoint.
fn push_context_fold(
    lines: &mut Vec<Line<'static>>,
    message: &Message,
    width: usize,
    theme: &Theme,
) {
    let folded = vikram_runtime::compaction::fold_counts(message)
        .map(|(folded, _, _)| folded)
        .unwrap_or(0);
    let label = match folded {
        0 => "earlier messages folded".to_owned(),
        1 => "1 earlier message folded".to_owned(),
        folded => format!("{folded} earlier messages folded"),
    };
    let rule = theme.separator();
    let full = format!("{rule}{rule} {label} · /history {rule}{rule}");
    let line = if UnicodeWidthStr::width(full.as_str()) <= width {
        full
    } else {
        format!("{label} · /history")
    };
    lines.push(Line::from(""));
    lines.push(Line::styled(line, theme.muted()));
}

fn separator_line(width: usize, theme: &Theme) -> Line<'static> {
    Line::styled(
        theme.separator().repeat(width.clamp(1, SEPARATOR_CAP)),
        theme.frame(),
    )
}

/// `· system` in Unicode, plain `system` where the terminal cannot draw the dot.
fn dim_label(theme: &Theme, name: &str) -> String {
    if theme.ascii {
        name.to_owned()
    } else {
        format!("{} {name}", theme.bullet())
    }
}

fn ellipsis(theme: &Theme) -> &'static str {
    if theme.ascii { "..." } else { "…" }
}

/// One line or several, in the transcript's own words.
fn line_noun(count: usize) -> &'static str {
    if count == 1 { "line" } else { "lines" }
}

/// The dot between a row and its fold mark: a middle dot, or the dash an ASCII terminal has.
fn dot(theme: &Theme) -> &'static str {
    if theme.ascii { " - " } else { " · " }
}

/// The run of columns every row of a turn starts with.
///
/// The indent and the selection cursor are the same columns: a cursor that pushed the row it sits
/// on one step sideways would break the alignment the indent exists to keep, so it *is* the indent
/// when the operator has walked to that row.
fn row_gutter(selected: bool) -> String {
    let width = indent::row(indent::TURN);
    if selected && width > 0 {
        format!(">{}", indent::spaces(width - 1))
    } else {
        indent::spaces(width)
    }
}

/// The arrow an `fs.edit` / `fs.delete` row opens with, in the same ascii-safe form as the rest.
fn fs_glyph(theme: &Theme) -> &'static str {
    if theme.ascii { "->" } else { "→" }
}

/// Put `prefix` in front of a line the renderer already built.
fn indent_line(line: Line<'static>, prefix: &str) -> Line<'static> {
    let mut spans: Vec<Span<'static>> = Vec::with_capacity(line.spans.len() + 1);
    spans.push(Span::raw(prefix.to_owned()));
    spans.extend(line.spans);
    Line::from(spans)
}

/// A compact one-line rendering of a tool call's arguments.
///
/// `arguments` is a JSON value; the exact type is not named here so this stays a formatting
/// concern and the crate needs no JSON dependency of its own.
fn argument_summary(arguments: &impl std::fmt::Display, max: usize, suffix: &str) -> String {
    let raw = arguments.to_string();
    let compact = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if compact.is_empty() || matches!(compact.as_str(), "null" | "{}" | "[]") {
        return String::new();
    }
    truncate(&compact, max, suffix)
}

fn truncate(text: &str, max: usize, suffix: &str) -> String {
    if text.width() <= max {
        return text.to_owned();
    }
    let budget = max.saturating_sub(suffix.width());
    let mut out = String::new();
    let mut used = 0usize;
    for ch in text.chars() {
        let cell = ch.width().unwrap_or(0);
        if used + cell > budget {
            break;
        }
        used += cell;
        out.push(ch);
    }
    out.push_str(suffix);
    out
}

fn clamp_u16(value: usize) -> u16 {
    u16::try_from(value).unwrap_or(u16::MAX)
}

/// Extract the file path from an activity text of the form
/// "fs.edit · {summary}" or "fs.delete · {summary}".
pub fn extract_file_path(text: &str) -> Option<String> {
    let summary = text
        .split_once('·')
        .map(|(_, rest)| rest.trim())
        .unwrap_or("");
    let rest = if text.trim_start().starts_with("fs.edit") {
        summary.strip_prefix("edited ")?
    } else if text.trim_start().starts_with("fs.delete") {
        summary.strip_prefix("deleted ")?
    } else {
        return None;
    };
    if text.trim_start().starts_with("fs.edit") {
        // path runs up to the ": old -> new bytes" suffix
        if let Some(idx) = rest.find(": ") {
            Some(rest[..idx].to_owned())
        } else {
            Some(rest.to_owned())
        }
    } else {
        // path runs up to the first newline (or end)
        Some(rest.split('\n').next().unwrap_or(rest).to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::Streaming;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use vikram_contracts::{SessionId, ToolCall, ToolCallId, Trust, TurnId};
    use vikram_runtime::types::{SessionSnapshot, TurnState};

    fn sample_session() -> SessionView {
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

    #[test]
    fn a_queued_follow_up_is_visible_before_its_turn_starts() {
        let app = App::new(false);
        let theme = Theme::new(false);
        let mut session = sample_session();
        session.queue = vec!["build me a cli that tails logs".into()];
        let lines = conversation_lines_with_hits(&app, &session, 76, &theme).0;
        let rendered = lines.iter().map(text_of).collect::<Vec<_>>().join("\n");
        assert!(
            rendered.contains("build me a cli that tails logs"),
            "the queued words must stay on screen: {rendered}"
        );
        assert!(rendered.contains("queued"), "got {rendered}");
    }

    #[test]
    fn a_context_fold_draws_a_quiet_divider_not_the_internal_summary() {
        let app = App::new(false);
        let theme = Theme::new(false);
        let mut session = sample_session();
        session.messages.push(Message::system(
            "[VIKRAM context summary] 6 earlier messages folded; the 12 most recent are \
             verbatim below. Originals are durable in the journal through seq 62 and can be \
             re-read.\n\
             SUMMARY DEGRADED (model summarizer unavailable) — verify file contents\n\
             ### Work completed\ninternal note the operator should not be shown",
        ));
        session.messages.push(Message::user("hello"));

        let lines = conversation_lines_with_hits(&app, &session, 76, &theme).0;
        let rendered = lines.iter().map(text_of).collect::<Vec<_>>().join("\n");

        assert!(rendered.contains("6 earlier messages folded"), "{rendered}");
        assert!(rendered.contains("/history"), "{rendered}");
        assert!(
            !rendered.contains("internal note the operator should not be shown"),
            "the model's checkpoint body belongs behind /history: {rendered}"
        );
        assert!(!rendered.contains("SUMMARY DEGRADED"), "{rendered}");
        assert!(
            rendered.contains("hello"),
            "the turn still renders: {rendered}"
        );
    }

    #[test]
    fn several_queued_follow_ups_are_numbered_in_run_order() {
        let app = App::new(false);
        let theme = Theme::new(false);
        let mut session = sample_session();
        session.queue = vec!["first wait".into(), "second wait".into()];
        let lines = conversation_lines_with_hits(&app, &session, 76, &theme).0;
        let rendered = lines.iter().map(text_of).collect::<Vec<_>>().join("\n");
        let first = rendered.find("first wait").expect("first queued row");
        let second = rendered.find("second wait").expect("second queued row");
        assert!(first < second, "run order is the queue order: {rendered}");
        assert!(rendered.contains("1/2 queued"), "got {rendered}");
        assert!(rendered.contains("2/2 queued"), "got {rendered}");
    }

    #[test]
    fn an_empty_queue_adds_no_row() {
        let app = App::new(false);
        let theme = Theme::new(false);
        let session = sample_session();
        let lines = conversation_lines_with_hits(&app, &session, 76, &theme).0;
        let rendered = lines.iter().map(text_of).collect::<Vec<_>>().join("\n");
        assert!(!rendered.contains("queued"), "got {rendered}");
    }

    #[test]
    fn a_steer_instruction_stays_visible_until_it_is_injected() {
        let app = App::new(false);
        let theme = Theme::new(false);
        let mut session = sample_session();
        session.steer_text = Some("stop refactoring and fix the failing test".into());
        let lines = conversation_lines_with_hits(&app, &session, 76, &theme).0;
        let rendered = lines.iter().map(text_of).collect::<Vec<_>>().join("\n");
        assert!(
            rendered.contains("stop refactoring and fix the failing test"),
            "the steered words must stay on screen: {rendered}"
        );
        assert!(rendered.contains("steering"), "got {rendered}");
    }

    fn text_of(line: &Line<'_>) -> String {
        line.spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect()
    }

    /// A finished turn starts folded, so a test that wants to read a turn's work has to open it the
    /// way the operator would. The keys are discovered from a first render.
    fn open_turns(session: &mut SessionView) {
        let app = App::new(false);
        let theme = Theme::new(false);
        let marks = conversation_lines_with_hits(&app, session, 76, &theme).1;
        for (_, _, key, _) in marks {
            if key.0 == ACTIVITY_TURN {
                session.thought_folds.insert(key, false);
            }
        }
    }

    fn shown(
        app: &App,
        session: &mut SessionView,
        width: usize,
        theme: &Theme,
    ) -> Vec<Line<'static>> {
        open_turns(session);
        conversation_lines(app, session, width, theme)
    }

    fn transcript(lines: &[Line<'_>]) -> Vec<String> {
        lines.iter().map(text_of).collect()
    }

    /// The columns a rendered row occupies before its first glyph.
    ///
    /// A row the operator has walked to spends its indent on the selection cursor instead of
    /// spaces, so this counts spaces rather than measuring the gutter.
    fn lead(row: &str) -> usize {
        row.chars().take_while(|ch| *ch == ' ').count()
    }

    /// The glyph a row opens with: the first word after the row's indent, or after the selection
    /// cursor that stands in the indent's place.
    fn glyph_of(row: &str) -> &str {
        let rest = row.trim_start_matches(' ');
        rest.strip_prefix('>')
            .map(str::trim_start)
            .unwrap_or(rest)
            .split_whitespace()
            .next()
            .unwrap_or_default()
    }

    /// The column a row's glyph sits in, cursor or no cursor.
    fn glyph_column(row: &str) -> usize {
        row.find(glyph_of(row)).unwrap_or_default()
    }

    /// The column the text after a row's glyph starts at.
    fn text_column(row: &str) -> usize {
        glyph_column(row) + glyph_of(row).width() + 1
    }

    /// What a row at a turn's depth opens with: the indent, the glyph, and the space after it.
    ///
    /// Written out rather than derived from the row, because a renderer that put anything else in
    /// front of the glyph would still have a first word for [`glyph_of`] to find.
    fn opens_with(glyph: &str) -> String {
        format!("{}{glyph} ", indent::row_prefix(indent::TURN))
    }

    /// A crude clock detector: two digits, a colon, two digits.
    fn looks_like_a_clock(text: &str) -> bool {
        let chars: Vec<char> = text.chars().collect();
        chars.windows(5).any(|window| {
            window[0].is_ascii_digit()
                && window[1].is_ascii_digit()
                && window[2] == ':'
                && window[3].is_ascii_digit()
                && window[4].is_ascii_digit()
        })
    }

    fn assert_no_timestamps(lines: &[String]) {
        for line in lines {
            assert!(!looks_like_a_clock(line), "timestamp-like text: {line:?}");
            assert!(!line.contains("[1"), "bracketed index-like text: {line:?}");
        }
    }

    #[test]
    fn an_empty_session_renders_no_fabricated_welcome() {
        let app = App::new(false);
        let mut session = sample_session();
        let theme = Theme::new(false);
        let lines = transcript(&shown(&app, &mut session, 76, &theme));
        assert!(lines.is_empty(), "expected no lines, got {lines:?}");
    }

    #[test]
    fn user_and_assistant_messages_are_labelled_without_timestamps() {
        let app = App::new(false);
        let mut session = sample_session();
        session.messages.push(Message::user("hello there"));
        session.messages.push(Message::text(
            Role::Assistant,
            "Hi. Here is **bold** and `code`.\n\n- one\n- two",
            Trust::Host,
        ));
        let theme = Theme::new(false);
        let lines = transcript(&shown(&app, &mut session, 76, &theme));
        let all = lines.join("\n");

        assert!(all.contains("❯ hello there"), "user row missing: {all}");
        assert!(
            all.contains("✻ Hi. Here is bold and code."),
            "assistant label missing: {all}"
        );
        assert!(!all.contains("Welcome, sir!"), "welcome leaked: {all}");
        assert!(all.contains("hello there"));
        assert!(all.contains("bold") && !all.contains('*'));
        assert!(all.contains("• one") && all.contains("• two"));
        assert!(all.contains('─'), "separator missing under the user turn");
        assert_no_timestamps(&lines);

        // The ask wears one filled band edge to edge: the text, the prompt glyph and the padding all
        // carry the band colour, so the row reads as one owned strip.
        let raw = shown(&app, &mut session, 76, &theme);
        let row = raw
            .iter()
            .find(|line| line.spans.first().is_some_and(|span| span.content == " "))
            .expect("user row missing");
        let filled: usize = row
            .spans
            .iter()
            .map(|span| UnicodeWidthStr::width(span.content.as_ref()))
            .sum();
        assert_eq!(filled, 76, "the band must span the transcript");
        for span in &row.spans {
            assert_eq!(
                span.style.bg,
                Some(theme.prompt_band),
                "unfilled span in the ask row: {:?}",
                span.content
            );
        }
    }

    #[test]
    fn ascii_mode_uses_ascii_labels() {
        let app = App::new(true);
        let mut session = sample_session();
        session.messages.push(Message::user("hello"));
        let theme = Theme::new(true);
        let all = transcript(&shown(&app, &mut session, 60, &theme)).join("\n");
        assert!(all.contains("> hello"), "ascii user row missing: {all}");
        assert!(!all.contains('❯'));
        assert!(!all.contains('░'));
        assert!(!all.contains('─'));
    }

    #[test]
    fn a_system_message_and_an_orphan_result_render_dim_and_indented() {
        let app = App::new(false);
        let mut session = sample_session();
        session.messages.push(Message::system("policy loaded"));
        let content = (0..30)
            .map(|index| format!("row {index}"))
            .collect::<Vec<_>>()
            .join("\n");
        session
            .messages
            .push(Message::tool_result(ToolCallId::generate(), content, false));
        let theme = Theme::new(false);
        let lines = shown(&app, &mut session, 76, &theme);
        let all = transcript(&lines).join("\n");

        assert!(all.contains("· system"), "system label missing: {all}");
        assert!(
            !all.contains("· tool"),
            "a result with no call must not reopen the old tool heading: {all}"
        );
        assert!(all.contains("policy loaded"));
        assert!(all.contains("(18 more lines)"), "cap missing: {all}");
        assert!(all.contains("row 0"));

        // The failed tool result is tinted with the error colour, not the tool colour.
        let row = lines
            .iter()
            .find(|line| text_of(line).contains("row 0"))
            .expect("tool line missing");
        assert!(
            row.spans
                .iter()
                .any(|span| span.style.fg == Some(theme.error))
        );
    }

    #[test]
    fn streaming_shows_the_text_and_the_thinking_frame() {
        let app = App::new(false);
        let mut session = sample_session();
        session.streaming = Some(Streaming {
            turn: TurnId::generate(),
            text: "partial answer".into(),
        });
        session.turn = TurnState::Streaming;
        session.activity.push(Activity {
            kind: ActivityKind::Tool,
            text: "shell · ls".into(),
            call: None,
            ok: None,
            expanded: false,
        });
        let theme = Theme::new(false);
        let lines = transcript(&shown(&app, &mut session, 76, &theme));
        let all = lines.join("\n");

        assert!(all.contains("partial answer"), "stream text missing: {all}");
        assert!(all.contains("Working"), "working line missing: {all}");
        assert!(
            all.contains(theme.assistant_marker()),
            "stream marker missing: {all}"
        );
        assert!(
            all.contains(app.thinking_frame().to_owned().as_str()),
            "thinking frame missing: {all}"
        );
        assert!(all.contains("shell"), "activity missing: {all}");
        assert!(!all.contains("Welcome, sir!"));
        assert_no_timestamps(&lines);
    }

    #[test]
    fn completed_and_failed_activity_use_their_glyphs() {
        let app = App::new(false);
        let mut session = sample_session();
        session.messages.push(Message::user("go"));
        session.activity.push(Activity {
            kind: ActivityKind::Tool,
            text: "shell · ls".into(),
            call: None,
            ok: Some(true),
            expanded: false,
        });
        session.activity.push(Activity {
            kind: ActivityKind::Tool,
            text: "shell · cat".into(),
            call: None,
            ok: Some(false),
            expanded: false,
        });
        session.activity.push(Activity {
            kind: ActivityKind::Error,
            text: "provider unreachable".into(),
            call: None,
            ok: Some(false),
            expanded: false,
        });
        session.activity.push(Activity {
            kind: ActivityKind::Notice,
            text: "screen redrawn".into(),
            call: None,
            ok: None,
            expanded: false,
        });
        let theme = Theme::new(false);
        let all = transcript(&shown(&app, &mut session, 76, &theme)).join("\n");

        assert!(all.contains(theme.check()), "success glyph missing: {all}");
        assert!(all.contains(theme.cross()), "failure glyph missing: {all}");
        assert!(all.contains("provider unreachable"));
        assert!(all.contains("screen redrawn"));
    }

    #[test]
    fn a_failed_row_says_why_on_the_row_itself() {
        let app = App::new(false);
        let mut session = turn_session("what is the news");
        let call = ToolCallId::generate();
        session.payloads.insert(
            call.clone(),
            crate::app::Payload {
                name: "web.search".to_owned(),
                resource: "today news".to_owned(),
                arguments: serde_json::json!({"query": "today news"}).to_string(),
                content: "web search failed: the backend answered with zero results".to_owned(),
                cwd: "/work".to_owned(),
                duration_ms: 1_200,
            },
        );
        session.activity.push(Activity {
            kind: ActivityKind::Tool,
            text: "web.search · today news".to_owned(),
            call: Some(call),
            ok: Some(false),
            expanded: false,
        });

        let theme = Theme::new(false);
        let rows = transcript(&shown(&app, &mut session, 78, &theme));
        let head = rows
            .iter()
            .position(|row| row.contains("today news"))
            .unwrap_or_else(|| panic!("the row is drawn: {rows:#?}"));

        // A turn that only failed has to look like it failed, without opening anything.
        assert!(rows[head].contains("1.2s"), "duration missing: {rows:#?}");
        assert!(rows[head].contains("0 results"), "count missing: {rows:#?}");
    }

    #[test]
    fn expanding_a_plain_tool_activity_reveals_more_lines() {
        let theme = Theme::new(false);
        let long = "shell · ls -la /very/long/path/that/wraps/to/two/lines/and/beyond";

        let collapsed_app = App::new(false);
        let mut s1 = sample_session();
        s1.activity.push(Activity {
            kind: ActivityKind::Tool,
            text: long.into(),
            call: None,
            ok: Some(true),
            expanded: false,
        });
        let collapsed = conversation_lines(&collapsed_app, &s1, 40, &theme);

        let expanded_app = App::new(false);
        let mut s2 = sample_session();
        s2.activity.push(Activity {
            kind: ActivityKind::Tool,
            text: long.into(),
            call: None,
            ok: Some(true),
            expanded: true,
        });
        let expanded = conversation_lines(&expanded_app, &s2, 40, &theme);

        assert!(
            expanded.len() > collapsed.len(),
            "a plain tool activity must grow when expanded (collapsed={}, expanded={})",
            collapsed.len(),
            expanded.len(),
        );
    }

    // -----------------------------------------------------------------------
    // the indent rule
    //
    // A turn is signed at depth zero — `✻` for the agent, `❯` for the request — and everything it did
    // hangs one step under that name. Four renderers draw an activity row (`push_activity`,
    // `push_fs_activity`, `push_activity_tool_row` and `payload::push_row`) and they used to pick
    // their own prefixes, so a report sat flush left while the speech above it did not. These
    // tests pin the columns of all four plus the message row they sit beside.
    // -----------------------------------------------------------------------

    /// A turn with one request in it, which is all an activity needs to have somewhere to hang.
    fn turn_session(request: &str) -> SessionView {
        let mut session = sample_session();
        session.messages.push(Message::user(request));
        session
    }

    #[test]
    fn a_live_turn_with_nothing_to_show_says_it_is_working() {
        let app = App::new(false);
        let mut session = turn_session("tell me todays news");
        session.turn = TurnState::Streaming;

        let theme = Theme::new(false);
        let rows = transcript(&shown(&app, &mut session, 78, &theme));
        let all = rows.join("\n");

        let header = format!("{} Working · ", theme.assistant_marker());
        assert!(
            rows.iter().any(|row| row.starts_with(&header)),
            "the marker carries the clock beside it while the turn runs: {all}"
        );
        assert!(
            !all.contains("Waiting for the model"),
            "a placeholder is not a status: {all}"
        );
        assert!(
            all.contains("tell me todays news"),
            "the request stays on screen while the turn is in flight: {all}"
        );
    }

    #[test]
    fn a_turn_waiting_on_its_first_token_draws_no_placeholder() {
        let app = App::new(false);
        let mut session = turn_session("tell me todays news");
        session.turn = TurnState::Streaming;
        // The real sequence: the runtime announces the turn before the model has said anything,
        // which gives the view an empty buffer.
        session.streaming = Some(crate::app::Streaming {
            turn: TurnId::generate(),
            text: String::new(),
        });
        session.streaming_thought = Some(String::new());

        let theme = Theme::new(false);
        let rows = transcript(&shown(&app, &mut session, 78, &theme));
        let all = rows.join("\n");

        assert!(
            !all.contains("Waiting for the model"),
            "an empty buffer draws nothing but the header: {all}"
        );
    }

    #[test]
    fn a_turn_with_its_first_token_draws_the_token() {
        let app = App::new(false);
        let mut session = turn_session("tell me todays news");
        session.turn = TurnState::Streaming;
        session.streaming = Some(crate::app::Streaming {
            turn: TurnId::generate(),
            text: "Here are today's headlines".to_owned(),
        });

        let theme = Theme::new(false);
        let rows = transcript(&shown(&app, &mut session, 78, &theme));
        let all = rows.join("\n");

        assert!(
            all.contains("Here are today's headlines"),
            "the text is drawn: {all}"
        );
    }

    #[test]
    fn a_top_level_activity_row_starts_in_the_turn_indent() {
        let app = App::new(false);
        let mut session = turn_session("look around");
        session.activity.push(Activity {
            kind: ActivityKind::Notice,
            text: "screen redrawn".to_owned(),
            call: None,
            ok: None,
            expanded: false,
        });
        let theme = Theme::new(false);
        let rows = transcript(&shown(&app, &mut session, 60, &theme));

        let row = rows
            .iter()
            .find(|row| row.contains("screen redrawn"))
            .unwrap_or_else(|| panic!("the notice is drawn: {rows:#?}"));
        assert_eq!(
            lead(row),
            indent::row(indent::TURN),
            "a row the turn reported sits one step under the name row: {rows:#?}"
        );
        assert!(
            row.starts_with(&opens_with(theme.bullet())),
            "the glyph opens the row, right after the indent: {rows:#?}"
        );
        assert_eq!(
            text_column(row),
            indent::body(indent::TURN, theme.bullet()),
            "the text starts one glyph past the row's column: {rows:#?}"
        );
    }

    #[test]
    fn an_activity_row_under_a_tool_call_lines_up_with_the_call() {
        let app = App::new(false);
        let mut session = turn_session("check the middleware");

        // A call the transcript keeps a block for: the row is drawn from that block.
        let read = ToolCall::new("fs.read", serde_json::json!({"path": "src/api/jwt.rs"}));
        let id = read.id.clone();
        session.messages.push(Message {
            role: Role::Assistant,
            blocks: vec![Block::ToolCall { call: read }],
        });
        session
            .messages
            .push(Message::tool_result(id, "fn main() {}", true));

        // A call the runtime only reported: the row is drawn from the report instead.
        let run = ToolCallId::generate();
        session.activity.push(Activity {
            kind: ActivityKind::Tool,
            text: "shell.run  command=cargo test --all".to_owned(),
            call: Some(run.clone()),
            ok: Some(true),
            expanded: false,
        });
        session
            .messages
            .push(Message::tool_result(run, "test result: ok", true));

        let theme = Theme::new(false);
        let rows = transcript(&shown(&app, &mut session, 70, &theme));
        let call = rows
            .iter()
            .find(|row| row.contains("src/api/jwt.rs"))
            .unwrap_or_else(|| panic!("the call row is drawn: {rows:#?}"));
        let report = rows
            .iter()
            .find(|row| row.contains("cargo test --all"))
            .unwrap_or_else(|| panic!("the activity row is drawn: {rows:#?}"));

        assert!(
            call.starts_with(&opens_with(theme.check())),
            "the call row opens in the turn indent: {rows:#?}"
        );
        assert!(
            report.starts_with(&opens_with(theme.check())),
            "an activity row under a tool call opens in the same columns: {rows:#?}"
        );
        assert_eq!(
            lead(report),
            indent::row(indent::TURN),
            "an activity row under a tool call sits in the turn indent: {rows:#?}"
        );
        assert_eq!(
            glyph_column(report),
            glyph_column(call),
            "the activity's glyph and the call's share one column: {rows:#?}"
        );
        assert_eq!(
            text_column(report),
            text_column(call),
            "and so does the text after them: {rows:#?}"
        );
    }

    #[test]
    fn a_wrapped_activity_line_keeps_the_indent_of_its_row() {
        let app = App::new(false);
        let mut session = turn_session("look around");
        session.activity.push(Activity {
            kind: ActivityKind::Tool,
            text: "shell · ls -la --color=auto /very/long/path/that/wraps/because/it/is/long"
                .to_owned(),
            call: None,
            ok: Some(true),
            expanded: true,
        });
        let theme = Theme::new(false);
        let rows = transcript(&shown(&app, &mut session, 40, &theme));

        let head = rows
            .iter()
            .position(|row| row.contains("shell"))
            .unwrap_or_else(|| panic!("the activity row is drawn: {rows:#?}"));
        let glyph = theme.check();
        assert!(
            rows[head].starts_with(&opens_with(glyph)),
            "the row that folds opens in the turn indent, even with its arrow at the end: {rows:#?}"
        );
        let column = indent::body(indent::TURN, glyph);
        assert_eq!(
            text_column(&rows[head]),
            column,
            "its text sits one glyph past its column: {rows:#?}"
        );

        let wrapped = &rows[head + 1..];
        assert!(
            !wrapped.is_empty(),
            "the row has to wrap at this width to test a wrapped line: {rows:#?}"
        );
        for row in wrapped
            .iter()
            .filter(|row| !row.starts_with(theme.separator()))
        {
            assert_eq!(
                lead(row),
                column,
                "a wrapped line continues under the text it continues: {rows:#?}"
            );
        }
    }

    #[test]
    fn a_message_row_and_an_activity_row_share_the_turn_indent() {
        let app = App::new(false);
        let mut session = turn_session("check the middleware");
        session.messages.push(Message::text(
            Role::Assistant,
            "here is what I found",
            Trust::Host,
        ));
        session.activity.push(Activity {
            kind: ActivityKind::Notice,
            text: "screen redrawn".to_owned(),
            call: None,
            ok: None,
            expanded: false,
        });
        session.turn = TurnState::Idle;
        let theme = Theme::new(false);
        let rows = transcript(&shown(&app, &mut session, 70, &theme));

        let message = rows
            .iter()
            .find(|row| row.contains("here is what I found"))
            .unwrap_or_else(|| panic!("the message is drawn: {rows:#?}"));
        let activity = rows
            .iter()
            .find(|row| row.contains("screen redrawn"))
            .unwrap_or_else(|| panic!("the activity is drawn: {rows:#?}"));

        assert!(
            message.starts_with(theme.assistant_marker()),
            "what the agent says opens the marker row: {rows:#?}"
        );
        assert!(
            activity.starts_with(&opens_with(theme.bullet())),
            "and so does the glyph of a row the turn reported: {rows:#?}"
        );
        assert_eq!(
            glyph_column(activity),
            indent::row(indent::TURN),
            "the glyph of a reported row sits one step in from the marker: {rows:#?}"
        );
    }

    #[test]
    fn a_payload_row_is_indented_like_the_call_it_belongs_to() {
        let app = App::new(false);
        let mut session = turn_session("run the tests");
        let call = ToolCallId::generate();
        session.payloads.insert(
            call.clone(),
            crate::app::Payload {
                name: "shell.run".to_owned(),
                resource: "cargo test".to_owned(),
                arguments: serde_json::json!({"command": "cargo test"}).to_string(),
                content: "running one\n[exit 0]".to_owned(),
                cwd: "/work".to_owned(),
                duration_ms: 1_200,
            },
        );
        session.activity.push(Activity {
            kind: ActivityKind::Tool,
            text: "shell.run · cargo test".to_owned(),
            call: Some(call),
            ok: Some(true),
            expanded: false,
        });
        let position = session.activity.len() - 1;
        session.tool_folds.insert((ACTIVITY_TOOL, position), true);

        let theme = Theme::new(false);
        let rows = transcript(&shown(&app, &mut session, 70, &theme));
        let head = rows
            .iter()
            .position(|row| row.contains("cargo test"))
            .unwrap_or_else(|| panic!("the row is drawn: {rows:#?}"));
        assert!(
            rows[head].starts_with(&opens_with(theme.check())),
            "a receipt row is a row of the turn like any other: {rows:#?}"
        );

        let body = &rows[head + 1..];
        assert!(!body.is_empty(), "the open row shows its body: {rows:#?}");
        for row in body
            .iter()
            .filter(|row| !row.starts_with(theme.separator()))
        {
            assert_eq!(
                lead(row),
                indent::nested(indent::TURN),
                "the body of a row steps in exactly one step from it: {rows:#?}"
            );
        }
    }

    #[test]
    fn an_fs_activity_row_shares_the_activity_column() {
        let app = App::new(false);
        let mut session = turn_session("edit the entry point");
        session.activity.push(Activity {
            kind: ActivityKind::Tool,
            text: "fs.edit path=src/main.rs · one two three four five six seven eight nine ten"
                .to_owned(),
            call: None,
            ok: Some(true),
            expanded: true,
        });
        let theme = Theme::new(false);
        let rows = transcript(&shown(&app, &mut session, 50, &theme));

        let head = rows
            .iter()
            .position(|row| row.contains("Edited"))
            .unwrap_or_else(|| panic!("the edit row is drawn: {rows:#?}"));
        assert!(
            rows[head].starts_with(&opens_with("→")),
            "an edit row is an activity row, so it keeps the same column: {rows:#?}"
        );
        let body = &rows[head + 1..];
        assert!(
            !body.is_empty(),
            "the expanded row shows the summary it edited: {rows:#?}"
        );
        for row in body
            .iter()
            .filter(|row| !row.starts_with(theme.separator()))
        {
            assert_eq!(
                lead(row),
                indent::nested(indent::TURN),
                "its body steps in one step from it: {rows:#?}"
            );
        }
    }

    #[test]
    fn the_selection_cursor_uses_the_indent_instead_of_pushing_the_row_along() {
        let app = App::new(false);
        let mut session = turn_session("look around");
        for text in ["screen redrawn", "policy reloaded"] {
            session.activity.push(Activity {
                kind: ActivityKind::Notice,
                text: text.to_owned(),
                call: None,
                ok: None,
                expanded: false,
            });
        }
        let theme = Theme::new(false);
        let plain = transcript(&shown(&app, &mut session, 60, &theme));

        session.selected_activity = Some(0);
        let chosen = transcript(&shown(&app, &mut session, 60, &theme));

        let first = plain
            .iter()
            .position(|row| row.contains("screen redrawn"))
            .unwrap_or_else(|| panic!("the first row is drawn: {plain:#?}"));
        assert_eq!(
            chosen[first].find(theme.bullet()),
            Some(indent::row(indent::TURN)),
            "the cursor takes the indent's place rather than adding to it: {chosen:#?}"
        );
        assert!(
            chosen[first].starts_with('>'),
            "the cursor is visible in the leftmost column: {chosen:#?}"
        );
        assert_eq!(
            lead(&chosen[first + 1]),
            indent::row(indent::TURN),
            "and the row beside it does not move: {chosen:#?}"
        );
    }

    #[test]
    fn a_very_long_transcript_still_draws() {
        let app = App::new(false);
        let mut session = sample_session();
        for index in 0..200 {
            session
                .messages
                .push(Message::user(format!("message number {index}")));
            session.messages.push(Message::text(
                Role::Assistant,
                format!("reply number {index}"),
                Trust::Host,
            ));
        }
        let theme = Theme::new(false);
        let lines = shown(&app, &mut session, 76, &theme);
        assert!(lines.len() > 700, "expected a long transcript");

        let backend = TestBackend::new(80, 12);
        let mut terminal = Terminal::new(backend).expect("terminal");
        terminal
            .draw(|frame| {
                conversation(frame, frame.area(), &app, &session, &theme);
            })
            .expect("draw");
    }

    #[test]
    fn drawing_the_widget_does_not_panic() {
        let app = App::new(false);
        let mut session = sample_session();
        session.messages.push(Message::user("hello"));
        session.messages.push(Message::text(
            Role::Assistant,
            "# Heading\n\nbody text\n\n```rust\nfn main() {}\n```",
            Trust::Host,
        ));
        let theme = Theme::new(false);

        let backend = TestBackend::new(80, 24);
        let mut terminal = Terminal::new(backend).expect("terminal");
        terminal
            .draw(|frame| {
                conversation(frame, frame.area(), &app, &session, &theme);
            })
            .expect("draw");
        let buffer = terminal.backend().buffer().clone();
        let rendered: String = buffer.content().iter().map(|cell| cell.symbol()).collect();
        assert!(
            rendered.contains(theme.assistant_marker()),
            "assistant label not drawn"
        );
        assert!(rendered.contains("hello"), "user text not drawn");
    }

    #[test]
    fn drawing_an_empty_and_a_scrolled_session_does_not_panic() {
        let app = App::new(false);
        let theme = Theme::new(false);

        let session = sample_session();
        let backend = TestBackend::new(40, 10);
        let mut terminal = Terminal::new(backend).expect("terminal");
        terminal
            .draw(|frame| {
                conversation(frame, frame.area(), &app, &session, &theme);
            })
            .expect("draw");

        let mut scrolled = sample_session();
        for index in 0..40 {
            scrolled
                .messages
                .push(Message::user(format!("line {index}")));
        }
        scrolled.follow = false;
        scrolled.scroll = 1_000_000;
        let backend = TestBackend::new(40, 10);
        let mut terminal = Terminal::new(backend).expect("terminal");
        terminal
            .draw(|frame| {
                conversation(frame, frame.area(), &app, &scrolled, &theme);
            })
            .expect("draw");
    }

    #[test]
    fn a_pending_question_renders_its_prompt_and_the_answer_being_typed() {
        let mut app = App::new(false);
        app.pending_question = Some(crate::app::PendingQuestion {
            request_id: "ask-1-0".into(),
            question: "Which file should I edit?".into(),
            choices: vec!["main.rs".into(), "lib.rs".into()],
            input: "main".into(),
        });
        let mut session = sample_session();
        let theme = Theme::new(false);
        let lines = transcript(&shown(&app, &mut session, 76, &theme));
        let all = lines.join("\n");

        assert!(all.contains("VIKRAM asks"), "question label missing: {all}");
        assert!(all.contains("Which file should I edit?"), "{all}");
        assert!(all.contains("main.rs") && all.contains("lib.rs"), "{all}");
        assert!(all.contains("Answer: main"), "answer line missing: {all}");
    }

    #[test]
    fn no_question_prompt_is_drawn_when_nothing_is_pending() {
        let app = App::new(false);
        let mut session = sample_session();
        let theme = Theme::new(false);
        let all = transcript(&shown(&app, &mut session, 76, &theme)).join("\n");
        assert!(!all.contains("Answer:"), "{all}");
    }

    /// An assistant turn that thought at length and then answered.
    fn thinking_then_answer(lines: usize) -> Message {
        let thought = (1..=lines)
            .map(|i| format!("thought line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        Message {
            role: Role::Assistant,
            blocks: vec![
                Block::Reasoning {
                    text: thought,
                    trust: Trust::Model,
                    signature: None,
                },
                Block::Text {
                    text: "the answer".into(),
                    trust: Trust::Model,
                },
            ],
        }
    }

    #[test]
    fn thinking_is_folded_so_it_cannot_push_the_answer_off_the_screen() {
        let app = App::new(false);
        let mut session = sample_session();
        session.messages.push(thinking_then_answer(24));
        let theme = Theme::new(false);
        let all = transcript(&shown(&app, &mut session, 76, &theme)).join("\n");

        assert!(all.contains('▶'), "no way to open it: {all}");
        assert!(
            all.contains(&format!("{} Thinking", ellipsis_pointing(&theme, false))),
            "a folded block is one plain Thinking row: {all}"
        );
        assert!(
            !all.contains("thought line 1") && !all.contains("thought line 7"),
            "a folded block must not print any of its body: {all}"
        );
        assert_eq!(
            all.lines().filter(|line| line.contains("Thinking")).count(),
            1,
            "folding is one row per block, not one per thought: {all}"
        );
        assert!(all.contains("the answer"), "the answer must survive: {all}");
    }

    #[test]
    fn a_failed_turn_has_no_worked_receipt() {
        let mut session = sample_session();
        session.turn_elapsed_ms = 1_490;
        session.outcome = Some(vikram_runtime::types::TurnOutcome::Failed);
        assert_eq!(
            turn_clock(&session),
            "",
            "a failure is not a completion, so it cannot wear the completion receipt"
        );
    }

    #[test]
    fn a_failed_turn_draws_no_assistant_marker() {
        let app = App::new(false);
        let mut session = sample_session();
        session.messages.push(Message::user("hello"));
        session.messages.push(Message {
            role: Role::Assistant,
            blocks: Vec::new(),
        });
        session.outcome = Some(vikram_runtime::types::TurnOutcome::Failed);
        session.turn_elapsed_ms = 1_490;
        session.activity.push(Activity {
            kind: ActivityKind::Error,
            text: "provider rejected the request".into(),
            call: None,
            ok: Some(false),
            expanded: false,
        });
        let theme = Theme::new(false);
        let rows = transcript(&shown(&app, &mut session, 76, &theme));

        assert!(
            !rows
                .iter()
                .any(|row| row.trim() == theme.assistant_marker()),
            "a failed turn has no speaker row to hang a marker on: {rows:#?}"
        );
        assert!(
            rows.iter().any(|row| row.contains("provider rejected")),
            "the error itself is what the turn shows: {rows:#?}"
        );
    }

    #[test]
    fn a_notice_with_no_turn_behind_it_draws_no_speaker_marker() {
        let app = App::new(false);
        let mut session = sample_session();
        session.activity.push(Activity {
            kind: ActivityKind::Notice,
            text: "last time: `hello` (conversation) ended with an error".into(),
            call: None,
            ok: None,
            expanded: false,
        });
        let theme = Theme::new(false);
        let rows = transcript(&shown(&app, &mut session, 80, &theme));

        assert!(
            !rows
                .iter()
                .any(|row| row.trim() == theme.assistant_marker()),
            "a runtime notice is not something the speaker said: {rows:#?}"
        );
        assert!(
            rows.iter().any(|row| row.contains("last time")),
            "the notice itself still draws: {rows:#?}"
        );
    }

    #[test]
    fn an_error_is_drawn_whole_even_when_it_wraps() {
        let app = App::new(false);
        let mut session = sample_session();
        session.messages.push(Message::user("hi"));
        session.activity.push(Activity {
            kind: ActivityKind::Error,
            text: "provider rejected the request: rate limited (429 Too Many Requests) by \
                   https://example.test/v1/chat/completions after retries"
                .into(),
            call: None,
            ok: Some(false),
            expanded: false,
        });
        let theme = Theme::new(false);
        let all = transcript(&conversation_lines(&app, &session, 40, &theme)).join("\n");
        assert!(
            all.contains("after retries"),
            "an error is never folded to its first line: {all}"
        );
    }

    #[test]
    fn a_recovered_error_draws_dimmed_and_a_live_one_stays_red() {
        let app = App::new(false);
        let mut session = sample_session();
        session.messages.push(Message::user("go"));
        session.activity.push(Activity {
            kind: ActivityKind::Error,
            text: "provider rejected the request: out of credit — recovered".into(),
            call: None,
            ok: Some(true),
            expanded: false,
        });
        session.activity.push(Activity {
            kind: ActivityKind::Error,
            text: "provider still unreachable".into(),
            call: None,
            ok: Some(false),
            expanded: false,
        });
        let theme = Theme::new(false);
        let lines = shown(&app, &mut session, 76, &theme);
        let all = transcript(&lines).join("\n");

        assert!(all.contains("out of credit — recovered"), "{all}");
        assert!(all.contains("provider still unreachable"), "{all}");

        let line_with = |needle: &str| {
            lines
                .iter()
                .find(|line| text_of(line).contains(needle))
                .unwrap_or_else(|| panic!("no line containing {needle:?}: {all}"))
        };
        let recovered = line_with("out of credit");
        assert!(
            recovered
                .spans
                .iter()
                .any(|span| span.style.fg == theme.muted().fg),
            "the recovered error is dimmed, not red: {all}"
        );
        assert!(
            !recovered
                .spans
                .iter()
                .any(|span| span.style.fg == Some(theme.error)),
            "a recovered error must not wear the live error colour: {all}"
        );
        let live = line_with("provider still unreachable");
        assert!(
            live.spans
                .iter()
                .any(|span| span.style.fg == Some(theme.error)),
            "an unresolved error stays red: {all}"
        );
    }

    #[test]
    fn opening_the_thinking_shows_all_of_it_and_says_how_to_fold_it_again() {
        let app = App::new(false);
        let mut session = sample_session();
        session.expanded_thought = true;
        session.messages.push(thinking_then_answer(24));
        let theme = Theme::new(false);
        let all = transcript(&shown(&app, &mut session, 76, &theme)).join("\n");

        assert!(
            all.contains("thought line 24"),
            "not the whole block: {all}"
        );
        assert!(all.contains('▼'), "no way to close it: {all}");
    }

    #[test]
    fn a_folded_live_thought_stays_one_quiet_row() {
        let app = App::new(false);
        let mut session = sample_session();
        session.streaming_thought = Some(
            "oldest line\nsecond thought line of the stream\nweighing the third option here".into(),
        );
        let theme = Theme::new(false);
        let all = transcript(&shown(&app, &mut session, 76, &theme)).join("\n");

        assert!(
            all.contains(&format!("{} Thinking", ellipsis_pointing(&theme, false))),
            "a live thought is the same quiet row: {all}"
        );
        assert!(
            !all.contains("oldest line")
                && !all.contains("second thought line")
                && !all.contains("weighing the third option here"),
            "the whole stream leaked through the fold: {all}"
        );
    }

    #[test]
    fn thinking_that_said_nothing_draws_no_header() {
        let mut session = sample_session();
        session.streaming = Some(Streaming {
            turn: TurnId::generate(),
            text: "the answer".into(),
        });
        for blank in ["", "   ", "\n\n"] {
            session.streaming_thought = Some(blank.into());
            let theme = Theme::new(false);
            let all =
                transcript(&conversation_lines(&App::new(false), &session, 76, &theme)).join("\n");
            assert!(
                !all.contains("Thought"),
                "empty thinking drew a header: {all}"
            );
            assert!(all.contains("the answer"), "{all}");
        }
    }

    #[test]
    fn a_thought_row_prints_no_count() {
        let app = App::new(false);
        let mut session = sample_session();
        session.messages.push(thinking_then_answer(1));
        let theme = Theme::new(false);
        let all = transcript(&shown(&app, &mut session, 76, &theme)).join("\n");

        assert!(
            all.contains("Thinking"),
            "the row still says what it is: {all}"
        );
        assert!(
            !all.contains("line)") && !all.contains("lines)"),
            "the count is gone, as it is in OpenCode: {all}"
        );
    }

    #[test]
    fn a_thought_row_looks_the_same_live_or_settled() {
        let app = App::new(false);
        let theme = Theme::new(false);
        let label = format!("{} Thinking", ellipsis_pointing(&theme, false));

        let mut thinking = sample_session();
        thinking.streaming_thought = Some("weighing the options".into());
        let live = transcript(&shown(&app, &mut thinking, 76, &theme)).join("\n");
        assert!(
            live.contains(&label),
            "a thought still being written is the same row: {live}"
        );

        let mut settled = sample_session();
        settled.messages.push(thinking_then_answer(1));
        let done = transcript(&shown(&app, &mut settled, 76, &theme)).join("\n");
        assert!(
            done.contains(&label),
            "a finished thought keeps the same shape: {done}"
        );
        assert!(
            !done.contains('💭') && !done.contains('💬'),
            "a balloon glyph is back on the row: {done}"
        );
    }

    #[test]
    fn a_turn_reports_its_calls_above_the_answer_and_only_once() {
        let mut session = sample_session();
        session.messages.push(Message::user("do a web search"));
        // The same call, reported once on dispatch and once on return.
        let call = ToolCallId::generate();
        session.activity.push(Activity {
            kind: ActivityKind::Tool,
            text: "web.search".to_owned(),
            call: Some(call.clone()),
            ok: None,
            expanded: false,
        });
        session.activity.push(Activity {
            kind: ActivityKind::Tool,
            text: "web.search  limit=10 query=todays news".to_owned(),
            call: Some(call.clone()),
            ok: Some(true),
            expanded: false,
        });
        session
            .messages
            .push(Message::tool_result(call, "first hit", true));
        session.messages.push(Message::text(
            Role::Assistant,
            "here is the answer",
            Trust::Model,
        ));

        open_turns(&mut session);
        let rows = transcript(&conversation_lines(
            &App::new(false),
            &session,
            80,
            &Theme::new(false),
        ));
        let row = rows
            .iter()
            .position(|line| line.contains("Web search"))
            .expect("the call is reported");
        let answer = rows
            .iter()
            .position(|line| line.contains("here is the answer"))
            .expect("the answer is drawn");
        assert!(
            row < answer,
            "the call belongs above the answer it produced: {rows:#?}"
        );
        assert_eq!(
            rows.iter()
                .filter(|line| line.contains("Web search"))
                .count(),
            1,
            "one call is one row: {rows:#?}"
        );
        assert!(rows[row].contains("todays news"), "got {}", rows[row]);
    }

    #[test]
    fn an_activity_call_and_its_result_draw_one_folded_row() {
        let mut session = sample_session();
        let id = ToolCall::new("web.search", serde_json::json!({ "query": "todays news" })).id;
        session.messages.push(Message::tool_result(
            id.clone(),
            "1. first hit\n2. second hit",
            true,
        ));
        session.activity.push(Activity {
            kind: ActivityKind::Tool,
            text: "web.search  limit=10 query=todays news".to_owned(),
            call: Some(id),
            ok: Some(true),
            expanded: false,
        });
        let app = App::new(false);

        let folded = transcript(&shown(&app, &mut session, 80, &Theme::new(false)));
        let rows: Vec<&String> = folded
            .iter()
            .filter(|row| row.contains("Web search"))
            .collect();
        assert_eq!(rows.len(), 1, "one call draws one row: {folded:#?}");
        assert!(
            rows[0].contains("todays news"),
            "the argument is the label: {rows:#?}"
        );
        assert!(
            !folded.iter().any(|row| row.contains("second hit")),
            "the payload stays folded: {folded:#?}"
        );
        assert!(
            !folded.iter().any(|row| row.contains("· tool")),
            "the old heading is gone: {folded:#?}"
        );

        session.toggle_tool((ACTIVITY_TOOL, 0));
        let open = transcript(&shown(&app, &mut session, 80, &Theme::new(false)));
        assert!(
            open.iter().any(|row| row.contains("second hit")),
            "clicking the row reveals the payload: {open:#?}"
        );
    }

    #[test]
    fn a_call_and_its_result_draw_one_row_and_keep_the_payload_folded() {
        let app = App::new(false);
        let mut session = sample_session();
        let call = ToolCall::new("fs.read", serde_json::json!({"path": "Cargo.toml"}));
        let id = call.id.clone();
        session.messages.push(Message {
            role: Role::Assistant,
            blocks: vec![Block::ToolCall { call }],
        });
        session.messages.push(Message {
            role: Role::Assistant,
            blocks: vec![Block::ToolResult {
                call: id.clone(),
                content: "line one\nline two".into(),
                trust: Trust::Host,
                ok: true,
            }],
        });
        session
            .messages
            .push(Message::tool_result(id, "line one\nline two", true));

        let theme = Theme::new(false);
        let rows = transcript(&shown(&app, &mut session, 76, &theme));
        let calls: Vec<&String> = rows.iter().filter(|row| row.contains("Read")).collect();
        assert_eq!(calls.len(), 1, "one call is one row: {rows:?}");
        assert!(
            calls[0].contains("Cargo.toml"),
            "label names the file: {rows:?}"
        );
        assert!(
            !rows.iter().any(|row| row.contains("line two")),
            "the payload starts folded: {rows:?}"
        );
        assert!(
            !rows.iter().any(|row| row.contains("· tool")),
            "the old tool heading is gone: {rows:?}"
        );

        session.toggle_tool((0, 0));
        let opened = transcript(&shown(&app, &mut session, 76, &theme));
        assert!(
            opened.iter().any(|row| row.contains("line two")),
            "folding the row opens the payload: {opened:?}"
        );
    }

    #[test]
    fn speech_between_two_tool_rows_keeps_its_place_and_never_folds() {
        let app = App::new(false);
        let mut session = sample_session();
        session
            .messages
            .push(Message::user("check the jwt middleware"));

        let run = ToolCallId::generate();
        session.activity.push(Activity {
            kind: ActivityKind::Tool,
            text: "shell.run  command=cargo test --all".to_owned(),
            call: Some(run.clone()),
            ok: Some(true),
            expanded: false,
        });
        session
            .messages
            .push(Message::tool_result(run, "test result: ok", true));

        let search = ToolCall::new("web.search", serde_json::json!({"query": "jwt rotation"}));
        let read = ToolCall::new("fs.read", serde_json::json!({"path": "src/api/jwt.rs"}));
        let speech = "The security review is running in the background. I'm checking the remaining integration tests.";
        session.messages.push(Message {
            role: Role::Assistant,
            blocks: vec![
                Block::ToolCall { call: search },
                Block::Text {
                    text: speech.into(),
                    trust: Trust::Model,
                },
                Block::ToolCall { call: read },
            ],
        });

        // Speech is what the agent says while it is still working: the answer of a finished turn
        // is drawn under the header without a second name.
        session.turn = TurnState::Streaming;

        let theme = Theme::new(false);
        let rows = transcript(&shown(&app, &mut session, 80, &theme));
        let at = |needle: &str| {
            rows.iter()
                .position(|row| row.contains(needle))
                .unwrap_or_else(|| panic!("{needle:?} is missing: {rows:#?}"))
        };

        let ran = at("cargo test --all");
        let searched = at("Web search");
        // The marker rides the first line of the speech instead of standing on a row of its own, so
        // there is no name row to find: the words and the signature share a row.
        let said = at("security review");
        let read_row = at("src/api/jwt.rs");

        assert!(
            ran < searched && searched < said && said < read_row,
            "a turn's rows must arrive in the order they happened: {rows:#?}"
        );
        assert!(
            rows[said]
                .trim_start()
                .starts_with(theme.assistant_marker()),
            "the marker rides the first line of the speech: {rows:#?}"
        );
        assert_eq!(
            rows.iter()
                .filter(|row| row.contains("security review"))
                .count(),
            1,
            "speech is printed once, not once per tool: {rows:#?}"
        );
        let shut = ellipsis_pointing(&theme, false);
        let open = ellipsis_pointing(&theme, true);
        assert!(
            !rows[said].contains(shut) && !rows[said].contains(open),
            "speech must never fold: {rows:#?}"
        );
        assert!(
            rows[ran].contains(shut),
            "a finished tool row still folds, and says so with the shut arrow: {rows:#?}"
        );
    }

    #[test]
    fn one_call_reported_twice_and_its_result_draws_exactly_one_done_row() {
        let app = App::new(false);
        let mut session = sample_session();
        session.messages.push(Message::user("search the news"));

        // The runtime reports the same call on dispatch and again on return.
        let call = ToolCallId::generate();
        for ok in [None, Some(true)] {
            session.activity.push(Activity {
                kind: ActivityKind::Tool,
                text: "web.search  query=todays news".to_owned(),
                call: Some(call.clone()),
                ok,
                expanded: false,
            });
        }
        session
            .messages
            .push(Message::tool_result(call, "1. first hit", true));

        let theme = Theme::new(false);
        let rows = transcript(&shown(&app, &mut session, 80, &theme));
        let labelled: Vec<&String> = rows
            .iter()
            .filter(|row| row.contains("Web search"))
            .collect();
        assert_eq!(labelled.len(), 1, "one call is one row: {rows:#?}");
        assert!(
            glyph_of(labelled[0]) == theme.check(),
            "a finished call ends on the check glyph, not the running arrow: {rows:#?}"
        );
        assert_eq!(
            rows.iter()
                .filter(|row| glyph_of(row) == theme.check())
                .count(),
            1,
            "the call and its result is one done row, not two: {rows:#?}"
        );
        assert!(
            !rows.iter().any(|row| row.contains("first hit")),
            "the payload stays folded: {rows:#?}"
        );
    }

    #[test]
    fn a_thought_row_folds_without_touching_the_tool_row_beside_it() {
        let app = App::new(false);
        let mut session = sample_session();
        session.messages.push(Message::user("read the jwt file"));
        let call = ToolCall::new("fs.read", serde_json::json!({"path": "src/api/jwt.rs"}));
        let id = call.id.clone();
        session.messages.push(Message {
            role: Role::Assistant,
            blocks: vec![
                Block::Reasoning {
                    text: "thought line 1\nthought line 2".into(),
                    trust: Trust::Model,
                    signature: None,
                },
                Block::ToolCall { call },
            ],
        });
        session.messages.push(Message {
            role: Role::Assistant,
            blocks: vec![Block::ToolResult {
                call: id,
                content: "fn main() {}".into(),
                trust: Trust::Host,
                ok: true,
            }],
        });
        let theme = Theme::new(false);

        let folded = transcript(&shown(&app, &mut session, 80, &theme));
        assert!(
            folded
                .iter()
                .any(|row| row.contains("Thinking") && row.contains('▶')),
            "the thought row starts folded: {folded:#?}"
        );
        assert!(
            !folded.iter().any(|row| row.contains("thought line 2")),
            "a folded thought prints one line: {folded:#?}"
        );

        // Clicking the thought opens only the thought.
        session.toggle_thought((1, 0));
        let thought_open = transcript(&shown(&app, &mut session, 80, &theme));
        assert!(
            thought_open
                .iter()
                .any(|row| row.contains("thought line 2")),
            "the clicked thought opened: {thought_open:#?}"
        );
        assert!(
            !thought_open.iter().any(|row| row.contains("fn main()")),
            "the tool row beside it stayed closed: {thought_open:#?}"
        );

        // Clicking the tool opens only the tool; the thought keeps its own answer.
        session.toggle_tool((1, 1));
        let both_open = transcript(&shown(&app, &mut session, 80, &theme));
        assert!(
            both_open.iter().any(|row| row.contains("fn main()")),
            "the clicked tool row opened: {both_open:#?}"
        );
        assert!(
            both_open.iter().any(|row| row.contains("thought line 2")),
            "the thought is still open, so its tool row click did not fold it: {both_open:#?}"
        );
    }

    /// A turn that ran one call and got more back than the transcript shows, with the row already
    /// opened: the cap and its door are what is under test, not the fold that opens the row.
    fn opened_tool_call(tag: &str, lines: usize) -> (SessionView, ToolCallId) {
        let mut session = sample_session();
        session.messages.push(Message::user("read the big file"));
        let call = ToolCall::new("fs.read", serde_json::json!({"path": "src/big.rs"}));
        let id = call.id.clone();
        session.messages.push(Message {
            role: Role::Assistant,
            blocks: vec![Block::ToolCall { call }],
        });
        let content = (0..lines)
            .map(|index| format!("{tag} {index}"))
            .collect::<Vec<_>>()
            .join("\n");
        session.messages.push(Message {
            role: Role::Assistant,
            blocks: vec![Block::ToolResult {
                call: id.clone(),
                content,
                trust: Trust::Host,
                ok: true,
            }],
        });
        session.toggle_tool((1, 0));
        (session, id)
    }

    #[test]
    fn a_payload_over_the_cap_counts_the_lines_it_hides() {
        let app = App::new(false);
        let theme = Theme::new(false);
        let (mut session, _) = opened_tool_call("body", 30);
        let rows = transcript(&shown(&app, &mut session, 80, &theme));
        let all = rows.join("\n");

        assert!(
            rows.iter()
                .any(|row| row.contains('▶') && row.contains("payload (18 more lines)")),
            "a capped payload has to say how much it is hiding: {rows:#?}"
        );
        assert!(
            all.contains("body 0") && all.contains("body 11"),
            "the first screenful is still a preview: {all}"
        );
        assert!(
            !all.contains("body 12"),
            "nothing past the cap is drawn until the door is opened: {all}"
        );
    }

    #[test]
    fn opening_a_payload_shows_every_line_it_hid() {
        let app = App::new(false);
        let theme = Theme::new(false);
        let (mut session, id) = opened_tool_call("body", 30);
        let _ = shown(&app, &mut session, 80, &theme);

        session.toggle_tool(payload_fold_key(&id));
        let rows = transcript(&shown(&app, &mut session, 80, &theme));
        let all = rows.join("\n");

        assert!(
            rows.iter()
                .any(|row| row.contains('▼') && row.contains("payload (30 lines)")),
            "an open payload states the whole length: {rows:#?}"
        );
        assert!(
            all.contains("body 29"),
            "the line the operator opened the payload for is on screen: {all}"
        );
    }

    #[test]
    fn one_payload_opening_leaves_the_other_one_capped() {
        let app = App::new(false);
        let theme = Theme::new(false);
        let mut session = sample_session();
        session.messages.push(Message::user("read both files"));
        let first = ToolCall::new("fs.read", serde_json::json!({"path": "a.rs"}));
        let second = ToolCall::new("fs.read", serde_json::json!({"path": "b.rs"}));
        let (first_id, second_id) = (first.id.clone(), second.id.clone());
        session.messages.push(Message {
            role: Role::Assistant,
            blocks: vec![
                Block::ToolCall { call: first },
                Block::ToolCall { call: second },
            ],
        });
        let body = |tag: &str| {
            (0..30)
                .map(|index| format!("{tag} {index}"))
                .collect::<Vec<_>>()
                .join("\n")
        };
        session.messages.push(Message {
            role: Role::Assistant,
            blocks: vec![
                Block::ToolResult {
                    call: first_id.clone(),
                    content: body("alpha"),
                    trust: Trust::Host,
                    ok: true,
                },
                Block::ToolResult {
                    call: second_id.clone(),
                    content: body("beta"),
                    trust: Trust::Host,
                    ok: true,
                },
            ],
        });
        session.toggle_tool((1, 0));
        session.toggle_tool((1, 1));
        session.toggle_tool(payload_fold_key(&first_id));

        let all = transcript(&shown(&app, &mut session, 80, &theme)).join("\n");

        assert!(
            all.contains("alpha 29"),
            "the opened call prints in full: {all}"
        );
        assert!(
            !all.contains("beta 29"),
            "a fold keyed by the call cannot open the call beside it: {all}"
        );
        assert_eq!(
            all.matches("payload (18 more lines)").count(),
            1,
            "exactly one payload keeps its count: {all}"
        );
    }

    #[test]
    fn a_payload_fold_is_keyed_by_the_call_and_not_by_where_it_is_drawn() {
        let one = ToolCall::new("fs.read", serde_json::json!({"path": "one.rs"}));
        let two = ToolCall::new("fs.read", serde_json::json!({"path": "two.rs"}));
        assert_eq!(
            payload_fold_key(&one.id),
            payload_fold_key(&one.id.clone()),
            "the same call keeps one fold for the life of the session"
        );
        assert_ne!(
            payload_fold_key(&one.id),
            payload_fold_key(&two.id),
            "two calls never share a payload fold"
        );
        assert_ne!(
            payload_fold_key(&one.id).0,
            ACTIVITY_TOOL,
            "the payload fold is not the row's own fold"
        );
        assert_ne!(
            payload_fold_key(&one.id).0,
            crate::widgets::payload::ACTIVITY_SECTION,
            "the payload fold is not a section's fold"
        );
        assert_ne!(
            payload_fold_key(&one.id).0,
            crate::app::TURN_HEADERS,
            "the payload fold is not a turn header's fold"
        );
    }

    #[test]
    fn ascii_mode_draws_a_capped_payload_without_a_single_wide_glyph() {
        let app = App::new(true);
        let theme = Theme::new(true);
        let (mut session, id) = opened_tool_call("body", 30);
        session.toggle_tool(payload_fold_key(&id));
        let rows = transcript(&shown(&app, &mut session, 60, &theme));
        let all = rows.join("\n");

        assert!(all.contains("payload (30 lines)"), "door missing: {all}");
        assert!(all.is_ascii(), "ascii mode leaked a wide glyph: {all:?}");
    }

    #[test]
    fn a_scrolled_transcript_says_that_output_is_arriving_below() {
        let app = App::new(false);
        let theme = Theme::new(false);
        let mut session = sample_session();
        for index in 0..30 {
            session
                .messages
                .push(Message::user(format!("message {index}")));
        }

        let backend = TestBackend::new(40, 10);
        let mut terminal = Terminal::new(backend).expect("terminal");
        terminal
            .draw(|frame| {
                conversation(frame, frame.area(), &app, &session, &theme);
            })
            .expect("draw");
        let followed: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(
            !followed.contains("new output below"),
            "a following view has nothing to announce: {followed:?}"
        );

        session.follow = false;
        session.scroll = 3;
        terminal
            .draw(|frame| {
                conversation(frame, frame.area(), &app, &session, &theme);
            })
            .expect("draw");
        let buffer = terminal.backend().buffer().clone();
        let row: String = buffer
            .content()
            .iter()
            .rev()
            .take(40)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .map(|cell| cell.symbol())
            .collect();
        assert!(
            row.contains("new output below") && row.contains("End to follow"),
            "the last row of a scrolled view has to say what is happening: {row:?}"
        );
    }

    #[test]
    fn a_tool_row_keeps_its_fold_arrow_at_forty_columns() {
        let app = App::new(false);
        let theme = Theme::new(false);
        let mut session = sample_session();
        session.messages.push(Message::user("list the tree"));
        let call = ToolCall::new(
            "shell.run",
            serde_json::json!({"command": "ls -la /a/very/long/path/that/keeps/going"}),
        );
        let id = call.id.clone();
        session.messages.push(Message {
            role: Role::Assistant,
            blocks: vec![Block::ToolCall { call }],
        });
        session.messages.push(Message {
            role: Role::Assistant,
            blocks: vec![Block::ToolResult {
                call: id,
                content: "ok\n[exit 0]".into(),
                trust: Trust::Host,
                ok: true,
            }],
        });
        let rows = transcript(&shown(&app, &mut session, 40, &theme));
        let head = rows
            .iter()
            .find(|row| row.contains("Ran"))
            .unwrap_or_else(|| panic!("the tool row is drawn: {rows:#?}"));

        assert!(
            head.contains("exit 0"),
            "the receipt is the row's verdict and must not be the part that is cut: {head:?}"
        );
        assert!(
            UnicodeWidthStr::width(head.as_str()) <= 40,
            "a row that overflows loses its arrow off the edge: {head:?}"
        );
        assert!(
            head.contains('▶'),
            "the arrow that opens the row must survive forty columns: {head:?}"
        );
    }

    #[test]
    fn a_turn_with_text_still_arriving_reads_as_working_before_the_state_catches_up() {
        let mut session = sample_session();
        session.messages = vec![Message::user("say hi")];
        // The stream buffer can hold text before the turn state reports it, and the header has to
        // follow what is on screen rather than the lagging field.
        session.turn = TurnState::Idle;
        session.streaming = Some(Streaming {
            turn: TurnId::generate(),
            text: "hello".to_owned(),
        });
        session.turn_started_ms = Some(vikram_runtime::types::now_ms().saturating_sub(3_000));
        let app = App::new(false);
        let theme = Theme::new(false);
        let all = transcript(&shown(&app, &mut session, 80, &theme)).join("\n");
        assert!(
            all.contains("Working"),
            "a turn with text arriving is working: {all}"
        );
        assert!(
            !all.contains("Worked"),
            "a turn that has not finished has no receipt: {all}"
        );
    }

    #[test]
    fn a_settled_turn_keeps_its_duration_even_with_no_state_of_its_own() {
        let mut session = sample_session();
        session.messages = vec![
            Message::user("say hi"),
            Message::text(
                Role::Assistant,
                "hi there",
                vikram_contracts::Trust::External,
            ),
        ];
        session.turn = TurnState::Idle;
        session.turn_started_ms = None;
        session.turn_elapsed_ms = 4_200;
        assert!(!session.busy());
        assert_eq!(session.turn_seconds(), 4);
        let app = App::new(false);
        let theme = Theme::new(false);
        let all = transcript(&shown(&app, &mut session, 80, &theme)).join("\n");
        assert!(
            all.contains("Worked · 4.20s"),
            "the receipt keeps the time: {all}"
        );
    }

    #[test]
    fn a_finished_turn_names_itself_then_says_what_it_did() {
        let mut session = sample_session();
        session.messages = vec![
            Message::user("say hi"),
            Message::text(
                Role::Assistant,
                "hi there",
                vikram_contracts::Trust::External,
            ),
        ];
        session.turn = TurnState::Idle;
        session.turn_elapsed_ms = 10_000;
        let app = App::new(false);
        let theme = Theme::new(false);
        let all = transcript(&shown(&app, &mut session, 80, &theme)).join("\n");
        assert!(
            all.contains(&format!("{} hi there", theme.assistant_marker())),
            "a finished turn still says who did the work: {all}"
        );
        assert!(
            all.contains("Worked"),
            "a finished turn says how long it worked: {all}"
        );
        let at = |needle: &str| {
            all.find(needle)
                .unwrap_or_else(|| panic!("{needle:?} missing"))
        };
        assert!(
            at(&format!("{} hi there", theme.assistant_marker())) < at("Worked"),
            "the marker, then the answer, then the receipt: {all}"
        );
    }

    /// A thought the model started and never wrote into still gets its block, and that empty block
    /// used to cost the answer its place on the marker row.
    #[test]
    fn an_answer_after_an_empty_thought_still_opens_the_turn() {
        let mut session = sample_session();
        session.messages = vec![
            Message::user("say hi"),
            Message {
                role: Role::Assistant,
                blocks: vec![
                    Block::Reasoning {
                        text: String::new(),
                        trust: Trust::Model,
                        signature: None,
                    },
                    Block::Text {
                        text: "hi there".into(),
                        trust: Trust::Model,
                    },
                ],
            },
        ];
        session.turn = TurnState::Idle;
        session.turn_elapsed_ms = 1_000;
        let app = App::new(false);
        let theme = Theme::new(false);
        let rows = transcript(&shown(&app, &mut session, 80, &theme));
        let head = format!("{} hi there", theme.assistant_marker());
        assert!(
            rows.iter().any(|row| row.contains(&head)),
            "the answer should hang off the marker row: {rows:#?}"
        );
        assert_eq!(
            rows.iter().filter(|row| row.contains("hi there")).count(),
            1,
            "the answer is printed once: {rows:#?}"
        );
    }

    #[test]
    fn a_long_answer_does_not_push_the_receipt_off_the_row() {
        let mut session = sample_session();
        session.messages = vec![
            Message::user("how are you doing today"),
            Message::text(
                Role::Assistant,
                "I'm doing well today, thanks for asking! How are things with you?",
                Trust::Model,
            ),
        ];
        session.turn = TurnState::Idle;
        session.turn_elapsed_ms = 2_310;
        let app = App::new(false);
        let theme = Theme::new(false);
        let rows = transcript(&shown(&app, &mut session, 60, &theme));
        let receipt = worked_clock(2_310);
        let row = rows
            .iter()
            .find(|row| row.contains(&receipt))
            .expect("the receipt is drawn");
        assert!(
            UnicodeWidthStr::width(row.trim_end()) <= 60,
            "the header must fit the transcript: {row:?} is {} wide",
            UnicodeWidthStr::width(row.trim_end())
        );
        assert!(
            row.starts_with(&format!("{} I'm doing well", theme.assistant_marker())),
            "the answer's opening rides the header: {rows:#?}"
        );
        let joined = rows
            .iter()
            .map(|row| row.split_whitespace().collect::<Vec<_>>().join(" "))
            .collect::<Vec<_>>()
            .join(" ");
        let wanted = "I'm doing well today, thanks for asking! How are things with you?";
        assert!(
            joined
                .replace("Worked · 2.31s", "")
                .replace("  ", " ")
                .contains(wanted),
            "the whole answer survives the cut: {rows:#?}"
        );
        assert_eq!(
            rows.iter()
                .filter(|row| row.contains("I'm doing well"))
                .count(),
            1,
            "the answer's opening is printed once: {rows:#?}"
        );
        let body = rows
            .iter()
            .skip_while(|row| !row.contains(&receipt))
            .skip(1)
            .take_while(|row| !row.starts_with(theme.separator()))
            .map(|row| row.trim())
            .collect::<Vec<_>>();
        assert_eq!(
            body,
            vec!["How are things with you?"],
            "the words the header left behind fill the body instead of standing in a stub row: {rows:#?}"
        );
    }

    #[test]
    fn a_cut_answer_keeps_its_body_rows_full() {
        let mut session = sample_session();
        session.messages = vec![
            Message::user("how are you today?"),
            Message::text(
                Role::Assistant,
                "I'm doing well, thanks for asking — I'm up and running and ready to help you \
                 today. Right now I'm focused on being your personal AI assistant here in the \
                 VIKRAM-CLI workspace, supporting you with whatever tasks come up.",
                Trust::Model,
            ),
        ];
        session.turn = TurnState::Idle;
        session.turn_elapsed_ms = 4_010;
        let app = App::new(false);
        let theme = Theme::new(false);
        let width = 60;
        let rows = transcript(&shown(&app, &mut session, width, &theme));
        let receipt = worked_clock(4_010);
        let body_start = rows
            .iter()
            .position(|row| row.contains(&receipt))
            .expect("the receipt is drawn");
        let body = rows[body_start + 1..]
            .iter()
            .take_while(|row| !row.starts_with(theme.separator()))
            .map(|row| row.trim_end().to_string())
            .collect::<Vec<_>>();
        assert!(
            body.len() >= 3,
            "the answer needs several body rows to prove the wrap: {rows:#?}"
        );
        let full = width - indent::row(indent::TURN);
        for row in body.iter().take(body.len() - 1) {
            assert!(
                UnicodeWidthStr::width(row.as_str()) >= full - 12,
                "a cut answer must not leave a ragged row behind: {row:?} is {} of {full} columns: {rows:#?}",
                UnicodeWidthStr::width(row.as_str())
            );
        }
    }

    #[test]
    fn a_cut_answer_keeps_its_later_paragraphs_whole() {
        let mut session = sample_session();
        session.messages = vec![
            Message::user("how are you today?"),
            Message::text(
                Role::Assistant,
                "I'm doing well today, thanks for asking — I'm here in our workspace and ready to \
                 help. Right now I'm focused on this conversation with you.\n\nHow's your day \
                 going?",
                Trust::Model,
            ),
        ];
        session.turn = TurnState::Idle;
        session.turn_elapsed_ms = 2_790;
        let app = App::new(false);
        let theme = Theme::new(false);
        let width = 60;
        let rows = transcript(&shown(&app, &mut session, width, &theme));
        let receipt = worked_clock(2_790);
        let body_start = rows
            .iter()
            .position(|row| row.contains(&receipt))
            .expect("the receipt is drawn");
        let body = rows[body_start + 1..]
            .iter()
            .take_while(|row| !row.starts_with(theme.separator()))
            .map(|row| row.trim().to_string())
            .collect::<Vec<_>>();
        let full = width - indent::row(indent::TURN);
        let closer = body
            .iter()
            .position(|row| row.is_empty())
            .expect("a blank row separates the two paragraphs");
        for row in &body[..closer.saturating_sub(1)] {
            assert!(
                UnicodeWidthStr::width(row.as_str()) >= full - 12,
                "a cut answer must not leave a ragged row behind: {row:?} is {} of {full} columns: {rows:#?}",
                UnicodeWidthStr::width(row.as_str())
            );
        }
        assert_eq!(
            body[closer + 1..].join(" "),
            "How's your day going?",
            "the second paragraph opens on its own row: {rows:#?}"
        );
    }

    #[test]
    fn the_receipt_is_part_of_the_click_target() {
        let mut session = sample_session();
        session.messages = vec![
            Message::user("say hi"),
            Message::text(Role::Assistant, "hi there", Trust::External),
        ];
        session.turn = TurnState::Idle;
        session.turn_elapsed_ms = 1_100;
        let app = App::new(false);
        let theme = Theme::new(false);
        let (lines, marks) = conversation_lines_with_hits(&app, &session, 80, &theme);
        let rows = transcript(&lines);
        let receipt = worked_clock(1_100);
        let row = rows
            .iter()
            .position(|line| line.contains(&receipt))
            .expect("receipt missing");
        let start = rows[row].find(&receipt).unwrap();
        let receipt_end =
            UnicodeWidthStr::width(&rows[row][..start]) + UnicodeWidthStr::width(receipt.as_str());
        let (hit_row, hit_end, _, tool) = marks
            .iter()
            .find(|(hit_row, ..)| *hit_row == row)
            .expect("header is not clickable");
        assert_eq!(*hit_row, row);
        assert!(!tool, "a turn header folds the turn, not a tool payload");
        assert!(
            usize::from(*hit_end) >= receipt_end,
            "the receipt has to sit inside the fold target: {hit_end} < {receipt_end}"
        );
    }

    /// Two turns used to share one fold key, so clicking a header folded every turn at once.
    fn answer_of(text: &str) -> Message {
        Message {
            role: Role::Assistant,
            blocks: vec![
                Block::Reasoning {
                    text: "thinking".into(),
                    trust: Trust::External,
                    signature: None,
                },
                Block::Text {
                    text: text.into(),
                    trust: Trust::External,
                },
            ],
        }
    }

    #[test]
    fn an_older_turn_keeps_the_receipt_it_earned() {
        let app = App::new(false);
        let mut session = sample_session();
        session.messages.push(Message::user("first"));
        session.messages.push(answer_of("first answer"));
        let first = session.messages.len() - 1;
        session.turn_times.insert(first, 4_000);
        session.messages.push(Message::user("second"));
        session.messages.push(answer_of("second answer"));
        let second = session.messages.len() - 1;
        session.turn_times.insert(second, 10_000);

        let all =
            transcript(&conversation_lines(&app, &session, 80, &Theme::new(false))).join("\n");
        assert!(
            all.contains("Worked · 4.00s"),
            "the first turn lost its clock when the second one started: {all}"
        );
        assert!(
            all.contains("Worked · 10.00s"),
            "the last turn — the one drawn as the open turn rather than a settled message — has no \
             clock: {all}"
        );
    }

    #[test]
    fn a_turn_with_no_answer_shows_what_it_did_instead_of_a_bare_name_row() {
        let call = ToolCall::new("terminal", serde_json::json!({"action": "open"}));
        let id = call.id.clone();
        let mut session = sample_session();
        session.messages = vec![
            Message::user("run the game"),
            Message {
                role: Role::Assistant,
                blocks: vec![Block::ToolCall { call }],
            },
            Message::tool_result(id, "opened terminal session `snake-game`", true),
        ];
        session.turn = TurnState::Idle;
        let app = App::new(false);
        let theme = Theme::new(false);
        let all = transcript(&conversation_lines(&app, &session, 80, &theme)).join("\n");
        assert!(
            all.contains("Terminal"),
            "a tool-only turn must not fold to an empty name row: {all}"
        );
    }

    #[test]
    fn folding_one_turn_leaves_the_other_one_open() {
        let settled = |thought: &str, answer: &str| Message {
            role: Role::Assistant,
            blocks: vec![
                Block::Reasoning {
                    text: thought.into(),
                    trust: vikram_contracts::Trust::External,
                    signature: None,
                },
                Block::Text {
                    text: answer.into(),
                    trust: vikram_contracts::Trust::External,
                },
            ],
        };
        let mut session = sample_session();
        session.messages = vec![
            Message::user("first"),
            settled("first thought", "first answer"),
            Message::user("second"),
            settled("second thought", "second answer"),
        ];
        session.turn = TurnState::Idle;
        let app = App::new(false);
        let theme = Theme::new(false);

        let marks = conversation_lines_with_hits(&app, &session, 80, &theme).1;
        let headers: Vec<ThoughtKey> = marks
            .iter()
            .filter(|(_, _, key, _)| key.0 == ACTIVITY_TURN)
            .map(|(_, _, key, _)| *key)
            .collect();
        assert_eq!(headers.len(), 2, "one header per turn: {headers:?}");
        assert_ne!(
            headers[0], headers[1],
            "two turns must not answer to one fold key: {headers:?}"
        );

        // Both turns start folded, so the first thing a click does is open one of them.
        let quiet = transcript(&conversation_lines(&app, &session, 80, &theme)).join("\n");
        assert!(
            !quiet.contains("Thinking"),
            "a finished turn starts folded: {quiet}"
        );
        session.toggle_thought(headers[0]);
        let all = transcript(&conversation_lines(&app, &session, 80, &theme)).join("\n");
        assert!(
            all.contains("Thinking"),
            "the opened turn shows its work: {all}"
        );
        assert_eq!(
            all.matches("Thinking").count(),
            1,
            "the turn nobody touched stays folded: {all}"
        );
        assert!(
            all.contains("first answer") && all.contains("second answer"),
            "a fold hides the work, never the answer: {all}"
        );
    }

    // -----------------------------------------------------------------------
    // the markdown cache
    //
    // A transcript is redrawn on every runtime event and on a 120ms tick. Re-parsing the whole
    // visible history each time was O(buffer) work per frame, and it is what made a long turn feel
    // frozen. These tests pin the two halves of the fix: a redraw that changed nothing parses
    // nothing, and a redraw that changed only the tail parses only the tail.
    // -----------------------------------------------------------------------

    #[test]
    fn a_second_render_of_an_unchanged_transcript_reuses_every_parsed_body() {
        let app = App::new(false);
        let theme = Theme::new(false);
        let mut session = sample_session();
        session.messages.push(Message::user("what is a monad"));
        session.messages.push(Message::text(
            Role::Assistant,
            "A **monad** is a way to chain work.\n\n- one\n- two",
            Trust::Host,
        ));

        let first = conversation_lines(&app, &session, 76, &theme);
        let parsed = app.conversation_cache.parse_count();
        assert!(parsed > 0, "the first render has to parse something");

        let second = conversation_lines(&app, &session, 76, &theme);

        assert_eq!(
            app.conversation_cache.parse_count(),
            parsed,
            "a redraw of an unchanged transcript must not re-parse a single body"
        );
        assert_eq!(
            transcript(&first),
            transcript(&second),
            "the cached rows are the rows the first render drew"
        );
    }

    #[test]
    fn a_render_after_the_tail_changed_parses_only_the_new_message() {
        let app = App::new(false);
        let theme = Theme::new(false);
        let mut session = sample_session();
        session.messages.push(Message::user("first question"));

        conversation_lines(&app, &session, 76, &theme);
        let parsed = app.conversation_cache.parse_count();

        session.messages.push(Message::user("second question"));
        let rows = transcript(&conversation_lines(&app, &session, 76, &theme));

        assert_eq!(
            app.conversation_cache.parse_count(),
            parsed + 1,
            "only the message that changed is parsed again, not the whole transcript"
        );
        assert!(rows.iter().any(|row| row.contains("first question")));
        assert!(rows.iter().any(|row| row.contains("second question")));
    }

    #[test]
    fn the_streaming_buffer_is_reparsed_at_most_once_per_interval_and_forced_once_it_ends() {
        let app = App::new(false);
        let theme = Theme::new(false);
        let cache = &app.conversation_cache;
        let start = std::time::Instant::now();

        let first = cache.streaming("one", 40, &theme, start);
        assert_eq!(transcript(&first), vec!["one".to_owned()]);
        let parsed = cache.parse_count();

        let early = cache.streaming(
            "one two",
            40,
            &theme,
            start + std::time::Duration::from_millis(10),
        );
        assert_eq!(
            cache.parse_count(),
            parsed,
            "a delta inside the interval draws the last parse instead of starting another"
        );
        assert_eq!(
            transcript(&early),
            vec!["one".to_owned()],
            "the operator sees the previous frame for one tick; the tick catches up"
        );

        cache.end_stream();
        let flushed = cache.streaming(
            "one two",
            40,
            &theme,
            start + std::time::Duration::from_millis(10),
        );
        assert_eq!(
            cache.parse_count(),
            parsed + 1,
            "the end of a stream forces the final text through the parser"
        );
        assert_eq!(
            transcript(&flushed),
            vec!["one two".to_owned()],
            "the final state is never dropped"
        );
    }

    #[test]
    fn thinking_collapses_to_one_row_and_opens_from_it() {
        let app = App::new(false);
        let mut session = sample_session();
        session.messages.push(Message::user("why"));
        session.messages.push(thinking_then_answer(24));
        let theme = Theme::new(false);
        open_turns(&mut session);

        let folded = transcript(&conversation_lines(&app, &session, 80, &theme));
        let summary = folded
            .iter()
            .find(|row| row.contains("Thinking"))
            .unwrap_or_else(|| panic!("the Thinking row is drawn: {folded:#?}"));
        assert!(
            summary.contains(&format!("{} Thinking", ellipsis_pointing(&theme, false))),
            "a folded thought is one quiet row: {folded:#?}"
        );
        assert_eq!(
            folded.iter().filter(|row| row.contains("Thinking")).count(),
            1,
            "folding is one row per block: {folded:#?}"
        );
        assert!(
            !folded.iter().any(|row| row.contains("thought line 2")),
            "a folded block prints none of its body: {folded:#?}"
        );

        session.toggle_thought((1, 0));
        let opened = transcript(&conversation_lines(&app, &session, 80, &theme));
        assert!(
            opened.iter().any(|row| row.contains("thought line 24")),
            "the key opens the whole block: {opened:#?}"
        );
        assert!(
            opened
                .iter()
                .any(|row| row.contains(&format!("{} Thinking", ellipsis_pointing(&theme, true)))),
            "the opened row says it can be folded again: {opened:#?}"
        );
    }

    #[test]
    fn image_blocks_render_as_honest_placeholders() {
        let home = tempfile::tempdir().unwrap();
        let _guard = crate::widgets::image::HOME_LOCK.lock().unwrap();
        unsafe { std::env::set_var("VIKRAM_HOME", home.path()) };
        let app = App::new(false);
        let mut session = sample_session();
        session.messages.push(Message::user_with_images(
            "look at these",
            vec![
                vikram_contracts::ImageSource::url("https://example.test/shot.png"),
                vikram_contracts::ImageSource::data("image/png", "UE5HAAAA"),
                vikram_contracts::ImageSource::data("image/jpeg", "SlBFRwAA"),
            ],
        ));
        session.turn = TurnState::Idle;
        let theme = Theme::new(false);
        let all = transcript(&shown(&app, &mut session, 78, &theme)).join("\n");

        assert!(all.contains("look at these"), "text is unchanged: {all}");
        assert_eq!(
            all.matches("[image:").count(),
            3,
            "one row per image block: {all}"
        );
        assert!(all.contains("shot.png"), "got {all}");
        assert!(all.contains("image/png"), "got {all}");
        assert!(all.contains("image/jpeg"), "got {all}");
    }

    #[test]
    fn a_settled_multi_step_turn_draws_one_header_and_one_answer() {
        let app = App::new(false);
        let mut session = sample_session();
        session.messages.push(Message::user("fix the failing test"));

        let call = ToolCall::new("shell.run", serde_json::json!({"command": "cargo test"}));
        let call_id = call.id.clone();
        session.messages.push(Message {
            role: Role::Assistant,
            blocks: vec![
                Block::Text {
                    text: "running the suite".into(),
                    trust: Trust::Model,
                },
                Block::ToolCall { call },
            ],
        });
        session
            .messages
            .push(Message::tool_result(call_id, "test result: FAILED", false));
        session.messages.push(Message {
            role: Role::Assistant,
            blocks: vec![Block::Text {
                text: "Fixed: the fixture now resets the clock.".into(),
                trust: Trust::Model,
            }],
        });
        session.turn = TurnState::Idle;

        let theme = Theme::new(false);
        let rows = transcript(&conversation_lines(&app, &session, 80, &theme));

        assert_eq!(
            rows.iter().filter(|row| row.contains('✻')).count(),
            1,
            "a turn has one header, whatever its step count: {rows:#?}"
        );
        assert_eq!(
            rows.iter()
                .filter(|row| row.contains("Fixed: the fixture now resets the clock."))
                .count(),
            1,
            "the answer is drawn once, not once per step: {rows:#?}"
        );
    }
}
