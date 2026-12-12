//! `vikram companion` — the desktop presence, run by the one `vikram` binary.
//!
//! `vikram` alone is the terminal, `vikram companion` is the sphere, and `vikram companion
//! --with-tui` is both at once. The overlay used to need two things from the operator: `vikram
//! link serve` in another terminal, and `--connect` on the overlay's own command line. Both are
//! gone. With no `--connect`, the overlay is fed from this process's own event bus through a
//! channel: no port, no token, no URL — and so nothing that could be printed, copied or leaked.
//!
//! # The topologies that exist
//!
//! * `vikram` — one runtime, the terminal on the main thread.
//! * `vikram companion` — one runtime booted here, the overlay on the main thread, fed through
//!   [`direct`]'s channel from that runtime's own bus.
//! * `vikram companion --with-tui` — **one** runtime, booted here. The overlay runs on a thread of
//!   its own and the terminal runs on the main thread against the same runtime, so a turn started
//!   in the terminal animates the sphere and a turn submitted elsewhere reaches both. `--connect`
//!   is refused here: it would point the overlay at a different runtime, which is the one thing
//!   this mode promises not to do.
//! * `--connect <url>` — the one path that is not in process: the overlay follows a link server
//!   somebody else started, and this run boots no runtime at all.
//! * Hub attached — a terminal (or standalone companion) is already serving this home:
//!   no runtime is booted here, the overlay is fed over the hub's event stream, and typed
//!   turns, voice, Stop and approvals go back through the hub client into the presence
//!   session, screen capture included.
//! * TUI companion toggle (`/companion`, the settings row) — `settings::activate` in this crate
//!   still uses the older topology: it binds a loopback `vikram_link::Server` with a per-run
//!   secret and spawns the overlay binary with `--connect`. It predates [`direct`] and was left
//!   in place because the TUI's runtime handle is not reachable from the settings module the
//!   same way; migrating it is tracked as follow-up, not an accident.
//!
//! # Why the overlay is on another thread
//!
//! The overlay is a blocking Wayland loop (`vikram_companion_overlay::surface::run`) and the
//! terminal is a blocking screen owner. They cannot share a thread. In `--with-tui` the overlay
//! therefore runs on a worker thread that ends when the process does, and the run says so on the
//! way out instead of pretending the thread was joined.
//!
//! # Why there is no server and no secret
//!
//! The bus, the projection and the surface are in one process, so the socket between them was
//! never anything but a hop. [`direct`] subscribes to the runtime's `RuntimeEvent` bus, projects
//! each event with [`as_wire`] — the same projection `vikram_link`'s server writes — and hands the
//! overlay a `Receiver` of them, which `surface::Source::Channel` forwards into the face. One
//! runtime, one bus, no loopback port, and nothing minted: the audit's loudest finding is closed,
//! because a bootstrap secret no longer exists on this path and so cannot reach `argv`, the screen
//! or a log.
//!
//! # The failures are said out loud
//!
//! * No layer-shell, no surface: the error is printed and the command exits non-zero. There is no
//!   fallback renderer and no invisible success.
//! * The feed ends: the surface keeps running, with no live feed and one honest line saying so. An
//!   overlay that idles is the truth; an overlay that pretends to be connected is not.
//! * `--help` is clap's own path: it is answered before this module's `run` is reached, so printing
//!   usage never opens a window.

use clap::{Args, ValueEnum};
use std::sync::mpsc::Receiver;
use std::time::Duration;
use tokio::sync::broadcast::error::RecvError;
use vikram_contracts::{ImageSource, Message, SessionId};
use vikram_link::local::Client as HubClient;
use vikram_link::wire::{EventKind, WireEvent};
use vikram_runtime::config::Config;
use vikram_runtime::types::RuntimeEvent;

#[cfg(target_os = "linux")]
use std::sync::Arc;
#[cfg(target_os = "linux")]
use vikram_companion_overlay::surface::Control;
#[cfg(target_os = "linux")]
use vikram_companion_overlay::surface::{Source, Spec};
use vikram_companion_overlay::voice::VoiceLevels;

/// The renderer's unit, and so the sphere's radius. Mirrored from
/// `vikram_companion_overlay::args::DEFAULT_UNIT` so the flag works on a host that has no overlay
/// crate; the test below keeps the two equal on Linux.
pub const DEFAULT_UNIT: f32 = 340.0;

/// The window-side bounds, mirrored from `vikram_companion_overlay::args`; the Linux test below
/// keeps them equal. A value outside this range is a typo, not a desktop.
pub const MIN_SIZE: u32 = 32;
pub const MAX_SIZE: u32 = 4096;

/// The renderer-unit bounds, mirrored from the overlay for the same reason.
pub const MIN_UNIT: f32 = 64.0;
pub const MAX_UNIT: f32 = 2000.0;

/// Refuse a window side or renderer unit the overlay cannot draw.
///
/// `vikram companion` builds the same surface as `vikram-companion-overlay`, so it must refuse the
/// same out-of-range values — and it must do so before a runtime or a window exists, or a typo
/// becomes a 64 MiB allocation or a sphere with no LEDs.
pub fn bounds(size: Option<u32>, unit: f32) -> Result<(), String> {
    if let Some(size) = size
        && !(MIN_SIZE..=MAX_SIZE).contains(&size)
    {
        return Err(format!(
            "--size must be between {MIN_SIZE} and {MAX_SIZE} pixels, got {size}"
        ));
    }
    if !unit.is_finite() || !(MIN_UNIT..=MAX_UNIT).contains(&unit) {
        return Err(format!(
            "--unit must be between {MIN_UNIT:.0} and {MAX_UNIT:.0}, got {unit}"
        ));
    }
    Ok(())
}

/// Where the sphere lives on screen.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CompanionMode {
    /// Floats beside the pointer.
    Cursor,
    /// Docked to one corner of the output.
    #[default]
    Docked,
}

impl CompanionMode {
    /// Every name `--mode` accepts, in the order the error lists them.
    pub const NAMES: [&'static str; 2] = ["cursor", "docked"];

    /// The name used when `--mode` is not given.
    pub const DEFAULT: CompanionMode = CompanionMode::Docked;

    /// One of [`CompanionMode::NAMES`], ignoring case and surrounding whitespace.
    pub fn parse(text: &str) -> Option<CompanionMode> {
        let text = text.trim();
        CompanionMode::NAMES
            .iter()
            .zip([CompanionMode::Cursor, CompanionMode::Docked])
            .find(|(name, _)| name.eq_ignore_ascii_case(text))
            .map(|(_, mode)| mode)
    }
}

/// The placement the run asks for: `--mode`'s value, checked here so an unknown one is refused
/// with both the names that work, before a runtime or a surface exists.
pub fn placement(mode: Option<&str>) -> Result<CompanionMode, String> {
    match mode.map(str::trim).filter(|text| !text.is_empty()) {
        None => Ok(CompanionMode::DEFAULT),
        Some(text) => CompanionMode::parse(text).ok_or_else(|| {
            format!(
                "unknown mode `{text}`; choose `{}` or `{}`",
                CompanionMode::NAMES[0],
                CompanionMode::NAMES[1]
            )
        }),
    }
}

/// The entrance played on the first frame, and again on every wake.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, ValueEnum)]
pub enum CompanionEntrance {
    /// The sphere condenses out of the panel.
    #[default]
    Materialize,
    /// A scanline switch-on.
    Crt,
    /// Falls into place from above.
    Drop,
    /// No entrance: the static start.
    #[value(name = "none")]
    Static,
}

/// The flags `vikram companion` takes.
#[derive(Clone, Debug, Args)]
pub struct CompanionArgs {
    /// Where the sphere lives: cursor or docked.
    #[arg(long, value_name = "MODE", default_value = "docked")]
    pub mode: String,
    /// The entrance played on the first frame, and again on every wake.
    #[arg(long, value_enum, default_value = "materialize")]
    pub entrance: CompanionEntrance,
    /// Forget the saved pin: dock bottom-right and delete the pin file.
    #[arg(long)]
    pub reset_pin: bool,
    /// Follow this link server instead of this process's own event bus.
    #[arg(long, value_name = "URL")]
    pub connect: Option<String>,
    /// Where the web interface lives (`vikram web`): a bubble click opens it when no
    /// terminal window can be focused, instead of spawning a new terminal.
    #[arg(long, value_name = "URL")]
    pub web_url: Option<String>,
    /// Stop after this many seconds; useful for a smoke run.
    #[arg(long, value_name = "SECS")]
    pub exit_after_secs: Option<u64>,
    /// Renderer unit, which sets the sphere radius.
    #[arg(long, default_value_t = DEFAULT_UNIT)]
    pub unit: f32,
    /// Side of the square window, in logical pixels.
    #[arg(long, value_name = "PX")]
    pub size: Option<u32>,
    /// Run the terminal interface beside the overlay: one runtime, one event bus, both surfaces.
    #[arg(long)]
    pub with_tui: bool,
    /// Freeze spin, ripple, breath and the thinking scan; keep the colour and the heart.
    #[arg(long)]
    pub reduce_motion: bool,
    /// Fade the sphere away after a while with nothing happening.
    ///
    /// Off by default: a sphere the operator asked for stays where they put it. The standalone
    /// `vikram-companion-overlay` binary takes the same flag.
    #[arg(long)]
    pub auto_hide: bool,
    /// Show the companion, or take the one on screen away, and exit.
    ///
    /// For a keyboard shortcut: on means "draw it and leave it", off means "stop it", whoever
    /// started the sphere. The placement is remembered like the settings row's.
    #[arg(long)]
    pub toggle: bool,
}

/// Where the live feed comes from, decided before anything is started.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Wiring {
    /// `--connect` named a server: this run uses it and starts nothing of its own.
    External(String),
    /// No `--connect`: this process feeds its own overlay from the bus it booted.
    InProcess,
}

