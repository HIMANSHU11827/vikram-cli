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
use vikram_companion::{CompanionState, Emote, Mood};
use vikram_link::wire::{EventKind, WireEvent};
use vikram_runtime::types::TurnOutcome;

/// Where `vikram link serve` puts its event stream with no flags.
pub const DEFAULT_URL: &str = "ws://127.0.0.1:7717/events";

/// How long an upset stays on the face after one error, in stream milliseconds.
pub const UPSET_HOLD_MS: u64 = 2_500;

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
#[derive(Clone, Copy, Debug, PartialEq)]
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
            emote: Emote::Ask,
            last_event_ms: None,
        }
    }

    fn holding(mood: Mood, emote: Emote) -> Self {
        Self {
            mood,
            thinking: false,
            until_ms: None,
            connected: true,
            emote,
            last_event_ms: None,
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
        }
    }
}

/// What one event does to the bridge. Pure: no socket, no wall clock — `ts_ms` in the event is the
/// clock, so a temporary mood is measured on the stream's own timeline.
///
/// The mapping is deliberately narrow. A turn that is streaming is *thinking*, not talking, because
/// nothing has been voiced; an approval and a question are *upset*, because the runtime is blocked
/// on the human; an error is briefly upset; a completed turn celebrates briefly (the reference's
/// hype act, which is what `Mood::Hype` is *for* on the globe); a truncated answer is briefly
/// tired; a shutdown is tired and holds. Everything else — metrics, status, notices, roster
/// changes, a reader that lagged — leaves the face alone, but still stamps the idle clock: a
/// quiet stream, not a busy one, is what puts the sphere to sleep.
pub fn absorb(prev: &BridgeState, event: &WireEvent) -> BridgeState {
    let mut next = match &event.event {
        EventKind::UserMessage { .. }
        | EventKind::StreamStarted { .. }
        | EventKind::StreamThinkingDelta { .. }
        | EventKind::StreamDelta { .. }
        | EventKind::ToolStarted { .. }
        | EventKind::ToolFinished { ok: true, .. }
        | EventKind::ApprovalResolved { .. } => BridgeState::working(),

        EventKind::ToolFinished { ok: false, .. } => BridgeState::upset(event.ts_ms),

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
        // expires: it is answered by an event, not by the clock.
        EventKind::ApprovalRequested(_) | EventKind::UserQuestion { .. } => {
            BridgeState::holding(Mood::Upset, Emote::Ask)
        }

        EventKind::Error { .. } => BridgeState::upset(event.ts_ms),

        EventKind::Shutdown => BridgeState::holding(Mood::Tired, Emote::Note),

        // An event arrived, so the socket it arrived on is open, whatever the previous state
        // claimed. Everything else about the face is left alone.
        _ => BridgeState {
            connected: true,
            ..*prev
        },
    };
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
    CompanionState {
        t,
        mood: if sleepy { Mood::Sleepy } else { mood },
        thinking: state.thinking,
        emote: if sleepy {
            Emote::None
        } else {
            state.emote_at(now_ms)
        },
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
        assert_eq!(state.mood, Mood::Neutral);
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
        assert_eq!(working.emote, Emote::Ask, "thinking asks");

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
            (lit - 1.0).abs() < 1e-6,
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
    fn big_moments_open_a_readout() {
        let finished = wire(RuntimeEvent::TurnFinished {
            session: session(),
            turn: turn(),
            state: TurnState::Idle,
            outcome: TurnOutcome::Completed,
        });
        let done = absorb(&BridgeState::working(), &finished);
        let state = companion(&done, finished.ts_ms + 1_000, 1.0);
        assert_eq!(state.readout, Readout::Heart, "a completed turn opens a heart readout");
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
        assert_eq!(asked.readout, Readout::Clock, "waiting on the human is clock time");

        let working = state_for(&started(), &BridgeState::idle());
        assert_eq!(working.readout, Readout::None, "ordinary thinking opens no panel");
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
                ..running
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
    fn the_default_endpoint_is_the_route_the_server_serves() {
        // `vikram link serve` binds 127.0.0.1:7717 and upgrades `GET /events`; nothing else.
        assert_eq!(DEFAULT_URL, "ws://127.0.0.1:7717/events");
        // `open` refuses a non-`ws` scheme before it resolves or connects, so this touches nothing.
        let error = open("https://127.0.0.1:7717/events").expect_err("https is not ws");
        assert!(error.contains("not a ws:// address"), "{error}");
    }
}
