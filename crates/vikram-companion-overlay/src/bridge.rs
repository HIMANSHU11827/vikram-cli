//! The live half: Vikram's own event stream, decoded and turned into a face.
//!
//! On its own the overlay is a loop with a clock. This module gives it something to be about: the
//! same runtime events the terminal and every linked device read, served by `vikram link serve` on
//! the WebSocket it already exposes at `/events`.
//!
//! # The transport, as it exists
//!
//! There is no new protocol here. [`vikram_link::server`] upgrades a `GET /events` request to a
//! WebSocket, authenticates it from the `token` query parameter (or a bearer header), and writes
//! one JSON [`WireEvent`] per text frame. So the bridge is a WebSocket client: `tungstenite`,
//! the crate the server half is built on, at the same version. The default endpoint is
//! [`DEFAULT_URL`], which is what `vikram link serve` prints as `http://127.0.0.1:7717` plus the
//! `/events` route.
//!
//! A token is required by that server for every request, including the upgrade. `VIKRAM_LINK_TOKEN`
//! (the bootstrap secret) is sent as `?token=`, or a minted secret is passed inside the URL itself:
//! `--connect 'ws://127.0.0.1:7717/events?token=vlink_...'`.
//!
//! # What is drawn, and what is not
//!
//! An event says what the runtime is *doing*; it never says what the runtime *sounds* like. This
//! mapping therefore only moves the body between idle, thinking and a few moods.
//! [`CompanionState::speaking`] and [`CompanionState::listening`] are not its business either:
//! they belong to the voice phase, which a host that owns the audio in-process (`vikram
//! companion`) feeds through [`crate::surface::Spec::voice`] — never through this feed, because
//! no event carries an envelope.
//!
//! # The seam
//!
//! Everything that decides a face is pure — [`absorb`], [`companion`], [`state_for`], [`decode_line`],
//! [`Backoff::next`], [`LinkEvent::note`] — so it is all tested without a socket. The only I/O is
//! [`Link`], one thread and one connection.

use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use calloop::channel::Sender;
use tungstenite::Message;
use tungstenite::client::IntoClientRequest;
use tungstenite::http::Uri;
use tungstenite::protocol::WebSocket;
use vikram_companion::{CompanionState, Emote, Mood, Readout};
use vikram_link::wire::{EventKind, WireEvent};
use vikram_runtime::types::TurnOutcome;

/// Where `vikram link serve` puts its event stream with no flags.
pub const DEFAULT_URL: &str = "ws://127.0.0.1:7717/events";

/// How long an upset stays on the face after one error, in stream milliseconds.
pub const UPSET_HOLD_MS: u64 = 2_500;

/// How long a good tool stays happy on the face, in stream milliseconds.
pub const TOOL_HAPPY_HOLD_MS: u64 = 800;

/// How long a completed turn celebrates — the reference's hype act runs 2.8 s on the globe;
/// two seconds reads as a spin-up, not a seizure.
pub const CELEBRATE_HOLD_MS: u64 = 2_000;

/// How long the stream may stay quiet after its last event before the face falls sleepy:
/// spin all but stopped, heart dimmed to a dot. Thirty seconds, against the reference's
/// twelve, because this panel also carries approvals and plans that outlive a glance.
pub const IDLE_SLEEP_MS: u64 = 30_000;

/// How long an emote glyph takes to fade in once it replaces the previous one. The renderer
/// takes the fade as a level, so the surface stamps when the glyph changed and asks here.
pub const EMOTE_FADE_SECS: f32 = 0.09;

/// The emote's fade at `now_s`, stamped at `changed_at_s`: 0 until the stamp, 1 once the
/// fade window is over. A stamp in the far past (the default) is fully faded in.
pub fn emote_fade(now_s: f32, changed_at_s: f32) -> f32 {
    let elapsed = now_s - changed_at_s;
    if !elapsed.is_finite() || elapsed >= EMOTE_FADE_SECS {
        return 1.0;
    }
    if elapsed <= 0.0 {
        return 0.0;
    }
    (elapsed / EMOTE_FADE_SECS).clamp(0.0, 1.0)
}

/// The first wait after a failed attempt.
pub const BACKOFF_START_MS: u64 = 500;

/// The longest wait between two attempts.
pub const BACKOFF_CAP_MS: u64 = 15_000;

/// Attempts before the bridge says it is retrying at the cap: about half a minute in total. It
/// keeps trying after this — a link server started later is still worth reaching.
pub const MAX_ATTEMPTS: u32 = 6;

/// How long one TCP connect may take before it counts as a failed attempt.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);

/// How long the upgrade may take. The server answers at once, or not at all.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);

/// How long one read waits before the thread checks whether it was told to stop.
const READ_TICK: Duration = Duration::from_millis(250);

/// How long a session has to live before it counts as a working server: a socket that is accepted
/// and closed at once is a failing server, and must not refresh the reconnect schedule.
pub const STABLE_SESSION: Duration = Duration::from_secs(30);

/// The printable form of a link URL: scheme, host, port and path, with the whole query dropped.
///
/// The query is where the token lives (`?token=vlink_…`, either from `VIKRAM_LINK_TOKEN` or inside
/// a `--connect` argument), and a URL is printed in notes, errors and the exit summary. Nothing that
/// prints a URL may print a secret, so every printer goes through this.
pub fn redact_url(url: &str) -> String {
    let route = url.split(['?', '#']).next().unwrap_or_default();
    let Some((scheme, rest)) = route.split_once("://") else {
        // No authority to hide behind: the whole thing is the route.
        return route.to_string();
    };
    // `user:password@host` is a credential too: keep the host and drop what precedes it.
    let authority_end = rest.find('/').unwrap_or(rest.len());
    let (authority, path) = rest.split_at(authority_end);
    let host = authority.rsplit('@').next().unwrap_or(authority);
    format!("{scheme}://{host}{path}")
}

/// The current time, on the clock `ts_ms` is stamped from.
pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or(0)
}

fn select_env_token<'a>(
    link_token: Option<&'a str>,
    gateway_token: Option<&'a str>,
) -> Option<&'a str> {
    link_token
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .or_else(|| gateway_token.map(str::trim).filter(|t| !t.is_empty()))
}

/// Read the link token from `VIKRAM_LINK_TOKEN`, falling back to `VIKRAM_GATEWAY_TOKEN`
/// when `VIKRAM_LINK_TOKEN` is unset or blank.
pub fn env_token() -> Option<String> {
    let link = std::env::var("VIKRAM_LINK_TOKEN").ok();
    let gateway = std::env::var("VIKRAM_GATEWAY_TOKEN").ok();
    select_env_token(link.as_deref(), gateway.as_deref()).map(str::to_owned)
}

/// The URL to open, with `VIKRAM_LINK_TOKEN` as the query token when the environment has one and
/// the URL does not already name a token. Secrets are `vlink_` plus hex, so nothing needs escaping.
///
/// "Already names a token" means a `token` parameter in the query — `?mytoken=` or a `token=` in
/// the path or fragment is not one — and a `#fragment` stays last: a query appended after it
/// would be part of the fragment, not the request.
pub fn with_token(url: &str, token: Option<&str>) -> String {
    let Some(token) = token.map(str::trim).filter(|token| !token.is_empty()) else {
        return url.to_owned();
    };
    let (base, fragment) = match url.split_once('#') {
        Some((base, fragment)) => (base, Some(fragment)),
        None => (url, None),
    };
    let has_token = base.split_once('?').is_some_and(|(_, query)| {
        query
            .split('&')
            .any(|pair| pair.split('=').next() == Some("token"))
    });
    if has_token {
        return url.to_owned();
    }
    let separator = if base.contains('?') { '&' } else { '?' };
    match fragment {
        Some(fragment) => format!("{base}{separator}token={token}#{fragment}"),
        None => format!("{base}{separator}token={token}"),
    }
}

/// One line of the stream, as this client understands it.
pub fn decode_line(line: &str) -> Result<WireEvent, String> {
    serde_json::from_str(line).map_err(|error| error.to_string())
}

/// What the bridge knows between two events.
#[derive(Clone, Debug, PartialEq)]
pub struct BridgeState {
    /// The mood the last event left behind.
    pub mood: Mood,
    /// A turn or a tool is running.
    pub thinking: bool,
    /// When a temporary mood ends, on the stream's clock. `None` means it holds until the next
    /// event — an approval waits for a human, so it has no deadline.
    pub until_ms: Option<u64>,
    /// Whether this state came from a socket that is still open. A turn that was running when the
    /// stream died must not hold the presence on screen forever, so [`crate::presence::busy`] only
    /// believes a state that is connected.
    pub connected: bool,
    /// The reaction glyph the last event left behind. It follows the mood's clock: a timed
    /// mood's glyph retires with it, a held mood's glyph holds.
    pub emote: Emote,
    /// When the last event of any kind arrived, on the stream's clock. Every event stamps it —
    /// a metrics tick is still proof the runtime is alive — and [`companion`] reads the quiet
    /// since it to fall sleepy. `None` until the first event lands.
    pub last_event_ms: Option<u64>,
    /// The HUD readout panel the last big moment opened, and when it opened on the stream's
    /// clock. Unread events leave both alone, so a panel opened by an error closes on its own
    /// clock while ordinary events stream past underneath it.
    pub readout: Readout,
    pub readout_at_ms: Option<u64>,
    /// What the currently running tool is acting on: the `resource` of the last
    /// `ToolStarted`, verbatim. [`absorb`] sets it on `ToolStarted` (an empty resource
    /// sets `None`), carries it across every other event — a `ToolFinished`, streamed
    /// text, even an error — and clears it on `TurnFinished`, so it names the target of
    /// the tool the turn is currently inside, or `None` between turns. The surface reads
    /// it directly to point at that tool's window; [`companion`] does not project it.
    pub tool_resource: Option<String>,
    /// Whether the turn's last tool finished badly and no tool has succeeded since: the
    /// memory the bolt readout strikes on recovery. Set on a failed `ToolFinished`, cleared
    /// on a successful one and on `TurnFinished`, carried across every other event.
    pub tool_failed: bool,
    /// Instruction marks the agent drew for the operator this turn, in global logical
    /// pixels: read from a `draw` tool's arguments by [`absorb`], carried across the turn,
    /// cleared when the turn ends. Empty between turns. The surface renders these (shifted
    /// into panel pixels) until the turn ends; [`companion`] does not project them.
    pub agent_ink: Vec<crate::layout::Point>,
    /// The `draw` tool's caption for those marks, when it sent a usable one (non-blank,
    /// within the tool's own 80-character bound): shown in the bubble while the marks stand.
    pub agent_ink_label: Option<String>,
}

impl Default for BridgeState {
    fn default() -> Self {
        // "No feed" is not "a feed that is idle": the default is what a caller gets before it has
        // been told otherwise, and it must not claim a connection.
        Self::disconnected()
    }
}

impl BridgeState {
    /// Nothing has happened yet: idle, neutral, no deadline.
    pub fn idle() -> Self {
        Self {
            mood: Mood::Neutral,
            thinking: false,
            until_ms: None,
            connected: true,
            emote: Emote::None,
            last_event_ms: None,
            readout: Readout::None,
            readout_at_ms: None,
            tool_resource: None,
            tool_failed: false,
            agent_ink: Vec::new(),
            agent_ink_label: None,
        }
    }

    /// The feed is gone: no mood, nothing running, and no claim to a connection.
    pub fn disconnected() -> Self {
        Self {
            mood: Mood::Neutral,
            thinking: false,
            until_ms: None,
            connected: false,
            emote: Emote::None,
            last_event_ms: None,
            readout: Readout::None,
            readout_at_ms: None,
            tool_resource: None,
            tool_failed: false,
            agent_ink: Vec::new(),
            agent_ink_label: None,
        }
    }