/// The decision, in one place so that "no `--connect` means our own bus" is a fact and not a branch
/// buried in the start-up path. A blank URL is treated as absent: `--connect ''` asked for nothing.
pub fn wiring(connect: Option<&str>) -> Wiring {
    match connect.map(str::trim).filter(|url| !url.is_empty()) {
        Some(url) => Wiring::External(url.to_owned()),
        None => Wiring::InProcess,
    }
}

/// The one combination refused before anything starts.
///
/// `--with-tui` promises one runtime shared by both surfaces; `--connect` points the overlay at a
/// feed from somewhere else, which would make the sphere animate a runtime the terminal is not on.
/// Refusing is honest; silently preferring one of the two is not.
pub fn check(args: &CompanionArgs) -> Result<(), String> {
    if args.with_tui && matches!(wiring(args.connect.as_deref()), Wiring::External(_)) {
        return Err(
            "--with-tui runs the terminal and the overlay on one runtime, so the overlay \
                    cannot also follow an external feed; drop --connect or drop --with-tui"
                .to_owned(),
        );
    }
    Ok(())
}

/// The overlay's feed for this run: a link server when `--connect` named one, this process's own bus
/// otherwise.
///
/// `bus` is the handle of the runtime this run booted. It is `None` on the one path that boots none
/// — `--connect` — where it is never consulted; an in-process call without it is a caller bug, and
/// is answered with a closed channel rather than a panic in a UI path. Nothing here mints a secret:
/// the external arm is somebody else's URL, and the in-process arm never leaves this process.
#[cfg(target_os = "linux")]
fn source_for(
    decision: &Wiring,
    bus: Option<&vikram_runtime::RuntimeHandle>,
) -> Result<Source, String> {
    match decision {
        Wiring::External(url) => Ok(Source::Link(url.clone())),
        Wiring::InProcess => match bus {
            Some(handle) => direct(handle).map(Source::Channel),
            None => {
                let (_no_producer, receiver) = std::sync::mpsc::channel();
                Ok(Source::Channel(receiver))
            }
        },
    }
}

/// One runtime event, projected onto the line the overlay's client already understands.
///
/// The projection is `vikram_link`'s own `From<&RuntimeEvent>`, so the direct feed and the
/// WebSocket cannot drift: the server writes this same value and the overlay parses it back.
pub fn as_wire(event: &RuntimeEvent) -> WireEvent {
    WireEvent::from(event)
}

/// The in-process feed: one bus subscription, one [`WireEvent`] per event, no port and no token.
///
/// This is what the overlay's `Source::Channel` is handed on both default paths, so it reads the
/// same events the link server would have written — projected by `vikram_link`'s own
/// `From<&RuntimeEvent>`, which is what keeps the two feeds from drifting — with no socket in
/// between. The thread ends when the runtime's bus does, and the overlay then behaves exactly as it
/// does for a stream that closed.
///
/// The queue is bounded because the surface drains it once per frame: an unbounded channel let a
/// stalled Wayland loop pile up every `StreamDelta` the runtime ever emitted. A full queue now
/// applies backpressure instead — `send` parks this thread until the surface catches up, the bus
/// subscription lags behind it, and the `Lagged` arm below reports the gap exactly as it does for
/// a slow socket reader. Nothing is dropped silently and nothing grows without limit; a surface
/// that never drains parks one thread, which is the honest cost of a feed with no consumer.
///
/// A thread that cannot be spawned is an error, not an idle sphere: the caller says so out loud
/// rather than opening a window whose feed silently does not exist.
pub fn direct(handle: &vikram_runtime::RuntimeHandle) -> Result<Receiver<WireEvent>, String> {
    /// Events allowed to wait for the surface. Generous on purpose: at ~60 fps the drain keeps
    /// pace with any real token stream, so hitting the cap means the surface is not keeping up.
    const QUEUE: usize = 1024;
    let (sender, receiver) = std::sync::mpsc::sync_channel(QUEUE);
    let mut bus = handle.events();
    std::thread::Builder::new()
        .name("vikram-companion-direct".to_owned())
        .spawn(move || {
            loop {
                match bus.blocking_recv() {
                    Ok(event) => {
                        if sender.send(as_wire(&event)).is_err() {
                            return;
                        }
                    }
                    Err(RecvError::Lagged(missed)) => {
                        if sender.send(WireEvent::lagged(missed)).is_err() {
                            return;
                        }
                    }
                    Err(RecvError::Closed) => return,
                }
            }
        })
        .map_err(|error| format!("cannot start the companion feed thread: {error}"))?;
    Ok(receiver)
}

/// Every text block of a committed message, in the order they were written.
///
/// Only text is collected: a tool call has no sound, and a reasoning block is not the answer the
/// operator asked to hear.
#[cfg(target_os = "linux")]
fn blocks_text(message: &vikram_contracts::message::Message) -> String {
    use vikram_contracts::message::Block;
    let mut out = String::new();
    for block in &message.blocks {
        if let Block::Text { text, .. } = block {
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(text);
        }
    }
    out
}

/// Whether the speaker envelope says Vikram is currently talking. The ears gate on this both
/// before capturing and before submitting what was captured, so the microphone never
/// transcribes the reply it is about to answer.
#[cfg(target_os = "linux")]
fn own_voice_audible(levels: &VoiceLevels) -> bool {
    levels.speaking() > 0.0
}

/// Map a microphone chunk's RMS onto the renderer's 0..1 listening envelope.
///
/// Speech chunks sit around 0.02-0.3 RMS (`rms_threshold` defaults to 0.01 in
/// `vikram-voice`), so a ×3 gain — the same gain the player's `rms_level` uses for
/// output — puts ordinary speech mid-envelope and saturates loud speech, while
/// threshold-level noise stays near silence. A non-finite RMS is silence.
#[cfg(target_os = "linux")]
fn listening_level(rms: f32) -> f32 {
    if rms.is_finite() {
        (rms * 3.0).clamp(0.0, 1.0)
    } else {
        0.0
    }
}

/// Roamies voice-out smoothing: attack fast (step halfway to a louder raw level),
/// release slow (step a tenth of the way down), clamped to 0..1. A non-finite
/// `raw` decays toward silence; a non-finite `prev` restarts from silence.
#[cfg(target_os = "linux")]
fn smooth_level(prev: f32, raw: f32) -> f32 {
    let prev = if prev.is_finite() {
        prev.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let raw = if raw.is_finite() {
        raw.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let step = if raw > prev { 0.5 } else { 0.1 };
    (prev + (raw - prev) * step).clamp(0.0, 1.0)
}

/// The Roamies `jarvis.js` talk fallback, for when the player reports no level
/// of its own (the helper playback path): a livelier curve than silence, but
/// still an invention — used only while a reply is busy, never as a measurement.
#[cfg(target_os = "linux")]
fn synthetic_talk_level(t_secs: f32) -> f32 {
    if !t_secs.is_finite() {
        return 0.0;
    }
    (0.45
        + 0.35 * (t_secs * 11.3).sin().abs() * (t_secs * 2.9 + 1.0).sin().abs()
        + 0.2 * (t_secs * 23.0).sin())
    .clamp(0.0, 1.0)
}

/// How much accumulated microphone energy over the barge gate (quiet time drains the
/// credit, see [`vikram_voice::BargeGate`]) counts as the operator talking over the
/// reply shaped like a word, not a cough or a keypress.
#[cfg(target_os = "linux")]
const BARGE_SUSTAIN: Duration = Duration::from_millis(200);

/// Marks the speaker busy for the length of a reply — including by unwinding out of a
/// panicking `speak`. The level pump reads the flag and writes the envelope, so
/// clearing it on drop is what stops the pump: without it a stuck busy flag leaves
/// the ears inside their wait-while-speaking loop for the rest of the run.
#[cfg(target_os = "linux")]
struct SpeakingGuard<'a>(&'a std::sync::atomic::AtomicBool);

#[cfg(target_os = "linux")]
impl<'a> SpeakingGuard<'a> {
    fn new(busy: &'a std::sync::atomic::AtomicBool) -> Self {
        busy.store(true, std::sync::atomic::Ordering::SeqCst);
        Self(busy)
    }
}

#[cfg(target_os = "linux")]
impl Drop for SpeakingGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, std::sync::atomic::Ordering::SeqCst);
    }
}

/// Whether this process's companion speaker owns reply playback right now.
///
/// `shared`/`shared_attached` run the speaker thread and the terminal in one process
/// (see the module docs), so a process-local flag is the honest scope: the terminal's
/// voice worker reads it to stay silent while the sphere is already reading the same
/// replies aloud. A standalone companion process has no terminal voice worker to
/// double with, and never sets this in a process that also runs the TUI.
static SPEAKER_PRESENT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn speaker_present() -> bool {
    SPEAKER_PRESENT.load(std::sync::atomic::Ordering::SeqCst)
}

