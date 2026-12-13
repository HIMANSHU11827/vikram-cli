//! Where the pointer is, read from Hyprland.
//!
//! Hyprland exposes the pointer in two ways: a one-shot `cursorpos` command on `.socket.sock`,
//! and an event stream on `.socket2.sock`. The tracker uses both — events when the compositor
//! sends them, a ~125 Hz command poll otherwise — and reports honestly when neither answers, so
//! the caller can fall back to docked mode instead of guessing a position.

use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::layout::Point;

/// How often the fallback poll asks Hyprland for the pointer while it is moving: 8 ms, ~125 Hz.
pub const POLL_INTERVAL: Duration = Duration::from_millis(8);

/// How often the tracker polls when only hover proximity needs the pointer (docked with menu):
/// 100 ms, 10 Hz.
pub const HOVER_POLL_INTERVAL: Duration = Duration::from_millis(100);

/// Slowest poll cadence in active cursor mode once the pointer has come to rest: 100 ms, 10 Hz.
pub const STATIONARY_MAX_INTERVAL: Duration = Duration::from_millis(100);

/// Consecutive identical polls before active cursor mode steps down from 125 Hz.
pub const STATIONARY_THRESHOLD: u32 = 15;

/// Consecutive failed polls after which the tracker stops claiming a pointer and says why. It keeps
/// retrying — the socket may come back — but slowly, and it says so once.
pub const FAILURE_LIMIT: u32 = 25;

/// The longest wait between two polls after the failure limit: a compositor that is not answering
/// is retried twice a second, not given up on.
pub const MAX_RETRY: Duration = Duration::from_millis(500);

/// How long one `cursorpos` command may take before it counts as a failure.
pub const REPLY_TIMEOUT: Duration = Duration::from_millis(250);

/// Where a pointer position came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    /// A `mousemove` event on `.socket2.sock`.
    Event,
    /// A `cursorpos` command on `.socket.sock`.
    Poll,
}

/// Whether the tracker currently has a pointer position.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Availability {
    /// No answer yet; the first poll is still in flight.
    #[default]
    Waiting,
    /// Positions are arriving from `source`.
    Live(Source),
    /// The pointer cannot be read, with the reason to log.
    Unavailable(String),
}

/// A Hyprland instance: its runtime directory and instance signature.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hyprland {
    runtime_dir: PathBuf,
    signature: String,
}

/// The environment is missing a variable Hyprland needs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MissingEnv(pub &'static str);

impl std::fmt::Display for MissingEnv {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "${} is not set", self.0)
    }
}

impl std::error::Error for MissingEnv {}

impl Hyprland {
    /// Read `XDG_RUNTIME_DIR` and `HYPRLAND_INSTANCE_SIGNATURE` from the environment.
    pub fn detect() -> Result<Self, MissingEnv> {
        Hyprland::from_env(
            std::env::var("XDG_RUNTIME_DIR").ok(),
            std::env::var("HYPRLAND_INSTANCE_SIGNATURE").ok(),
        )
    }

    /// The same, with the two variables passed in, so the failure paths are testable.
    pub fn from_env(
        runtime_dir: Option<String>,
        signature: Option<String>,
    ) -> Result<Self, MissingEnv> {
        let runtime_dir = runtime_dir
            .filter(|value| !value.is_empty())
            .ok_or(MissingEnv("XDG_RUNTIME_DIR"))?;
        let signature = signature
            .filter(|value| !value.is_empty())
            .ok_or(MissingEnv("HYPRLAND_INSTANCE_SIGNATURE"))?;
        Ok(Self {
            runtime_dir: PathBuf::from(runtime_dir),
            signature,
        })
    }

    /// `$XDG_RUNTIME_DIR/hypr/$HYPRLAND_INSTANCE_SIGNATURE`.
    pub fn socket_dir(&self) -> PathBuf {
        self.runtime_dir.join("hypr").join(&self.signature)
    }

    /// The command socket, `.socket.sock`.
    pub fn command_socket(&self) -> PathBuf {
        self.socket_dir().join(".socket.sock")
    }

    /// The event socket, `.socket2.sock`.
    pub fn event_socket(&self) -> PathBuf {
        self.socket_dir().join(".socket2.sock")
    }

    /// Ask Hyprland for its client windows over the command socket: one `j/clients`
    /// request (the JSON form of `clients` — the plain spelling answers human text),
    /// parsed by [`parse_clients`]. No thread is started; this is a single bounded
    /// request, like `query_cursorpos`.
    ///
    /// `None` when the socket does not answer in time — the caller falls back rather
    /// than pointing at a guessed window. A reply that does arrive but does not parse
    /// is `Some` of no windows: the compositor answered, it just named none.
    pub fn clients(&self) -> Option<Vec<ClientWindow>> {
        let reply = command(&self.command_socket(), "j/clients").ok()?;
        Some(parse_clients(&reply))
    }
}

/// Parse a `cursorpos` reply, which Hyprland spells `"1234, 567"`.
pub fn parse_cursorpos(reply: &str) -> Option<Point> {
    let (x, y) = reply.trim().split_once(',')?;
    let x: f64 = x.trim().parse().ok()?;
    let y: f64 = y.trim().parse().ok()?;
    (x.is_finite() && y.is_finite()).then_some(Point::new(x, y))
}

/// Ambient desktop context parsed from Hyprland's `.socket2.sock` event stream.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AmbientDesktopState {
    pub active_class: Option<String>,
    pub active_title: Option<String>,
    pub workspace: Option<String>,
    pub fullscreen: bool,
}

/// One decoded Hyprland `.socket2.sock` event line.
#[derive(Clone, Debug, PartialEq)]
pub enum HyprEvent {
    MouseMove(Point),
    ActiveWindow {
        class: Option<String>,
        title: Option<String>,
    },
    Workspace(String),
    Fullscreen(bool),
}

impl AmbientDesktopState {
    /// Fold one event into the ambient snapshot. Returns whether the snapshot changed.
    pub fn apply(&mut self, event: &HyprEvent) -> bool {
        match event {
            HyprEvent::MouseMove(_) => false,
            HyprEvent::ActiveWindow { class, title } => {
                let changed = self.active_class != *class || self.active_title != *title;
                if changed {
                    self.active_class = class.clone();
                    self.active_title = title.clone();
                }
                changed
            }
            HyprEvent::Workspace(name) => {
                let next = (!name.is_empty()).then(|| name.clone());
                let changed = self.workspace != next;
                if changed {
                    self.workspace = next;
                }
                changed
            }
            HyprEvent::Fullscreen(on) => {
                let changed = self.fullscreen != *on;
                self.fullscreen = *on;
                changed
            }
        }
    }
}