    /// The mood to draw at `now_ms`; a temporary one that has run out is no mood at all.
    pub fn mood_at(&self, now_ms: u64) -> Mood {
        match self.until_ms {
            Some(until) if now_ms >= until => Mood::Neutral,
            _ => self.mood,
        }
    }

    /// The glyph to draw at `now_ms`; it retires on the same clock as its mood.
    pub fn emote_at(&self, now_ms: u64) -> Emote {
        match self.until_ms {
            Some(until) if now_ms >= until => Emote::None,
            _ => self.emote,
        }
    }

    fn working() -> Self {
        Self {
            mood: Mood::Neutral,
            thinking: true,
            until_ms: None,
            connected: true,
            // No glyph for ordinary thinking/streaming: the scan and the thought dots already
            // say so. `?` is reserved for waiting on the human (see `holding` below), so it
            // does not float over the transcript for a whole turn.
            emote: Emote::None,
            last_event_ms: None,
            readout: Readout::None,
            readout_at_ms: None,
            tool_resource: None,
            tool_failed: false,
            agent_ink: Vec::new(),
            agent_ink_label: None,
        }
    }

    fn holding(mood: Mood, emote: Emote, readout: Readout, readout_at_ms: Option<u64>) -> Self {
        Self {
            mood,
            thinking: false,
            until_ms: None,
            connected: true,
            emote,
            last_event_ms: None,
            readout,
            readout_at_ms,
            tool_resource: None,
            tool_failed: false,
            agent_ink: Vec::new(),
            agent_ink_label: None,
        }
    }

    fn upset(ts_ms: u64) -> Self {
        Self {
            mood: Mood::Upset,
            thinking: false,
            until_ms: Some(ts_ms.saturating_add(UPSET_HOLD_MS)),
            connected: true,
            emote: Emote::Error,
            last_event_ms: None,
            readout: Readout::Alarm,
            readout_at_ms: Some(ts_ms),
            tool_resource: None,
            tool_failed: false,
            agent_ink: Vec::new(),
            agent_ink_label: None,
        }
    }

    fn happy_tool(ts_ms: u64) -> Self {
        Self {
            mood: Mood::Happy,
            thinking: true,
            until_ms: Some(ts_ms.saturating_add(TOOL_HAPPY_HOLD_MS)),
            connected: true,
            emote: Emote::Idea,
            last_event_ms: None,
            readout: Readout::None,
            readout_at_ms: None,
            tool_resource: None,
            tool_failed: false,
            agent_ink: Vec::new(),
            agent_ink_label: None,
        }
    }

    /// A completed turn, celebrated the way the reference's hype act plays on the globe:
    /// fast spin, deep ripple, a bigger heart, for the hold and then done.
    fn celebrate(ts_ms: u64) -> Self {
        Self {
            mood: Mood::Hype,
            thinking: false,
            until_ms: Some(ts_ms.saturating_add(CELEBRATE_HOLD_MS)),
            connected: true,
            emote: Emote::Idea,
            last_event_ms: None,
            readout: Readout::Heart,
            readout_at_ms: Some(ts_ms),
            tool_resource: None,
            tool_failed: false,
            agent_ink: Vec::new(),
            agent_ink_label: None,
        }
    }

    /// The streamed text was withdrawn — a stop gate, the stuck detector or a failed verify
    /// sent the model back for a different answer. Dizzy for the hold: the pitch wobbles.
    fn dizzy(ts_ms: u64) -> Self {
        Self {
            mood: Mood::Dizzy,
            thinking: false,
            until_ms: Some(ts_ms.saturating_add(UPSET_HOLD_MS)),
            connected: true,
            emote: Emote::None,
            last_event_ms: None,
            readout: Readout::None,
            readout_at_ms: None,
            tool_resource: None,
            tool_failed: false,
            agent_ink: Vec::new(),
            agent_ink_label: None,
        }
    }

    /// A cut-off answer: not an error, not a success — tired for the hold.
    fn tired(ts_ms: u64) -> Self {
        Self {
            mood: Mood::Tired,
            thinking: false,
            until_ms: Some(ts_ms.saturating_add(UPSET_HOLD_MS)),
            connected: true,
            emote: Emote::Note,
            last_event_ms: None,
            readout: Readout::None,
            readout_at_ms: None,
            tool_resource: None,
            tool_failed: false,
            agent_ink: Vec::new(),
            agent_ink_label: None,
        }
    }
}

/// What one event does to the bridge. Pure: no socket, no wall clock — `ts_ms` in the event is the
/// clock, so a temporary mood is measured on the stream's own timeline.
///
/// The mapping is deliberately narrow. A turn that is streaming is *thinking*, not talking, because
/// nothing has been voiced, and it carries no glyph — the thinking scan and thought dots say so,
/// while `?` is kept for the moments below that actually wait on the human; a tool that finishes
/// well is briefly happy over the thinking that continues; an approval and a question are *upset*,
/// because the runtime is blocked on the human, and hold `?` (with the clock readout) until answered;
/// an error is briefly upset; a completed turn celebrates briefly (the reference's
/// hype act, which is what `Mood::Hype` is *for* on the globe); a truncated answer is briefly
/// tired; a shutdown is tired and holds. Everything else — metrics, status, notices, roster
/// changes, a reader that lagged — leaves the face alone, but still stamps the idle clock: a
/// quiet stream, not a busy one, is what puts the sphere to sleep. Two more moments earn their
/// faces: a withdrawn stream (`StreamReset`) is dizzy, and a second approval arriving while the
/// first is still held is a shout. Alongside the face, `absorb` tracks what the running tool
/// is acting on in [`BridgeState::tool_resource`]: set by `ToolStarted`, carried across the
/// rest of the turn, cleared by `TurnFinished`.
/// The marks a `draw` tool asked for, read from its arguments JSON: `points` as `[x, y]`
/// pairs in global logical pixels. The runtime tool validates before it runs; this read is
/// defensive anyway — malformed entries are skipped, at most the first 64 marks stand
/// (the tool's own bound), wild coordinates (>= 10000) are dropped, and fewer than two
/// surviving points is no stroke at all.
pub fn parse_draw_points(arguments: &str) -> Vec<crate::layout::Point> {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(arguments) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    collect_shape_points(&value, &mut out);
    if let Some(beats) = value.get("beats").and_then(|b| b.as_array()) {
        for beat in beats.iter().take(16) {
            collect_shape_points(beat, &mut out);
        }
    }
    out.truncate(128);
    if out.len() < 2 { Vec::new() } else { out }
}

fn push_point(out: &mut Vec<crate::layout::Point>, x: f64, y: f64) {
    if x.is_finite() && y.is_finite() && x.abs() <= 10_000.0 && y.abs() <= 10_000.0 {
        out.push(crate::layout::Point::new(x, y));
    }
}

fn collect_shape_points(value: &serde_json::Value, out: &mut Vec<crate::layout::Point>) {
    if let Some(points) = value.get("points").and_then(|p| p.as_array()) {
        for point in points.iter().take(64) {
            if let (Some(x), Some(y)) = (
                point.get(0).and_then(|v| v.as_f64()),
                point.get(1).and_then(|v| v.as_f64()),
            ) {
                push_point(out, x, y);
            }
        }
    }
    if let Some(ring) = value.get("ring")
        && let (Some(cx), Some(cy), Some(r)) = (
            ring.get("cx").and_then(|v| v.as_f64()),
            ring.get("cy").and_then(|v| v.as_f64()),
            ring.get("r").and_then(|v| v.as_f64()),
        )
        && r > 0.0
    {
        // Hand-drawn overshooting ring matching Roamies `ink.js::ringPts`.
        for i in 0..=32 {
            let a = -2.2 + (i as f64 / 30.0) * std::f64::consts::TAU;
            let k = 1.0 + 0.05 * (i as f64 * 1.7).sin() + if i > 28 { 0.06 } else { 0.0 };
            push_point(out, cx + a.cos() * r * k, cy + a.sin() * r * k);
        }
    }
    if let Some(arrow) = value.get("arrow")
        && let (Some(from), Some(to)) = (
            arrow.get("from").and_then(|v| v.as_array()),
            arrow.get("to").and_then(|v| v.as_array()),
        )
        && let (Some(x1), Some(y1), Some(x2), Some(y2)) = (
            from.first().and_then(|v| v.as_f64()),
            from.get(1).and_then(|v| v.as_f64()),
            to.first().and_then(|v| v.as_f64()),
            to.get(1).and_then(|v| v.as_f64()),
        )
    {
        push_point(out, x1, y1);
        push_point(out, x2, y2);
        let dx = x2 - x1;
        let dy = y2 - y1;
        let len = dx.hypot(dy);
        if len > 1.0 {
            let ux = dx / len;
            let uy = dy / len;
            let head = (len * 0.22).clamp(10.0, 22.0);
            let wing = head * 0.5;
            push_point(out, x2 - ux * head + uy * wing, y2 - uy * head - ux * wing);
            push_point(out, x2, y2);
            push_point(out, x2 - ux * head - uy * wing, y2 - uy * head + ux * wing);
        }
    }
    if let Some(rect) = value.get("box").or_else(|| value.get("rect"))
        && let (Some(x), Some(y), Some(w), Some(h)) = (
            rect.get("x").and_then(|v| v.as_f64()),
            rect.get("y").and_then(|v| v.as_f64()),
            rect.get("w").and_then(|v| v.as_f64()),
            rect.get("h").and_then(|v| v.as_f64()),
        )
    {
        push_point(out, x, y);
        push_point(out, x + w, y);
        push_point(out, x + w, y + h);
        push_point(out, x, y + h);
        push_point(out, x, y);
    }
}

/// A `draw` tool's caption, read defensively like its points: a non-blank string within
/// the tool's own 80-character bound, else no caption (the marks still stand).
pub fn parse_draw_label(arguments: &str) -> Option<String> {
    let value = serde_json::from_str::<serde_json::Value>(arguments).ok()?;
    let label = value
        .get("label")
        .or_else(|| value.get("say"))
        .or_else(|| {
            value
                .get("beats")
                .and_then(|b| b.as_array())
                .and_then(|arr| arr.first())
                .and_then(|beat| beat.get("label").or_else(|| beat.get("say")))
        })?
        .as_str()?;
    (!label.trim().is_empty() && label.chars().count() <= 80).then(|| label.to_owned())
}