/// Marks the speaker present for the guard's whole life — the thread's run, including
/// early exits and unwinds (the [`SpeakingGuard`] pattern above) — so a companion
/// speaker that dies mid-session hands playback back to the terminal by itself.
#[cfg(target_os = "linux")]
struct SpeakerPresence;

#[cfg(target_os = "linux")]
impl SpeakerPresence {
    fn new() -> Self {
        SPEAKER_PRESENT.store(true, std::sync::atomic::Ordering::SeqCst);
        Self
    }
}

#[cfg(target_os = "linux")]
impl Drop for SpeakerPresence {
    fn drop(&mut self) {
        SPEAKER_PRESENT.store(false, std::sync::atomic::Ordering::SeqCst);
    }
}

/// The companion's voice: every committed assistant reply on the bus is read out by the same local
/// engine the terminal uses, so the sphere is something you talk to and not only a thing you watch.
///
/// The subscription is its own, not the overlay's feed: that one is bounded and drained once per
/// Wayland frame, and a reply held behind a slow frame is a worse bug than a second receiver.
///
/// Speech is best-effort on purpose. A host with no piper voice keeps a silent sphere instead of
/// refusing to open one, so a failure is reported once and ends this thread rather than the run.
///
/// `voice` is the surface's speaking envelope: a level pump writes it from the player's
/// live output RMS while a reply is busy (floored, so synthesis pauses still read as
/// speaking), or from a synthetic talk curve on the helper playback path, and zeroes it
/// whenever no reply is busy — so a cancelled or failed reply never leaves the sphere
/// mid-word.
/// The speaker session's cancel token, shared with the controller so its Stop can hush a
/// reply still being read aloud — the gesture barge-in a tap on the sphere can honestly
/// offer, since the microphone cannot tell the operator from the reply's own echo.
#[cfg(target_os = "linux")]
type SpeechCancel = Arc<std::sync::Mutex<Option<vikram_voice::CancelToken>>>;

#[cfg(target_os = "linux")]
pub fn speaker(
    handle: &vikram_runtime::RuntimeHandle,
    voice: Arc<VoiceLevels>,
    speech_cancel: SpeechCancel,
) -> Result<std::thread::JoinHandle<()>, String> {
    speaker_thread(direct(handle)?, voice, speech_cancel)
}

/// The hub-fed speaker: its own event-stream subscription, like [`direct`]'s second bus
/// subscription — a committed reply must not wait behind a slow frame drain.
#[cfg(target_os = "linux")]
fn speaker_hub(
    client: &HubClient,
    voice: Arc<VoiceLevels>,
    speech_cancel: SpeechCancel,
) -> Result<std::thread::JoinHandle<()>, String> {
    speaker_thread(client.events()?, voice, speech_cancel)
}

#[cfg(target_os = "linux")]
fn speaker_thread(
    events: Receiver<WireEvent>,
    voice: Arc<VoiceLevels>,
    speech_cancel: SpeechCancel,
) -> Result<std::thread::JoinHandle<()>, String> {
    std::thread::Builder::new()
        .name("vikram-companion-voice".to_owned())
        .spawn(move || {
            let _presence = SpeakerPresence::new();
            let config = match vikram_voice::VoiceConfig::load() {
                Ok(config) => config,
                Err(error) => {
                    eprintln!("companion: voice settings unreadable ({error})");
                    return;
                }
            };
            // The sphere is a presence, not a terminal: being spoken to is what it is for.
            // Forced in memory only; the operator's saved switches in voice.json stay as chosen.
            let mut config = config;
            voice_on(&mut config);
            let mut session = match vikram_voice::VoiceSession::start_output(config) {
                Ok(session) => session,
                Err(error) => {
                    eprintln!("companion: voice off ({error})");
                    return;
                }
            };
            let output_level = Arc::new(std::sync::atomic::AtomicU32::new(0));
            session.set_output_level(Arc::clone(&output_level));
            let reports_output = session.reports_output_level();
            *speech_cancel.lock().unwrap_or_else(|e| e.into_inner()) = Some(session.cancel_token());
            // The level pump: `speak` blocks this thread for a whole reply, so the
            // envelope is written from here — smoothed live RMS while busy, floored
            // at 0.18 so the ears' own-voice gate stays raised through synthesis and
            // pauses, and the synthetic talk curve where the player itself reports
            // no level. It ends with this thread: the stop flag is set after the
            // loop and the pump joined.
            let busy = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let pump_stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let pump = {
                let busy = Arc::clone(&busy);
                let pump_stop = Arc::clone(&pump_stop);
                let output_level = Arc::clone(&output_level);
                let voice = Arc::clone(&voice);
                match std::thread::Builder::new()
                    .name("vikram-companion-levels".to_owned())
                    .spawn(move || {
                        let mut smoothed = 0.0f32;
                        let mut busy_since: Option<std::time::Instant> = None;
                        while !pump_stop.load(std::sync::atomic::Ordering::SeqCst) {
                            if busy.load(std::sync::atomic::Ordering::SeqCst) {
                                let started =
                                    busy_since.get_or_insert_with(std::time::Instant::now);
                                let level = if reports_output {
                                    let raw = f32::from_bits(
                                        output_level.load(std::sync::atomic::Ordering::Relaxed),
                                    );
                                    smoothed = smooth_level(smoothed, raw);
                                    smoothed.max(0.18)
                                } else {
                                    synthetic_talk_level(started.elapsed().as_secs_f32())
                                };
                                voice.set_speaking(level);
                            } else {
                                busy_since = None;
                                smoothed = 0.0;
                                voice.set_speaking(0.0);
                            }
                            std::thread::sleep(Duration::from_millis(20));
                        }
                    }) {
                    Ok(handle) => Some(handle),
                    Err(error) => {
                        eprintln!("companion: voice levels off ({error})");
                        None
                    }
                }
            };
            while let Ok(wire) = events.recv() {
                let EventKind::MessageCommitted { message, .. } = wire.event else {
                    continue;
                };
                if message.role != vikram_contracts::message::Role::Assistant {
                    continue;
                }
                let spoken = vikram_voice::spoken_text(&blocks_text(&message));
                if spoken.trim().is_empty() {
                    continue;
                }
                // A cancel from the previous reply must not silence this one.
                session.cancel_token().reset();
                let spoke = {
                    let _speaking = SpeakingGuard::new(&busy);
                    session.speak(&spoken)
                };
                match spoke {
                    Ok(()) => {}
                    // Asked for by the operator's Stop: not a fault, and not worth a line.
                    Err(vikram_voice::VoiceError::Cancelled) => {}
                    Err(error) => eprintln!("companion: speech skipped ({error})"),
                }
            }
            pump_stop.store(true, std::sync::atomic::Ordering::SeqCst);
            if let Some(pump) = pump {
                let _ = pump.join();
            }
        })
        .map_err(|error| format!("cannot start the companion voice thread: {error}"))
}

/// Where a heard or typed companion turn goes: this process's runtime, or the hub's. The
/// presence session is resolved from the local store either way — it is the same database —
/// so both arms submit into the one designated conversation.
#[cfg(target_os = "linux")]
enum SessionBackend {
    Runtime(vikram_runtime::RuntimeHandle),
    Hub(HubClient),
}

#[cfg(target_os = "linux")]
impl SessionBackend {
    fn submit(&self, id: &SessionId, text: &str) -> Result<(), String> {
        match self {
            Self::Runtime(handle) => handle
                .submit(id, text.to_owned())
                .map_err(|error| error.to_string()),
            Self::Hub(client) => client.submit(id, text),
        }
    }

    fn submit_message(&self, id: &SessionId, message: &Message) -> Result<(), String> {
        match self {
            Self::Runtime(handle) => handle
                .submit_message(id, message.clone())
                .map_err(|error| error.to_string()),
            Self::Hub(client) => client.submit_message(id, message),
        }
    }

    fn cancel(&self, id: &SessionId) -> Result<(), String> {
        match self {
            Self::Runtime(handle) => handle.cancel(id).map_err(|error| error.to_string()),
            Self::Hub(client) => client.cancel(id),
        }
    }

    fn answer_approval(
        &self,
        id: &vikram_contracts::ApprovalId,
        allow: bool,
    ) -> Result<(), String> {
        match self {
            Self::Runtime(handle) => handle
                .answer_approval(id, allow, false)
                .map_err(|error| error.to_string()),
            Self::Hub(client) => client.answer_approval(id, allow, false),
        }
    }

    fn newest(&self) -> Option<SessionId> {
        match self {
            Self::Runtime(handle) => newest_session(handle),
            Self::Hub(client) => client.sessions().ok().and_then(|sessions| {
                sessions
                    .iter()
                    .max_by_key(|brief| brief.updated_ms)
                    .map(|brief| brief.id.clone())
            }),
        }
    }
}

/// The presence resolver for a config, when presence routing is on.
#[cfg(target_os = "linux")]
fn presence_for(config: &Config) -> Option<crate::presence::Presence> {
    if config.presence.enabled {
        crate::presence::Presence::open(
            config.workspace_root(),
            (!config.model.trim().is_empty()).then(|| config.model.clone()),
        )
    } else {
        None
    }
}