/// Parse one `.socket2.sock` line into a typed Hyprland event.
pub fn parse_hypr_event(line: &str) -> Option<HyprEvent> {
    let (name, payload) = line.trim_end().split_once(">>")?;
    if name.eq_ignore_ascii_case("mousemove") {
        return parse_cursorpos(payload).map(HyprEvent::MouseMove);
    }
    if name.eq_ignore_ascii_case("activewindow") {
        let (class, title) = payload.split_once(',')?;
        let class = class.trim();
        let title = title.trim();
        return Some(HyprEvent::ActiveWindow {
            class: (!class.is_empty()).then(|| class.to_owned()),
            title: (!title.is_empty()).then(|| title.to_owned()),
        });
    }
    if name.eq_ignore_ascii_case("workspace") {
        let workspace = payload.trim();
        return (!workspace.is_empty()).then(|| HyprEvent::Workspace(workspace.to_owned()));
    }
    if name.eq_ignore_ascii_case("workspacev2") {
        let (id, ws_name) = payload.split_once(',')?;
        let ws_name = ws_name.trim();
        let chosen = if !ws_name.is_empty() {
            ws_name
        } else {
            id.trim()
        };
        return (!chosen.is_empty()).then(|| HyprEvent::Workspace(chosen.to_owned()));
    }
    if name.eq_ignore_ascii_case("fullscreen") {
        return match payload.trim() {
            "1" | "true" => Some(HyprEvent::Fullscreen(true)),
            "0" | "false" => Some(HyprEvent::Fullscreen(false)),
            _ => None,
        };
    }
    None
}

/// Parse one socket2 line, returning the position of a pointer-motion event.
///
/// Hyprland has spelled this event both `mousemove` and `mouseMove` across versions, so both are
/// accepted; every other event is ignored.
pub fn parse_event_line(line: &str) -> Option<Point> {
    match parse_hypr_event(line) {
        Some(HyprEvent::MouseMove(point)) => Some(point),
        _ => None,
    }
}

/// One client window from a `j/clients` reply: where it is, what it is, and whether it is
/// mapped (visible). `address`/`pid` serve the focus handoff ([`pick_focus_address`]);
/// `class`/`title`/`centre` are what tool-target pointing reads.
#[derive(Clone, Debug, PartialEq)]
pub struct ClientWindow {
    pub address: String,
    pub pid: u32,
    /// The window's compositor class (`firefox`, `Code`, …), or empty when the reply omitted it.
    pub class: String,
    /// The window's title, or empty when the reply omitted it.
    pub title: String,
    /// The window's centre in compositor pixels: `at + size / 2`. [`Point::default`] when a
    /// reply carries no usable `at` — the window can still be named, it just has nowhere
    /// honest to point.
    pub centre: Point,
    /// Whether the window is mapped, i.e. has a surface on screen. A reply that omits the
    /// field is read as mapped; real Hyprland always sends it.
    pub mapped: bool,
}

/// Parse a `j/clients` reply (the JSON form of Hyprland's `clients` request): an array of
/// window objects. Only `address`, `pid`, `class`, `title`, `at`, `size` and `mapped` are
/// read; everything else (`workspace`, `floating`, `initialClass`, …) is ignored.
///
/// Tolerance is per field, never a panic: a reply that is not a JSON array yields no
/// windows; a window with no usable `address` or `pid` is skipped (it can neither be
/// focused nor found); missing `class`/`title` default to empty, missing geometry to no
/// centre, missing `mapped` to mapped. Anything malformed yields what did parse — a
/// handoff or a glance that finds no window is a fallback, not a failure worth inventing.
pub fn parse_clients(reply: &str) -> Vec<ClientWindow> {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(reply) else {
        return Vec::new();
    };
    let Some(list) = value.as_array() else {
        return Vec::new();
    };
    list.iter()
        .filter_map(|client| {
            let address = client.get("address")?.as_str()?.to_owned();
            let pid = u32::try_from(client.get("pid")?.as_u64()?).ok()?;
            let text = |field: &str| {
                client
                    .get(field)
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default()
                    .to_owned()
            };
            let centre = point_pair(client.get("at")).map_or_else(Point::default, |(x, y)| {
                let (w, h) = point_pair(client.get("size")).unwrap_or((0.0, 0.0));
                Point::new(x + w / 2.0, y + h / 2.0)
            });
            Some(ClientWindow {
                address,
                pid,
                class: text("class"),
                title: text("title"),
                centre,
                mapped: client
                    .get("mapped")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(true),
            })
        })
        .collect()
}

/// A `[x, y]`-shaped field as a pair, when both entries are finite numbers.
fn point_pair(value: Option<&serde_json::Value>) -> Option<(f64, f64)> {
    let pair = value?.as_array()?;
    let x = pair.first()?.as_f64().filter(|v| v.is_finite())?;
    let y = pair.get(1)?.as_f64().filter(|v| v.is_finite())?;
    Some((x, y))
}

/// The last path segment of a tool resource, ignoring trailing separators: the file or
/// program a path points at (`/usr/bin/firefox` → `firefox`, `…/main.rs` → `main.rs`).
fn needle_basename(needle: &str) -> &str {
    let trimmed = needle.trim_end_matches(['/', '\\']);
    trimmed.rsplit(['/', '\\']).next().unwrap_or(trimmed)
}

/// A basename without its final extension: `firefox.desktop` → `firefox`,
/// `org.mozilla.firefox.desktop` → `org.mozilla.firefox`. A leading dot is a dotfile's
/// name, not an extension separator, so `.gitignore` stays whole.
fn needle_stem(base: &str) -> &str {
    match base.rfind('.') {
        Some(dot) if dot > 0 => &base[..dot],
        _ => base,
    }
}

/// Find the mapped window a tool is most likely acting on, from its resource string —
/// which may be an app name (`firefox`), a file path (`…/src/main.rs`), a command
/// (`cargo test`), or a URL.
///
/// Matching is case-insensitive and tiered; the first window (in list order) winning a
/// tier is returned before any later tier is consulted:
///
/// 1. the class equals the needle's basename minus directory and extension
///    (`/usr/bin/firefox`, `firefox.desktop` → class `firefox`);
/// 2. the class contains that stem, or the whole needle (class `org.mozilla.firefox`);
/// 3. the title contains the whole needle, its basename, or its stem.
///
/// Unmapped windows are skipped in every tier: they have no surface to glance at. An
/// empty (or all-separator) needle finds nothing.
///
/// The limits are the tiers': substring matching over free-form titles and natural
/// command strings is a guess with known false positives — a short stem (`a.rs` → `a`)
/// class-contains almost anything, a title mentioning the needle beats nothing, and
/// several windows of one class resolve to whichever Hyprland lists first. A tool
/// editing a file in an editor is found only when the editor's class matches the stem
/// or its title names the file; a shell command usually names no window at all. That
/// is the honest first half: know the likely window, or plainly know of none.
pub fn find_window<'a>(clients: &'a [ClientWindow], needle: &str) -> Option<&'a ClientWindow> {
    let needle = needle.trim();
    if needle.is_empty() {
        return None;
    }
    let base = needle_basename(needle);
    if base.is_empty() {
        return None;
    }
    let needle_l = needle.to_lowercase();
    let base_l = base.to_lowercase();
    let stem_l = needle_stem(base).to_lowercase();
    let mapped_find = |matches: &dyn Fn(&ClientWindow) -> bool| {
        clients
            .iter()
            .filter(|client| client.mapped)
            .find(|client| matches(client))
    };
    if !stem_l.is_empty()
        && let Some(window) = mapped_find(&|client| client.class.to_lowercase() == stem_l)
    {
        return Some(window);
    }
    if let Some(window) = mapped_find(&|client| {
        let class = client.class.to_lowercase();
        (!stem_l.is_empty() && class.contains(&stem_l)) || class.contains(&needle_l)
    }) {
        return Some(window);
    }
    mapped_find(&|client| {
        let title = client.title.to_lowercase();
        title.contains(&needle_l)
            || (!base_l.is_empty() && title.contains(&base_l))
            || (!stem_l.is_empty() && title.contains(&stem_l))
    })
}

