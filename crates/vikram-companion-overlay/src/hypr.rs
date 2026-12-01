//! Where the pointer is, read from Hyprland.
//!
//! Hyprland exposes the pointer in two ways: a one-shot `cursorpos` command on `.socket.sock`,
//! and an event stream on `.socket2.sock`. The tracker uses both — events when the compositor
//! sends them, a ~125 Hz command poll otherwise — and reports honestly when neither answers, so
//! the caller can fall back to docked mode instead of guessing a position.

use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::layout::Point;

/// How often the fallback poll asks Hyprland for the pointer: 8 ms, ~125 Hz.
pub const POLL_INTERVAL: Duration = Duration::from_millis(8);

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
}

/// Parse a `cursorpos` reply, which Hyprland spells `"1234, 567"`.
pub fn parse_cursorpos(reply: &str) -> Option<Point> {
    let (x, y) = reply.trim().split_once(',')?;
    let x: f64 = x.trim().parse().ok()?;
    let y: f64 = y.trim().parse().ok()?;
    (x.is_finite() && y.is_finite()).then_some(Point::new(x, y))
}

/// Parse one socket2 line, returning the position of a pointer-motion event.
///
/// Hyprland has spelled this event both `mousemove` and `mouseMove` across versions, so both are
/// accepted; every other event is ignored.
pub fn parse_event_line(line: &str) -> Option<Point> {
    let (name, payload) = line.trim_end().split_once(">>")?;
    if !name.eq_ignore_ascii_case("mousemove") {
        return None;
    }
    parse_cursorpos(payload)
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

/// A background reader that keeps the latest pointer position.
pub struct CursorTracker {
    shared: Arc<Mutex<Tracked>>,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl CursorTracker {
    /// Start tracking. This never fails: a missing socket surfaces through [`Self::availability`]
    /// after a few failed polls, which is what makes the degrade path honest rather than silent.
    pub fn spawn(hyprland: Hyprland) -> Self {
        let shared = Arc::new(Mutex::new(Tracked::default()));
        let stop = Arc::new(AtomicBool::new(false));
        let worker = {
            let shared = Arc::clone(&shared);
            let stop = Arc::clone(&stop);
            thread::Builder::new()
                .name("vikram-cursor".to_string())
                .spawn(move || track(hyprland, &shared, &stop))
                .ok()
        };
        Self {
            shared,
            stop,
            worker,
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
}

impl Drop for CursorTracker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn track(hyprland: Hyprland, shared: &Arc<Mutex<Tracked>>, stop: &Arc<AtomicBool>) {
    let command = hyprland.command_socket();
    let mut events = UnixStream::connect(hyprland.event_socket()).ok();
    if let Some(stream) = events.as_ref() {
        let _ = stream.set_nonblocking(true);
    }
    let mut pending = String::new();
    let mut retry = Retry::default();
    // The unavailability of the pointer is one fact, not one line per retry.
    let mut reported = false;

    while !stop.load(Ordering::Relaxed) {
        if let Some(point) = drain_events(&mut events, &mut pending) {
            retry.answered();
            reported = false;
            publish(shared, Some(point), Availability::Live(Source::Event));
        } else {
            match query_cursorpos(&command) {
                Ok(point) => {
                    retry.answered();
                    reported = false;
                    publish(shared, Some(point), Availability::Live(Source::Poll));
                }
                Err(error) => {
                    let wait = retry.failed();
                    if retry.exhausted() && !reported {
                        // Said once, then retried: a socket that comes back is picked up again
                        // instead of leaving the pointer permanently unknown.
                        reported = true;
                        let reason = format!("{}: {error}", command.display());
                        publish(shared, None, Availability::Unavailable(reason));
                    }
                    thread::sleep(wait);
                    continue;
                }
            }
        }
        thread::sleep(POLL_INTERVAL);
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

/// The longest the event socket's pending bytes may grow before they are drained or dropped.
///
/// A `mousemove` line is a few dozen bytes and every other event is ignored, so anything past
/// this is a flood or a line that never ends — either way the buffer is bounded, not grown.
const MAX_PENDING_BYTES: usize = 16 * 1024;

/// Read whatever the event socket has buffered and return the newest pointer motion in it.
fn drain_events(stream: &mut Option<UnixStream>, pending: &mut String) -> Option<Point> {
    let mut chunk = [0u8; 4096];
    let mut latest = None;
    loop {
        let outcome = {
            let Some(stream) = stream.as_mut() else {
                return latest_in(pending).or(latest);
            };
            stream.read(&mut chunk)
        };
        match outcome {
            Ok(0) => {
                *stream = None;
                return latest_in(pending).or(latest);
            }
            Ok(read) => {
                pending.push_str(&String::from_utf8_lossy(&chunk[..read]));
                if pending.len() > MAX_PENDING_BYTES {
                    // A flood of whole lines is drained for its newest motion; a partial line
                    // too long to be one is dropped outright.
                    if let Some(point) = latest_in(pending) {
                        latest = Some(point);
                    }
                    if pending.len() > MAX_PENDING_BYTES {
                        pending.clear();
                    }
                }
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                return latest_in(pending).or(latest);
            }
            Err(_) => {
                *stream = None;
                return latest_in(pending).or(latest);
            }
        }
    }
}

/// Consume whole lines from `pending`, keeping the newest pointer motion.
fn latest_in(pending: &mut String) -> Option<Point> {
    let mut latest = None;
    while let Some(end) = pending.find('\n') {
        let line: String = pending.drain(..=end).collect();
        if let Some(point) = parse_event_line(&line) {
            latest = Some(point);
        }
    }
    latest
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
        assert_eq!(latest_in(&mut pending), Some(Point::new(9.0, 8.0)));
        assert!(pending.is_empty());
    }

    #[test]
    fn a_partial_line_is_kept_until_it_completes() {
        let mut pending = String::from("mousemove>>1");
        assert_eq!(latest_in(&mut pending), None);
        pending.push_str("0,20\n");
        assert_eq!(latest_in(&mut pending), Some(Point::new(10.0, 20.0)));
    }

    /// Drain `stream` until `writer` has finished, then once more for the tail it left behind.
    /// Returns the newest motion seen and leaves `pending` as the last call left it.
    fn drain_until_done(
        stream: &mut Option<UnixStream>,
        pending: &mut String,
        writer: JoinHandle<()>,
    ) -> Option<Point> {
        let mut latest = None;
        while !writer.is_finished() {
            if let Some(point) = drain_events(stream, pending) {
                latest = Some(point);
            }
            thread::sleep(Duration::from_millis(1));
        }
        writer.join().unwrap();
        // The writer is gone, so the socket ends: this read takes the rest and sees the close.
        drain_events(stream, pending).or(latest)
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
}