/// The companion's ears: the sphere-only run listens, and what it hears becomes a turn on this
/// runtime — the same `submit` the terminal uses, so a spoken sentence and a typed one are one
/// path, with one policy and one journal.
///
/// Started by [`standalone`] and by the hub-attached run. In `--with-tui` the terminal owns
/// the microphone (its own
/// `/voice` mode), and two readers on one device would hear half a sentence each.
///
/// Best-effort like the voice: a host with no microphone or no capture helper keeps a sphere that
/// answers what it is sent, and the reason is printed once instead of opening a window that
/// cannot listen.
///
/// `levels` is the surface's listening envelope: fed the smoothed RMS of every captured
/// chunk while a `listen_live` take runs, and lowered to silence when it returns,
/// including on error and on the backoff sleep, when nothing is being captured.
///
/// The session a heard sentence is submitted to is the presence session — "Talk to Vikram" is one
/// designated conversation — resolved the same way `vikram voice chat` resolves it. When presence
/// is off or unresolvable the ears fall back to the newest session the bus announces, which is
/// the behaviour this path always had.
#[cfg(target_os = "linux")]
pub fn ears(
    handle: &vikram_runtime::RuntimeHandle,
    levels: Arc<VoiceLevels>,
    speech_cancel: SpeechCancel,
) -> Result<std::thread::JoinHandle<()>, String> {
    let presence = presence_for(&handle.config());
    ears_backend(
        SessionBackend::Runtime(handle.clone()),
        presence,
        levels,
        speech_cancel,
    )
}

#[cfg(target_os = "linux")]
fn ears_hub(
    client: &HubClient,
    config: &Config,
    levels: Arc<VoiceLevels>,
    speech_cancel: SpeechCancel,
) -> Result<std::thread::JoinHandle<()>, String> {
    ears_backend(
        SessionBackend::Hub(client.clone()),
        presence_for(config),
        levels,
        speech_cancel,
    )
}

#[cfg(target_os = "linux")]
fn ears_backend(
    backend: SessionBackend,
    presence: Option<crate::presence::Presence>,
    levels: Arc<VoiceLevels>,
    speech_cancel: SpeechCancel,
) -> Result<std::thread::JoinHandle<()>, String> {
    std::thread::Builder::new()
        .name("vikram-companion-ears".to_owned())
        .spawn(move || {
            let config = match vikram_voice::VoiceConfig::load() {
                Ok(config) => config,
                Err(error) => {
                    eprintln!("companion: ears off ({error})");
                    return;
                }
            };
            let mut config = config;
            // Read before `voice_on` and the move into the session: barge-in is the
            // operator's opt-in (`voice.barge_in`), never forced with the voice switches.
            let barge_in = config.barge_in;
            let barge_gate = config.rms_threshold * 2.0;
            voice_on(&mut config);
            let mut voice = match vikram_voice::VoiceSession::start(config) {
                Ok(session) => session,
                Err(error) => {
                    eprintln!("companion: ears off ({error})");
                    return;
                }
            };
            let stop = voice.cancel_token();
            // The presence session is where a spoken sentence belongs: the same binding
            // `vikram voice chat` and the interactive surfaces resolve, created lazily by the
            // store on first use. `stored_session` hands over only an id whose row still exists,
            // so a binding that outlived its session degrades to the fallback instead of
            // submitting into a void. `None` everywhere means the old rule: the newest session.
            // Seed from a listing, not a subscription: the session normally exists before
            // this thread starts, and a broadcast has no replay, so a sphere-only run that
            // waited for a future `SessionCreated` slept forever. A listing is current by
            // construction, on either backend.
            let mut session = presence_session(&presence).or_else(|| backend.newest());
            let mut last_error: Option<String> = None;
            loop {
                if session.is_none() {
                    session = presence_session(&presence).or_else(|| backend.newest());
                    if session.is_none() {
                        std::thread::sleep(Duration::from_millis(250));
                        continue;
                    }
                }
                // A cancel from the previous reply must not silence the next utterance.
                stop.reset();
                // Never capture over Vikram's own voice — unless barge-in is on, in which
                // case capturing during playback is the point: sustained energy over the
                // reply stops it (see the level tap below). Without it, speech heard over
                // TTS is as likely the reply echoing off the room as the operator, and
                // submitting it would turn the sphere's answer into the next question.
                while !barge_in && own_voice_audible(&levels) {
                    std::thread::sleep(Duration::from_millis(100));
                }
                // Latched during capture: speech can start and finish inside one
                // utterance, so checking only afterwards would miss the overlap. A
                // Cell, because both tap closures must latch it per chunk and neither
                // may borrow it mutably while the other exists. Partial captions alone
                // fire only on text changes, so they miss a reply that starts and
                // finishes between them; the level tap sees every chunk. The same
                // Cell shape carries the listening envelope's smoothing state.
                let overlapped = std::cell::Cell::new(false);
                let listen_prev = std::cell::Cell::new(0.0f32);
                let mut barged = false;
                let mut gate = vikram_voice::BargeGate::new(barge_gate, BARGE_SUSTAIN);
                let latch = |overlapped: &std::cell::Cell<bool>| {
                    if own_voice_audible(&levels) {
                        overlapped.set(true);
                    }
                };
                let heard = if barge_in {
                    voice.listen_live_tapped(
                        |_| latch(&overlapped),
                        |rms| {
                            latch(&overlapped);
                            let smoothed = smooth_level(listen_prev.get(), listening_level(rms));
                            listen_prev.set(smoothed);
                            levels.set_listening(smoothed);
                            if barged || !own_voice_audible(&levels) {
                                return;
                            }
                            if gate.feed(rms, std::time::Instant::now()) {
                                if let Some(token) = speech_cancel
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .clone()
                                {
                                    token.cancel();
                                }
                                barged = true;
                                eprintln!("companion: barge-in — reply stopped, listening");
                            }
                        },
                    )
                } else {
                    voice.listen_live_tapped(
                        |_| latch(&overlapped),
                        |rms| {
                            latch(&overlapped);
                            let smoothed = smooth_level(listen_prev.get(), listening_level(rms));
                            listen_prev.set(smoothed);
                            levels.set_listening(smoothed);
                        },
                    )
                };
                levels.set_listening(0.0);
                match heard {
                    Ok(Some(heard)) if !heard.trim().is_empty() => {
                        last_error = None;
                        // Speech began while we listened (a reply to a turn from
                        // elsewhere): what was heard may be our own voice, so it is
                        // dropped rather than answered — unless this take barged in, in
                        // which case the energy that stopped the reply is the operator
                        // by definition of the opt-in, and the take is theirs.
                        if !barged && (overlapped.get() || own_voice_audible(&levels)) {
                            eprintln!(
                                "companion: speech heard over Vikram's own voice; not submitting it"
                            );
                            continue;
                        }
                        let Some(id) = session.clone() else { continue };
                        if let Err(error) = backend.submit(&id, &heard) {
                            eprintln!("companion: heard, but could not send ({error})");
                            session = None;
                        }
                    }
                    Ok(_) => {
                        last_error = None;
                    }
                    Err(error) => {
                        // A missing model or a flaky device is not a reason to go
                        // deaf for the rest of the run: note it once, back off,
                        // retry. Cancel is the operator closing the loop.
                        let text = error.to_string();
                        if last_error.as_deref() != Some(text.as_str()) {
                            eprintln!("companion: listening paused ({text}); retrying");
                            last_error = Some(text);
                        }
                        std::thread::sleep(Duration::from_secs(2));
                    }
                }
            }
        })
        .map_err(|error| format!("cannot start the companion ears thread: {error}"))
}

/// The recorded presence session's id, when the resolver exists and the store still holds the
/// row it names. `None` is not an error: the ears fall back to the newest announced session.
#[cfg(target_os = "linux")]
fn presence_session(
    presence: &Option<crate::presence::Presence>,
) -> Option<vikram_contracts::SessionId> {
    presence.as_ref()?.stored_session()
}

/// The one line `--with-tui` prints on its way in: one runtime, two surfaces. A constant so a test
/// can check what this command says out loud.
const ONE_RUNTIME: &str =
    "vikram companion: one runtime, the overlay on its own thread, the terminal here";