/// The ppid chain above `start`, nearest ancestor first. `read_stat` supplies
/// `/proc/<pid>/stat` contents in production and canned ones in tests.
pub fn ancestor_pids(start: u32, read_stat: impl Fn(u32) -> Option<String>) -> Vec<u32> {
    let mut chain = Vec::new();
    let mut pid = start;
    // A healthy chain reaches init in a handful of hops; the cap is only a cycle guard.
    for _ in 0..64 {
        let Some(stat) = read_stat(pid) else { break };
        // comm may contain spaces and parens; ppid is the second field after the last ')'.
        let Some(rest) = stat.rsplit(')').next() else {
            break;
        };
        let ppid = rest
            .split_whitespace()
            .nth(1)
            .and_then(|field| field.parse::<u32>().ok());
        let Some(ppid) = ppid else { break };
        if ppid == 0 || ppid == pid || chain.contains(&ppid) {
            break;
        }
        chain.push(ppid);
        pid = ppid;
    }
    chain
}

fn proc_stat(pid: u32) -> Option<String> {
    std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()
}

/// The window to focus for an ancestor chain: the nearest ancestor that owns a mapped
/// window. The terminal emulator is that ancestor in both topologies (the TUI has no window
/// of its own; it lives inside the terminal).
pub fn pick_focus_address(clients: &[ClientWindow], ancestors: &[u32]) -> Option<String> {
    ancestors.iter().find_map(|pid| {
        clients
            .iter()
            .find(|client| client.pid == *pid)
            .map(|client| client.address.clone())
    })
}

fn command(socket: &Path, request: &str) -> io::Result<String> {
    let mut stream = UnixStream::connect(socket)?;
    stream.set_read_timeout(Some(REPLY_TIMEOUT))?;
    stream.set_write_timeout(Some(REPLY_TIMEOUT))?;
    stream.write_all(request.as_bytes())?;
    let mut reply = String::new();
    stream.read_to_string(&mut reply)?;
    Ok(reply)
}

/// Focus the window owned by the nearest ancestor process that has one (the terminal the
/// interface runs inside). `Ok(false)` when no ancestor owns a window: the caller falls
/// back to opening a new terminal rather than pretending.
pub fn focus_ancestor_window() -> io::Result<bool> {
    let hypr = Hyprland::detect()
        .map_err(|err| io::Error::new(io::ErrorKind::NotFound, err.to_string()))?;
    let socket = hypr.command_socket();
    let clients = parse_clients(&command(&socket, "j/clients")?);
    let ancestors = ancestor_pids(std::process::id(), proc_stat);
    let Some(address) = pick_focus_address(&clients, &ancestors) else {
        return Ok(false);
    };
    command(&socket, &format!("dispatch focuswindow address:{address}"))?;
    Ok(true)
}

/// Ask Hyprland for the pointer position over the command socket.
pub fn query_cursorpos(socket: &Path) -> io::Result<Point> {
    let mut stream = UnixStream::connect(socket)?;
    stream.set_read_timeout(Some(REPLY_TIMEOUT))?;
    stream.set_write_timeout(Some(REPLY_TIMEOUT))?;
    stream.write_all(b"cursorpos")?;
    let mut reply = String::new();
    stream.read_to_string(&mut reply)?;
    parse_cursorpos(&reply).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("Hyprland answered cursorpos with {:?}", reply.trim()),
        )
    })
}

#[derive(Default)]
struct Tracked {
    position: Option<Point>,
    availability: Availability,
    ambient: AmbientDesktopState,
}

/// The poll schedule after a failed `cursorpos`, pure so a socket that comes back can be tested
/// without one.
///
/// A failed poll costs [`POLL_INTERVAL`] until [`FAILURE_LIMIT`] failures in a row; past that the
/// tracker is honest that the pointer is unavailable, but still retries — backing off to
/// [`MAX_RETRY`] so a missing compositor is not spun on at 125 Hz forever. Any answer resets it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Retry {
    failures: u32,
}

impl Retry {
    /// Record a failure and answer how long to wait before the next attempt.
    pub fn failed(&mut self) -> Duration {
        self.failures = self.failures.saturating_add(1);
        self.delay()
    }

    /// The socket answered: the next failure starts from the ordinary poll interval again.
    pub fn answered(&mut self) {
        self.failures = 0;
    }

    /// How many polls have failed in a row.
    pub fn failures(&self) -> u32 {
        self.failures
    }

    /// Whether the pointer must be reported as unavailable rather than merely quiet.
    pub fn exhausted(&self) -> bool {
        self.failures >= FAILURE_LIMIT
    }

    /// The wait before the next attempt.
    pub fn delay(&self) -> Duration {
        if !self.exhausted() {
            return POLL_INTERVAL;
        }
        POLL_INTERVAL
            .saturating_mul(1 << (self.failures - FAILURE_LIMIT).min(6))
            .min(MAX_RETRY)
    }
}

/// How urgently the overlay needs cursor updates.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TrackingMode {
    /// Cursor-following mode: 125 Hz while moving, stepping back while stationary.
    #[default]
    Active,
    /// Proximity hover only (docked/pinned with menu): 10 Hz.
    Hover,
    /// Pointer is not needed (hidden, or docked without hover control): zero polling.
    Paused,
}

/// Pure poll-cadence controller: skips `cursorpos` while `.socket2.sock` is live and delivering
/// `mousemove` events, steps down when the pointer is stationary, and snaps back to 125 Hz on
/// motion.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct PollCadence {
    last_point: Option<(u64, u64)>,
    stationary_polls: u32,
    event_driven: bool,
}

impl PollCadence {
    pub(crate) fn record_event(&mut self, point: Point) {
        self.event_driven = true;
        self.last_point = Some(point_bits(point));
        self.stationary_polls = 0;
    }

    pub(crate) fn on_event_stream_closed(&mut self) {
        self.event_driven = false;
    }

    pub(crate) fn should_poll_command(&self, mode: TrackingMode, events_connected: bool) -> bool {
        match mode {
            TrackingMode::Paused => false,
            TrackingMode::Active | TrackingMode::Hover => !(events_connected && self.event_driven),
        }
    }

    pub(crate) fn record_poll(&mut self, point: Point) {
        let bits = point_bits(point);
        if self.last_point == Some(bits) {
            self.stationary_polls = self.stationary_polls.saturating_add(1);
        } else {
            self.last_point = Some(bits);
            self.stationary_polls = 0;
        }
    }

    pub(crate) fn delay(&self, mode: TrackingMode, events_connected: bool) -> Duration {
        match mode {
            TrackingMode::Paused | TrackingMode::Hover => HOVER_POLL_INTERVAL,
            TrackingMode::Active => {
                if events_connected && self.event_driven {
                    return POLL_INTERVAL;
                }
                if self.stationary_polls < STATIONARY_THRESHOLD {
                    return POLL_INTERVAL;
                }
                let shift = (self.stationary_polls - STATIONARY_THRESHOLD).min(4);
                POLL_INTERVAL
                    .saturating_mul(1 << shift)
                    .min(STATIONARY_MAX_INTERVAL)
            }
        }
    }
}