pub fn absorb(prev: &BridgeState, event: &WireEvent) -> BridgeState {
    let mut next = match &event.event {
        EventKind::UserMessage { .. }
        | EventKind::StreamStarted { .. }
        | EventKind::StreamThinkingDelta { .. }
        | EventKind::StreamDelta { .. }
        | EventKind::ToolStarted { .. }
        | EventKind::ApprovalResolved { .. } => BridgeState::working(),

        EventKind::ToolFinished { ok: true, .. } => BridgeState::happy_tool(event.ts_ms),

        EventKind::ToolFinished { ok: false, .. } => BridgeState::upset(event.ts_ms),

        // The text streamed so far is withdrawn: the model is sent back for a different
        // answer, which is the dizzy face's one honest trigger in this feed.
        EventKind::StreamReset { .. } => BridgeState::dizzy(event.ts_ms),

        // Read the verdict, not the activity: a finished, a refused and a cut-off answer all leave
        // the session `Idle` now, so `state` can no longer tell them apart. A completion is
        // celebrated, a cut-off answer is tired, and every other verdict — failed, refused,
        // budget-spent, timed-out, cancelled, unknowable — is upset for the hold.
        EventKind::TurnFinished { outcome, .. } => match outcome {
            TurnOutcome::Completed => BridgeState::celebrate(event.ts_ms),
            TurnOutcome::Truncated => BridgeState::tired(event.ts_ms),
            TurnOutcome::Failed
            | TurnOutcome::Indeterminate
            | TurnOutcome::Cancelled
            | TurnOutcome::Refused
            | TurnOutcome::BudgetExhausted
            | TurnOutcome::PromptTimeout => BridgeState::upset(event.ts_ms),
        },

        // Both are the runtime waiting on a person, which is what an upset face is for. Neither
        // expires: it is answered by an event, not by the clock. A second block arriving while
        // the first is still held wide-eyed instead — the shout face (lid forced open, tremor) —
        // and further blocks keep it there rather than downgrading back to upset. A held upset
        // is the one with no deadline; a timed upset from an error does not count as waiting.
        EventKind::ApprovalRequested(_) | EventKind::UserQuestion { .. } => {
            let mood = if prev.until_ms.is_none() && matches!(prev.mood, Mood::Upset | Mood::Shout)
            {
                Mood::Shout
            } else {
                Mood::Upset
            };
            BridgeState::holding(mood, Emote::Ask, Readout::Clock, Some(event.ts_ms))
        }

        EventKind::Error { .. } => BridgeState::upset(event.ts_ms),

        EventKind::Shutdown => BridgeState::holding(Mood::Tired, Emote::Note, Readout::None, None),

        // An event arrived, so the socket it arrived on is open, whatever the previous state
        // claimed. Everything else about the face is left alone.
        _ => {
            let mut state = prev.clone();
            state.connected = true;
            state
        }
    };
    // The tool target rides across the face changes above: those constructors are fresh
    // faces carrying no target, so without this the streamed delta after a `ToolStarted`
    // would forget what the tool is acting on. Only a new `ToolStarted` replaces it (an
    // empty resource replaces it with none) and only `TurnFinished` clears it — a tool
    // finishing, well or badly, leaves the target for the turn's next tool to overwrite.
    match &event.event {
        EventKind::ToolStarted { resource, .. } => {
            next.tool_resource = (!resource.is_empty()).then(|| resource.clone());
        }
        EventKind::TurnFinished { .. } => next.tool_resource = None,
        _ => next.tool_resource = prev.tool_resource.clone(),
    }
    // The bolt: a tool succeeding right after one failed is the reference's motivate
    // moment — recovery, struck once. The failure memory itself rides across the fresh
    // faces above exactly like the tool target does.
    match &event.event {
        EventKind::ToolFinished { ok: true, .. } if prev.tool_failed => {
            next.readout = Readout::Bolt;
            next.readout_at_ms = Some(event.ts_ms);
            next.tool_failed = false;
        }
        // A second failure in a row escalates the alarm to anger; the upset mood underneath
        // is the constructor's, unchanged.
        EventKind::ToolFinished { ok: false, .. } if prev.tool_failed => {
            next.readout = Readout::Anger;
            next.readout_at_ms = Some(event.ts_ms);
            next.tool_failed = true;
        }
        EventKind::ToolFinished { ok, .. } => next.tool_failed = !ok,
        // A turn that completes despite its failures burns instead of celebrating clean:
        // the flame is the recovery, the heart the straightforward success.
        EventKind::TurnFinished {
            outcome: TurnOutcome::Completed,
            ..
        } if prev.tool_failed => {
            next.readout = Readout::Flame;
            next.readout_at_ms = Some(event.ts_ms);
            next.tool_failed = false;
        }
        EventKind::TurnFinished { .. } => next.tool_failed = false,
        _ => next.tool_failed = prev.tool_failed,
    }
    // The agent's drawn marks ride the same way: a `draw` tool replaces them (its arguments
    // are the drawing), everything else carries them, and the turn ending clears them.
    match &event.event {
        EventKind::ToolStarted {
            name, arguments, ..
        } if name == "draw" => {
            next.agent_ink = parse_draw_points(arguments);
            next.agent_ink_label = parse_draw_label(arguments);
        }
        EventKind::TurnFinished { .. } => {
            next.agent_ink = Vec::new();
            next.agent_ink_label = None;
        }
        _ => {
            next.agent_ink = prev.agent_ink.clone();
            next.agent_ink_label = prev.agent_ink_label.clone();
        }
    }
    next.last_event_ms = Some(event.ts_ms);
    next
}

/// Project the bridge onto the renderer. `t` is the animation clock the overlay owns; `now_ms`
/// retires a temporary mood. `speaking` and `listening` stay at their defaults here: the feed
/// carries no audio, and the surface overwrites them from the host's [`crate::voice::VoiceLevels`]
/// when there is one.
pub fn companion(state: &BridgeState, now_ms: u64, t: f32) -> CompanionState {
    let mood = state.mood_at(now_ms);
    // A long quiet after the last event of any kind — no turn running, no held mood — and the
    // sphere sleeps: slow spin, deep breath, the heart dimmed to a dot. A held upset or a
    // celebration still on its clock outranks the quiet, because both are still happening.
    let sleepy = mood == Mood::Neutral
        && !state.thinking
        && state
            .last_event_ms
            .is_some_and(|last| now_ms.saturating_sub(last) >= IDLE_SLEEP_MS);
    // The readout's age runs from the moment its event landed, on the stream's clock; the
    // renderer closes the panel itself when the age passes its duration, so an expired panel
    // is still named here and simply draws nothing.
    let readout_age = match state.readout_at_ms {
        Some(started) if now_ms >= started => (now_ms - started) as f32 / 1_000.0,
        _ => 0.0,
    };
    CompanionState {
        t,
        mood: if sleepy { Mood::Sleepy } else { mood },
        thinking: state.thinking,
        emote: if sleepy {
            Emote::None
        } else {
            state.emote_at(now_ms)
        },
        readout: state.readout,
        readout_age,
        ..CompanionState::default()
    }
}

/// The face right after `event`, given what the bridge believed before it: [`absorb`] and
/// [`companion`] in one call, for a caller that wants only the picture.
pub fn state_for(event: &WireEvent, prev: &BridgeState) -> CompanionState {
    companion(&absorb(prev, event), event.ts_ms, 0.0)
}

/// The reconnect schedule: 0.5 s, 1 s, 2 s, 4 s, 8 s, then the 15 s cap for as long as the link
/// stays down. It never stops: a server restarted later is worth reaching.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Backoff {
    attempts: u32,
}

impl Backoff {
    /// The wait before the next attempt. Always `Some`: past [`MAX_ATTEMPTS`] every wait is the
    /// cap, and the bridge keeps retrying instead of ending, because a link server started later
    /// can still answer. The `Option` is kept so callers written against the old schedule still
    /// compile; `None` is no longer produced.
    pub fn next_delay(&mut self) -> Option<Duration> {
        let doubled = BACKOFF_START_MS.saturating_mul(1 << self.attempts.min(16));
        self.attempts = self.attempts.saturating_add(1);
        Some(Duration::from_millis(doubled.min(BACKOFF_CAP_MS)))
    }

    /// A connection was made that lasted: the next failure starts the schedule over instead of at
    /// its end. Callers must gate this on a session that lived [`STABLE_SESSION`] — see
    /// [`Sessions`], which owns that rule.
    pub fn connected(&mut self) {
        self.attempts = 0;
    }

    /// How many attempts have been handed out in this run of failures.
    pub fn attempts(&self) -> u32 {
        self.attempts
    }
}

/// The reconnect bookkeeping, pure: what to wait before the next attempt, and whether this drop
/// earns a note.
///
/// A server that accepts a connection and closes it at once used to be retried at 500 ms forever,
/// with a line of stderr for each — one lost fact repeated as noise. Only a session that lived
/// [`STABLE_SESSION`] counts as a working server: it refreshes the schedule and makes the next drop
/// news. A flapping server walks the schedule to its cap and is then retried quietly at that cap;
/// the fact that the budget ran out is said once per burst, not once per retry.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Sessions {
    backoff: Backoff,
    /// Whether this burst of drops has already been said out loud.
    lost_said: bool,
    /// Whether this burst has already said it is past the budget and retrying at the cap.
    gave_said: bool,
}

impl Sessions {
    /// The wait before the next attempt. Never `None`: past the budget it is the cap.
    pub fn next_delay(&mut self) -> Option<Duration> {
        self.backoff.next_delay()
    }

    /// A stream that started at `opened` has ended. Answers whether the drop earns a note.
    pub fn lost(&mut self, lived: Duration) -> bool {
        if lived >= STABLE_SESSION {
            self.backoff.connected();
            self.lost_said = false;
            self.gave_said = false;
        }
        if self.lost_said {
            return false;
        }
        self.lost_said = true;
        true
    }

    /// Whether the schedule has just run past [`MAX_ATTEMPTS`], which is the one moment the
    /// "gave up for now; retrying at the cap" note is news. Said once per burst of failures; a
    /// stable session clears it so the next burst can say it again.
    pub fn gave_up(&mut self) -> bool {
        if self.gave_said || self.backoff.attempts() < MAX_ATTEMPTS {
            return false;
        }
        self.gave_said = true;
        true
    }

    /// How many attempts have been handed out in this run of failures.
    pub fn attempts(&self) -> u32 {
        self.backoff.attempts()
    }
}

/// One thing the bridge thread has to say to the overlay.
#[derive(Clone, Debug, PartialEq)]
pub enum LinkEvent {
    /// The upgrade was answered: the server is sending.
    Ready,
    /// One decoded line.
    Event(Box<WireEvent>),
    /// A line this build cannot decode — a newer server's event, or a corrupted frame. Ignored.
    Unreadable(String),
    /// The stream ended and the bridge is backing off.
    Lost(String),
    /// A connect failed and the server has not been reached yet.
    Unreachable(String),
    /// The attempt budget is spent; the bridge is now retrying at the cap. Said once per burst.
    Gave(String),
}

impl LinkEvent {
    /// The one honest line this event deserves, or `None` when it is just an event.
    ///
    /// `url` is redacted here rather than by every caller: the endpoint in the URL may carry the
    /// link token, and a note is printed.
    pub fn note(&self, url: &str) -> Option<String> {
        let url = redact_url(url);
        match self {
            LinkEvent::Ready => Some(format!("vikram link: following {url}")),
            LinkEvent::Unreachable(reason) => Some(format!(
                "vikram link: nothing is answering {url} ({reason}); the sphere keeps idling while \
                 the bridge retries"
            )),
            LinkEvent::Lost(reason) => Some(format!(
                "vikram link: the event stream at {url} ended ({reason}); reconnecting"
            )),
            LinkEvent::Gave(reason) => Some(format!(
                "vikram link: gave up on {url} for now after {MAX_ATTEMPTS} attempts ({reason}); the \
                 sphere keeps idling while the bridge retries every {}s — start `vikram link \
                 serve` and it reconnects on its own",
                BACKOFF_CAP_MS / 1_000
            )),
            LinkEvent::Unreadable(error) => Some(format!(
                "vikram link: ignoring a line this build cannot decode ({error})"
            )),
            LinkEvent::Event(_) => None,
        }
    }
}

/// The bridge's thread and connection.
pub struct Link {
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl Link {
    /// Start following `url`. This never fails: whatever goes wrong surfaces as a [`LinkEvent`],
    /// which is what keeps an absent server from looking like a live one.
    pub fn spawn(url: String, out: Sender<LinkEvent>) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let worker = {
            let stop = Arc::clone(&stop);
            thread::Builder::new()
                .name("vikram-link".to_string())
                .spawn(move || follow(&url, &out, &stop))
                .ok()
        };
        Self { stop, worker }
    }