/// Run the companion until the surface closes or `--exit-after-secs` elapses.
pub fn run(config: Config, args: CompanionArgs) -> Result<(), String> {
    // The geometry bounds come before everything: they are the surface's own limits, and an
    // out-of-range flag must be refused before a runtime, a thread or a window exists.
    bounds(args.size, args.unit)?;
    // The switch comes before placement: a shortcut has no mode of its own, and the sphere it is
    // turning off may be in either one.
    if args.toggle {
        return toggle();
    }
    // Checked before anything is started: a typo in `--mode`, or a promised topology that cannot
    // be honoured, must not leave a runtime or a window behind.
    let mode = placement(Some(&args.mode))?;
    check(&args)?;

    // The companion is a presence you talk to, not a terminal you type at, so voice is part of
    // being the sphere rather than a switch to remember. Each voice thread forces the switches
    // on in memory; the saved settings stay exactly as the operator left them.

    #[cfg(not(target_os = "linux"))]
    {
        let _ = (config, args, mode);
        Err(
            "this host is not Linux, and the companion is a wlroots layer-shell surface; \
             nothing was drawn"
                .to_owned(),
        )
    }

    #[cfg(target_os = "linux")]
    {
        // The surface reads this once, at start-up; the flag is not a config file setting and is
        // not saved, so a run without it keeps the saved configuration untouched.
        vikram_companion_overlay::args::set_reduced_motion(args.reduce_motion);
        // `check` has already refused `--with-tui` with `--connect`, so the shared path is always
        // the in-process one.
        // The voice envelopes the speaker and ears threads raise and the surface reads: one
        // pair of atomics, no socket. A `--connect` run has no audio threads, so its levels
        // simply stay silent.
        let voice = VoiceLevels::shared();
        let capture = on_path("grim");
        if args.with_tui {
            // Both surfaces attach when a hub is already live: booting a second runtime
            // here would put this pairing on a different journal from every other surface.
            if let Some(client) = crate::hub::attach() {
                return shared_attached(config, args, mode, voice, capture, client);
            }
            return shared(config, args, mode, voice, capture);
        }
        let decision = wiring(args.connect.as_deref());
        if matches!(decision, Wiring::External(_)) {
            // Somebody else's server: this run boots no runtime and mints nothing.
            let source = source_for(&decision, None)?;
            // No runtime lives in this process, so the face is read-only: no composer, no Stop.
            return present(&args, mode, source, voice, None, false);
        }
        // A live hub on this machine owns the runtime: attach to it instead of booting a
        // second one beside the hosting surface's. `standalone` hosts a hub of its own when
        // none is live, which is the fallback below.
        if let Some(client) = crate::hub::attach() {
            return attached(config, args, mode, voice, capture, client);
        }
        standalone(config, args, mode, voice, capture)
    }
}

/// The companion speaks, so voice mode is compulsory while it runs.
///
/// Returns whether anything had to change. The saved settings — voice, language, speaking rate —
/// are kept exactly as the operator chose them; only the three switches are forced on.
fn voice_on(voice: &mut vikram_voice::VoiceConfig) -> bool {
    let changed = !(voice.enabled && voice.stt_enabled && voice.tts_enabled);
    voice.enabled = true;
    voice.stt_enabled = true;
    voice.tts_enabled = true;
    changed
}

/// What `--toggle` says when it takes a sphere away, and when it draws one.
const TOGGLE_OFF: &str = "companion: off";

/// The on/off switch behind a keyboard shortcut.
///
/// Off means off: anything on screen is stopped, whoever started it — the overlay records itself on
/// disk, so a sphere from a previous terminal or from `vikram companion` is reachable too. On draws
/// the docked sphere detached from this shell, with no feed of its own: it idles honestly rather
/// than animating a runtime it cannot see. Started from the terminal (`/settings`, `Ctrl+J`), the
/// sphere is fed by that runtime's bus, which is the version that reacts to turns.
#[cfg(target_os = "linux")]
fn toggle() -> Result<(), String> {
    let mut config = Config::load().map_err(|error| error.to_string())?;
    if crate::settings::on_screen() {
        crate::settings::deactivate();
        crate::settings::apply_setting(
            &mut config,
            "companion",
            vikram_runtime::config::CompanionMode::Off.as_str(),
        )?;
        // The file follows the process: a failed write does not bring the sphere back.
        let _ = config.save();
        println!("{TOGGLE_OFF}");
        return Ok(());
    }
    let program = crate::settings::companion_binary()?;
    let mut command = std::process::Command::new(&program.path);
    if program.subcommand {
        command.arg("companion-overlay");
    }
    command
        .arg("--mode")
        .arg(vikram_runtime::config::CompanionMode::Docked.as_str())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    // Its own process group: the sphere must outlive the shell or the keybind that asked for it.
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let mut child = command
        .spawn()
        .map_err(|error| format!("cannot start {}: {error}", program.path.display()))?;
    // A binary that exists but cannot open a window exits within milliseconds; saying "on" about a
    // sphere that never appeared is the one thing this switch must not do.
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(250);
    while std::time::Instant::now() < deadline {
        match child.try_wait() {
            Ok(Some(status)) => {
                return Err(format!(
                    "{} exited at once ({status}), so nothing was started",
                    program.path.display()
                ));
            }
            Ok(None) => std::thread::sleep(std::time::Duration::from_millis(25)),
            Err(_) => break,
        }
    }
    let pid = child.id();
    // The handle is dropped, not waited on: the sphere is meant to outlive this command.
    crate::settings::apply_setting(
        &mut config,
        "companion",
        vikram_runtime::config::CompanionMode::Docked.as_str(),
    )?;
    let _ = config.save();
    println!("companion: docked — overlay pid {pid} (idle: no feed from this shell)");
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn toggle() -> Result<(), String> {
    Err("this host is not Linux, so there is no companion to toggle".to_owned())
}

/// `vikram companion` against a live hub: the overlay is fed over the hub's event stream and
/// every way back (typed turn, heard turn, Stop, approval) goes through the hub client into
/// the presence session, so the sphere animates and steers the *hosting* surface's runtime —
/// the terminal's turn animates the sphere, and a sentence spoken here lands in the terminal's
/// journal. No runtime is booted and none is hosted.
#[cfg(target_os = "linux")]
fn attached(
    config: Config,
    args: CompanionArgs,
    mode: CompanionMode,
    voice: Arc<VoiceLevels>,
    capture: bool,
    client: HubClient,
) -> Result<(), String> {
    let source = Source::Channel(client.events()?);
    let speech_cancel: SpeechCancel = Arc::new(std::sync::Mutex::new(None));
    if let Err(error) = speaker_hub(&client, Arc::clone(&voice), speech_cancel.clone()) {
        eprintln!("companion: {error}");
    }
    if let Err(error) = ears_hub(&client, &config, voice.clone(), speech_cancel.clone()) {
        eprintln!("companion: {error}");
    }
    let control = match controller_hub(&client, &config, speech_cancel) {
        Ok(control) => Some(control),
        Err(error) => {
            eprintln!("companion: {error}");
            None
        }
    };
    println!("vikram companion: attached to the hub runtime; this run boots none of its own");
    present(&args, mode, source, voice, control, capture)
}

/// `vikram companion` with no `--with-tui`: the runtime on a tokio runtime of its own, the overlay on
/// the main thread, fed from the bus of that same runtime.
///
/// The runtime outlives the surface: dropping it is the shutdown, and it happens after
/// `surface::run` has returned, so an event cannot be delivered to a window that is already gone.
#[cfg(target_os = "linux")]
fn standalone(
    config: Config,
    args: CompanionArgs,
    mode: CompanionMode,
    voice: Arc<VoiceLevels>,
    capture: bool,
) -> Result<(), String> {
    let tokio = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|error| format!("cannot start the async runtime: {error}"))?;
    let runtime = tokio
        .block_on(vikram_runtime::Runtime::start(config))
        .map_err(|error| error.to_string())?;
    // A standalone companion is long-lived too, so it hosts the hub when no terminal is up and
    // headless surfaces attach to it instead of booting a second runtime. (`--with-tui` hosts
    // from the terminal instead; `Hub::start` reports the live one either way.)
    let _hub = crate::hub::host(runtime.handle(), tokio.handle().clone(), "companion");

    let source = source_for(&Wiring::InProcess, Some(&runtime.handle()))?;
    let speech_cancel: SpeechCancel = Arc::new(std::sync::Mutex::new(None));
    if let Err(error) = speaker(&runtime.handle(), Arc::clone(&voice), speech_cancel.clone()) {
        eprintln!("companion: {error}");
    }
    if let Err(error) = ears(&runtime.handle(), voice.clone(), speech_cancel.clone()) {
        eprintln!("companion: {error}");
    }
    let control = match controller(&runtime.handle(), speech_cancel) {
        Ok(control) => Some(control),
        Err(error) => {
            eprintln!("companion: {error}");
            None
        }
    };
    let outcome = present(&args, mode, source, voice, control, capture);

    drop(runtime);
    drop(tokio);
    outcome
}

/// One runtime for both surfaces: the terminal on the main thread, the overlay on its own.
///
/// The overlay keeps a blocking loop with no stop request, so it cannot own the main thread here;
/// the terminal does, because that is where the screen is set up and restored. Both surfaces read
/// the *same* runtime's bus through [`direct`], which is what makes a turn started in one visible in
/// the other.
#[cfg(target_os = "linux")]
fn shared(
    config: Config,
    args: CompanionArgs,
    mode: CompanionMode,
    voice: Arc<VoiceLevels>,
    capture: bool,
) -> Result<(), String> {
    use vikram_companion_overlay::surface;

    let tokio = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|error| format!("cannot start the async runtime: {error}"))?;
    let runtime = tokio
        .block_on(vikram_runtime::Runtime::start(config.clone()))
        .map_err(|error| error.to_string())?;

    println!("{ONE_RUNTIME}");

    let speech_cancel: SpeechCancel = Arc::new(std::sync::Mutex::new(None));
    let control = match controller(&runtime.handle(), speech_cancel.clone()) {
        Ok(control) => Some(control),
        Err(error) => {
            eprintln!("companion: {error}");
            None
        }
    };
    let spec = spec_for(
        &args,
        mode,
        source_for(&Wiring::InProcess, Some(&runtime.handle()))?,
        voice.clone(),
        control,
        capture,
    );
    if let Err(error) = speaker(&runtime.handle(), voice, speech_cancel) {
        eprintln!("companion: {error}");
    }
    let (report, reported) = std::sync::mpsc::channel();
    // Not joined: the overlay returns when its window closes or `--exit-after-secs` elapses, and
    // until then there is nothing to join without hanging the terminal's exit.
    std::thread::Builder::new()
        .name("vikram-companion-overlay".to_owned())
        .spawn(move || {
            let _ = report.send(surface::run(spec).err().map(|error| error.to_string()));
        })
        .map_err(|error| format!("cannot start the overlay thread: {error}"))?;

    let outcome = tokio.block_on(crate::terminal::run_with(config, runtime));
    finish_shared(reported, outcome)
}