fn point_bits(point: Point) -> (u64, u64) {
    (point.x.to_bits(), point.y.to_bits())
}

struct TrackerControl {
    mode: TrackingMode,
    stop: bool,
}

/// A background reader that keeps the latest pointer position.
pub struct CursorTracker {
    shared: Arc<Mutex<Tracked>>,
    control: Arc<(Mutex<TrackerControl>, Condvar)>,
    worker: Option<JoinHandle<()>>,
}

impl CursorTracker {
    /// Start tracking. This never fails: a missing socket surfaces through [`Self::availability`]
    /// after a few failed polls, which is what makes the degrade path honest rather than silent.
    pub fn spawn(hyprland: Hyprland) -> Self {
        Self::spawn_in_mode(hyprland, TrackingMode::Active)
    }

    /// Start tracking in a specific [`TrackingMode`].
    pub fn spawn_in_mode(hyprland: Hyprland, mode: TrackingMode) -> Self {
        let shared = Arc::new(Mutex::new(Tracked::default()));
        let control = Arc::new((
            Mutex::new(TrackerControl { mode, stop: false }),
            Condvar::new(),
        ));
        let worker = {
            let shared = Arc::clone(&shared);
            let control = Arc::clone(&control);
            thread::Builder::new()
                .name("vikram-cursor".to_string())
                .spawn(move || track(hyprland, &shared, &control))
                .ok()
        };
        Self {
            shared,
            control,
            worker,
        }
    }

    /// Adjust the tracker's polling cadence without restarting the worker thread.
    pub fn set_mode(&self, mode: TrackingMode) {
        let (lock, wake) = &*self.control;
        if let Ok(mut guard) = lock.lock()
            && guard.mode != mode
        {
            guard.mode = mode;
            wake.notify_one();
        }
    }

    /// The most recent position, if any has arrived.
    pub fn sample(&self) -> Option<Point> {
        self.shared.lock().ok().and_then(|shared| shared.position)
    }

    /// Whether positions are flowing, still starting, or impossible.
    pub fn availability(&self) -> Availability {
        self.shared
            .lock()
            .map(|shared| shared.availability.clone())
            .unwrap_or(Availability::Waiting)
    }

    /// The latest ambient desktop snapshot from `.socket2.sock` (active window, workspace,
    /// fullscreen state).
    pub fn ambient(&self) -> AmbientDesktopState {
        self.shared
            .lock()
            .map(|shared| shared.ambient.clone())
            .unwrap_or_default()
    }
}