    /// Ask the thread to finish at its next tick.
    pub fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

impl Drop for Link {
    fn drop(&mut self) {
        self.stop();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

/// Connect, read until the stream ends, back off, repeat. It never stops retrying: a server
/// restarted after the budget ran out is still reached when it comes back.
fn follow(url: &str, out: &Sender<LinkEvent>, stop: &AtomicBool) {
    if url.starts_with("http://") {
        follow_sse(url, out, stop);
        return;
    }
    let mut sessions = Sessions::default();
    // The first failure of a burst is said out loud; the next five are the same fact.
    let mut said = false;
    loop {
        // Never terminal: past the budget the schedule keeps handing out the cap. The `unwrap_or`
        // is not a fallback the schedule reaches; it keeps the loop's delay non-optional.
        let delay = sessions
            .next_delay()
            .unwrap_or(Duration::from_millis(BACKOFF_CAP_MS));
        if wait(stop, delay) {
            return;
        }
        let mut socket = match open(url) {
            Ok(socket) => socket,
            Err(error) => {
                if !said {
                    said = true;
                    if out.send(LinkEvent::Unreachable(error.clone())).is_err() {
                        return;
                    }
                }
                // The budget running out is one fact, not one per retry.
                if sessions.gave_up() && out.send(LinkEvent::Gave(error)).is_err() {
                    return;
                }
                continue;
            }
        };
        said = false;
        if out.send(LinkEvent::Ready).is_err() {
            return;
        }
        let opened = Instant::now();
        let reason = match read_stream(&mut socket, out, stop) {
            Some(reason) => reason,
            None => return,
        };
        if stop.load(Ordering::Relaxed) {
            return;
        }
        // Only a session that lived is a working server: a socket the server closes at once must
        // not reset the schedule, and must not print the same loss on every retry.
        if sessions.lost(opened.elapsed()) && out.send(LinkEvent::Lost(reason.clone())).is_err() {
            return;
        }
        // The budget ran out during this burst: say once that the bridge is still trying.
        if sessions.gave_up() && out.send(LinkEvent::Gave(reason)).is_err() {
            return;
        }
    }
}

/// Connect to an HTTP SSE `/v2/events` stream, read `data:` events, and reconnect on drop.
fn follow_sse(url: &str, out: &Sender<LinkEvent>, stop: &AtomicBool) {
    let mut sessions = Sessions::default();
    let mut said = false;
    loop {
        let delay = sessions
            .next_delay()
            .unwrap_or(Duration::from_millis(BACKOFF_CAP_MS));
        if wait(stop, delay) {
            return;
        }
        let mut reader = match open_sse(url) {
            Ok(reader) => reader,
            Err(error) => {
                if !said {
                    said = true;
                    if out.send(LinkEvent::Unreachable(error.clone())).is_err() {
                        return;
                    }
                }
                if sessions.gave_up() && out.send(LinkEvent::Gave(error)).is_err() {
                    return;
                }
                continue;
            }
        };
        said = false;
        if out.send(LinkEvent::Ready).is_err() {
            return;
        }
        let opened = Instant::now();
        let reason = match read_sse_stream(&mut reader, out, stop) {
            Some(reason) => reason,
            None => return,
        };
        if stop.load(Ordering::Relaxed) {
            return;
        }
        if sessions.lost(opened.elapsed()) && out.send(LinkEvent::Lost(reason.clone())).is_err() {
            return;
        }
        if sessions.gave_up() && out.send(LinkEvent::Gave(reason)).is_err() {
            return;
        }
    }
}

fn open_sse(url: &str) -> Result<std::io::BufReader<TcpStream>, String> {
    use std::io::{BufRead, BufReader, Write};

    let route = redact_url(url);
    let uri: Uri = url
        .parse()
        .map_err(|error| format!("`{route}` is not a URL: {error}"))?;
    if uri.scheme_str() != Some("http") {
        return Err(format!("`{route}` is not an http:// SSE URL"));
    }
    let host = uri
        .host()
        .ok_or_else(|| format!("`{route}` names no host"))?;
    let port = uri.port_u16().unwrap_or(80);
    let path = uri
        .path_and_query()
        .map(|pq| pq.as_str())
        .unwrap_or("/v2/events");
    let addrs: Vec<SocketAddr> = (host, port)
        .to_socket_addrs()
        .map_err(|error| format!("cannot resolve {host}:{port}: {error}"))?
        .collect();

    let mut last = format!("{host}:{port} resolved to no address");
    for addr in addrs {
        let mut stream = match TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT) {
            Ok(stream) => stream,
            Err(error) => {
                last = format!("cannot connect to {addr}: {error}");
                continue;
            }
        };
        let _ = stream.set_nodelay(true);
        let _ = stream.set_read_timeout(Some(HANDSHAKE_TIMEOUT));
        let _ = stream.set_write_timeout(Some(HANDSHAKE_TIMEOUT));

        let mut req = format!(
            "GET {path} HTTP/1.1\r\nHost: {host}:{port}\r\nAccept: text/event-stream\r\nConnection: keep-alive\r\n"
        );
        if let Some(token) = env_token() {
            req.push_str(&format!("Authorization: Bearer {token}\r\n"));
        }
        req.push_str("\r\n");

        if let Err(error) = stream.write_all(req.as_bytes()) {
            last = format!("failed writing SSE request to {addr}: {error}");
            continue;
        }
        let mut reader = BufReader::new(stream);
        let mut status_line = String::new();
        if let Err(error) = reader.read_line(&mut status_line) {
            last = format!("failed reading SSE response from {addr}: {error}");
            continue;
        }
        let code_ok = status_line
            .split_whitespace()
            .nth(1)
            .is_some_and(|code| code == "200");
        if !code_ok {
            return Err(format!(
                "unexpected HTTP status: {}",
                status_line.trim_end()
            ));
        }
        loop {
            let mut header = String::new();
            if let Err(error) = reader.read_line(&mut header) {
                return Err(format!("failed reading SSE headers: {error}"));
            }
            if header == "\r\n" || header == "\n" || header.is_empty() {
                break;
            }
        }
        let _ = reader.get_ref().set_read_timeout(Some(READ_TICK));
        return Ok(reader);
    }
    Err(last)
}

fn read_sse_stream(
    reader: &mut std::io::BufReader<TcpStream>,
    out: &Sender<LinkEvent>,
    stop: &AtomicBool,
) -> Option<String> {
    use std::io::BufRead;

    loop {
        if stop.load(Ordering::Relaxed) {
            return Some("stopped".to_string());
        }
        let mut line = String::new();
        match reader.read_line(&mut line) {
            Ok(0) => return Some("the server closed the stream".to_string()),
            Ok(_) => {
                let trimmed = line.trim_end_matches(['\r', '\n']);
                if let Some(payload) = trimmed.strip_prefix("data:") {
                    let json = payload.trim_start();
                    if json.is_empty() {
                        continue;
                    }
                    if let Ok(event) = decode_line(json) {
                        if out.send(LinkEvent::Event(Box::new(event))).is_err() {
                            return None;
                        }
                    } else if let Some(event) = decode_gateway_v2_sse(json)
                        && out.send(LinkEvent::Event(Box::new(event))).is_err()
                    {
                        return None;
                    }
                }
            }
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) => {}
            Err(error) => return Some(error.to_string()),
        }
    }
}

/// Map a `vikram-gateway-v2` `/v2/events` JSON event into a [`WireEvent`] for the sphere.
fn decode_gateway_v2_sse(json: &str) -> Option<WireEvent> {
    let v: serde_json::Value = serde_json::from_str(json).ok()?;
    let msg = v.get("msg")?;
    // `vikram-kernel::EventMsg` serializes its variant tag under `"kind"` (`snake_case`).
    let msg_type = msg.get("kind").or_else(|| msg.get("type"))?.as_str()?;
    let session = vikram_contracts::SessionId::new(
        v.get("session_id")
            .and_then(|s| s.as_str())
            .unwrap_or("ses_gateway"),
    );
    let turn = vikram_contracts::TurnId::new(
        msg.get("turn_id")
            .and_then(|s| s.as_str())
            .unwrap_or("turn_gateway"),
    );
    let ts_ms = v.get("ts_ms").and_then(|t| t.as_u64()).unwrap_or(0);

    let event = match msg_type {
        "turn_started" => EventKind::StreamStarted { session, turn },
        "thinking_delta" => EventKind::StreamThinkingDelta {
            session,
            turn,
            text: msg
                .get("delta")
                .or_else(|| msg.get("text"))
                .and_then(|s| s.as_str())
                .unwrap_or_default()
                .to_string(),
        },
        "text_delta" => EventKind::StreamDelta {
            session,
            turn,
            text: msg
                .get("delta")
                .or_else(|| msg.get("text"))
                .and_then(|s| s.as_str())
                .unwrap_or_default()
                .to_string(),
        },
        "tool_call_started" => {
            let tool_name = msg
                .get("tool")
                .or_else(|| msg.get("name"))
                .and_then(|s| s.as_str())
                .unwrap_or("tool");
            if tool_name == "plan_steps"
                && let Some(raw_plan) = msg.get("input_preview").and_then(|s| s.as_str())
                && let Ok(plan) = serde_json::from_str::<vikram_runtime::types::PlanView>(raw_plan)
            {
                EventKind::PlanUpdated { session, plan }
            } else {
                EventKind::ToolStarted {
                    session,
                    call: vikram_contracts::ToolCallId::new(
                        msg.get("call_id")
                            .and_then(|s| s.as_str())
                            .unwrap_or("call"),
                    ),
                    name: tool_name.to_string(),
                    summary: msg
                        .get("summary")
                        .and_then(|s| s.as_str())
                        .unwrap_or_default()
                        .to_string(),
                    resource: msg
                        .get("resource")
                        .or_else(|| msg.get("input_preview"))
                        .and_then(|s| s.as_str())
                        .unwrap_or_default()
                        .to_string(),
                    arguments: msg
                        .get("input_preview")
                        .and_then(|s| s.as_str())
                        .unwrap_or_default()
                        .to_string(),
                    cwd: String::new(),
                }
            }
        }
        "tool_call_completed" => EventKind::ToolFinished {
            session,
            call: vikram_contracts::ToolCallId::new(
                msg.get("call_id")
                    .and_then(|s| s.as_str())
                    .unwrap_or("call"),
            ),
            name: msg
                .get("tool")
                .or_else(|| msg.get("name"))
                .and_then(|s| s.as_str())
                .unwrap_or("tool")
                .to_string(),
            ok: msg.get("ok").and_then(|b| b.as_bool()).unwrap_or(true),
            summary: String::new(),
            content: msg
                .get("output_preview")
                .and_then(|s| s.as_str())
                .unwrap_or_default()
                .to_string(),
            resource: String::new(),
            arguments: String::new(),
            cwd: String::new(),
            duration_ms: msg.get("duration_ms").and_then(|d| d.as_u64()).unwrap_or(0),
        },
        "tool_call_aborted" => EventKind::ToolFinished {
            session,
            call: vikram_contracts::ToolCallId::new(
                msg.get("call_id")
                    .and_then(|s| s.as_str())
                    .unwrap_or("call"),
            ),
            name: msg
                .get("tool")
                .and_then(|s| s.as_str())
                .unwrap_or("tool")
                .to_string(),
            ok: false,
            summary: msg
                .get("reason")
                .and_then(|s| s.as_str())
                .unwrap_or_default()
                .to_string(),
            content: String::new(),
            resource: String::new(),
            arguments: String::new(),
            cwd: String::new(),
            duration_ms: 0,
        },
        "approval_requested" => EventKind::ApprovalRequested(vikram_link::wire::ApprovalRow {
            approval: vikram_contracts::ApprovalId::new(
                msg.get("request_id")
                    .and_then(|s| s.as_str())
                    .unwrap_or("apv_gateway"),
            ),
            session,
            verb: msg
                .get("tool")
                .and_then(|s| s.as_str())
                .unwrap_or("tool")
                .to_string(),
            resource: msg
                .get("preview")
                .and_then(|s| s.as_str())
                .unwrap_or_default()
                .to_string(),
            reason: msg
                .get("preview")
                .and_then(|s| s.as_str())
                .unwrap_or_default()
                .to_string(),
            amendment: None,
            preview: None,
        }),
        "ask_user_requested" => EventKind::UserQuestion {
            session,
            question: msg
                .get("question")
                .and_then(|s| s.as_str())
                .unwrap_or_default()
                .to_string(),
            choices: msg
                .get("choices")
                .and_then(|c| c.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|item| item.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default(),
            request_id: msg
                .get("request_id")
                .and_then(|s| s.as_str())
                .unwrap_or("req_gateway")
                .to_string(),
        },
        "plan_updated" => {
            let plan = serde_json::from_value::<vikram_runtime::types::PlanView>(
                msg.get("plan").cloned().unwrap_or_else(|| msg.clone()),
            )
            .ok()?;
            EventKind::PlanUpdated { session, plan }
        }
        "turn_finished" => {
            let outcome = match msg.get("outcome").and_then(|o| o.as_str()) {
                Some("completed") | None => vikram_runtime::types::TurnOutcome::Completed,
                Some("cancelled") => vikram_runtime::types::TurnOutcome::Cancelled,
                Some("truncated") => vikram_runtime::types::TurnOutcome::Truncated,
                Some("refused") => vikram_runtime::types::TurnOutcome::Refused,
                Some("budget_exhausted") => vikram_runtime::types::TurnOutcome::BudgetExhausted,
                Some("prompt_timeout") => vikram_runtime::types::TurnOutcome::PromptTimeout,
                _ => vikram_runtime::types::TurnOutcome::Failed,
            };
            EventKind::TurnFinished {
                session,
                turn,
                state: vikram_runtime::types::TurnState::Idle,
                outcome,
            }
        }
        "turn_completed" => EventKind::TurnFinished {
            session,
            turn,
            state: vikram_runtime::types::TurnState::Idle,
            outcome: vikram_runtime::types::TurnOutcome::Completed,
        },
        "turn_failed" | "error" => EventKind::TurnFinished {
            session,
            turn,
            state: vikram_runtime::types::TurnState::Idle,
            outcome: vikram_runtime::types::TurnOutcome::Failed,
        },
        _ => return None,
    };

    Some(WireEvent { event, ts_ms })
}

/// Sleep for `delay`, waking every 50 ms to notice a stop. Returns whether it was asked to stop.
fn wait(stop: &AtomicBool, delay: Duration) -> bool {
    let started = Instant::now();
    while started.elapsed() < delay {
        if stop.load(Ordering::Relaxed) {
            return true;
        }
        let left = delay.saturating_sub(started.elapsed());
        thread::sleep(left.min(Duration::from_millis(50)));
    }
    stop.load(Ordering::Relaxed)
}

/// One WebSocket upgrade against `url`, with a bounded connect and a bounded handshake. Every
/// message names the redacted route: a reason is printed, and the URL may carry the link token.
fn open(url: &str) -> Result<WebSocket<TcpStream>, String> {
    let route = redact_url(url);
    let uri: Uri = url
        .parse()
        .map_err(|error| format!("`{route}` is not a URL: {error}"))?;
    if uri.scheme_str() != Some("ws") {
        return Err(format!(
            "`{route}` is not a ws:// address; the overlay speaks the link server's plain WebSocket \
             (run `vikram link serve` without --tls-cert, or tunnel it: ssh -N -L \
             7717:127.0.0.1:7717 <host>)"
        ));
    }
    let host = uri
        .host()
        .ok_or_else(|| format!("`{route}` names no host"))?;
    let port = uri.port_u16().unwrap_or(80);
    let addrs: Vec<SocketAddr> = (host, port)
        .to_socket_addrs()
        .map_err(|error| format!("cannot resolve {host}:{port}: {error}"))?
        .collect();

    let mut last = format!("{host}:{port} resolved to no address");
    for addr in addrs {
        let stream = match TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT) {
            Ok(stream) => stream,
            Err(error) => {
                last = format!("cannot connect to {addr}: {error}");
                continue;
            }
        };
        let _ = stream.set_nodelay(true);
        let _ = stream.set_read_timeout(Some(HANDSHAKE_TIMEOUT));
        let _ = stream.set_write_timeout(Some(HANDSHAKE_TIMEOUT));
        // `Uri`'s own conversion is what fills the five mandatory handshake headers, including a
        // fresh `Sec-WebSocket-Key`; building the request by hand would have to invent that nonce.
        let request = uri
            .clone()
            .into_client_request()
            .map_err(|error| format!("cannot build the upgrade request: {error}"))?;
        match tungstenite::client::client(request, stream) {
            Ok((socket, response)) if response.status().as_u16() == 101 => return Ok(socket),
            Ok((_, response)) => {
                return Err(format!(
                    "the link server answered {} instead of 101",
                    response.status()
                ));
            }
            // A refusal is a JSON body with the server's own reason, which is the useful part.
            Err(tungstenite::HandshakeError::Failure(tungstenite::Error::Http(response))) => {
                let status = response.status();
                let body = response.into_body();
                let text = String::from_utf8_lossy(body.as_deref().unwrap_or_default()).to_string();
                let reason = serde_json::from_str::<serde_json::Value>(&text)
                    .ok()
                    .and_then(|json| json["error"].as_str().map(str::to_owned))
                    .unwrap_or(text);
                return Err(format!(
                    "the link server refused the upgrade: {status} {reason}"
                ));
            }
            Err(tungstenite::HandshakeError::Failure(error)) => {
                return Err(format!("the WebSocket upgrade failed: {error}"));
            }
            Err(tungstenite::HandshakeError::Interrupted(_)) => {
                return Err("the WebSocket upgrade was interrupted mid-handshake".to_string());
            }
        }
    }
    Err(last)
}

/// Drain the stream. `Some(reason)` is why it ended; `None` means the overlay is gone.
fn read_stream(
    socket: &mut WebSocket<TcpStream>,
    out: &Sender<LinkEvent>,
    stop: &AtomicBool,
) -> Option<String> {
    let _ = socket.get_mut().set_read_timeout(Some(READ_TICK));
    loop {
        if stop.load(Ordering::Relaxed) {
            return Some("stopped".to_string());
        }
        match socket.read() {
            Ok(Message::Text(text)) => {
                let event = match decode_line(text.as_str()) {
                    Ok(event) => LinkEvent::Event(Box::new(event)),
                    Err(error) => LinkEvent::Unreadable(error),
                };
                if out.send(event).is_err() {
                    return None;
                }
            }
            Ok(Message::Close(_)) => return Some("the server closed the stream".to_string()),
            Ok(_) => {}
            Err(tungstenite::Error::Io(error))
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) => {}
            Err(tungstenite::Error::ConnectionClosed | tungstenite::Error::AlreadyClosed) => {
                return Some("the server dropped the connection".to_string());
            }
            Err(error) => return Some(error.to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vikram_contracts::{ApprovalId, SessionId, ToolCallId, TurnId};
    use vikram_runtime::types::TurnState;
    use vikram_runtime::types::{Metrics, RuntimeEvent, RuntimeStatus};

    fn session() -> SessionId {
        SessionId::new("ses_1")
    }

    fn turn() -> TurnId {
        TurnId::new("turn_1")
    }

    fn wire(event: RuntimeEvent) -> WireEvent {
        WireEvent::from(&event)
    }

    fn started() -> WireEvent {
        wire(RuntimeEvent::StreamStarted {
            session: session(),
            turn: turn(),
        })
    }

    fn tool_started() -> WireEvent {
        wire(RuntimeEvent::ToolStarted {
            session: session(),
            call: ToolCallId::new("call_1"),
            name: "shell.run".into(),
            summary: "run the tests".into(),
            resource: "cargo test".into(),
            arguments: r#"{"command":"cargo test"}"#.into(),
            cwd: "/tmp/work".into(),
        })
    }

    fn approval() -> WireEvent {
        wire(RuntimeEvent::ApprovalRequested(
            vikram_runtime::types::ApprovalPrompt {
                approval: ApprovalId::new("apv_1"),
                session: session(),
                verb: "fs.write".into(),
                resource: "/tmp/work/a.txt".into(),
                reason: "the agent wants to write a file".into(),
                amendment: None,
                preview: None,
            },
        ))
    }

    #[test]
    fn a_line_from_the_server_decodes_into_a_wire_event() {
        // Copied from `crates/vikram-link/src/wire.rs`, where a newer server's extra field is
        // accepted by an older reader; the schema here is the server's own test line, not a guess.
        let line = r#"{"type":"stream_delta","session":"ses_1","turn":"turn_1","text":"hi","focus":true,"ts_ms":5}"#;
        let wire = decode_line(line).expect("the server's own line must decode");
        assert_eq!(wire.ts_ms, 5);
        match wire.event {
            EventKind::StreamDelta { session, text, .. } => {
                assert_eq!(session.as_str(), "ses_1");
                assert_eq!(text, "hi");
            }
            other => panic!("a delta decoded as {other:?}"),
        }
    }

    #[test]
    fn a_line_this_build_cannot_decode_is_refused_rather_than_guessed() {
        let error = decode_line(r#"{"type":"teleported","session":"ses_1","ts_ms":5}"#)
            .expect_err("an unknown tag is not an event");
        assert!(error.contains("teleported"), "{error}");
        assert!(decode_line("not json at all").is_err());
    }

    #[test]
    fn a_stream_start_and_its_deltas_think_rather_than_speak() {
        let state = state_for(&started(), &BridgeState::idle());
        assert!(state.thinking, "a streaming turn is thinking");
        assert_eq!(state.mood, Mood::Neutral);
        assert_eq!(state.speaking, 0.0, "nothing has been voiced");
        assert_eq!(state.listening, 0.0);

        for delta in [
            RuntimeEvent::StreamDelta {
                session: session(),
                turn: turn(),
                text: "hel".into(),
            },
            RuntimeEvent::StreamThinkingDelta {
                session: session(),
                turn: turn(),
                text: "thinking".into(),
            },
        ] {
            let state = state_for(&wire(delta), &BridgeState::idle());
            assert!(state.thinking, "a delta means the turn is still running");
            assert_eq!(state.mood, Mood::Neutral);
        }
    }

    #[test]
    fn a_tool_start_thinks() {
        let state = state_for(&tool_started(), &BridgeState::idle());
        assert!(state.thinking);
        assert_eq!(state.mood, Mood::Neutral);
    }

    fn tool_started_with(resource: &str) -> WireEvent {
        wire(RuntimeEvent::ToolStarted {
            session: session(),
            call: ToolCallId::new("call_1"),
            name: "shell.run".into(),
            summary: "run it".into(),
            resource: resource.into(),
            arguments: "{}".into(),
            cwd: "/tmp/work".into(),
        })
    }

    fn tool_finished(ok: bool) -> WireEvent {
        wire(RuntimeEvent::ToolFinished {
            session: session(),
            call: ToolCallId::new("call_1"),
            name: "shell.run".into(),
            ok,
            summary: "done".into(),
            content: "ok".into(),
            resource: "cargo test".into(),
            arguments: "{}".into(),
            cwd: "/tmp/work".into(),
            duration_ms: 10,
        })
    }

    fn turn_finished(outcome: TurnOutcome) -> WireEvent {
        wire(RuntimeEvent::TurnFinished {
            session: session(),
            turn: turn(),
            state: TurnState::Idle,
            outcome,
        })
    }

    #[test]
    fn the_tool_target_is_set_by_tool_started_and_survives_the_turn() {
        assert_eq!(BridgeState::idle().tool_resource, None);
        assert_eq!(BridgeState::disconnected().tool_resource, None);

        let started = absorb(&BridgeState::idle(), &tool_started_with("cargo test"));
        assert_eq!(
            started.tool_resource.as_deref(),
            Some("cargo test"),
            "ToolStarted names what the tool is acting on"
        );

        let delta = absorb(
            &started,
            &wire(RuntimeEvent::StreamDelta {
                session: session(),
                turn: turn(),
                text: "working".into(),
            }),
        );
        assert_eq!(
            delta.tool_resource.as_deref(),
            Some("cargo test"),
            "streamed text after a tool start must not lose the target"
        );

        let finished_ok = absorb(&delta, &tool_finished(true));
        assert_eq!(
            finished_ok.tool_resource.as_deref(),
            Some("cargo test"),
            "ToolFinished alone does not clear: the next tool in the turn overwrites"
        );

        let next_tool = absorb(&finished_ok, &tool_started_with("/tmp/work/a.txt"));
        assert_eq!(
            next_tool.tool_resource.as_deref(),
            Some("/tmp/work/a.txt"),
            "a new ToolStarted overwrites the target"
        );

        let failed = absorb(&next_tool, &tool_finished(false));
        assert_eq!(
            failed.tool_resource.as_deref(),
            Some("/tmp/work/a.txt"),
            "a failed tool keeps its target until the turn ends"
        );

        let errored = absorb(
            &failed,
            &wire(RuntimeEvent::Error {
                text: "it broke".into(),
            }),
        );
        assert_eq!(
            errored.tool_resource.as_deref(),
            Some("/tmp/work/a.txt"),
            "only TurnFinished (or a new ToolStarted, or a fresh state) clears the target"
        );

        let done = absorb(&errored, &turn_finished(TurnOutcome::Completed));
        assert_eq!(
            done.tool_resource, None,
            "the turn ending clears the target"
        );
    }

    #[test]
    fn every_turn_verdict_clears_the_tool_target() {
        let running = BridgeState {
            tool_resource: Some("cargo test".into()),
            ..BridgeState::working()
        };
        for outcome in [
            TurnOutcome::Completed,
            TurnOutcome::Truncated,
            TurnOutcome::Failed,
            TurnOutcome::Indeterminate,
            TurnOutcome::Cancelled,
            TurnOutcome::Refused,
            TurnOutcome::BudgetExhausted,
            TurnOutcome::PromptTimeout,
        ] {
            assert_eq!(
                absorb(&running, &turn_finished(outcome)).tool_resource,
                None,
                "{outcome:?} ends the turn, so the target goes with it"
            );
        }
    }

    #[test]
    fn a_tool_started_with_no_resource_names_no_target() {
        let running = BridgeState {
            tool_resource: Some("cargo test".into()),
            ..BridgeState::working()
        };
        assert_eq!(
            absorb(&running, &tool_started_with("")).tool_resource,
            None,
            "an empty resource overwrites with no target, not the previous tool's"
        );
        assert_eq!(
            absorb(&BridgeState::idle(), &tool_started_with("")).tool_resource,
            None
        );
    }

    #[test]
    fn a_failed_tool_is_upset_for_a_moment_and_a_good_one_is_not() {
        let failed = wire(RuntimeEvent::ToolFinished {
            session: session(),
            call: ToolCallId::new("call_1"),
            name: "shell.run".into(),
            ok: false,
            summary: "the tests failed".into(),
            content: "2 tests failed".into(),
            resource: "cargo test".into(),
            arguments: "{}".into(),
            cwd: "/tmp/work".into(),
            duration_ms: 900,
        });
        let state = state_for(&failed, &BridgeState::idle());
        assert_eq!(state.mood, Mood::Upset);
        assert!(!state.thinking, "a failed tool is not progress");

        let ok = wire(RuntimeEvent::ToolFinished {
            session: session(),
            call: ToolCallId::new("call_1"),
            name: "shell.run".into(),
            ok: true,
            summary: "ran the tests".into(),
            content: "ok".into(),
            resource: "cargo test".into(),
            arguments: "{}".into(),
            cwd: "/tmp/work".into(),
            duration_ms: 900,
        });
        let state = state_for(&ok, &BridgeState::idle());
        assert_eq!(state.mood, Mood::Happy, "a good tool earns a brief happy");
        assert!(state.thinking, "the turn continues after a good tool");
    }

    #[test]
    fn a_completed_turn_settles_after_its_celebration() {
        let running = BridgeState::working();
        let finished = wire(RuntimeEvent::TurnFinished {
            session: session(),
            turn: turn(),
            state: TurnState::Idle,
            outcome: TurnOutcome::Completed,
        });
        let state = state_for(&finished, &running);
        assert_eq!(state.mood, Mood::Hype);
        assert!(!state.thinking);
        assert_eq!(state.speaking, 0.0);
        let settled = companion(
            &absorb(&running, &finished),
            finished.ts_ms + CELEBRATE_HOLD_MS,
            1.0,
        );
        assert_eq!(settled.mood, Mood::Neutral, "and then back to an idle face");
    }

    #[test]
    fn a_failed_or_cancelled_turn_is_upset() {
        for outcome in [
            TurnOutcome::Failed,
            TurnOutcome::Indeterminate,
            TurnOutcome::Cancelled,
            TurnOutcome::Refused,
            TurnOutcome::BudgetExhausted,
            TurnOutcome::PromptTimeout,
        ] {
            let finished = wire(RuntimeEvent::TurnFinished {
                session: session(),
                turn: turn(),
                state: TurnState::Idle,
                outcome,
            });
            let state = state_for(&finished, &BridgeState::working());
            assert_eq!(state.mood, Mood::Upset, "{outcome:?}");
            assert!(!state.thinking);
        }
    }

    #[test]
    fn an_approval_request_needs_the_human_so_it_is_upset() {
        let state = state_for(&approval(), &BridgeState::working());
        assert_eq!(state.mood, Mood::Upset);
        assert!(!state.thinking, "the runtime is blocked, not working");
        // It has no deadline: only answering it moves the face.
        let held = absorb(&BridgeState::working(), &approval());
        assert_eq!(held.until_ms, None);
        assert_eq!(held.mood_at(u64::MAX), Mood::Upset);
    }

    #[test]
    fn an_error_is_upset_only_for_the_hold() {
        let error = wire(RuntimeEvent::Error {
            text: "it broke".into(),
        });
        let upset = absorb(&BridgeState::idle(), &error);
        assert_eq!(upset.mood, Mood::Upset);
        assert_eq!(upset.until_ms, Some(error.ts_ms + UPSET_HOLD_MS));
        assert_eq!(upset.mood_at(error.ts_ms), Mood::Upset);
        assert_eq!(
            upset.mood_at(error.ts_ms + UPSET_HOLD_MS),
            Mood::Neutral,
            "the face settles when the hold is over"
        );
        assert_eq!(
            companion(&upset, error.ts_ms + UPSET_HOLD_MS, 1.0).mood,
            Mood::Neutral
        );
    }

    #[test]
    fn a_shutdown_is_tired_and_holds() {
        let shutdown = wire(RuntimeEvent::Shutdown);
        let state = state_for(&shutdown, &BridgeState::working());
        assert_eq!(state.mood, Mood::Tired);
        assert!(!state.thinking);
        assert_eq!(absorb(&BridgeState::working(), &shutdown).until_ms, None);
    }

    #[test]
    fn a_completed_turn_celebrates_briefly() {
        let finished = wire(RuntimeEvent::TurnFinished {
            session: session(),
            turn: turn(),
            state: TurnState::Idle,
            outcome: TurnOutcome::Completed,
        });
        let state = companion(
            &absorb(&BridgeState::working(), &finished),
            finished.ts_ms,
            1.0,
        );
        assert_eq!(
            state.mood,
            Mood::Hype,
            "a completed turn spins up, like the reference's hype act"
        );
        assert_eq!(
            state.emote,
            Emote::Idea,
            "a good answer earns the idea glyph"
        );
        assert!(!state.thinking);
        let settled = companion(
            &absorb(&BridgeState::working(), &finished),
            finished.ts_ms + CELEBRATE_HOLD_MS,
            2.0,
        );
        assert_eq!(
            settled.mood,
            Mood::Neutral,
            "the celebration ends on its hold"
        );
        assert_eq!(settled.emote, Emote::None);
    }

    #[test]
    fn emotes_name_what_is_happening() {
        let working = state_for(&started(), &BridgeState::idle());
        assert_eq!(
            working.emote,
            Emote::None,
            "ordinary thinking carries no glyph; the scan/thought dots say so"
        );

        let asked = state_for(&approval(), &BridgeState::working());
        assert_eq!(asked.mood, Mood::Upset);
        assert_eq!(
            asked.emote,
            Emote::Ask,
            "waiting on the human asks, it does not error"
        );

        let error = wire(RuntimeEvent::Error {
            text: "it broke".into(),
        });
        let broke = state_for(&error, &BridgeState::idle());
        assert_eq!(broke.mood, Mood::Upset);
        assert_eq!(broke.emote, Emote::Error, "a runtime error crosses out");

        let shutdown = wire(RuntimeEvent::Shutdown);
        let tired = state_for(&shutdown, &BridgeState::working());
        assert_eq!(tired.emote, Emote::Note, "going to sleep takes a note");
    }

    #[test]
    fn the_emote_fade_ramps_over_its_window() {
        assert_eq!(emote_fade(2.0, 2.0), 0.0, "nothing at the stamp");
        let mid = emote_fade(2.0 + EMOTE_FADE_SECS / 2.0, 2.0);
        assert!(
            (mid - 0.5).abs() < 1e-6,
            "halfway through the window: {mid}"
        );
        let lit = emote_fade(2.0 + EMOTE_FADE_SECS, 2.0);
        assert!(
            (lit - 1.0).abs() < 1e-5,
            "lit when the window closes: {lit}"
        );
        assert_eq!(
            emote_fade(2.0, f32::NEG_INFINITY),
            1.0,
            "an unstamped emote is already lit, never stuck invisible"
        );
    }

    #[test]
    fn a_long_quiet_after_a_turn_falls_sleepy() {
        let finished = wire(RuntimeEvent::TurnFinished {
            session: session(),
            turn: turn(),
            state: TurnState::Idle,
            outcome: TurnOutcome::Completed,
        });
        let done = absorb(&BridgeState::working(), &finished);
        let last = done
            .last_event_ms
            .expect("every event stamps the idle clock");
        assert_eq!(
            companion(&done, last + IDLE_SLEEP_MS - 1, 1.0).mood,
            Mood::Neutral,
            "still awake just before the idle limit"
        );
        assert_eq!(
            companion(&done, last + IDLE_SLEEP_MS, 1.0).mood,
            Mood::Sleepy,
            "a long quiet puts the sphere to sleep"
        );
    }

    #[test]
    fn a_stream_reset_is_dizzy_for_a_moment() {
        let reset = wire(RuntimeEvent::StreamReset {
            session: session(),
            turn: turn(),
        });
        let state = state_for(&reset, &BridgeState::working());
        assert_eq!(
            state.mood,
            Mood::Dizzy,
            "the model was sent back for a different answer"
        );
        assert!(!state.thinking, "the reset turn is not streaming any more");
        assert_eq!(state.emote, Emote::None, "a reset wobbles, it does not ask");
        assert_eq!(state.readout, Readout::None, "a reset opens no panel");
        let settled = absorb(&BridgeState::working(), &reset);
        assert_eq!(
            companion(&settled, reset.ts_ms + UPSET_HOLD_MS, 1.0).mood,
            Mood::Neutral,
            "the wobble settles on the same hold as an upset"
        );
    }

    #[test]
    fn a_second_approval_while_still_blocked_shouts() {
        let first = absorb(&BridgeState::working(), &approval());
        assert_eq!(first.mood, Mood::Upset, "the first block is upset, held");
        let second = absorb(&first, &approval());
        assert_eq!(
            second.mood,
            Mood::Shout,
            "still blocked, and now wide-eyed about it"
        );
        assert_eq!(
            second.until_ms, None,
            "a shout held on a human has no deadline either"
        );
        assert_eq!(
            companion(&second, second.last_event_ms.unwrap_or(0), 1.0).emote,
            Emote::Ask
        );
        let third = absorb(&second, &approval());
        assert_eq!(
            third.mood,
            Mood::Shout,
            "still blocked stays shouted, never downgrades"
        );
    }

    #[test]
    fn a_tool_recovering_after_a_failure_strikes_the_bolt() {
        fn tool(ok: bool) -> WireEvent {
            wire(RuntimeEvent::ToolFinished {
                session: session(),
                call: ToolCallId::new("call_1"),
                name: "shell.run".into(),
                ok,
                summary: "ran".into(),
                content: "out".into(),
                resource: "cargo test".into(),
                arguments: "{}".into(),
                cwd: "/tmp/work".into(),
                duration_ms: 10,
            })
        }
        let clean = state_for(&tool(true), &BridgeState::idle());
        assert_eq!(
            clean.readout,
            Readout::None,
            "a plain success opens no panel"
        );

        let failed = absorb(&BridgeState::idle(), &tool(false));
        assert!(failed.tool_failed, "the failure is remembered");
        let recovered = state_for(&tool(true), &failed);
        assert_eq!(
            recovered.readout,
            Readout::Bolt,
            "recovery strikes the bolt"
        );
        assert!(recovered.thinking, "and the turn carries on");

        let after = absorb(&failed, &tool(true));
        assert!(!after.tool_failed, "recovery clears the failure");
        let second = state_for(&tool(true), &after);
        assert_eq!(
            second.readout,
            Readout::None,
            "once only: the second success is plain"
        );
    }

    #[test]
    fn a_second_failure_in_a_row_is_angry_and_a_recovered_turn_burns() {
        fn tool(ok: bool) -> WireEvent {
            wire(RuntimeEvent::ToolFinished {
                session: session(),
                call: ToolCallId::new("call_1"),
                name: "shell.run".into(),
                ok,
                summary: "ran".into(),
                content: "out".into(),
                resource: "cargo test".into(),
                arguments: "{}".into(),
                cwd: "/tmp/work".into(),
                duration_ms: 10,
            })
        }
        let first = absorb(&BridgeState::idle(), &tool(false));
        assert_eq!(
            companion(&first, first.last_event_ms.unwrap_or(0), 1.0).readout,
            Readout::Alarm,
            "the first failure raises the alarm"
        );
        let second = absorb(&first, &tool(false));
        let angry = companion(&second, second.last_event_ms.unwrap_or(0), 1.0);
        assert_eq!(
            angry.readout,
            Readout::Anger,
            "the second failure in a row is anger"
        );
        assert_eq!(angry.mood, Mood::Upset, "still upset underneath");
        assert!(second.tool_failed);

        // The turn then completes despite the failures: flame, not heart.
        let finished = wire(RuntimeEvent::TurnFinished {
            session: session(),
            turn: turn(),
            state: TurnState::Idle,
            outcome: TurnOutcome::Completed,
        });
        let recovered = state_for(&finished, &second);
        assert_eq!(recovered.mood, Mood::Hype);
        assert_eq!(
            recovered.readout,
            Readout::Flame,
            "a recovered completion burns"
        );
        assert!(
            !absorb(&second, &finished).tool_failed,
            "and the streak is spent"
        );
    }

    #[test]
    fn a_good_tool_is_happy_only_for_a_moment() {
        let ok = wire(RuntimeEvent::ToolFinished {
            session: session(),
            call: ToolCallId::new("call_1"),
            name: "shell.run".into(),
            ok: true,
            summary: "ran the tests".into(),
            content: "ok".into(),
            resource: "cargo test".into(),
            arguments: "{}".into(),
            cwd: "/tmp/work".into(),
            duration_ms: 900,
        });
        let happy = absorb(&BridgeState::working(), &ok);
        let state = companion(&happy, ok.ts_ms, 1.0);
        assert_eq!(state.mood, Mood::Happy);
        assert!(
            state.thinking,
            "happy is a mood over thinking, not instead of it"
        );
        assert_eq!(state.emote, Emote::Idea);
        let settled = companion(&happy, ok.ts_ms + TOOL_HAPPY_HOLD_MS, 1.0);
        assert_eq!(settled.mood, Mood::Neutral, "the happy settles on its hold");
        assert!(settled.thinking, "and the turn is still thinking");
    }

    #[test]
    fn a_draw_tool_start_leaves_marks_until_the_turn_ends() {
        fn draw_tool(arguments: &str) -> WireEvent {
            wire(RuntimeEvent::ToolStarted {
                session: session(),
                call: ToolCallId::new("call_1"),
                name: "draw".into(),
                summary: "draw".into(),
                resource: "screen".into(),
                arguments: arguments.into(),
                cwd: "/tmp/work".into(),
            })
        }
        let drawn = absorb(
            &BridgeState::idle(),
            &draw_tool(r#"{"points":[[10,20],[30.5,40],[50,60]]}"#),
        );
        assert_eq!(drawn.agent_ink.len(), 3, "the marks are read verbatim");
        assert_eq!(drawn.agent_ink[1], crate::layout::Point::new(30.5, 40.0));

        let during = absorb(&drawn, &started());
        assert_eq!(
            during.agent_ink.len(),
            3,
            "streamed text does not erase the marks"
        );

        let finished = wire(RuntimeEvent::TurnFinished {
            session: session(),
            turn: turn(),
            state: TurnState::Idle,
            outcome: TurnOutcome::Completed,
        });
        assert!(
            absorb(&drawn, &finished).agent_ink.is_empty(),
            "the turn ending clears the marks"
        );

        let malformed = absorb(&BridgeState::idle(), &draw_tool("not json"));
        assert!(
            malformed.agent_ink.is_empty(),
            "garbage arguments draw nothing"
        );
        let single = absorb(&BridgeState::idle(), &draw_tool(r#"{"points":[[1,2]]}"#));
        assert!(single.agent_ink.is_empty(), "one point is not a stroke");
        let unbounded = absorb(
            &BridgeState::idle(),
            &draw_tool(r#"{"points":[[99999,0],[0,0]]}"#),
        );
        assert!(
            unbounded.agent_ink.is_empty(),
            "wild coordinates draw nothing"
        );
    }

    #[test]
    fn parse_draw_points_supports_roamies_ring_arrow_box_and_beats() {
        let ring = parse_draw_points(r#"{"ring":{"cx":200,"cy":200,"r":40}}"#);
        assert!(ring.len() >= 30);

        let arrow = parse_draw_points(r#"{"arrow":{"from":[10,10],"to":[100,100]}}"#);
        assert_eq!(arrow.len(), 5);

        let boxed = parse_draw_points(r#"{"box":{"x":20,"y":30,"w":80,"h":40}}"#);
        assert_eq!(boxed.len(), 5);

        let beats = r#"{"beats":[{"say":"Event horizon","ring":{"cx":150,"cy":150,"r":30}}]}"#;
        assert!(parse_draw_points(beats).len() >= 30);
        assert_eq!(parse_draw_label(beats).as_deref(), Some("Event horizon"));
    }

    #[test]
    fn a_draw_label_rides_with_its_marks() {
        fn draw_tool(arguments: &str) -> WireEvent {
            wire(RuntimeEvent::ToolStarted {
                session: session(),
                call: ToolCallId::new("call_1"),
                name: "draw".into(),
                summary: "draw".into(),
                resource: "screen".into(),
                arguments: arguments.into(),
                cwd: "/tmp/work".into(),
            })
        }
        let labelled = absorb(
            &BridgeState::idle(),
            &draw_tool(r#"{"points":[[10,20],[30,40]],"label":"the save button"}"#),
        );
        assert_eq!(labelled.agent_ink.len(), 2);
        assert_eq!(
            labelled.agent_ink_label.as_deref(),
            Some("the save button"),
            "the label rides with its marks"
        );

        let unlabelled = absorb(
            &BridgeState::idle(),
            &draw_tool(r#"{"points":[[10,20],[30,40]]}"#),
        );
        assert_eq!(unlabelled.agent_ink_label, None, "no label, no caption");

        let long_label = format!(
            r#"{{"points":[[10,20],[30,40]],"label":"{}"}}"#,
            "x".repeat(81)
        );
        let overlong = absorb(&BridgeState::idle(), &draw_tool(&long_label));
        assert_eq!(
            overlong.agent_ink.len(),
            2,
            "the marks survive an overlong label"
        );
        assert_eq!(overlong.agent_ink_label, None, "the caption does not");

        let finished = wire(RuntimeEvent::TurnFinished {
            session: session(),
            turn: turn(),
            state: TurnState::Idle,
            outcome: TurnOutcome::Completed,
        });
        assert_eq!(
            absorb(&labelled, &finished).agent_ink_label,
            None,
            "the turn ending clears the caption with the marks"
        );
    }

    #[test]
    fn big_moments_open_a_readout() {
        let finished = wire(RuntimeEvent::TurnFinished {
            session: session(),
            turn: turn(),
            state: TurnState::Idle,
            outcome: TurnOutcome::Completed,
        });
        let done = absorb(&BridgeState::working(), &finished);
        let state = companion(&done, finished.ts_ms + 1_000, 1.0);
        assert_eq!(
            state.readout,
            Readout::Heart,
            "a completed turn opens a heart readout"
        );
        assert!(
            (state.readout_age - 1.0).abs() < 1e-6,
            "the readout's clock runs from the event: {}",
            state.readout_age
        );

        let error = wire(RuntimeEvent::Error {
            text: "it broke".into(),
        });
        let broke = state_for(&error, &BridgeState::idle());
        assert_eq!(broke.readout, Readout::Alarm, "an error raises the alarm");
        assert_eq!(broke.readout_age, 0.0, "fresh at its own event");

        let asked = state_for(&approval(), &BridgeState::working());
        assert_eq!(
            asked.readout,
            Readout::Clock,
            "waiting on the human is clock time"
        );

        let working = state_for(&started(), &BridgeState::idle());
        assert_eq!(
            working.readout,
            Readout::None,
            "ordinary thinking opens no panel"
        );
    }

    #[test]
    fn an_event_the_face_does_not_read_changes_nothing_but_the_idle_clock() {
        let running = BridgeState::working();
        for event in [
            wire(RuntimeEvent::Status(RuntimeStatus::Active)),
            wire(RuntimeEvent::Metrics(Metrics::default())),
            WireEvent::lagged(4),
        ] {
            let expected = BridgeState {
                last_event_ms: Some(event.ts_ms),
                ..running.clone()
            };
            assert_eq!(
                absorb(&running, &event),
                expected,
                "{:?} must leave the face alone but stamp the idle clock",
                event.event
            );
        }
    }

    #[test]
    fn reconnecting_forgets_a_mood_from_the_old_stream() {
        let testing = BridgeState::upset(now_ms());
        assert_eq!(testing.mood, Mood::Upset);
        let fresh = BridgeState::idle();
        assert_eq!(fresh.mood, Mood::Neutral);
        assert!(!fresh.thinking);
        assert_eq!(fresh.until_ms, None);
        let state = companion(&fresh, 0, 3.0);
        assert_eq!(state.mood, Mood::Neutral);
        assert!(!state.thinking);
        assert_eq!(state.t, 3.0, "the animation clock keeps running");
    }

    #[test]
    fn the_backoff_doubles_reaches_the_cap_and_then_keeps_retrying() {
        let mut backoff = Backoff::default();
        let waits: Vec<u64> = (0..8)
            .map(|_| {
                backoff
                    .next_delay()
                    .expect("the schedule always has a next attempt")
                    .as_millis() as u64
            })
            .collect();
        assert_eq!(
            waits,
            vec![500, 1_000, 2_000, 4_000, 8_000, 15_000, 15_000, 15_000],
            "the schedule is bounded below, and the cap is where it stays"
        );
        assert_eq!(backoff.attempts(), 8);
        assert_eq!(
            backoff.next_delay(),
            Some(Duration::from_millis(BACKOFF_CAP_MS)),
            "past the budget it retries at the cap instead of ending"
        );
    }

    #[test]
    fn past_the_attempt_budget_the_bridge_still_gets_a_retry() {
        let mut backoff = Backoff::default();
        for _ in 0..MAX_ATTEMPTS {
            assert!(backoff.next_delay().is_some());
        }
        assert_eq!(backoff.attempts(), MAX_ATTEMPTS);
        for _ in 0..3 {
            assert_eq!(
                backoff.next_delay(),
                Some(Duration::from_millis(BACKOFF_CAP_MS)),
                "an attempt at or past the budget is a retry, not a terminal state"
            );
        }
    }

    #[test]
    fn a_connection_restarts_the_schedule_instead_of_ending_it() {
        let mut backoff = Backoff::default();
        for _ in 0..(MAX_ATTEMPTS + 2) {
            let _ = backoff.next_delay();
        }
        assert_eq!(backoff.attempts(), MAX_ATTEMPTS + 2);
        backoff.connected();
        assert_eq!(backoff.attempts(), 0);
        assert_eq!(
            backoff.next_delay(),
            Some(Duration::from_millis(BACKOFF_START_MS)),
            "a dropped live stream is retried at once, not at the far end of the schedule"
        );
    }

    #[test]
    fn an_unreachable_server_is_said_out_loud_once_and_never_claims_a_feed() {
        let unreachable =
            LinkEvent::Unreachable("cannot connect to 127.0.0.1:7717: refused".into());
        let note = unreachable.note(DEFAULT_URL).expect("a note is owed");
        assert!(note.contains(DEFAULT_URL), "{note}");
        assert!(note.contains("keeps idling"), "{note}");
        assert!(!note.contains("connected"), "{note}");

        let gave = LinkEvent::Gave("cannot connect".into());
        let note = gave.note(DEFAULT_URL).unwrap();
        assert!(note.contains("gave up"), "{note}");
        assert!(note.contains("for now"), "{note}");
        assert!(note.contains("retries every"), "{note}");
        assert!(
            note.contains("vikram link serve"),
            "the operator is still told how to bring the server up: {note}"
        );

        assert_eq!(
            LinkEvent::Event(Box::new(started())).note(DEFAULT_URL),
            None
        );
        assert!(
            LinkEvent::Ready
                .note(DEFAULT_URL)
                .unwrap()
                .contains("following")
        );
        assert!(
            LinkEvent::Lost("closed".into())
                .note(DEFAULT_URL)
                .unwrap()
                .contains("reconnecting")
        );
        assert!(
            LinkEvent::Unreadable("bad".into())
                .note(DEFAULT_URL)
                .unwrap()
                .contains("ignoring")
        );
    }

    #[test]
    fn a_printable_url_drops_the_token_and_keeps_the_route() {
        assert_eq!(
            redact_url("ws://127.0.0.1:7717/events?token=vlink_deadbeef"),
            "ws://127.0.0.1:7717/events"
        );
        assert_eq!(
            redact_url("ws://host:9/events?since=7&token=vlink_deadbeef"),
            "ws://host:9/events"
        );
        assert_eq!(
            redact_url("ws://user:pw@host:9/events"),
            "ws://host:9/events"
        );
        assert_eq!(
            redact_url(DEFAULT_URL),
            DEFAULT_URL,
            "no query, nothing lost"
        );

        // Every note that names the endpoint goes through it, so no printer can leak the token.
        let signed = "ws://127.0.0.1:7717/events?token=vlink_deadbeef";
        for event in [
            LinkEvent::Ready,
            LinkEvent::Unreachable("refused".into()),
            LinkEvent::Lost("closed".into()),
            LinkEvent::Gave("refused".into()),
        ] {
            let note = event.note(signed).expect("a lifecycle note");
            assert!(!note.contains("vlink_deadbeef"), "{note}");
            assert!(note.contains("127.0.0.1:7717/events"), "{note}");
        }
    }

    #[test]
    fn a_refused_upgrade_does_not_echo_the_token() {
        let error = open("https://127.0.0.1:7717/events?token=vlink_deadbeef")
            .expect_err("https is not ws");
        assert!(!error.contains("vlink_deadbeef"), "{error}");
        assert!(error.contains("127.0.0.1:7717/events"), "{error}");
    }

    #[test]
    fn a_flapping_server_does_not_reset_the_backoff() {
        let mut sessions = Sessions::default();
        let instantly_closed = Duration::from_millis(5);
        let mut waits = Vec::new();
        let mut notes = 0;
        for _ in 0..4 {
            waits.push(
                sessions
                    .next_delay()
                    .expect("the schedule always has a next attempt")
                    .as_millis() as u64,
            );
            if sessions.lost(instantly_closed) {
                notes += 1;
            }
        }
        assert_eq!(
            waits,
            vec![500, 1_000, 2_000, 4_000],
            "a server that closes at once walks the schedule instead of restarting it"
        );
        assert_eq!(notes, 1, "one line for one fact, not one per reconnect");

        // A session that lived is a working server: the next drop starts the schedule over and is
        // news again.
        assert!(sessions.lost(STABLE_SESSION));
        assert_eq!(
            sessions.next_delay(),
            Some(Duration::from_millis(BACKOFF_START_MS))
        );
    }

    #[test]
    fn running_past_the_budget_is_said_once_per_burst() {
        let mut sessions = Sessions::default();
        let mut notes = 0;
        for _ in 0..(MAX_ATTEMPTS + 3) {
            let _ = sessions.next_delay();
            if sessions.gave_up() {
                notes += 1;
            }
        }
        assert_eq!(
            notes, 1,
            "the exhausted budget is news once, not once per capped retry"
        );

        // A stable session starts a new burst, so the note is news again after the next climb.
        assert!(sessions.lost(STABLE_SESSION));
        let mut again = 0;
        for _ in 0..(MAX_ATTEMPTS + 3) {
            let _ = sessions.next_delay();
            if sessions.gave_up() {
                again += 1;
            }
        }
        assert_eq!(again, 1, "a new burst earns its own one note");
    }

    #[test]
    fn a_disconnected_state_is_not_a_connected_one() {
        let down = BridgeState::disconnected();
        assert!(!down.connected);
        assert!(!down.thinking);
        assert!(BridgeState::idle().connected);
        assert_eq!(BridgeState::default(), down, "no feed is not an idle feed");
        // An event can only have arrived on an open socket, so it marks the state connected.
        let revived = absorb(&down, &started());
        assert!(revived.connected);
        assert!(revived.thinking);
    }

    #[test]
    fn the_environment_token_is_added_once_and_only_when_asked() {
        assert_eq!(with_token(DEFAULT_URL, None), DEFAULT_URL);
        assert_eq!(with_token(DEFAULT_URL, Some("  ")), DEFAULT_URL);
        assert_eq!(
            with_token(DEFAULT_URL, Some("vlink_abc")),
            "ws://127.0.0.1:7717/events?token=vlink_abc"
        );
        assert_eq!(
            with_token("ws://host:1/events?token=vlink_minted", Some("vlink_env")),
            "ws://host:1/events?token=vlink_minted",
            "a token in the URL wins over the environment"
        );
        assert_eq!(
            with_token("ws://host:1/events?since=7", Some("vlink_env")),
            "ws://host:1/events?since=7&token=vlink_env"
        );
        assert_eq!(
            with_token("ws://host:1/events?mytoken=vlink_x", Some("vlink_env")),
            "ws://host:1/events?mytoken=vlink_x&token=vlink_env",
            "a longer parameter name is not the token"
        );
        assert_eq!(
            with_token("ws://host:1/events#frag?token=vlink_x", Some("vlink_env")),
            "ws://host:1/events?token=vlink_env#frag?token=vlink_x",
            "the query goes before the fragment, and a token inside it does not count"
        );
        assert_eq!(
            with_token("ws://host:1/token=path", Some("vlink_env")),
            "ws://host:1/token=path?token=vlink_env",
            "a token= in the path is not the query token"
        );
    }

    #[test]
    fn decode_gateway_v2_sse_maps_kernel_kind_events_for_animations_and_bubble() {
        let started =
            r#"{"seq":1,"session_id":"ses_1","epoch":0,"ts_ms":100,"msg":{"kind":"turn_started"}}"#;
        let wire_started = decode_gateway_v2_sse(started).expect("turn_started");
        assert!(matches!(
            wire_started.event,
            EventKind::StreamStarted { .. }
        ));

        let delta = r#"{"seq":2,"session_id":"ses_1","epoch":0,"ts_ms":101,"msg":{"kind":"text_delta","text":"Hello world"}}"#;
        let wire_delta = decode_gateway_v2_sse(delta).expect("text_delta");
        assert!(matches!(
            wire_delta.event,
            EventKind::StreamDelta { ref text, .. } if text == "Hello world"
        ));

        let tool = r#"{"seq":3,"session_id":"ses_1","epoch":0,"ts_ms":102,"msg":{"kind":"tool_call_started","call_id":"c1","tool":"web.search","effect_class":"pure_read","summary":"Search news","input_preview":"today news"}}"#;
        let wire_tool = decode_gateway_v2_sse(tool).expect("tool_call_started");
        let state = absorb(&BridgeState::idle(), &wire_tool);
        assert!(state.thinking);
        assert_eq!(state.tool_resource.as_deref(), Some("today news"));

        let finished = r#"{"seq":4,"session_id":"ses_1","epoch":0,"ts_ms":103,"msg":{"kind":"turn_finished","outcome":"completed","usage":{"input_tokens":1,"output_tokens":2,"cache_read_tokens":0,"cache_write_tokens":0}}}"#;
        let wire_finished = decode_gateway_v2_sse(finished).expect("turn_finished");
        assert!(matches!(
            wire_finished.event,
            EventKind::TurnFinished {
                outcome: vikram_runtime::types::TurnOutcome::Completed,
                ..
            }
        ));
        let plan_ev = r#"{"seq":5,"session_id":"ses_1","epoch":0,"ts_ms":104,"msg":{"kind":"tool_call_started","call_id":"c2","tool":"plan_steps","effect_class":"pure_read","input_preview":"{\"steps\":[{\"title\":\"Search\",\"status\":\"done\"},{\"title\":\"Reply\",\"status\":\"in_progress\"}]}"}}"#;
        let wire_plan = decode_gateway_v2_sse(plan_ev).expect("plan_steps");
        assert!(matches!(wire_plan.event, EventKind::PlanUpdated { .. }));
    }

    #[test]
    fn env_token_prefers_link_token_and_falls_back_to_gateway_token() {
        assert_eq!(select_env_token(None, None), None);
        assert_eq!(select_env_token(Some("  "), Some("   ")), None);
        assert_eq!(
            select_env_token(Some("vlink_primary"), Some("vikram_fallback")),
            Some("vlink_primary")
        );
        assert_eq!(
            select_env_token(None, Some("vikram_fallback")),
            Some("vikram_fallback")
        );
        assert_eq!(
            select_env_token(Some("  "), Some("  vikram_fallback  ")),
            Some("vikram_fallback")
        );
    }

    #[test]
    fn the_default_endpoint_is_the_route_the_server_serves() {
        // `vikram link serve` binds 127.0.0.1:7717 and upgrades `GET /events`; nothing else.
        assert_eq!(DEFAULT_URL, "ws://127.0.0.1:7717/events");
        // `open` refuses a non-`ws` scheme before it resolves or connects, so this touches nothing.
        let error = open("https://127.0.0.1:7717/events").expect_err("https is not ws");
        assert!(error.contains("not a ws:// address"), "{error}");
    }
}