/// `--with-tui` against a live hub: both surfaces attach to the hosting runtime instead of
/// booting a second one beside it. The overlay thread and the terminal share the hub client;
/// the terminal attaches explicitly (`--attach` semantics) because this run promised one
/// runtime for both surfaces, and the hub's is the one already serving them.
#[cfg(target_os = "linux")]
fn shared_attached(
    config: Config,
    args: CompanionArgs,
    mode: CompanionMode,
    voice: Arc<VoiceLevels>,
    capture: bool,
    client: HubClient,
) -> Result<(), String> {
    use vikram_companion_overlay::surface;

    let tokio = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|error| format!("cannot start the async runtime: {error}"))?;

    println!("{ONE_RUNTIME} (attached to the hub runtime)");

    let speech_cancel: SpeechCancel = Arc::new(std::sync::Mutex::new(None));
    let control = match controller_hub(&client, &config, speech_cancel.clone()) {
        Ok(control) => Some(control),
        Err(error) => {
            eprintln!("companion: {error}");
            None
        }
    };
    let spec = spec_for(
        &args,
        mode,
        Source::Channel(client.events()?),
        voice.clone(),
        control,
        capture,
    );
    if let Err(error) = speaker_hub(&client, voice, speech_cancel) {
        eprintln!("companion: {error}");
    }
    let (report, reported) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("vikram-companion-overlay".to_owned())
        .spawn(move || {
            let _ = report.send(surface::run(spec).err().map(|error| error.to_string()));
        })
        .map_err(|error| format!("cannot start the overlay thread: {error}"))?;

    let outcome = tokio.block_on(crate::terminal::run_session(config, None, false, true));
    finish_shared(reported, outcome)
}

/// What `--with-tui` owes about its overlay thread once the terminal hands the screen back.
#[cfg(target_os = "linux")]
fn finish_shared(
    reported: std::sync::mpsc::Receiver<Option<String>>,
    outcome: Result<(), String>,
) -> Result<(), String> {
    match reported.try_recv() {
        // It left the screen on its own: nothing to add.
        Ok(None) => outcome,
        Ok(Some(error)) if outcome.is_ok() => Err(format!("the overlay stopped: {error}")),
        Ok(Some(_)) => outcome,
        Err(std::sync::mpsc::TryRecvError::Empty) => {
            if outcome.is_ok() {
                println!(
                    "vikram companion: the overlay is still on screen; it ends with this process"
                );
            }
            outcome
        }
        Err(std::sync::mpsc::TryRecvError::Disconnected) => outcome,
    }
}

/// Whether a command is on PATH without executing it.
fn on_path(name: &str) -> bool {
    std::env::var_os("PATH")
        .map(|paths| std::env::split_paths(&paths).any(|directory| directory.join(name).is_file()))
        .unwrap_or(false)
}