impl Drop for CursorTracker {
    fn drop(&mut self) {
        let (lock, wake) = &*self.control;
        if let Ok(mut guard) = lock.lock() {
            guard.stop = true;
            wake.notify_one();
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn wait_for_active(control: &(Mutex<TrackerControl>, Condvar)) -> Option<TrackingMode> {
    let (lock, wake) = control;
    let mut guard = lock.lock().ok()?;
    while !guard.stop && guard.mode == TrackingMode::Paused {
        guard = wake.wait(guard).ok()?;
    }
    (!guard.stop).then_some(guard.mode)
}

fn sleep_or_wake(
    control: &(Mutex<TrackerControl>, Condvar),
    duration: Duration,
    current_mode: TrackingMode,
) -> bool {
    let (lock, wake) = control;
    let Ok(guard) = lock.lock() else {
        return false;
    };
    if guard.stop {
        return false;
    }
    if guard.mode != current_mode {
        return true;
    }
    let Ok((guard, _)) =
        wake.wait_timeout_while(guard, duration, |c| !c.stop && c.mode == current_mode)
    else {
        return false;
    };
    !guard.stop
}

fn track(
    hyprland: Hyprland,
    shared: &Arc<Mutex<Tracked>>,
    control: &Arc<(Mutex<TrackerControl>, Condvar)>,
) {
    let command = hyprland.command_socket();
    let mut events = UnixStream::connect(hyprland.event_socket()).ok();
    if let Some(stream) = events.as_ref() {
        let _ = stream.set_nonblocking(true);
    }
    let mut pending = String::new();
    let mut ambient = AmbientDesktopState::default();
    let mut retry = Retry::default();
    let mut cadence = PollCadence::default();
    let mut reported = false;

    while let Some(mode) = wait_for_active(control) {
        let (point, ambient_changed) = drain_events(&mut events, &mut pending, &mut ambient);
        if ambient_changed {
            publish_ambient(shared, &ambient);
        }
        if let Some(point) = point {
            retry.answered();
            reported = false;
            cadence.record_event(point);
            publish(shared, Some(point), Availability::Live(Source::Event));
        } else {
            if events.is_none() {
                cadence.on_event_stream_closed();
                if ambient.fullscreen {
                    ambient.fullscreen = false;
                    publish_ambient(shared, &ambient);
                }
            }
            if cadence.should_poll_command(mode, events.is_some()) {
                match query_cursorpos(&command) {
                    Ok(point) => {
                        retry.answered();
                        reported = false;
                        cadence.record_poll(point);
                        publish(shared, Some(point), Availability::Live(Source::Poll));
                    }
                    Err(error) => {
                        let wait = retry.failed();
                        if retry.exhausted() && !reported {
                            reported = true;
                            let reason = format!("{}: {error}", command.display());
                            publish(shared, None, Availability::Unavailable(reason));
                        }
                        if !sleep_or_wake(control, wait, mode) {
                            break;
                        }
                        continue;
                    }
                }
            }
        }
        let wait = cadence.delay(mode, events.is_some());
        if !sleep_or_wake(control, wait, mode) {
            break;
        }
    }
}

fn publish(shared: &Arc<Mutex<Tracked>>, position: Option<Point>, availability: Availability) {
    if let Ok(mut shared) = shared.lock() {
        if position.is_some() {
            shared.position = position;
        }
        shared.availability = availability;
    }
}

fn publish_ambient(shared: &Arc<Mutex<Tracked>>, ambient: &AmbientDesktopState) {
    if let Ok(mut shared) = shared.lock() {
        shared.ambient = ambient.clone();
    }
}

/// The longest the event socket's pending bytes may grow before they are drained or dropped.
///
/// A `mousemove` line is a few dozen bytes and every other event is ignored, so anything past
/// this is a flood or a line that never ends — either way the buffer is bounded, not grown.
const MAX_PENDING_BYTES: usize = 16 * 1024;

/// Read whatever the event socket has buffered, folding ambient events into `ambient` and
/// returning the newest pointer motion plus whether `ambient` changed.
fn drain_events(
    stream: &mut Option<UnixStream>,
    pending: &mut String,
    ambient: &mut AmbientDesktopState,
) -> (Option<Point>, bool) {
    let mut chunk = [0u8; 4096];
    let mut latest = None;
    let mut changed = false;
    loop {
        let outcome = {
            let Some(stream) = stream.as_mut() else {
                let (point, more) = latest_in(pending, ambient);
                return (point.or(latest), changed || more);
            };
            stream.read(&mut chunk)
        };
        match outcome {
            Ok(0) => {
                *stream = None;
                let (point, more) = latest_in(pending, ambient);
                return (point.or(latest), changed || more);
            }
            Ok(read) => {
                pending.push_str(&String::from_utf8_lossy(&chunk[..read]));
                if pending.len() > MAX_PENDING_BYTES {
                    // A flood of whole lines is drained for its newest motion; a partial line
                    // too long to be one is dropped outright.
                    let (point, more) = latest_in(pending, ambient);
                    if let Some(point) = point {
                        latest = Some(point);
                    }
                    changed |= more;
                    if pending.len() > MAX_PENDING_BYTES {
                        pending.clear();
                    }
                }
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                let (point, more) = latest_in(pending, ambient);
                return (point.or(latest), changed || more);
            }
            Err(_) => {
                *stream = None;
                let (point, more) = latest_in(pending, ambient);
                return (point.or(latest), changed || more);
            }
        }
    }
}

/// Consume whole lines from `pending`, keeping the newest pointer motion and applying ambient
/// desktop events.
fn latest_in(pending: &mut String, ambient: &mut AmbientDesktopState) -> (Option<Point>, bool) {
    let mut latest = None;
    let mut changed = false;
    while let Some(end) = pending.find('\n') {
        let line: String = pending.drain(..=end).collect();
        if let Some(event) = parse_hypr_event(&line) {
            match event {
                HyprEvent::MouseMove(point) => latest = Some(point),
                other => changed |= ambient.apply(&other),
            }
        }
    }
    (latest, changed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn hyprland() -> Hyprland {
        Hyprland::from_env(Some("/run/user/1000".into()), Some("abc_1".into())).unwrap()
    }

    #[test]
    fn clients_parse_to_address_and_pid() {
        let reply = r#"[{"address":"0x5558","pid":4448},{"address":"0x5559","pid":5071},{}]"#;
        assert_eq!(
            parse_clients(reply),
            vec![
                ClientWindow {
                    address: "0x5558".to_owned(),
                    pid: 4448,
                    class: String::new(),
                    title: String::new(),
                    centre: Point::default(),
                    mapped: true,
                },
                ClientWindow {
                    address: "0x5559".to_owned(),
                    pid: 5071,
                    class: String::new(),
                    title: String::new(),
                    centre: Point::default(),
                    mapped: true,
                },
            ]
        );
        assert!(parse_clients("not json").is_empty());
        assert!(parse_clients("{}").is_empty());
    }

    /// A realistic `j/clients` reply: extra fields (`workspace`, `floating`, `initialClass`)
    /// are ignored, and `centre` is `at + size / 2`.
    const CLIENTS_FIXTURE: &str = r#"[
      {"address":"0x5558a1b2c3d4","mapped":true,"hidden":false,"at":[10,20],"size":[1200,800],
       "workspace":{"id":1,"name":"1"},"floating":false,"pid":4448,"class":"firefox",
       "title":"YouTube — Mozilla Firefox","initialClass":"firefox","initialTitle":"YouTube"},
      {"address":"0x5559e5f60718","mapped":true,"hidden":false,"at":[1220,20],"size":[600,800],
       "workspace":{"id":2,"name":"code"},"floating":true,"pid":5071,"class":"Code",
       "title":"main.rs — vikram-cli","initialClass":"code","initialTitle":"Code"},
      {"address":"0x555be5f60718","mapped":false,"hidden":true,"at":[0,0],"size":[800,600],
       "workspace":{"id":1,"name":"1"},"floating":false,"pid":6100,"class":"mpv","title":"Movie Night"}
    ]"#;

    #[test]
    fn clients_fixture_parses_class_title_centre_and_mapped() {
        let clients = parse_clients(CLIENTS_FIXTURE);
        assert_eq!(clients.len(), 3);
        assert_eq!(clients[0].address, "0x5558a1b2c3d4");
        assert_eq!(clients[0].pid, 4448);
        assert_eq!(clients[0].class, "firefox");
        assert_eq!(clients[0].title, "YouTube — Mozilla Firefox");
        // at [10, 20] + size [1200, 800] / 2
        assert_eq!(clients[0].centre, Point::new(610.0, 420.0));
        assert!(clients[0].mapped);
        assert_eq!(clients[1].class, "Code");
        assert_eq!(clients[1].centre, Point::new(1520.0, 420.0));
        assert_eq!(clients[2].class, "mpv");
        assert!(!clients[2].mapped, "an unmapped window is kept but flagged");
        assert_eq!(clients[2].centre, Point::new(400.0, 300.0));
    }

    #[test]
    fn clients_parser_tolerates_missing_fields_and_refuses_garbage() {
        // No class/title/at/size/mapped: defaults, window kept (address + pid are the floor,
        // as they were for the focus handoff).
        let bare = parse_clients(r#"[{"address":"0x1","pid":1}]"#);
        assert_eq!(bare.len(), 1);
        assert_eq!(bare[0].class, "");
        assert_eq!(bare[0].title, "");
        assert_eq!(bare[0].centre, Point::new(0.0, 0.0));
        assert!(
            bare[0].mapped,
            "a reply that omits `mapped` assumes visible"
        );

        // Position without size: the centre is the position itself.
        let no_size = parse_clients(r#"[{"address":"0x1","pid":1,"class":"kitty","at":[5,6]}]"#);
        assert_eq!(no_size[0].centre, Point::new(5.0, 6.0));

        // Malformed geometry fields degrade to no geometry, not to a lost window.
        let bent =
            parse_clients(r#"[{"address":"0x1","pid":1,"class":"kitty","at":"soon","size":[1]}]"#);
        assert_eq!(bent.len(), 1);
        assert_eq!(bent[0].centre, Point::new(0.0, 0.0));

        // A window with no address or no pid cannot be focused or found: skipped, as before.
        assert!(parse_clients(r#"[{"pid":1,"class":"kitty"}]"#).is_empty());
        assert!(parse_clients(r#"[{"address":"0x1","class":"kitty"}]"#).is_empty());

        for garbage in [
            "",
            "not json",
            "{}",
            "123",
            r#"{"address":"0x1"}"#,
            "[1,\"x\",null]",
        ] {
            assert!(
                parse_clients(garbage).is_empty(),
                "garbage must parse to no windows, never panic: {garbage:?}"
            );
        }
    }

    fn window(class: &str, title: &str) -> ClientWindow {
        ClientWindow {
            address: format!("0x{class}"),
            pid: 1,
            class: class.to_owned(),
            title: title.to_owned(),
            centre: Point::new(100.0, 100.0),
            mapped: true,
        }
    }

    #[test]
    fn find_window_prefers_exact_class_then_class_contains_then_title() {
        let clients = vec![
            window("code", "firefox bugs — editor"),
            window("foot", "shell"),
            window("firefox", "Inbox"),
        ];
        // Exact class wins over an earlier window whose title merely mentions the needle.
        assert_eq!(
            find_window(&clients, "firefox").map(|w| w.class.as_str()),
            Some("firefox")
        );

        let clients = vec![
            window("terminal", "org.mozilla.firefox release notes"),
            window("org.mozilla.firefox", "Inbox"),
        ];
        // Class-contains wins over title-contains, whatever the order.
        assert_eq!(
            find_window(&clients, "firefox").map(|w| w.class.as_str()),
            Some("org.mozilla.firefox")
        );

        // Title is the last resort, and it works when no class matches at all.
        let clients = vec![
            window("code", "main.rs — vikram-cli"),
            window("foot", "shell"),
        ];
        assert_eq!(
            find_window(&clients, "/home/u/vikram-cli/src/main.rs").map(|w| w.class.as_str()),
            Some("code"),
            "a file path needle matches the title naming that file"
        );
    }

    #[test]
    fn find_window_strips_dirs_and_extensions_from_the_needle() {
        let clients = vec![window("firefox", "Inbox"), window("mpv", "Movie")];
        for needle in [
            "firefox",
            "Firefox",
            "/usr/bin/firefox",
            "/usr/bin/firefox/",
            "/usr/share/applications/firefox.desktop",
            "firefox.desktop",
        ] {
            assert_eq!(
                find_window(&clients, needle).map(|w| w.class.as_str()),
                Some("firefox"),
                "{needle:?} should find the firefox window"
            );
        }
        // A URL needle finds the window titled with its last path segment.
        let clients = vec![window("firefox", "org/repo · GitHub")];
        assert_eq!(
            find_window(&clients, "https://github.com/org/repo").map(|w| w.class.as_str()),
            Some("firefox")
        );
    }

    #[test]
    fn find_window_misses_honestly() {
        let clients = vec![window("firefox", "Inbox"), window("code", "main.rs")];
        assert_eq!(find_window(&clients, ""), None);
        assert_eq!(find_window(&clients, "   "), None);
        assert_eq!(find_window(&clients, "/"), None);
        assert_eq!(
            find_window(&clients, "cargo test"),
            None,
            "a shell command names no window"
        );
        assert_eq!(find_window(&clients, "thunderbird"), None);
        assert_eq!(find_window(&[], "firefox"), None);

        // An unmapped window has no surface to glance at: skipped even on an exact class.
        let clients = vec![
            ClientWindow {
                mapped: false,
                ..window("firefox", "Inbox")
            },
            window("mail", "firefox account settings"),
        ];
        assert_eq!(
            find_window(&clients, "firefox").map(|w| w.class.as_str()),
            Some("mail"),
            "the mapped window mentioning firefox beats the unmapped firefox"
        );
        let only_unmapped = vec![ClientWindow {
            mapped: false,
            ..window("firefox", "Inbox")
        }];
        assert_eq!(find_window(&only_unmapped, "firefox"), None);
    }

    #[test]
    fn the_clients_request_is_answered_by_a_listening_socket() {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let runtime_dir = std::env::temp_dir().join(format!(
            "vikram-hypr-clients-{}-{stamp}",
            std::process::id()
        ));
        let hypr = Hyprland::from_env(
            Some(runtime_dir.to_string_lossy().into_owned()),
            Some("test_sig".to_string()),
        )
        .unwrap();
        std::fs::create_dir_all(hypr.socket_dir()).unwrap();
        let listener = UnixListener::bind(hypr.command_socket()).unwrap();
        let server = thread::spawn(move || {
            let (mut client, _) = listener.accept().expect("one client");
            let mut request = [0u8; 16];
            let read = client.read(&mut request).expect("the request");
            assert_eq!(&request[..read], b"j/clients");
            client
                .write_all(CLIENTS_FIXTURE.as_bytes())
                .expect("the reply");
        });

        let clients = hypr.clients().expect("the reply parses");
        assert_eq!(clients.len(), 3);
        assert_eq!(clients[0].class, "firefox");
        assert_eq!(clients[0].centre, Point::new(610.0, 420.0));
        server.join().unwrap();
        let _ = std::fs::remove_dir_all(&runtime_dir);
    }

    #[test]
    fn a_missing_command_socket_answers_no_clients_rather_than_guessing() {
        let hypr = Hyprland::from_env(
            Some("/nonexistent/vikram-test-runtime".into()),
            Some("no_such_instance".into()),
        )
        .unwrap();
        assert_eq!(hypr.clients(), None);
    }

    #[test]
    fn ancestors_walk_the_ppid_chain_and_stop_at_init() {
        let stats = [
            "100 (vikram) S 90 100 100 0 -1 4194560",
            "90 (sh) S 40 90 90 0 -1 4194560",
            "40 (foot) S 1 40 40 0 -1 4194560",
            "1 (systemd) S 0 1 1 0 -1 4194560",
        ];
        let chain = ancestor_pids(100, |pid| {
            stats
                .iter()
                .find(|s| s.starts_with(&format!("{pid} ")))
                .map(|s| (*s).to_owned())
        });
        assert_eq!(chain, vec![90, 40, 1]);
        assert!(
            ancestor_pids(999, |_| None).is_empty(),
            "a pid with no stat has no ancestors"
        );
    }

    #[test]
    fn focus_picks_the_nearest_ancestor_with_a_window() {
        let clients = vec![
            ClientWindow {
                address: "0xTERM".to_owned(),
                pid: 40,
                class: "foot".to_owned(),
                title: "shell".to_owned(),
                centre: Point::default(),
                mapped: true,
            },
            ClientWindow {
                address: "0xOTHER".to_owned(),
                pid: 777,
                class: "firefox".to_owned(),
                title: "Inbox".to_owned(),
                centre: Point::default(),
                mapped: true,
            },
        ];
        assert_eq!(
            pick_focus_address(&clients, &[90, 40, 1]).as_deref(),
            Some("0xTERM")
        );
        assert_eq!(pick_focus_address(&clients, &[90, 1]), None);
    }

    #[test]
    fn the_instance_directory_is_named_after_the_signature() {
        assert_eq!(
            hyprland().socket_dir(),
            PathBuf::from("/run/user/1000/hypr/abc_1")
        );
        assert_eq!(
            hyprland().command_socket(),
            PathBuf::from("/run/user/1000/hypr/abc_1/.socket.sock")
        );
        assert_eq!(
            hyprland().event_socket(),
            PathBuf::from("/run/user/1000/hypr/abc_1/.socket2.sock")
        );
    }

    #[test]
    fn a_missing_runtime_dir_names_the_variable() {
        let error = Hyprland::from_env(None, Some("abc".into())).unwrap_err();
        assert_eq!(error.to_string(), "$XDG_RUNTIME_DIR is not set");
    }

    #[test]
    fn a_missing_signature_names_the_variable() {
        let error = Hyprland::from_env(Some("/run/user/1000".into()), None).unwrap_err();
        assert_eq!(error.to_string(), "$HYPRLAND_INSTANCE_SIGNATURE is not set");
    }

    #[test]
    fn a_cursorpos_reply_is_parsed() {
        assert_eq!(
            parse_cursorpos("135, 694\n"),
            Some(Point::new(135.0, 694.0))
        );
        assert_eq!(parse_cursorpos("0,0"), Some(Point::new(0.0, 0.0)));
    }

    #[test]
    fn a_garbage_cursorpos_reply_is_refused() {
        assert_eq!(parse_cursorpos(""), None);
        assert_eq!(parse_cursorpos("135"), None);
        assert_eq!(parse_cursorpos("a, b"), None);
        assert_eq!(parse_cursorpos("NaN, 4"), None);
    }

    #[test]
    fn a_mouse_event_line_carries_the_pointer_position() {
        assert_eq!(
            parse_event_line("mousemove>>120, 340"),
            Some(Point::new(120.0, 340.0))
        );
        assert_eq!(
            parse_event_line("mouseMove>>1,2"),
            Some(Point::new(1.0, 2.0))
        );
    }

    #[test]
    fn an_unrelated_event_line_is_ignored() {
        assert_eq!(parse_event_line("workspace>>3"), None);
        assert_eq!(parse_event_line("activewindow>>kitty,foot"), None);
        assert_eq!(parse_event_line("mousemove"), None);
    }

    #[test]
    fn the_newest_motion_in_a_batch_wins() {
        let mut pending = String::from("mousemove>>1,2\nworkspace>>2\nmousemove>>9,8\n");
        let mut ambient = AmbientDesktopState::default();
        let (point, changed) = latest_in(&mut pending, &mut ambient);
        assert_eq!(point, Some(Point::new(9.0, 8.0)));
        assert!(changed);
        assert_eq!(ambient.workspace.as_deref(), Some("2"));
        assert!(pending.is_empty());
    }

    #[test]
    fn a_partial_line_is_kept_until_it_completes() {
        let mut pending = String::from("mousemove>>1");
        let mut ambient = AmbientDesktopState::default();
        assert_eq!(latest_in(&mut pending, &mut ambient).0, None);
        pending.push_str("0,20\n");
        assert_eq!(
            latest_in(&mut pending, &mut ambient).0,
            Some(Point::new(10.0, 20.0))
        );
    }

    #[test]
    fn ambient_events_parse_activewindow_workspace_and_fullscreen() {
        assert_eq!(
            parse_hypr_event("activewindow>>firefox,YouTube - Watch, Live\n"),
            Some(HyprEvent::ActiveWindow {
                class: Some("firefox".into()),
                title: Some("YouTube - Watch, Live".into()),
            })
        );
        assert_eq!(
            parse_hypr_event("activewindow>>,\n"),
            Some(HyprEvent::ActiveWindow {
                class: None,
                title: None,
            })
        );
        assert_eq!(
            parse_hypr_event("workspace>>3\n"),
            Some(HyprEvent::Workspace("3".into()))
        );
        assert_eq!(
            parse_hypr_event("workspacev2>>4,code\n"),
            Some(HyprEvent::Workspace("code".into()))
        );
        assert_eq!(
            parse_hypr_event("fullscreen>>1\n"),
            Some(HyprEvent::Fullscreen(true))
        );
        assert_eq!(
            parse_hypr_event("fullscreen>>0\n"),
            Some(HyprEvent::Fullscreen(false))
        );
        assert_eq!(parse_hypr_event("fullscreen>>maybe\n"), None);

        let mut ambient = AmbientDesktopState::default();
        let mut pending =
            String::from("workspace>>2\nactivewindow>>mpv,Movie Night, Part 1\nfullscreen>>1\n");
        let (point, changed) = latest_in(&mut pending, &mut ambient);
        assert_eq!(point, None);
        assert!(changed);
        assert_eq!(
            ambient,
            AmbientDesktopState {
                active_class: Some("mpv".into()),
                active_title: Some("Movie Night, Part 1".into()),
                workspace: Some("2".into()),
                fullscreen: true,
            }
        );

        let mut off = String::from("fullscreen>>0\n");
        let (_, changed) = latest_in(&mut off, &mut ambient);
        assert!(changed);
        assert!(!ambient.fullscreen);
    }

    /// Drain `stream` until `writer` has finished, then once more for the tail it left behind.
    /// Returns the newest motion seen and leaves `pending` as the last call left it.
    fn drain_until_done(
        stream: &mut Option<UnixStream>,
        pending: &mut String,
        writer: JoinHandle<()>,
    ) -> Option<Point> {
        let mut latest = None;
        let mut ambient = AmbientDesktopState::default();
        while !writer.is_finished() {
            if let Some(point) = drain_events(stream, pending, &mut ambient).0 {
                latest = Some(point);
            }
            thread::sleep(Duration::from_millis(1));
        }
        writer.join().unwrap();
        // The writer is gone, so the socket ends: this read takes the rest and sees the close.
        drain_events(stream, pending, &mut ambient).0.or(latest)
    }

    #[test]
    fn an_event_line_that_never_ends_cannot_grow_the_buffer() {
        let (reader, mut writer) = UnixStream::pair().expect("a socket pair");
        reader.set_nonblocking(true).expect("nonblocking reads");
        // One partial line, longer than the cap and with no newline in sight.
        let flood = "mousemove>>1".repeat(MAX_PENDING_BYTES);
        let writer = thread::spawn(move || {
            writer.write_all(flood.as_bytes()).expect("the flood");
        });
        let mut pending = String::new();
        let mut stream = Some(reader);
        assert_eq!(drain_until_done(&mut stream, &mut pending, writer), None);
        assert!(
            pending.len() <= MAX_PENDING_BYTES,
            "an unterminated flood is dropped, not kept: {} bytes",
            pending.len()
        );
    }

    #[test]
    fn a_flood_of_whole_event_lines_keeps_the_newest_motion() {
        let (reader, mut writer) = UnixStream::pair().expect("a socket pair");
        reader.set_nonblocking(true).expect("nonblocking reads");
        let mut flood = String::new();
        for index in 0..3_000 {
            flood.push_str(&format!("mousemove>>{index}, 0\n"));
        }
        assert!(flood.len() > MAX_PENDING_BYTES);
        let writer = thread::spawn(move || {
            writer.write_all(flood.as_bytes()).expect("the flood");
        });
        let mut pending = String::new();
        let mut stream = Some(reader);
        let point = drain_until_done(&mut stream, &mut pending, writer);
        assert_eq!(point, Some(Point::new(2_999.0, 0.0)));
        assert!(pending.len() <= MAX_PENDING_BYTES);
    }

    #[test]
    fn a_cursorpos_request_is_answered_by_a_listening_socket() {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "vikram-cursorpos-{}-{stamp}.sock",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let listener = UnixListener::bind(&path).expect("bind a socket in the temp dir");
        let server = thread::spawn(move || {
            let (mut client, _) = listener.accept().expect("one client");
            let mut request = [0u8; 16];
            let read = client.read(&mut request).expect("the request");
            assert_eq!(&request[..read], b"cursorpos");
            client.write_all(b"640, 480").expect("the reply");
        });

        let point = query_cursorpos(&path).expect("the reply parses");
        assert_eq!(point, Point::new(640.0, 480.0));
        server.join().unwrap();
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_missing_command_socket_is_an_error_not_a_position() {
        let missing = std::env::temp_dir().join("vikram-no-such-socket.sock");
        let _ = std::fs::remove_file(&missing);
        assert!(query_cursorpos(&missing).is_err());
    }

    #[test]
    fn a_socket_that_answers_again_resets_the_failure_count() {
        let mut retry = Retry::default();
        assert_eq!(
            retry.failed(),
            POLL_INTERVAL,
            "a first failure is just a poll"
        );

        for _ in 0..(FAILURE_LIMIT - 1) {
            retry.failed();
        }
        assert_eq!(retry.failures(), FAILURE_LIMIT);
        assert!(
            retry.exhausted(),
            "the pointer is honest about being unknown"
        );
        assert!(
            retry.failed() > POLL_INTERVAL,
            "past the limit the poll backs off instead of spinning"
        );
        assert!(
            retry.failed() <= MAX_RETRY,
            "and the backoff is bounded at {MAX_RETRY:?}"
        );

        // The compositor came back: one answer is all it takes.
        retry.answered();
        assert_eq!(retry.failures(), 0);
        assert!(!retry.exhausted());
        assert_eq!(retry.delay(), POLL_INTERVAL);
    }

    #[test]
    fn poll_cadence_backs_off_when_stationary_and_snaps_back_on_motion() {
        let mut cadence = PollCadence::default();
        let rest = Point::new(100.0, 200.0);

        for _ in 0..STATIONARY_THRESHOLD {
            cadence.record_poll(rest);
            assert_eq!(cadence.delay(TrackingMode::Active, false), POLL_INTERVAL);
        }

        // Past the threshold, stationary polls back off smoothly to STATIONARY_MAX_INTERVAL.
        let mut last = POLL_INTERVAL;
        for _ in 0..8 {
            cadence.record_poll(rest);
            let next = cadence.delay(TrackingMode::Active, false);
            assert!(next >= last);
            assert!(next <= STATIONARY_MAX_INTERVAL);
            last = next;
        }
        assert_eq!(last, STATIONARY_MAX_INTERVAL);

        // Moving one pixel snaps straight back to 125 Hz.
        cadence.record_poll(Point::new(101.0, 200.0));
        assert_eq!(cadence.delay(TrackingMode::Active, false), POLL_INTERVAL);
    }

    #[test]
    fn poll_cadence_skips_command_polls_while_event_socket_is_delivering() {
        let mut cadence = PollCadence::default();
        assert!(cadence.should_poll_command(TrackingMode::Active, true));
        assert!(!cadence.should_poll_command(TrackingMode::Paused, true));

        cadence.record_event(Point::new(50.0, 60.0));
        assert!(
            !cadence.should_poll_command(TrackingMode::Active, true),
            "live mousemove events make cursorpos polling redundant"
        );
        assert!(
            !cadence.should_poll_command(TrackingMode::Hover, true),
            "hover mode also skips cursorpos while events flow"
        );

        // If the event stream drops, polling resumes immediately.
        cadence.on_event_stream_closed();
        assert!(cadence.should_poll_command(TrackingMode::Active, false));
    }

    #[test]
    fn hover_mode_never_polls_at_125_hz() {
        let mut cadence = PollCadence::default();
        cadence.record_poll(Point::new(1.0, 2.0));
        cadence.record_poll(Point::new(3.0, 4.0));
        assert_eq!(
            cadence.delay(TrackingMode::Hover, false),
            HOVER_POLL_INTERVAL
        );
    }

    #[test]
    fn a_paused_tracker_makes_no_cursorpos_requests_and_wakes_on_mode_change() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::Instant;

        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let runtime_dir =
            std::env::temp_dir().join(format!("vikram-hypr-pause-{}-{stamp}", std::process::id()));
        let sig = "test_sig".to_string();
        let hypr = Hyprland::from_env(Some(runtime_dir.to_string_lossy().into_owned()), Some(sig))
            .unwrap();
        std::fs::create_dir_all(hypr.socket_dir()).unwrap();
        let listener = UnixListener::bind(hypr.command_socket()).unwrap();
        listener.set_nonblocking(true).unwrap();

        let hits = Arc::new(AtomicUsize::new(0));
        let stop_server = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let server_hits = Arc::clone(&hits);
        let server_stop = Arc::clone(&stop_server);
        let server = thread::spawn(move || {
            while !server_stop.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut client, _)) => {
                        server_hits.fetch_add(1, Ordering::SeqCst);
                        let mut buf = [0u8; 16];
                        let _ = client.read(&mut buf);
                        let _ = client.write_all(b"320, 240");
                    }
                    Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        let tracker = CursorTracker::spawn_in_mode(hypr, TrackingMode::Paused);
        thread::sleep(Duration::from_millis(60));
        assert_eq!(
            hits.load(Ordering::SeqCst),
            0,
            "paused tracker must not open the command socket"
        );

        tracker.set_mode(TrackingMode::Active);
        let deadline = Instant::now() + Duration::from_secs(1);
        while tracker.sample().is_none() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(tracker.sample(), Some(Point::new(320.0, 240.0)));
        assert!(hits.load(Ordering::SeqCst) >= 1);

        let drop_start = Instant::now();
        drop(tracker);
        assert!(
            drop_start.elapsed() < Duration::from_millis(200),
            "dropping a sleeping tracker must wake promptly"
        );

        stop_server.store(true, Ordering::Relaxed);
        server.join().unwrap();
        let _ = std::fs::remove_dir_all(&runtime_dir);
    }

    #[test]
    fn live_event_socket_suppresses_command_polls_until_it_closes() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::Instant;

        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let runtime_dir =
            std::env::temp_dir().join(format!("vikram-hypr-events-{}-{stamp}", std::process::id()));
        let hypr = Hyprland::from_env(
            Some(runtime_dir.to_string_lossy().into_owned()),
            Some("test_sig".to_string()),
        )
        .unwrap();
        std::fs::create_dir_all(hypr.socket_dir()).unwrap();

        let cmd_listener = UnixListener::bind(hypr.command_socket()).unwrap();
        cmd_listener.set_nonblocking(true).unwrap();
        let evt_listener = UnixListener::bind(hypr.event_socket()).unwrap();

        let cmd_hits = Arc::new(AtomicUsize::new(0));
        let stop_server = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let cmd_hits_bg = Arc::clone(&cmd_hits);
        let stop_bg = Arc::clone(&stop_server);
        let cmd_server = thread::spawn(move || {
            while !stop_bg.load(Ordering::Relaxed) {
                match cmd_listener.accept() {
                    Ok((mut client, _)) => {
                        cmd_hits_bg.fetch_add(1, Ordering::SeqCst);
                        let mut buf = [0u8; 16];
                        let _ = client.read(&mut buf);
                        let _ = client.write_all(b"900, 800");
                    }
                    Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        let (close_tx, close_rx) = std::sync::mpsc::channel::<()>();
        let evt_server = thread::spawn(move || {
            let (mut client, _) = evt_listener.accept().unwrap();
            client.write_all(b"mousemove>>111, 222\n").unwrap();
            let _ = close_rx.recv();
        });

        let tracker = CursorTracker::spawn_in_mode(hypr, TrackingMode::Active);
        let deadline = Instant::now() + Duration::from_secs(1);
        while tracker.availability() != Availability::Live(Source::Event)
            && Instant::now() < deadline
        {
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(tracker.availability(), Availability::Live(Source::Event));
        assert_eq!(tracker.sample(), Some(Point::new(111.0, 222.0)));

        let hits_while_event_driven = cmd_hits.load(Ordering::SeqCst);
        thread::sleep(Duration::from_millis(80));
        assert_eq!(
            cmd_hits.load(Ordering::SeqCst),
            hits_while_event_driven,
            "live socket2 mousemove events must prevent redundant cursorpos polls"
        );

        let _ = close_tx.send(());
        evt_server.join().unwrap();

        let fallback_deadline = Instant::now() + Duration::from_secs(1);
        while tracker.availability() != Availability::Live(Source::Poll)
            && Instant::now() < fallback_deadline
        {
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(tracker.availability(), Availability::Live(Source::Poll));
        assert_eq!(tracker.sample(), Some(Point::new(900.0, 800.0)));

        drop(tracker);
        stop_server.store(true, Ordering::Relaxed);
        cmd_server.join().unwrap();
        let _ = std::fs::remove_dir_all(&runtime_dir);
    }
}