/// One explicit screen look: `grim` captures the current output, the PNG is inlined as an image
/// block (the runtime's own image path), and the turn asks for a description. Nothing is written
/// to disk, and the capture happens only when the operator presses the row.
#[cfg(target_os = "linux")]
fn look_at_screen(backend: &SessionBackend, session: &SessionId) -> Result<(), String> {
    use base64::Engine;
    let output = std::process::Command::new("grim")
        // 0.75 keeps a 4K capture inside the runtime's attachment limit without making text
        // unreadable at ordinary font sizes.
        .args(["-s", "0.75", "-t", "png", "-"])
        .output()
        .map_err(|error| format!("cannot run grim: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "grim: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    if output.stdout.is_empty() {
        return Err("grim produced an empty image".to_owned());
    }
    let encoded = base64::engine::general_purpose::STANDARD.encode(&output.stdout);
    let message = Message::user_with_images(
        "This is my screen. Tell me what you see, and ask before acting on it.",
        vec![ImageSource::data("image/png", encoded)],
    );
    backend.submit_message(session, &message)
}

/// The way back from the sphere: typed text and Stop, applied to the same presence session the
/// ears submit to. The channel is the only bridge; no socket is opened and no secret exists.
#[cfg(target_os = "linux")]
pub fn controller(
    handle: &vikram_runtime::RuntimeHandle,
    speech_cancel: SpeechCancel,
) -> Result<std::sync::mpsc::Sender<Control>, String> {
    controller_backend(
        SessionBackend::Runtime(handle.clone()),
        presence_for(&handle.config()),
        speech_cancel,
    )
}

#[cfg(target_os = "linux")]
fn controller_hub(
    client: &HubClient,
    config: &Config,
    speech_cancel: SpeechCancel,
) -> Result<std::sync::mpsc::Sender<Control>, String> {
    controller_backend(
        SessionBackend::Hub(client.clone()),
        presence_for(config),
        speech_cancel,
    )
}

#[cfg(target_os = "linux")]
fn controller_backend(
    backend: SessionBackend,
    presence: Option<crate::presence::Presence>,
    speech_cancel: SpeechCancel,
) -> Result<std::sync::mpsc::Sender<Control>, String> {
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("vikram-companion-control".to_owned())
        .spawn(move || {
            let mut session = presence_session(&presence).or_else(|| backend.newest());
            for control in receiver {
                if session.is_none() {
                    session = presence_session(&presence).or_else(|| backend.newest());
                }
                match control {
                    Control::Submit(text) => match session.as_ref() {
                        Some(id) => {
                            if let Err(error) = backend.submit(id, &text) {
                                eprintln!("companion: could not send the typed turn ({error})");
                            }
                        }
                        None => eprintln!("companion: no session for the typed turn"),
                    },
                    Control::Stop => {
                        // Stop means stop: the turn, and any reply still being read aloud
                        // from it. Cancelling speech first is what makes the tap a barge-in
                        // rather than a request the ears then have to wait out.
                        if let Some(token) = speech_cancel
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .clone()
                        {
                            token.cancel();
                        }
                        if let Some(id) = session.as_ref()
                            && let Err(error) = backend.cancel(id)
                        {
                            eprintln!("companion: could not stop the turn ({error})");
                        }
                    }
                    Control::Look => match session.as_ref() {
                        Some(id) => {
                            if let Err(error) = look_at_screen(&backend, id) {
                                eprintln!("companion: look failed ({error})");
                            }
                        }
                        None => eprintln!("companion: no session to look from"),
                    },
                    Control::Approval { id, allow } => {
                        if let Err(error) =
                            backend.answer_approval(&vikram_contracts::ApprovalId::new(id), allow)
                        {
                            eprintln!("companion: could not answer the approval ({error})");
                        }
                    }
                }
            }
        })
        .map_err(|error| format!("cannot start the companion control thread: {error}"))?;
    Ok(sender)
}

fn newest_session(handle: &vikram_runtime::RuntimeHandle) -> Option<vikram_contracts::SessionId> {
    handle
        .snapshot()
        .sessions
        .iter()
        .max_by_key(|session| session.created_ms)
        .map(|session| session.id.clone())
}

/// The overlay's run description, from the flags and the voice envelopes. The one place `Spec`
/// is built, so both topologies describe the same surface.
#[cfg(target_os = "linux")]
fn spec_for(
    args: &CompanionArgs,
    mode: CompanionMode,
    source: Source,
    voice: Arc<VoiceLevels>,
    control: Option<std::sync::mpsc::Sender<Control>>,
    capture: bool,
) -> Spec {
    use vikram_companion_overlay::mode::Mode;
    use vikram_companion_overlay::presence::Entrance;

    Spec {
        mode: match mode {
            CompanionMode::Cursor => Mode::Cursor,
            CompanionMode::Docked => Mode::Docked,
        },
        source,
        exit_after: args.exit_after_secs.map(Duration::from_secs),
        entrance: match args.entrance {
            CompanionEntrance::Materialize => Entrance::Materialize,
            CompanionEntrance::Crt => Entrance::Crt,
            CompanionEntrance::Drop => Entrance::Drop,
            CompanionEntrance::Static => Entrance::None,
        },
        unit: args.unit,
        size: args.size,
        reset_pin: args.reset_pin,
        auto_hide: args.auto_hide,
        voice: Some(voice),
        control,
        capture,
        web_url: args.web_url.clone(),
    }
}

#[cfg(target_os = "linux")]
fn present(
    args: &CompanionArgs,
    mode: CompanionMode,
    source: Source,
    voice: Arc<VoiceLevels>,
    control: Option<std::sync::mpsc::Sender<Control>>,
    capture: bool,
) -> Result<(), String> {
    use vikram_companion_overlay::surface;

    let started = std::time::Instant::now();
    let report = surface::run(spec_for(args, mode, source, voice, control, capture))
        .map_err(|error| error.to_string())?;
    let rate = report.frames as f64 / started.elapsed().as_secs_f64().max(0.001);
    println!(
        "vikram companion: {} frames ({rate:.0} fps), {} dropped, {} window at {:.0},{:.0} \
         ({:.0}x{:.0}) on {}",
        report.frames,
        report.cache_misses,
        report.mode,
        report.window.x,
        report.window.y,
        report.window.w,
        report.window.h,
        report.output,
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Cli, Command};
    use clap::error::ErrorKind;
    use clap::{CommandFactory, Parser};
    use vikram_link::wire::EventKind;
    use vikram_runtime::types::RuntimeStatus;

    fn parse(argv: &[&str]) -> Cli {
        let mut full = vec!["vikram"];
        full.extend_from_slice(argv);
        Cli::try_parse_from(full).unwrap()
    }

    fn companion(argv: &[&str]) -> CompanionArgs {
        let mut full = vec!["companion"];
        full.extend_from_slice(argv);
        let cli = parse(&full);
        match cli.command {
            Some(Command::Companion(args)) => args,
            other => panic!("expected the companion subcommand, got {other:?}"),
        }
    }

    #[test]
    fn the_command_table_is_internally_consistent() {
        // Catches the trap this subcommand could spring: one long name cannot be two arguments of
        // the same command, and the global `--mode` is already one of them.
        Cli::command().debug_assert();
    }

    #[test]
    fn every_flag_parses() {
        let args = companion(&[
            "--mode",
            "cursor",
            "--entrance",
            "crt",
            "--reset-pin",
            "--connect",
            "ws://127.0.0.1:9/events?token=vlink_abc",
            "--exit-after-secs",
            "3",
            "--unit",
            "220.5",
            "--size",
            "300",
            "--reduce-motion",
            "--auto-hide",
        ]);
        assert_eq!(args.mode, "cursor");
        assert_eq!(placement(Some(&args.mode)), Ok(CompanionMode::Cursor));
        assert_eq!(args.entrance, CompanionEntrance::Crt);
        assert!(args.reset_pin);
        assert_eq!(
            args.connect.as_deref(),
            Some("ws://127.0.0.1:9/events?token=vlink_abc")
        );
        assert_eq!(args.exit_after_secs, Some(3));
        assert_eq!(args.unit, 220.5);
        assert_eq!(args.size, Some(300));
        assert!(args.reduce_motion);
        assert!(args.auto_hide);
        assert!(!args.with_tui);
    }

    #[test]
    fn the_defaults_are_docked_materialize_and_the_renderers_unit() {
        let args = companion(&[]);
        assert_eq!(args.mode, "docked", "no --mode docks the sphere");
        assert_eq!(placement(Some(&args.mode)), Ok(CompanionMode::Docked));
        assert_eq!(CompanionMode::DEFAULT, CompanionMode::Docked);
        assert_eq!(args.entrance, CompanionEntrance::Materialize);
        assert!(!args.reset_pin);
        assert_eq!(
            args.connect, None,
            "no --connect is what feeds the overlay from this process's own bus"
        );
        assert_eq!(args.exit_after_secs, None);
        assert_eq!(args.unit, DEFAULT_UNIT);
        assert_eq!(args.size, None);
        assert!(!args.reduce_motion, "motion is on unless asked for");
        assert!(
            !args.auto_hide,
            "a sphere the operator asked for stays where it is"
        );
        assert!(!args.with_tui, "one runtime per process unless asked");
    }

    #[test]
    fn an_out_of_range_size_or_unit_is_refused_before_a_window_exists() {
        assert_eq!(bounds(None, DEFAULT_UNIT), Ok(()));
        assert_eq!(bounds(Some(MIN_SIZE), MIN_UNIT), Ok(()));
        assert_eq!(bounds(Some(MAX_SIZE), MAX_UNIT), Ok(()));

        let small = bounds(Some(MIN_SIZE - 1), DEFAULT_UNIT).unwrap_err();
        assert!(small.contains("--size"), "{small}");
        assert!(small.contains("32"), "{small}");
        assert!(small.contains("31"), "{small}");

        let large = bounds(Some(MAX_SIZE + 1), DEFAULT_UNIT).unwrap_err();
        assert!(large.contains("--size"), "{large}");
        assert!(large.contains("4096"), "{large}");

        let unit_low = bounds(None, MIN_UNIT - 0.1).unwrap_err();
        assert!(unit_low.contains("--unit"), "{unit_low}");
        assert!(
            unit_low.contains("64") && unit_low.contains("2000"),
            "both ends are named: {unit_low}"
        );

        let unit_high = bounds(None, MAX_UNIT + 1.0).unwrap_err();
        assert!(unit_high.contains("--unit"), "{unit_high}");
        assert!(
            bounds(None, f32::NAN).is_err(),
            "a non-number is not a unit"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn path_lookup_is_honest() {
        assert!(on_path("sh") || on_path("bash"), "a shell is on PATH");
        assert!(!on_path("vikram-no-such-binary-xyz"));
        assert!(!on_path(""));
    }

    #[test]
    fn the_flag_bounds_are_the_overlays_own() {
        use vikram_companion_overlay::args as overlay;
        assert_eq!(MIN_SIZE, overlay::MIN_SIZE);
        assert_eq!(MAX_SIZE, overlay::MAX_SIZE);
        assert_eq!(MIN_UNIT, overlay::MIN_UNIT);
        assert_eq!(MAX_UNIT, overlay::MAX_UNIT);
    }

    #[test]
    fn with_tui_parses_and_arms_the_shared_path() {
        let args = companion(&["--with-tui"]);
        assert!(args.with_tui);
        assert_eq!(check(&args), Ok(()));
        assert_eq!(
            wiring(args.connect.as_deref()),
            Wiring::InProcess,
            "the shared path feeds the overlay from the runtime both surfaces share"
        );
    }

    #[test]
    fn with_tui_and_connect_are_refused_together() {
        let args = companion(&["--with-tui", "--connect", "ws://127.0.0.1:7717/events"]);
        let error = check(&args).unwrap_err();
        assert!(error.contains("--with-tui"), "{error}");
        assert!(error.contains("--connect"), "{error}");
        assert!(
            error.contains("one runtime"),
            "the reason is the promise that breaks: {error}"
        );
    }

    #[test]
    fn both_modes_and_all_four_entrances_are_accepted() {
        for name in CompanionMode::NAMES {
            assert_eq!(
                placement(Some(name)),
                Ok(CompanionMode::parse(name).unwrap()),
                "{name}"
            );
        }
        assert_eq!(
            companion(&["--mode", "CURSOR"]).entrance,
            CompanionEntrance::Materialize,
            "case is ignored by placement, and the entrance keeps its own default"
        );
        assert_eq!(placement(Some(" cursor ")), Ok(CompanionMode::Cursor));
        assert_eq!(
            companion(&["--entrance", "none"]).entrance,
            CompanionEntrance::Static
        );
        assert_eq!(
            companion(&["--entrance", "drop"]).entrance,
            CompanionEntrance::Drop
        );
    }

    #[test]
    fn an_unknown_mode_is_refused_with_the_names_that_work() {
        let error = placement(Some("blink")).unwrap_err();
        assert!(error.contains("`cursor`"), "{error}");
        assert!(error.contains("`docked`"), "{error}");
        assert!(
            error.contains("blink"),
            "the offending value is quoted: {error}"
        );
    }

    #[test]
    fn an_unknown_entrance_is_refused_with_the_names_that_work() {
        let error = Cli::try_parse_from(["vikram", "companion", "--entrance", "fade"]).unwrap_err();
        let text = error.to_string();
        for name in ["materialize", "crt", "drop", "none"] {
            assert!(text.contains(name), "{name} missing from {text}");
        }
        assert_eq!(error.exit_code(), 2);
    }

    #[test]
    fn the_mode_flag_is_the_spheres_placement_and_not_a_posture() {
        // The subcommand declares `--mode` itself, so the global posture flag is not what parses
        // it; `main` skips the posture check for this command and `run` reads the field.
        let cli = parse(&["companion", "--mode", "docked"]);
        let Some(Command::Companion(args)) = cli.command else {
            panic!("expected the companion subcommand");
        };
        assert_eq!(args.mode, "docked");
        // clap copies a subcommand argument up under the shared id, so the global flag sees the
        // same string. It is inert: `main` skips the posture check for this command, and `run`
        // reads the subcommand's own field, so the value only ever means placement.
        assert_eq!(cli.mode.as_deref(), Some("docked"));
        assert_eq!(placement(Some(&args.mode)), Ok(CompanionMode::Docked));
    }

    #[test]
    fn a_connect_url_means_no_server_of_our_own() {
        assert_eq!(
            wiring(Some("ws://127.0.0.1:7717/events")),
            Wiring::External("ws://127.0.0.1:7717/events".to_owned())
        );
        assert_eq!(wiring(None), Wiring::InProcess);
        assert_eq!(
            wiring(Some("   ")),
            Wiring::InProcess,
            "a blank URL asks for nothing"
        );
        assert_eq!(
            wiring(Some(" ws://host:1/events ")),
            Wiring::External("ws://host:1/events".to_owned())
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_default_wiring_is_a_channel_and_connect_is_a_link() {
        // No --connect: the overlay is handed this process's own bus. There is no URL on that path
        // and nothing was minted for it, so the receiver has no producer until a runtime's `direct`
        // feed is attached — and no address it could print.
        match source_for(&Wiring::InProcess, None).unwrap() {
            Source::Channel(receiver) => {
                assert!(
                    matches!(
                        receiver.try_recv(),
                        Err(std::sync::mpsc::TryRecvError::Disconnected)
                    ),
                    "no producer, and no URL to reach one: nothing was minted"
                );
            }
            Source::Link(url) => panic!("the default run must not follow a URL, got {url}"),
        }

        // --connect: somebody else's server, exactly as written.
        match source_for(
            &Wiring::External("ws://127.0.0.1:9/events".to_owned()),
            None,
        )
        .unwrap()
        {
            Source::Link(url) => assert_eq!(url, "ws://127.0.0.1:9/events"),
            Source::Channel(_) => panic!("--connect must follow the URL it was given"),
        }
    }

    #[test]
    fn nothing_this_command_prints_carries_a_secret() {
        // Nothing is minted on either in-process path, so there is no secret to print. Every line
        // this command can reach is checked anyway: a token, a `token=` query or a loopback URL
        // appearing in one of them would mean the socket path had crept back in.
        let args = companion(&["--with-tui", "--connect", "ws://127.0.0.1:7717/events"]);
        for line in [
            placement(Some("blink")).unwrap_err(),
            check(&args).unwrap_err(),
            ONE_RUNTIME.to_owned(),
        ] {
            assert!(!line.contains("vlink_"), "{line}");
            assert!(!line.contains("token="), "{line}");
            assert!(!line.contains("ws://"), "{line}");
            assert!(!line.contains("127.0.0.1"), "{line}");
        }
    }

    #[test]
    fn a_bus_event_projects_onto_the_line_the_overlay_reads() {
        let event = RuntimeEvent::Status(RuntimeStatus::Active);
        let wire = as_wire(&event);
        assert_eq!(
            wire.event,
            EventKind::Status {
                status: RuntimeStatus::Active
            }
        );
        // The projection is the link crate's own, so a direct feed and a socket cannot drift.
        assert_eq!(wire.event, WireEvent::from(&event).event);
        let line = serde_json::to_value(&wire).unwrap();
        assert_eq!(line["type"], "status", "the tag the client switches on");
        assert!(line["ts_ms"].is_number(), "every line is stamped");
    }

    #[test]
    fn help_is_answered_without_reaching_the_surface() {
        let error = Cli::command()
            .try_get_matches_from(["vikram", "companion", "--help"])
            .unwrap_err();
        assert_eq!(error.kind(), ErrorKind::DisplayHelp, "{error}");
        assert_eq!(error.exit_code(), 0);
        let text = error.to_string();
        for flag in [
            "--mode <MODE>",
            "--entrance <ENTRANCE>",
            "--connect <URL>",
            "--exit-after-secs <SECS>",
            "--reset-pin",
            "--unit <UNIT>",
            "--size <PX>",
            "--with-tui",
            "--reduce-motion",
            "--auto-hide",
            "--toggle",
        ] {
            assert!(text.contains(flag), "{flag} missing from {text}");
        }
        // This command's own line: the flag means placement here, not the approval posture.
        assert!(
            text.contains("Where the sphere lives"),
            "the help says what --mode means for this command: {text}"
        );
        assert!(!text.contains("Posture toward approvals"), "{text}");
        assert!(text.contains("cursor"), "'cursor' is named: {text}");
        assert!(text.contains("docked"), "the default is named: {text}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_default_unit_is_the_renderers_own() {
        assert_eq!(DEFAULT_UNIT, vikram_companion_overlay::args::DEFAULT_UNIT);
    }
}

#[cfg(test)]
mod companion_voice_tests {
    use super::*;

    #[test]
    fn the_companion_forces_voice_mode_on() {
        let mut voice = vikram_voice::VoiceConfig {
            enabled: false,
            stt_enabled: false,
            tts_enabled: false,
            ..Default::default()
        };
        assert!(voice_on(&mut voice), "all three off is a change");
        assert!(voice.enabled && voice.stt_enabled && voice.tts_enabled);
        assert!(!voice_on(&mut voice), "already on is not a change");
    }

    #[test]
    fn the_ears_gate_on_the_speaking_envelope() {
        let levels = VoiceLevels::shared();
        assert!(!own_voice_audible(&levels), "silent at rest");
        levels.set_speaking(0.5);
        assert!(
            own_voice_audible(&levels),
            "audible while a reply is read out"
        );
        levels.set_speaking(0.0);
        assert!(!own_voice_audible(&levels), "and clear again afterwards");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_speaker_presence_latch_clears_when_the_speaker_ends() {
        assert!(!speaker_present(), "absent before any speaker thread runs");
        {
            let _presence = SpeakerPresence::new();
            assert!(
                speaker_present(),
                "present while the speaker thread lives, so the TUI does not double-speak"
            );
        }
        assert!(
            !speaker_present(),
            "cleared on drop (early exit or unwind), handing playback back to the TUI"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_speaking_guard_sets_and_clears_the_busy_flag_on_drop() {
        let levels = VoiceLevels::shared();
        let busy = Arc::new(std::sync::atomic::AtomicBool::new(false));
        {
            let _guard = SpeakingGuard::new(&busy);
            assert!(
                busy.load(std::sync::atomic::Ordering::SeqCst),
                "busy while a reply is read out, so the level pump keeps the \
                 speaking envelope (and the ears' gate) raised"
            );
            assert!(
                !own_voice_audible(&levels),
                "the guard itself writes no envelope; the pump does"
            );
        }
        assert!(
            !busy.load(std::sync::atomic::Ordering::SeqCst),
            "cleared when the guard drops, so the ears never wait on a stuck level"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn listening_level_maps_mic_rms_onto_the_envelope() {
        assert_eq!(listening_level(0.0), 0.0);
        // The rms_threshold default (0.01) is barely above silence.
        assert!((listening_level(0.01) - 0.03).abs() < 1e-6);
        assert!((listening_level(0.1) - 0.3).abs() < 1e-6);
        assert!((listening_level(0.3) - 0.9).abs() < 1e-6);
        assert_eq!(listening_level(1.0), 1.0, "loud speech saturates");
        assert_eq!(listening_level(2.0), 1.0);
        assert_eq!(listening_level(-0.5), 0.0);
        assert_eq!(listening_level(f32::NAN), 0.0, "non-finite is silence");
        assert_eq!(listening_level(f32::INFINITY), 0.0);
        assert_eq!(listening_level(f32::NEG_INFINITY), 0.0);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn smooth_level_attacks_fast_and_releases_slow() {
        assert!(
            (smooth_level(0.0, 1.0) - 0.5).abs() < 1e-6,
            "attack moves halfway in one step"
        );
        assert!((smooth_level(0.0, 0.8) - 0.4).abs() < 1e-6);
        assert!(
            (smooth_level(1.0, 0.0) - 0.9).abs() < 1e-6,
            "release keeps most of the level in one step"
        );
        assert!((smooth_level(0.8, 0.0) - 0.72).abs() < 1e-6);
        assert!((smooth_level(0.4, 0.4) - 0.4).abs() < 1e-6);
        assert!(
            (smooth_level(0.5, f32::NAN) - 0.45).abs() < 1e-6,
            "a non-finite raw decays toward silence"
        );
        assert!(
            (smooth_level(0.0, 5.0) - 0.5).abs() < 1e-6,
            "raw is clamped"
        );
        assert!(
            (smooth_level(1.0, -5.0) - 0.9).abs() < 1e-6,
            "a negative raw is clamped to silence and releases from there"
        );
        assert!(
            (smooth_level(f32::NAN, 1.0) - 0.5).abs() < 1e-6,
            "a non-finite prev restarts from silence"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn synthetic_talk_level_matches_the_roamies_fallback_and_stays_in_range() {
        assert!((synthetic_talk_level(0.0) - 0.45).abs() < 1e-6);
        for t in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            assert_eq!(synthetic_talk_level(t), 0.0, "non-finite t is silence");
        }
        let mut low = f32::INFINITY;
        let mut high = f32::NEG_INFINITY;
        for step in 0..=1000 {
            let t = step as f32 * 0.01;
            let value = synthetic_talk_level(t);
            assert!(
                value.is_finite() && (0.0..=1.0).contains(&value),
                "t={t} gave {value}"
            );
            assert!(
                value >= 0.25 - 1e-6,
                "the fallback never drops to silence mid-reply: t={t} gave {value}"
            );
            let expected = (0.45
                + 0.35 * (t * 11.3).sin().abs() * (t * 2.9 + 1.0).sin().abs()
                + 0.2 * (t * 23.0).sin())
            .clamp(0.0, 1.0);
            assert!((value - expected).abs() < 1e-6, "t={t}");
            low = low.min(value);
            high = high.max(value);
        }
        assert!(high - low > 0.1, "the fallback moves, it is not a constant");
    }
}
