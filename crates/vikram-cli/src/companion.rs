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

/// The body drawn inside the frame: the globe, or the HUD reticle the reference uses at
/// cursor size. Placement (`--mode`) is a separate axis and keeps its own meaning.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, ValueEnum)]
pub enum CompanionForm {
    /// The golden-spiral globe.
    #[default]
    Sphere,
    /// The small HUD reticle instead of the globe.
    Cursor,
}

/// Palette look for the companion body and its panels.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, ValueEnum)]
pub enum CompanionLook {
    /// Original teal/cyan palette (default).
    #[default]
    Vikram,
    /// Warm orange embers.
    Ember,
    /// Deep ocean blue.
    Tide,
    /// Violet and magenta.
    Orchid,
    /// Cool ice blue.
    Glacier,
    /// Golden amber.
    Solar,
    /// Crimson and soft pink.
    Rose,
    /// Saturated royal blue.
    Cobalt,
}

impl CompanionLook {
    fn overlay(self) -> vikram_companion_overlay::Look {
        match self {
            CompanionLook::Vikram => vikram_companion_overlay::Look::Vikram,
            CompanionLook::Ember => vikram_companion_overlay::Look::Ember,
            CompanionLook::Tide => vikram_companion_overlay::Look::Tide,
            CompanionLook::Orchid => vikram_companion_overlay::Look::Orchid,
            CompanionLook::Glacier => vikram_companion_overlay::Look::Glacier,
            CompanionLook::Solar => vikram_companion_overlay::Look::Solar,
            CompanionLook::Rose => vikram_companion_overlay::Look::Rose,
            CompanionLook::Cobalt => vikram_companion_overlay::Look::Cobalt,
        }
    }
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
    /// The body drawn in the frame: `sphere` (the globe) or `cursor` (the HUD reticle).
    /// The standalone overlay binary takes the same flag.
    #[arg(long, value_enum, default_value = "sphere")]
    pub form: CompanionForm,
    /// Palette look for the body and panels: vikram, ember, tide, orchid, glacier, solar, rose,
    /// or cobalt. The standalone overlay binary takes the same flag.
    #[arg(long, value_enum, default_value = "vikram")]
    pub look: CompanionLook,
    /// Draw the body at half size (the reference's Small). Not the window `--size`.
    #[arg(long)]
    pub small: bool,
    /// The monitor to draw on, by name (e.g. `HDMI-A-1`) or 0-based index. Unset lets the
    /// compositor pick, as it always did. Applies at startup only.
    #[arg(long, value_name = "NAME_OR_INDEX")]
    pub output: Option<String>,
    /// Put a system tray icon up (Show/Hide/Quit), for a long-lived companion you want to
    /// put away without ending it. Best effort: no StatusNotifier host, no tray, same run.
    /// Not in `--with-tui` (the terminal owns that process).
    #[arg(long)]
    pub tray: bool,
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
    /// Toggle push-to-talk in the running companion and exit.
    ///
    /// For a keyboard shortcut: one press arms the ears for exactly one sentence —
    /// current speech is stopped and the next heard sentence is submitted without a
    /// wake word — and a second press turns push-to-talk back off.
    #[arg(long)]
    pub talk: bool,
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

/// Optional greetings that may precede the wake phrase.
const WAKE_GREETINGS: [&str; 4] = ["hey", "hi", "ok", "okay"];

/// The words of `text` — runs of alphanumeric characters — lowercased, with their byte
/// ranges. Punctuation and spacing are separators only, which is what makes the wake
/// match whole-word: `vikramji` is one word and never matches `vikram`.
fn words_of(text: &str) -> Vec<(String, usize, usize)> {
    let mut words = Vec::new();
    let mut start: Option<usize> = None;
    for (index, ch) in text.char_indices() {
        if ch.is_alphanumeric() {
            start.get_or_insert(index);
        } else if let Some(start) = start.take() {
            words.push((text[start..index].to_lowercase(), start, index));
        }
    }
    if let Some(start) = start {
        words.push((text[start..].to_lowercase(), start, text.len()));
    }
    words
}

/// If `text` starts with the wake phrase — an optional hey/hi/ok/okay, then `wake_word`
/// (itself possibly several words) — the remainder after it, trimmed of the separating
/// punctuation and spaces. A bare wake phrase gives `Some("")`. Matching is
/// case-insensitive and whole-word at both ends, leading punctuation/space aside, so
/// `"hey viking"` and `"vikramji …"` do not match `vikram`, and a wake phrase anywhere
/// but the start does not match at all. An empty `wake_word` never matches.
fn wake_match(text: &str, wake_word: &str) -> Option<String> {
    let wake: Vec<String> = words_of(wake_word)
        .into_iter()
        .map(|(word, _, _)| word)
        .collect();
    if wake.is_empty() {
        return None;
    }
    let words = words_of(text);
    if words.is_empty() {
        return None;
    }
    let end_at = |start: usize| -> Option<usize> {
        let window = words.get(start..start + wake.len())?;
        if window
            .iter()
            .map(|(word, _, _)| word.as_str())
            .eq(wake.iter().map(String::as_str))
        {
            window.last().map(|(_, _, end)| *end)
        } else {
            None
        }
    };
    // Direct first, so a configured phrase that itself starts with a greeting word
    // still matches; the greeting form is the fallback.
    let end = end_at(0).or_else(|| {
        if WAKE_GREETINGS.contains(&words[0].0.as_str()) {
            end_at(1)
        } else {
            None
        }
    })?;
    Some(
        text[end..]
            .trim_start_matches(|ch: char| !ch.is_alphanumeric())
            .trim()
            .to_owned(),
    )
}

/// What the ears do with one heard utterance under wake-word gating.
#[derive(Clone, Debug, PartialEq, Eq)]
enum WakeDecision {
    /// Submit this text as the next turn.
    Submit(String),
    /// A bare wake phrase: submit nothing, arm the one-shot flag for the next take.
    ArmAwake,
    /// Not addressed to the companion: submit nothing, keep listening quietly.
    Drop,
}

/// The wake gate for one non-overlapping utterance.
///
/// Batch adaptation of the streaming pattern this follows: there a wake phrase opened a
/// hands-free take and the speech after it in the same take was addressed to it. Our
/// takes are whole utterances, so a bare wake arms a one-shot flag instead — the next
/// non-overlapping utterance is submitted as-is, and the flag clears when it is
/// submitted. An overlapped take never reaches this gate (the caller drops it first),
/// so it neither submits nor consumes the flag. With the gate off this is the identity:
/// the heard text, unchanged.
///
/// `woke_midtake` is the mid-take latch: a partial caption during *this* take matched
/// `wake_word` at its start (see the ears' partial tap). When the final text carries
/// no wake prefix — the final ASR dropped the greeting the partial saw — the latch
/// still submits the final text as-is, because the wake phrase was addressed to the
/// companion in the trailing transcript the partial saw; the final ASR remains
/// authoritative for the content. A final match always takes precedence over the
/// latch: a wake-prefixed final submits its remainder, and a bare final wake phrase
/// arms the next take rather than submitting an empty turn. A mid-take submit spends
/// the one-shot flag exactly like an armed submit. With the gate off the latch is
/// ignored entirely.
fn wake_gate(
    text: &str,
    wake_enabled: bool,
    wake_word: &str,
    awake: &mut bool,
    woke_midtake: bool,
) -> WakeDecision {
    if !wake_enabled {
        *awake = false;
        return WakeDecision::Submit(text.to_owned());
    }
    match wake_match(text, wake_word) {
        Some(remainder) if remainder.is_empty() => {
            *awake = true;
            WakeDecision::ArmAwake
        }
        Some(remainder) => {
            *awake = false;
            WakeDecision::Submit(remainder)
        }
        None if woke_midtake || *awake => {
            *awake = false;
            WakeDecision::Submit(text.to_owned())
        }
        None => WakeDecision::Drop,
    }
}

/// Whether a take is submitted bypassing the wake gate under push-to-talk: the arm was
/// set between takes (`armed`) or latched mid-take by a press during capture
/// (`latched`). Either one alone is enough; neither means the wake gate decides.
fn ptt_take(armed: bool, latched: bool) -> bool {
    armed || latched
}

/// How long the ears keep re-listening hands-free after a spoken question reply
/// (the live follow-up window, adapted from Roamies' live conversation in our
/// own code): 60s of idle from the end of that reply, not from any submit.
const LIVE_WINDOW: Duration = Duration::from_secs(60);

/// The live-window record shared by one topology's speaker and ears: when the
/// last committed reply finished speaking, and whether it ended with a
/// question. `None` until a reply has been spoken.
#[cfg(target_os = "linux")]
type LiveWindow = Arc<std::sync::Mutex<Option<(std::time::Instant, bool)>>>;

/// Whether the live follow-up window is open at `now`: a question-ending reply
/// was recorded and it ended less than [`LIVE_WINDOW`] ago
/// (`now - end < window`, so exactly at the boundary it is closed). Only
/// question-ending replies open the window — Roamies also offers an
/// every-reply mode as a setting; here it is question-only, on purpose. A
/// future `end` (clock skew) saturates to zero elapsed and reads as
/// just-ended. The window is purely time-based: submitting a follow-up does
/// not consume it, and a further spoken question reply re-arms it by
/// recording a fresh end.
fn live_window_open(recorded: Option<(std::time::Instant, bool)>, now: std::time::Instant) -> bool {
    matches!(recorded, Some((end, true)) if now.saturating_duration_since(end) < LIVE_WINDOW)
}

/// Whether spoken `text` ended with a question: its last non-space character
/// (trailing whitespace aside) is `?`.
fn ends_with_question(text: &str) -> bool {
    text.trim_end().ends_with('?')
}

/// Whether an utterance submits as-is through the live window instead of the
/// wake gate: the gate is on (with it off everything submits anyway), the
/// window is open, and the utterance is a real follow-up rather than a bare
/// wake phrase — a bare wake still arms via [`wake_gate`], it is not a submit
/// and the window does not take precedence over that. The window is not
/// consumed here; see [`live_window_open`].
fn live_window_bypasses_gate(
    text: &str,
    wake_enabled: bool,
    wake_word: &str,
    recorded: Option<(std::time::Instant, bool)>,
    now: std::time::Instant,
) -> bool {
    wake_enabled
        && live_window_open(recorded, now)
        && wake_match(text, wake_word).is_none_or(|remainder| !remainder.is_empty())
}

/// One push-to-talk socket request, answered without touching a socket: the new armed
/// state and the reply line. `toggle` flips the state (`armed`/`disarmed`); anything
/// else is `?` and leaves the state alone.
fn talk_reply(line: &str, currently_armed: bool) -> (String, bool) {
    if line.trim() == "toggle" {
        let armed = !currently_armed;
        (
            if armed { "armed\n" } else { "disarmed\n" }.to_owned(),
            armed,
        )
    } else {
        ("?\n".to_owned(), currently_armed)
    }
}

/// What a tray menu item asks of the sphere. [`CompanionTray`] maps these onto the overlay's
/// `OverlayCmd` channel (Show/Hide/Quit) — the seam the tray needed, now in `Spec`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrayAction {
    /// Put the sphere back on screen.
    Show,
    /// Take the sphere off screen without ending the run.
    Hide,
    /// End the companion run.
    Quit,
}

#[allow(dead_code)]
impl TrayAction {
    /// Every action, in menu order.
    pub const ALL: [TrayAction; 3] = [TrayAction::Show, TrayAction::Hide, TrayAction::Quit];

    /// The stable id a menu item carries in its action mapping.
    pub fn id(self) -> &'static str {
        match self {
            TrayAction::Show => "show",
            TrayAction::Hide => "hide",
            TrayAction::Quit => "quit",
        }
    }

    /// The action a menu item id names, ignoring surrounding whitespace. Anything else —
    /// an empty id, different case, a label instead of an id — is `None`: a tray callback
    /// holding an id it cannot name asks the sphere for nothing.
    pub fn from_id(id: &str) -> Option<TrayAction> {
        match id.trim() {
            "show" => Some(TrayAction::Show),
            "hide" => Some(TrayAction::Hide),
            "quit" => Some(TrayAction::Quit),
            _ => None,
        }
    }
}

/// One row of the tray menu: the action it sends, what it says, and whether it can be
/// picked now. Show while the sphere is already shown (and its mirror) would ask for a
/// state the sphere is in, so only the meaningful visibility row is enabled; Quit always is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TrayMenuItem {
    pub action: TrayAction,
    pub label: &'static str,
    pub enabled: bool,
}

/// The tray menu for a sphere that is (`shown`) or is not on screen.
pub fn tray_menu(shown: bool) -> [TrayMenuItem; 3] {
    [
        TrayMenuItem {
            action: TrayAction::Show,
            label: "Show sphere",
            enabled: !shown,
        },
        TrayMenuItem {
            action: TrayAction::Hide,
            label: "Hide sphere",
            enabled: shown,
        },
        TrayMenuItem {
            action: TrayAction::Quit,
            label: "Quit",
            enabled: true,
        },
    ]
}

/// A plain filled-circle tray icon as ARGB32 in network byte order (`A,R,G,B` per pixel,
/// the shape a StatusNotifier pixmap takes): a gold disc on transparency, because no icon
/// asset ships with the companion and a missing icon must not be faked with a borrowed
/// file. `size` is the side in pixels; `0` (or a side whose pixel count does not fit) is
/// an empty icon.
pub fn tray_icon_argb(size: u32) -> (u32, u32, Vec<u8>) {
    let side = size as usize;
    let Some(bytes) = side
        .checked_mul(side)
        .and_then(|pixels| pixels.checked_mul(4))
    else {
        return (0, 0, Vec::new());
    };
    if size == 0 {
        return (0, 0, Vec::new());
    }
    let center = (f64::from(size) - 1.0) / 2.0;
    let radius = f64::from(size) / 2.0;
    let mut data = vec![0u8; bytes];
    for y in 0..size {
        for x in 0..size {
            let dx = f64::from(x) - center;
            let dy = f64::from(y) - center;
            if dx * dx + dy * dy <= radius * radius {
                let at = (y as usize * side + x as usize) * 4;
                data[at] = 0xFF;
                data[at + 1] = 0xD9;
                data[at + 2] = 0xA4;
                data[at + 3] = 0x41;
            }
        }
    }
    (size, size, data)
}

/// The StatusNotifier tray item: a gold disc and three menu rows (Show/Hide/Quit) whose
/// activations ride the commands channel into the overlay event loop as `OverlayCmd`s.
/// Callbacks only flip the shown flag and send — the sphere itself does the hiding,
/// entering and exiting on its own thread, so a slow compositor never freezes the menu.
#[cfg(target_os = "linux")]
struct CompanionTray {
    commands: std::sync::mpsc::Sender<vikram_companion_overlay::surface::OverlayCmd>,
    shown: Arc<std::sync::atomic::AtomicBool>,
}

#[cfg(target_os = "linux")]
impl CompanionTray {
    fn send(&self, action: TrayAction) {
        use vikram_companion_overlay::surface::OverlayCmd;
        let cmd = match action {
            TrayAction::Show => {
                self.shown.store(true, std::sync::atomic::Ordering::Relaxed);
                OverlayCmd::Show
            }
            TrayAction::Hide => {
                self.shown
                    .store(false, std::sync::atomic::Ordering::Relaxed);
                OverlayCmd::Hide
            }
            TrayAction::Quit => OverlayCmd::Quit,
        };
        let _ = self.commands.send(cmd);
    }
}

#[cfg(target_os = "linux")]
impl ksni::Tray for CompanionTray {
    fn id(&self) -> String {
        "vikram-companion".to_owned()
    }

    fn title(&self) -> String {
        "Vikram".to_owned()
    }

    fn icon_pixmap(&self) -> Vec<ksni::Icon> {
        let (width, height, data) = tray_icon_argb(32);
        if data.is_empty() {
            Vec::new()
        } else {
            vec![ksni::Icon {
                width: width as i32,
                height: height as i32,
                data,
            }]
        }
    }

    fn menu(&self) -> Vec<ksni::MenuItem<Self>> {
        tray_menu(self.shown.load(std::sync::atomic::Ordering::Relaxed))
            .iter()
            .map(|item| {
                let commands = self.commands.clone();
                let shown = Arc::clone(&self.shown);
                let sender_tray = CompanionTray {
                    commands: commands.clone(),
                    shown: Arc::clone(&shown),
                };
                let action = item.action;
                ksni::MenuItem::Standard(ksni::menu::StandardItem {
                    label: item.label.to_owned(),
                    enabled: item.enabled,
                    activate: Box::new(move |_tray: &mut Self| {
                        sender_tray.send(action);
                    }),
                    ..Default::default()
                })
            })
            .collect()
    }
}

/// Register the tray, or say once why not and run trayless: a companion with no
/// StatusNotifierHost is still a companion — the sphere never depended on the tray to exist.
#[cfg(target_os = "linux")]
fn spawn_tray(
    commands: std::sync::mpsc::Sender<vikram_companion_overlay::surface::OverlayCmd>,
) -> Option<ksni::blocking::Handle<CompanionTray>> {
    use ksni::blocking::TrayMethods;
    let tray = CompanionTray {
        commands,
        shown: Arc::new(std::sync::atomic::AtomicBool::new(true)),
    };
    match tray.spawn() {
        Ok(handle) => Some(handle),
        Err(error) => {
            eprintln!("companion: tray unavailable ({error:?}); continuing without it");
            None
        }
    }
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

/// How long a turn may run with nothing committed before the speaker fills the silence
/// with one short beat, the reference's pre-synthesised filler while tools run.
#[cfg(target_os = "linux")]
const FILLER_DELAY_MS: u64 = 700;

/// The filler beat's state machine, on millisecond stamps (the speaker thread's own
/// clock): a user turn arms it, a committed reply spends it silently, and it fires at
/// most once per turn.
#[cfg(target_os = "linux")]
#[derive(Default)]
struct Filler {
    pending_since: Option<u64>,
    spoken: bool,
}

#[cfg(target_os = "linux")]
impl Filler {
    fn on_user(&mut self, now_ms: u64) {
        self.pending_since = Some(now_ms);
        self.spoken = false;
    }

    fn on_reply(&mut self) {
        self.pending_since = None;
        self.spoken = false;
    }

    fn due(&self, now_ms: u64) -> bool {
        matches!(self.pending_since, Some(since) if !self.spoken && now_ms.saturating_sub(since) >= FILLER_DELAY_MS)
    }

    fn on_filler_spoken(&mut self) {
        self.spoken = true;
    }
}

/// At most one act tone per this interval, across every kind: a burst of failing tools
/// or a repeated approval prompt gets one buzz or ping, not a stack of them.
#[cfg(target_os = "linux")]
const TONE_MIN_INTERVAL_MS: u64 = 1_500;

/// The companion's short act sounds (its own syntheses, written for this speaker): a turn
/// completed, a turn or tool failed, an approval waiting. Each is a couple of sine notes.
#[cfg(target_os = "linux")]
const SUCCESS_CHIME: &[(f32, u32)] = &[(660.0, 90), (880.0, 120)];
#[cfg(target_os = "linux")]
const ERROR_BUZZ: &[(f32, u32)] = &[(220.0, 110), (160.0, 140)];
#[cfg(target_os = "linux")]
const APPROVAL_PING: &[(f32, u32)] = &[(990.0, 120)];

/// Whether a tone may play at `now_ms` given the last one played at `last_ms` (on the
/// speaker thread's own clock): the first tone is always due, later ones only once
/// [`TONE_MIN_INTERVAL_MS`] has passed. A backwards stamp saturates to zero elapsed and
/// is never due.
#[cfg(target_os = "linux")]
fn tone_due(last_ms: Option<u64>, now_ms: u64) -> bool {
    match last_ms {
        None => true,
        Some(last) => now_ms.saturating_sub(last) >= TONE_MIN_INTERVAL_MS,
    }
}

/// The act tone an event earns, if any: a completed turn chimes, an error or a failed
/// tool buzzes, an approval request pings. Everything else — a passing tool, a failed
/// turn (its `Error` event buzzes) — is silent.
#[cfg(target_os = "linux")]
fn tone_for_event(event: &EventKind) -> Option<&'static [(f32, u32)]> {
    use vikram_runtime::types::TurnOutcome;
    match event {
        EventKind::TurnFinished {
            outcome: TurnOutcome::Completed,
            ..
        } => Some(SUCCESS_CHIME),
        EventKind::Error { .. } | EventKind::ToolFinished { ok: false, .. } => Some(ERROR_BUZZ),
        EventKind::ApprovalRequested(_) => Some(APPROVAL_PING),
        _ => None,
    }
}

/// One act tone as a WAV: 22050 Hz mono 16-bit PCM, one sine per `(Hz, ms)` note segment
/// concatenated, each segment ramped in and out over 5 ms so note edges never click. A
/// non-finite or non-positive frequency is silence for that segment. Amplitude stays well
/// inside full scale. No notes is a valid header-only WAV.
#[cfg(target_os = "linux")]
fn chime_wav(notes: &[(f32, u32)]) -> Vec<u8> {
    const RATE: u32 = 22_050;
    const RAMP_SAMPLES: usize = 5 * RATE as usize / 1_000;
    const AMPLITUDE: f32 = 0.35;
    let count = |ms: u32| (u64::from(ms) * u64::from(RATE) / 1_000) as usize;
    let total: usize = notes.iter().map(|&(_, ms)| count(ms)).sum();
    let mut samples: Vec<i16> = Vec::with_capacity(total);
    for &(freq, ms) in notes {
        let segment = count(ms);
        for i in 0..segment {
            let sample = if freq.is_finite() && freq > 0.0 {
                let attack = if i < RAMP_SAMPLES {
                    i as f32 / RAMP_SAMPLES as f32
                } else {
                    1.0
                };
                let release_at = segment.saturating_sub(RAMP_SAMPLES);
                let release = if i >= release_at {
                    (segment - 1 - i) as f32 / RAMP_SAMPLES as f32
                } else {
                    1.0
                };
                let envelope = attack.min(release).clamp(0.0, 1.0);
                let phase = 2.0 * std::f32::consts::PI * freq * i as f32 / RATE as f32;
                (phase.sin() * envelope * AMPLITUDE * i16::MAX as f32).round()
            } else {
                0.0
            };
            samples.push(sample.clamp(i16::MIN as f32, i16::MAX as f32) as i16);
        }
    }
    let data_size = (samples.len() * 2) as u32;
    let mut wav = Vec::with_capacity(44 + samples.len() * 2);
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(36 + data_size).to_le_bytes());
    wav.extend_from_slice(b"WAVE");
    wav.extend_from_slice(b"fmt ");
    wav.extend_from_slice(&16u32.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes());
    wav.extend_from_slice(&RATE.to_le_bytes());
    wav.extend_from_slice(&(RATE * 2).to_le_bytes());
    wav.extend_from_slice(&2u16.to_le_bytes());
    wav.extend_from_slice(&16u16.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&data_size.to_le_bytes());
    for sample in samples {
        wav.extend_from_slice(&sample.to_le_bytes());
    }
    wav
}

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
    live_window: LiveWindow,
) -> Result<std::thread::JoinHandle<()>, String> {
    speaker_thread(direct(handle)?, voice, speech_cancel, live_window)
}

/// The hub-fed speaker: its own event-stream subscription, like [`direct`]'s second bus
/// subscription — a committed reply must not wait behind a slow frame drain.
#[cfg(target_os = "linux")]
fn speaker_hub(
    client: &HubClient,
    voice: Arc<VoiceLevels>,
    speech_cancel: SpeechCancel,
    live_window: LiveWindow,
) -> Result<std::thread::JoinHandle<()>, String> {
    speaker_thread(client.events()?, voice, speech_cancel, live_window)
}

/// Coordinates streaming TTS sentence chunking and full-duplex turn phase state for
/// [`speaker_thread`], ensuring complete sentences speak immediately as `StreamDelta`
/// arrives, remainders flush on commit/turn end, and barge-in/reset clears any buffered text.
#[cfg(target_os = "linux")]
struct SpeakerTurnState {
    chunker: vikram_voice::TtsChunker,
    duplex: vikram_voice::DuplexController,
    streamed_deltas: bool,
    spoke_in_turn: bool,
    last_spoken: String,
    cancelled: bool,
}

#[cfg(target_os = "linux")]
impl SpeakerTurnState {
    fn new() -> Self {
        Self {
            chunker: vikram_voice::TtsChunker::new(),
            duplex: vikram_voice::DuplexController::new(vikram_voice::BargeGate::new(
                0.05,
                BARGE_SUSTAIN,
            )),
            streamed_deltas: false,
            spoke_in_turn: false,
            last_spoken: String::new(),
            cancelled: false,
        }
    }

    fn on_turn_start(&mut self) {
        self.chunker = vikram_voice::TtsChunker::new();
        self.streamed_deltas = false;
        self.spoke_in_turn = false;
        self.last_spoken.clear();
        self.cancelled = false;
        self.duplex.start_thinking();
    }

    fn on_stream_reset(&mut self) {
        self.on_turn_start();
    }

    fn on_delta(&mut self, delta: &str) -> Vec<String> {
        if self.cancelled {
            return Vec::new();
        }
        self.streamed_deltas = true;
        self.chunker.push_delta(delta)
    }

    fn on_message_committed(&mut self, message_text: &str) -> Vec<String> {
        if self.cancelled {
            return Vec::new();
        }
        if self.streamed_deltas {
            self.chunker.flush().into_iter().collect()
        } else {
            self.chunker = vikram_voice::TtsChunker::new();
            vec![message_text.to_owned()]
        }
    }

    fn flush_turn_end(&mut self) -> Option<String> {
        if self.cancelled {
            self.chunker = vikram_voice::TtsChunker::new();
            return None;
        }
        self.chunker.flush()
    }

    fn begin_speaking(&mut self) {
        if self.duplex.phase() != vikram_voice::DuplexPhase::Speaking {
            let _ = self.duplex.start_speaking();
        }
    }

    fn on_spoken(&mut self, spoken: &str) {
        self.spoke_in_turn = true;
        self.last_spoken = spoken.to_owned();
    }

    fn on_cancelled(&mut self) {
        self.cancelled = true;
        self.chunker = vikram_voice::TtsChunker::new();
        self.duplex.start_listening();
    }

    fn finish_turn(&mut self) {
        self.duplex.start_listening();
    }
}

#[cfg(target_os = "linux")]
fn record_live_window(live_window: &LiveWindow, spoken: &str) {
    *live_window.lock().unwrap_or_else(|e| e.into_inner()) =
        Some((std::time::Instant::now(), ends_with_question(spoken)));
}

#[cfg(target_os = "linux")]
fn speaker_thread(
    events: Receiver<WireEvent>,
    voice: Arc<VoiceLevels>,
    speech_cancel: SpeechCancel,
    live_window: LiveWindow,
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
            // The filler beat: while a turn runs with nothing committed, the loop waits
            // with a timeout instead of blocking forever, so one short "One sec." can land
            // in the silence the tools are making. Replies and their synthesis still block
            // this thread exactly as before.
            let started = std::time::Instant::now();
            let mut filler = Filler::default();
            let mut turn_state = SpeakerTurnState::new();
            // When the last act tone played, on this thread's own clock (see `tone_due`).
            let mut last_tone_ms: Option<u64> = None;
            loop {
                let now_ms = started.elapsed().as_millis() as u64;
                let wire = if filler.pending_since.is_some() && !filler.spoken {
                    let since = filler.pending_since.unwrap_or(now_ms);
                    let remaining = FILLER_DELAY_MS
                        .saturating_sub(now_ms.saturating_sub(since))
                        .max(1);
                    match events.recv_timeout(Duration::from_millis(remaining)) {
                        Ok(wire) => wire,
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                            if filler.due(started.elapsed().as_millis() as u64) {
                                session.cancel_token().reset();
                                turn_state.begin_speaking();
                                let spoke = {
                                    let _speaking = SpeakingGuard::new(&busy);
                                    session.speak_streaming("One sec.")
                                };
                                match spoke {
                                    Ok(()) => {}
                                    Err(vikram_voice::VoiceError::Cancelled) => {
                                        turn_state.on_cancelled();
                                    }
                                    Err(error) => {
                                        eprintln!("companion: filler skipped ({error})")
                                    }
                                }
                                filler.on_filler_spoken();
                            }
                            continue;
                        }
                        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                } else {
                    match events.recv() {
                        Ok(wire) => wire,
                        Err(_) => break,
                    }
                };
                // Act sounds, played inline on this thread: the speaker is serial anyway,
                // so a short tone delays the next reply by its own length and nothing
                // spawns a second audio path. Under the speaking guard the level pump
                // and the ears' gate treat a tone exactly like a reply.
                if let Some(notes) = tone_for_event(&wire.event) {
                    let now_ms = started.elapsed().as_millis() as u64;
                    if tone_due(last_tone_ms, now_ms) {
                        last_tone_ms = Some(now_ms);
                        // A cancel from the previous reply must not silence this tone.
                        session.cancel_token().reset();
                        let wav = chime_wav(notes);
                        let played = {
                            let _speaking = SpeakingGuard::new(&busy);
                            session.play_wav(&wav)
                        };
                        match played {
                            Ok(()) => {}
                            // The operator's Stop hushed it: not a fault, no line.
                            Err(vikram_voice::VoiceError::Cancelled) => {}
                            Err(error) => eprintln!("companion: tone skipped ({error})"),
                        }
                    }
                }
                match &wire.event {
                    EventKind::UserMessage { .. } => {
                        filler.on_user(started.elapsed().as_millis() as u64);
                        turn_state.on_turn_start();
                        continue;
                    }
                    EventKind::StreamStarted { .. } => {
                        turn_state.on_turn_start();
                    }
                    EventKind::StreamReset { .. } => {
                        turn_state.on_stream_reset();
                    }
                    EventKind::StreamDelta { text, .. } => {
                        filler.on_reply();
                        for chunk in turn_state.on_delta(text) {
                            let spoken = vikram_voice::spoken_text(&chunk);
                            if spoken.trim().is_empty() {
                                continue;
                            }
                            if turn_state.duplex.phase() != vikram_voice::DuplexPhase::Speaking {
                                // A cancel from the previous reply must not silence this one.
                                session.cancel_token().reset();
                                turn_state.begin_speaking();
                            }
                            let spoke = {
                                let _speaking = SpeakingGuard::new(&busy);
                                session.speak(&spoken)
                            };
                            match spoke {
                                Ok(()) => turn_state.on_spoken(&spoken),
                                // Asked for by the operator's Stop or barge-in: not a fault.
                                Err(vikram_voice::VoiceError::Cancelled) => {
                                    turn_state.on_cancelled();
                                    break;
                                }
                                Err(error) => eprintln!("companion: speech skipped ({error})"),
                            }
                        }
                    }
                    EventKind::MessageCommitted { message, .. }
                        if message.role == vikram_contracts::message::Role::Assistant =>
                    {
                        filler.on_reply();
                        let was_streamed = turn_state.streamed_deltas;
                        let segments = turn_state.on_message_committed(&blocks_text(message));
                        for segment in segments {
                            let spoken = vikram_voice::spoken_text(&segment);
                            if spoken.trim().is_empty() {
                                continue;
                            }
                            if turn_state.duplex.phase() != vikram_voice::DuplexPhase::Speaking {
                                // A cancel from the previous reply must not silence this one.
                                session.cancel_token().reset();
                                turn_state.begin_speaking();
                            }
                            let spoke = {
                                let _speaking = SpeakingGuard::new(&busy);
                                if was_streamed {
                                    session.speak(&spoken)
                                } else {
                                    // Sentence-streamed, like the terminal's speaker and the
                                    // reference's sentence pipeline: the first sentence is audible
                                    // while the rest is still synthesizing, instead of the whole
                                    // reply's wait landing before the first sound.
                                    session.speak_streaming(&spoken)
                                }
                            };
                            match spoke {
                                Ok(()) => turn_state.on_spoken(&spoken),
                                Err(vikram_voice::VoiceError::Cancelled) => {
                                    turn_state.on_cancelled();
                                    break;
                                }
                                Err(error) => eprintln!("companion: speech skipped ({error})"),
                            }
                        }
                        if turn_state.spoke_in_turn && !turn_state.cancelled {
                            // Only a reply actually heard can open the live follow-up window,
                            // and only in ears topologies is it read.
                            record_live_window(&live_window, &turn_state.last_spoken);
                        }
                    }
                    EventKind::TurnFinished { outcome, .. } => {
                        if *outcome == vikram_runtime::types::TurnOutcome::Completed
                            && let Some(rem) = turn_state.flush_turn_end()
                        {
                            let spoken = vikram_voice::spoken_text(&rem);
                            if !spoken.trim().is_empty() {
                                if turn_state.duplex.phase() != vikram_voice::DuplexPhase::Speaking
                                {
                                    session.cancel_token().reset();
                                    turn_state.begin_speaking();
                                }
                                let spoke = {
                                    let _speaking = SpeakingGuard::new(&busy);
                                    session.speak(&spoken)
                                };
                                match spoke {
                                    Ok(()) => {
                                        turn_state.on_spoken(&spoken);
                                        record_live_window(&live_window, &turn_state.last_spoken);
                                    }
                                    Err(vikram_voice::VoiceError::Cancelled) => {
                                        turn_state.on_cancelled();
                                    }
                                    Err(error) => eprintln!("companion: speech skipped ({error})"),
                                }
                            }
                        }
                        turn_state.finish_turn();
                    }
                    _ => {}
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
    live_window: LiveWindow,
) -> Result<std::thread::JoinHandle<()>, String> {
    let presence = presence_for(&handle.config());
    ears_backend(
        SessionBackend::Runtime(handle.clone()),
        presence,
        levels,
        speech_cancel,
        live_window,
    )
}

#[cfg(target_os = "linux")]
fn ears_hub(
    client: &HubClient,
    config: &Config,
    levels: Arc<VoiceLevels>,
    speech_cancel: SpeechCancel,
    live_window: LiveWindow,
) -> Result<std::thread::JoinHandle<()>, String> {
    ears_backend(
        SessionBackend::Hub(client.clone()),
        presence_for(config),
        levels,
        speech_cancel,
        live_window,
    )
}

/// Tracks VAD speech/silence durations and partial transcripts across voice takes so
/// [`vikram_voice::EotPredictor`] can distinguish a mid-sentence pause from a completed turn.
#[cfg(target_os = "linux")]
struct EotTracker {
    predictor: vikram_voice::EotPredictor,
    vad_threshold: f32,
    speech_ms: u64,
    silence_ms: u64,
    last_sample_at: Option<std::time::Instant>,
    speech_started: bool,
    last_partial: String,
    pending_utterance: Option<String>,
    held_since: Option<std::time::Instant>,
}

#[cfg(target_os = "linux")]
impl EotTracker {
    fn new(vad_threshold: f32) -> Self {
        Self {
            predictor: vikram_voice::EotPredictor::new(vikram_voice::EotConfig::default()),
            vad_threshold,
            speech_ms: 0,
            silence_ms: 0,
            last_sample_at: None,
            speech_started: false,
            last_partial: String::new(),
            pending_utterance: None,
            held_since: None,
        }
    }

    fn begin_take(&mut self) {
        self.speech_ms = 0;
        self.silence_ms = 0;
        self.last_sample_at = None;
        self.speech_started = false;
        self.last_partial.clear();
    }

    /// Feed a microphone RMS sample at `now`. Returns `true` when a previously held
    /// incomplete utterance has waited past `max_hold_silence_ms` without new speech.
    fn on_level(&mut self, rms: f32, now: std::time::Instant) -> bool {
        let dt_ms = self
            .last_sample_at
            .map(|prev| now.saturating_duration_since(prev).as_millis() as u64)
            .unwrap_or(0);
        self.last_sample_at = Some(now);

        if rms.is_finite() && rms >= self.vad_threshold {
            self.speech_started = true;
            self.speech_ms = self.speech_ms.saturating_add(dt_ms.max(1));
            self.silence_ms = 0;
            self.held_since = None;
        } else {
            self.silence_ms = self.silence_ms.saturating_add(dt_ms);
        }

        self.pending_utterance.is_some()
            && !self.speech_started
            && self.held_since.is_some_and(|since| {
                now.saturating_duration_since(since).as_millis() as u64
                    >= self.predictor.config().max_hold_silence_ms
            })
    }

    fn on_partial(&mut self, partial: &str) {
        self.last_partial = partial.to_owned();
    }

    fn join_with_pending(&self, text: &str) -> String {
        let trimmed = text.trim();
        match self.pending_utterance.as_deref() {
            Some(prev) if !prev.trim().is_empty() && !trimmed.is_empty() => {
                format!("{} {trimmed}", prev.trim())
            }
            Some(prev) if !prev.trim().is_empty() => prev.trim().to_owned(),
            _ => trimmed.to_owned(),
        }
    }

    fn on_final_take(&mut self, heard: &str, now: std::time::Instant) -> Option<String> {
        let combined = self.join_with_pending(heard);
        self.pending_utterance = None;
        self.held_since = None;
        if combined.is_empty() {
            return None;
        }
        // Recognizers that do not capture local audio never fire `on_level`, so dispatch
        // immediately rather than holding on zeroed timing counters.
        if self.last_sample_at.is_none() {
            return Some(combined);
        }
        match self
            .predictor
            .evaluate(&combined, self.speech_ms, self.silence_ms)
        {
            vikram_voice::EotVerdict::EndpointReady
            | vikram_voice::EotVerdict::FastEndpointReady => Some(combined),
            vikram_voice::EotVerdict::Hold => {
                if self.speech_ms >= self.predictor.config().min_speech_ms {
                    self.pending_utterance = Some(combined);
                    self.held_since = Some(now);
                }
                None
            }
        }
    }

    fn flush_or_join(&mut self, heard: &str) -> Option<String> {
        let combined = self.join_with_pending(heard);
        self.pending_utterance = None;
        self.held_since = None;
        (!combined.is_empty()).then_some(combined)
    }

    fn take_held_on_timeout(&mut self) -> Option<String> {
        self.held_since = None;
        self.pending_utterance.take()
    }
}

#[cfg(target_os = "linux")]
fn ears_backend(
    backend: SessionBackend,
    presence: Option<crate::presence::Presence>,
    levels: Arc<VoiceLevels>,
    speech_cancel: SpeechCancel,
    live_window: LiveWindow,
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
            let vad_threshold = config.rms_threshold;
            let barge_gate = vad_threshold * 2.0;
            // Likewise the wake gate is the operator's opt-in (`voice.wake_enabled` /
            // `voice.wake_word`), read here and never forced with the voice switches.
            let wake_enabled = config.wake_enabled;
            let wake_word = config.wake_word.clone();
            voice_on(&mut config);
            let mut voice = match vikram_voice::VoiceSession::start(config) {
                Ok(session) => session,
                Err(error) => {
                    eprintln!("companion: ears off ({error})");
                    return;
                }
            };
            let stop = voice.cancel_token();
            // Push-to-talk (`vikram companion --talk`): the socket flips this flag and
            // stops current speech; the ears spend it on exactly one submitted take.
            let ptt_armed = Arc::new(std::sync::atomic::AtomicBool::new(false));
            spawn_talk_server(Arc::clone(&ptt_armed), speech_cancel.clone());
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
            // One-shot wake flag (see `wake_gate`): set by a bare wake phrase, spent by
            // the next submitted utterance. An overlapped take is dropped before the
            // gate is consulted, so it does not spend the flag.
            let mut awake = false;
            let eot = std::cell::RefCell::new(EotTracker::new(vad_threshold));
            let duplex = std::cell::RefCell::new(vikram_voice::DuplexController::new(
                vikram_voice::BargeGate::new(barge_gate, BARGE_SUSTAIN),
            ));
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
                eot.borrow_mut().begin_take();
                duplex.borrow_mut().start_listening();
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
                // Per-take mid-take wake latch, next to `overlapped` for the same
                // reason: the partial tap is a closure that may not borrow it
                // mutably. Set during capture when a partial caption matches the
                // wake phrase at its start; consulted by `wake_gate` only on the
                // submit path, after the overlap check below.
                let woke_midtake = std::cell::Cell::new(false);
                // Per-take push-to-talk latch, same Cell shape: set by either tap when
                // the arm is on mid-capture (the press also stopped speech, so this
                // take is the operator's even if it began over a reply).
                let ptt_latched = std::cell::Cell::new(false);
                let hold_timed_out = std::cell::Cell::new(false);
                let listen_prev = std::cell::Cell::new(0.0f32);
                let barged = std::cell::Cell::new(false);
                let latch = |overlapped: &std::cell::Cell<bool>| {
                    if own_voice_audible(&levels) {
                        overlapped.set(true);
                    }
                };
                // The partial-caption tap latches overlap and, when the wake gate
                // is on, a mid-take wake phrase: cheap at the ~400ms partial
                // cadence, and skipped entirely (byte-identical behaviour) when
                // the gate is off. The gate itself is only consulted after the
                // overlap check below, so an overlapped take spends neither flag.
                let heard = if barge_in {
                    voice.listen_live_tapped(
                        |partial| {
                            latch(&overlapped);
                            eot.borrow_mut().on_partial(partial);
                            if ptt_armed.load(std::sync::atomic::Ordering::SeqCst) {
                                ptt_latched.set(true);
                            }
                            if wake_enabled && wake_match(partial, &wake_word).is_some() {
                                woke_midtake.set(true);
                            }
                        },
                        |rms| {
                            latch(&overlapped);
                            let now = std::time::Instant::now();
                            if eot.borrow_mut().on_level(rms, now) {
                                hold_timed_out.set(true);
                                stop.cancel();
                                return;
                            }
                            if ptt_armed.load(std::sync::atomic::Ordering::SeqCst) {
                                ptt_latched.set(true);
                            }
                            let smoothed = smooth_level(listen_prev.get(), listening_level(rms));
                            listen_prev.set(smoothed);
                            levels.set_listening(smoothed);
                            if barged.get() || !own_voice_audible(&levels) {
                                return;
                            }
                            let mut ctrl = duplex.borrow_mut();
                            if ctrl.phase() != vikram_voice::DuplexPhase::Speaking {
                                let _ = ctrl.start_speaking();
                            }
                            if ctrl.on_mic_rms(rms, now) {
                                if let Some(token) = speech_cancel
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .clone()
                                {
                                    token.cancel();
                                }
                                barged.set(true);
                                eprintln!("companion: barge-in — reply stopped, listening");
                            }
                        },
                    )
                } else {
                    voice.listen_live_tapped(
                        |partial| {
                            latch(&overlapped);
                            eot.borrow_mut().on_partial(partial);
                            if ptt_armed.load(std::sync::atomic::Ordering::SeqCst) {
                                ptt_latched.set(true);
                            }
                            if wake_enabled && wake_match(partial, &wake_word).is_some() {
                                woke_midtake.set(true);
                            }
                        },
                        |rms| {
                            latch(&overlapped);
                            if eot.borrow_mut().on_level(rms, std::time::Instant::now()) {
                                hold_timed_out.set(true);
                                stop.cancel();
                                return;
                            }
                            if ptt_armed.load(std::sync::atomic::Ordering::SeqCst) {
                                ptt_latched.set(true);
                            }
                            let smoothed = smooth_level(listen_prev.get(), listening_level(rms));
                            listen_prev.set(smoothed);
                            levels.set_listening(smoothed);
                        },
                    )
                };
                levels.set_listening(0.0);
                let candidate = match heard {
                    Ok(Some(heard)) if !heard.trim().is_empty() => {
                        last_error = None;
                        Some((heard, false))
                    }
                    Ok(_) => {
                        last_error = None;
                        eot.borrow_mut().take_held_on_timeout().map(|h| (h, true))
                    }
                    Err(vikram_voice::VoiceError::Cancelled) if hold_timed_out.get() => {
                        last_error = None;
                        eot.borrow_mut().take_held_on_timeout().map(|h| (h, true))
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
                        None
                    }
                };
                if let Some((heard, from_hold_timeout)) = candidate {
                    // Speech began while we listened (a reply to a turn from
                    // elsewhere): what was heard may be our own voice, so it is
                    // dropped rather than answered — unless this take barged in, in
                    // which case the energy that stopped the reply is the operator
                    // by definition of the opt-in, and the take is theirs.
                    // Order: overlap-drop first (unless latched/barged — a dropped
                    // take spends neither the push-to-talk arm nor the wake flag),
                    // then EOT endpoint check, then push-to-talk, then the live
                    // follow-up window, then the wake gate.
                    let ptt_bypass = ptt_take(
                        ptt_armed.load(std::sync::atomic::Ordering::SeqCst),
                        ptt_latched.get(),
                    );
                    if !from_hold_timeout
                        && !barged.get()
                        && !ptt_latched.get()
                        && (overlapped.get() || own_voice_audible(&levels))
                    {
                        eprintln!(
                            "companion: speech heard over Vikram's own voice; not submitting it"
                        );
                        continue;
                    }
                    let utterance = if from_hold_timeout {
                        Some(heard)
                    } else if ptt_bypass {
                        eot.borrow_mut().flush_or_join(&heard)
                    } else {
                        eot.borrow_mut()
                            .on_final_take(&heard, std::time::Instant::now())
                    };
                    let Some(heard) = utterance else {
                        continue;
                    };
                    // The live window, after push-to-talk and before the wake
                    // gate: a follow-up inside the window submits as-is with
                    // no wake word and no armed flag required. It is checked
                    // here, at submit time, only on a take that survived the
                    // overlap drop above, and it is not consumed by a submit
                    // (it is time-based; a new spoken question re-arms it).
                    // A bare wake phrase is excluded by the helper, so it
                    // still arms via the gate below.
                    let live_bypass = !ptt_bypass
                        && live_window_bypasses_gate(
                            &heard,
                            wake_enabled,
                            &wake_word,
                            *live_window.lock().unwrap_or_else(|e| e.into_inner()),
                            std::time::Instant::now(),
                        );
                    if ptt_bypass || live_bypass {
                        // One-shot: spend the push-to-talk arm (on a ptt take,
                        // submitted as-is, wake word or not) and any wake
                        // arming. A live submit spends the wake flag the same
                        // way but does not consume the time-based window.
                        if ptt_bypass {
                            ptt_armed.store(false, std::sync::atomic::Ordering::SeqCst);
                        }
                        awake = false;
                    }
                    // The wake gate, judged only on a take that survived the
                    // overlap check above — so Vikram's own voice can neither
                    // submit nor arm the flag (the wait-while-speaking loop and
                    // the latch are the self-wake guard; the barge-in path is
                    // unchanged). Unaddressed speech drops silently: a line per
                    // ambient take would spam the log.
                    let to_submit = if ptt_bypass || live_bypass {
                        heard
                    } else {
                        match wake_gate(
                            &heard,
                            wake_enabled,
                            &wake_word,
                            &mut awake,
                            woke_midtake.get(),
                        ) {
                            WakeDecision::Submit(text) => text,
                            WakeDecision::ArmAwake | WakeDecision::Drop => continue,
                        }
                    };
                    let Some(id) = session.clone() else { continue };
                    if let Err(error) = backend.submit(&id, &to_submit) {
                        eprintln!("companion: heard, but could not send ({error})");
                        session = None;
                    }
                }
            }
        })
        .map_err(|error| format!("cannot start the companion ears thread: {error}"))
}

/// The push-to-talk socket: `$VIKRAM_HOME/companion/talk.sock`, resolved through the same
/// `vikram_home()` every other companion-adjacent path uses.
#[cfg(target_os = "linux")]
fn talk_socket_path() -> std::path::PathBuf {
    vikram_runtime::config::vikram_home()
        .join("companion")
        .join("talk.sock")
}

/// The push-to-talk server: one line per connection (`toggle`), one reply line, then close.
///
/// Spawned beside the ears (see `ears_backend`), so it exists exactly where ears do and
/// nowhere else — `--with-tui` never starts it. The thread is detached and lives with the
/// process. A bind failure (a second companion, a foreign socket) is logged once and the
/// companion runs on without push-to-talk; a stale socket from a dead run is probed first,
/// so a live listener is never stolen, only an unanswered file is replaced.
#[cfg(target_os = "linux")]
fn spawn_talk_server(ptt_armed: Arc<std::sync::atomic::AtomicBool>, speech_cancel: SpeechCancel) {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixListener;

    let spawned = std::thread::Builder::new()
        .name("vikram-companion-talk".to_owned())
        .spawn(move || {
            let path = talk_socket_path();
            if let Some(parent) = path.parent()
                && let Err(error) = std::fs::create_dir_all(parent)
            {
                eprintln!(
                    "companion: push-to-talk off (cannot create {}: {error})",
                    parent.display()
                );
                return;
            }
            let listener = match UnixListener::bind(&path) {
                Ok(listener) => listener,
                Err(first) => {
                    let stale = std::os::unix::net::UnixStream::connect(&path).is_err()
                        && std::fs::remove_file(&path).is_ok();
                    if !stale {
                        eprintln!("companion: push-to-talk off ({first})");
                        return;
                    }
                    match UnixListener::bind(&path) {
                        Ok(listener) => listener,
                        Err(error) => {
                            eprintln!("companion: push-to-talk off ({error})");
                            return;
                        }
                    }
                }
            };
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else {
                    continue;
                };
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
                let Ok(read_side) = stream.try_clone() else {
                    continue;
                };
                let mut line = String::new();
                let _ = BufReader::new(read_side).read_line(&mut line);
                let currently_armed = ptt_armed.load(std::sync::atomic::Ordering::SeqCst);
                let (reply, armed) = talk_reply(&line, currently_armed);
                ptt_armed.store(armed, std::sync::atomic::Ordering::SeqCst);
                if line.trim() == "toggle"
                    && let Some(token) = speech_cancel
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .clone()
                {
                    token.cancel();
                }
                let _ = stream.write_all(reply.as_bytes());
                let _ = stream.flush();
            }
        });
    if let Err(error) = spawned {
        eprintln!("companion: push-to-talk off ({error})");
    }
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
    if args.talk {
        return talk();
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
        // The monitor pick rides the same launch static as reduced motion (see the overlay
        // args): normalised like the overlay binary's own `--output` — trimmed, blank is none.
        vikram_companion_overlay::args::set_launch_output(
            args.output
                .as_deref()
                .map(str::trim)
                .filter(|selector| !selector.is_empty())
                .map(str::to_owned),
        );
        // The tray, where asked for and where a tray Quit can end the run: every topology
        // except `--with-tui`, whose surface thread ending must not pretend to end the
        // terminal. The receiver rides whichever present() below draws the sphere; the
        // handle stays in this frame until that return, because the tray service dies
        // with it. Best effort: no StatusNotifierHost, no tray, same run without one.
        let (_tray_handle, tray_commands) = if args.tray && !args.with_tui {
            let (sender, receiver) = std::sync::mpsc::channel();
            (spawn_tray(sender), Some(receiver))
        } else {
            (None, None)
        };
        // `check` has already refused `--with-tui` with `--connect`, so the shared path is always
        // the in-process one.
        // The voice envelopes the speaker and ears threads raise and the surface reads: one
        // pair of atomics, no socket. A `--connect` run has no audio threads, so its levels
        // simply stay silent.
        let voice = VoiceLevels::shared();
        let capture = on_path("grim");
        let decision = wiring(args.connect.as_deref());
        // Every topology that starts ears or a speaker funnels through here; the read-only
        // `--connect` run starts no audio, so a voice hint there would be wrong, and
        // `--toggle`/`--talk` already returned above. (`check` refused `--with-tui` with
        // `--connect`, so this gate is what keeps the hint off the external feed.)
        if !matches!(decision, Wiring::External(_)) {
            print_voice_setup_hint();
        }
        if args.with_tui {
            // Both surfaces attach when a hub is already live: booting a second runtime
            // here would put this pairing on a different journal from every other surface.
            if let Some(client) = crate::hub::attach() {
                return shared_attached(config, args, mode, voice, capture, client);
            }
            return shared(config, args, mode, voice, capture);
        }
        if matches!(decision, Wiring::External(_)) {
            // Somebody else's server: this run boots no runtime and mints nothing.
            let source = source_for(&decision, None)?;
            // No runtime lives in this process, so the face is read-only: no composer, no Stop.
            return present(&args, mode, source, voice, None, false, tray_commands);
        }
        // A live hub on this machine owns the runtime: attach to it instead of booting a
        // second one beside the hosting surface's. `standalone` hosts a hub of its own when
        // none is live, which is the fallback below.
        if let Some(client) = crate::hub::attach() {
            return attached(config, args, mode, voice, capture, client, tray_commands);
        }
        standalone(config, args, mode, voice, capture, tray_commands)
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

/// The one-line voice-setup hint for a probed status, if a stage the companion needs is
/// missing: the ears need capture and ASR, the speaker needs TTS and playback, and only
/// `Missing` earns a hint — `Degraded` has a working fallback and `Disabled` is a switch,
/// not a setup gap (the wired probe runs with [`voice_on`] applied, so a forced-on stage is
/// judged by its probe result, never by the saved switch).
fn voice_setup_hint(status: &vikram_voice::VoiceStatus) -> Option<String> {
    let stages = [
        ("capture", &status.capture),
        ("asr", &status.asr),
        ("tts", &status.tts),
        ("playback", &status.playback),
    ];
    let missing: Vec<String> = stages
        .iter()
        .filter_map(|(name, stage)| match stage {
            vikram_voice::StageStatus::Missing(reason) => Some(format!("{name}: {reason}")),
            _ => None,
        })
        .collect();
    if missing.is_empty() {
        return None;
    }
    Some(format!(
        "companion: voice not set up — {}; run `vikram voice setup` (the sphere still shows; it just cannot hear/speak)",
        missing.join("; ")
    ))
}

/// Print the voice-setup hint once at start-up, with the same config the ears and speaker
/// threads load (`VoiceConfig::load` plus [`voice_on`]), judged by the same probe
/// `vikram voice status` uses. Best-effort like the voice threads themselves: an unreadable
/// config prints nothing, and a hint never fails the run.
fn print_voice_setup_hint() {
    let mut config = match vikram_voice::VoiceConfig::load() {
        Ok(config) => config,
        Err(_) => return,
    };
    voice_on(&mut config);
    if let Some(hint) = voice_setup_hint(&vikram_voice::probe(&config)) {
        eprintln!("{hint}");
    }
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
/// The arguments the detached `--toggle` overlay is spawned with: docked placement (the
/// toggle's own long-standing choice), plus the saved body form and size, so the sphere a
/// keybind draws is the one the operator configured — not overlay defaults.
#[cfg(target_os = "linux")]
fn toggle_overlay_args(config: &Config) -> Vec<String> {
    let mut args = vec![
        "--mode".to_owned(),
        vikram_runtime::config::CompanionMode::Docked
            .as_str()
            .to_owned(),
        "--form".to_owned(),
        config.companion_form.as_str().to_owned(),
    ];
    if config.companion_small {
        args.push("--small".to_owned());
    }
    args
}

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
        .args(toggle_overlay_args(&config))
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

/// Push-to-talk for the running companion: one `toggle` line to its talk socket, one
/// reply line back, then exit. The socket is local and answers at once; the read and
/// write are bounded to ~500ms so a wedged companion cannot hang the shortcut.
#[cfg(target_os = "linux")]
fn talk() -> Result<(), String> {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixStream;

    let path = talk_socket_path();
    let unreachable = format!(
        "no companion ears reachable at {}; start `vikram companion` first",
        path.display()
    );
    let mut stream = UnixStream::connect(&path).map_err(|_| unreachable.clone())?;
    let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(500)));
    stream
        .write_all(b"toggle\n")
        .and_then(|_| stream.flush())
        .map_err(|_| unreachable.clone())?;
    let mut reply = String::new();
    BufReader::new(stream)
        .read_line(&mut reply)
        .map_err(|_| unreachable.clone())?;
    match reply.trim() {
        "armed" => {
            println!("companion: listening (push-to-talk)");
            Ok(())
        }
        "disarmed" => {
            println!("companion: push-to-talk off");
            Ok(())
        }
        _ => Err(format!(
            "{unreachable} (unexpected reply {:?})",
            reply.trim()
        )),
    }
}

#[cfg(not(target_os = "linux"))]
fn talk() -> Result<(), String> {
    Err("this host is not Linux, so there is no companion push-to-talk".to_owned())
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
    commands: Option<std::sync::mpsc::Receiver<vikram_companion_overlay::surface::OverlayCmd>>,
) -> Result<(), String> {
    let source = Source::Channel(client.events()?);
    let speech_cancel: SpeechCancel = Arc::new(std::sync::Mutex::new(None));
    let live_window: LiveWindow = Arc::new(std::sync::Mutex::new(None));
    if let Err(error) = speaker_hub(
        &client,
        Arc::clone(&voice),
        speech_cancel.clone(),
        Arc::clone(&live_window),
    ) {
        eprintln!("companion: {error}");
    }
    if let Err(error) = ears_hub(
        &client,
        &config,
        voice.clone(),
        speech_cancel.clone(),
        live_window,
    ) {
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
    present(&args, mode, source, voice, control, capture, commands)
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
    commands: Option<std::sync::mpsc::Receiver<vikram_companion_overlay::surface::OverlayCmd>>,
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
    let live_window: LiveWindow = Arc::new(std::sync::Mutex::new(None));
    if let Err(error) = speaker(
        &runtime.handle(),
        Arc::clone(&voice),
        speech_cancel.clone(),
        Arc::clone(&live_window),
    ) {
        eprintln!("companion: {error}");
    }
    if let Err(error) = ears(
        &runtime.handle(),
        voice.clone(),
        speech_cancel.clone(),
        live_window,
    ) {
        eprintln!("companion: {error}");
    }
    let control = match controller(&runtime.handle(), speech_cancel) {
        Ok(control) => Some(control),
        Err(error) => {
            eprintln!("companion: {error}");
            None
        }
    };
    let outcome = present(&args, mode, source, voice, control, capture, commands);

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
        None,
    );
    // No ears in this topology (the terminal owns the microphone), so the
    // live-window record the speaker writes is never read: a throwaway.
    if let Err(error) = speaker(
        &runtime.handle(),
        voice,
        speech_cancel,
        Arc::new(std::sync::Mutex::new(None)),
    ) {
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
        None,
    );
    // No ears in this topology (the terminal owns the microphone), so the
    // live-window record the speaker writes is never read: a throwaway.
    if let Err(error) = speaker_hub(
        &client,
        voice,
        speech_cancel,
        Arc::new(std::sync::Mutex::new(None)),
    ) {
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

/// One `grim` capture to stdout, or why it failed. Shared by the full-screen look and the
/// circled-area capture below, which differ only in their arguments.
#[cfg(target_os = "linux")]
fn grim_png(args: &[&str]) -> Result<Vec<u8>, String> {
    let output = std::process::Command::new("grim")
        .args(args)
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
    Ok(output.stdout)
}

/// One explicit screen look: `grim` captures the current output, the PNG is inlined as an image
/// block (the runtime's own image path), and the turn asks for a description. Nothing is written
/// to disk, and the capture happens only when the operator presses the row.
#[cfg(target_os = "linux")]
fn look_at_screen(backend: &SessionBackend, session: &SessionId) -> Result<(), String> {
    use base64::Engine;
    // 0.75 keeps a 4K capture inside the runtime's attachment limit without making text
    // unreadable at ordinary font sizes.
    let png = grim_png(&["-s", "0.75", "-t", "png", "-"])?;
    let encoded = base64::engine::general_purpose::STANDARD.encode(&png);
    let message = Message::user_with_images(
        "This is my screen. Tell me what you see, and ask before acting on it.",
        vec![ImageSource::data("image/png", encoded)],
    );
    backend.submit_message(session, &message)
}

/// The `grim -g` geometry for a circled area: whole pixels, `"x,y wxh"`, a sub-pixel box
/// still captures the one pixel it covers.
#[cfg(target_os = "linux")]
fn grim_geometry(rect: &vikram_companion_overlay::layout::Rect) -> String {
    format!(
        "{},{} {}x{}",
        rect.x.round(),
        rect.y.round(),
        rect.w.round().max(1.0),
        rect.h.round().max(1.0)
    )
}

/// The circled area, asked about: `grim` captures exactly the rectangle the operator drew
/// (global logical pixels, as the surface sent it), and the turn asks about its contents —
/// the reference's circle-to-talk, minus its walkthrough drawing.
#[cfg(target_os = "linux")]
fn ask_about_area(
    backend: &SessionBackend,
    session: &SessionId,
    rect: &vikram_companion_overlay::layout::Rect,
) -> Result<(), String> {
    use base64::Engine;
    let geometry = grim_geometry(rect);
    let png = grim_png(&["-g", &geometry, "-t", "png", "-"])?;
    let encoded = base64::engine::general_purpose::STANDARD.encode(&png);
    let message = Message::user_with_images(
        "I circled an area of my screen. Tell me what is in it, and ask before acting on it.",
        vec![ImageSource::data("image/png", encoded)],
    );
    backend.submit_message(session, &message)
}

/// The click-wait queue directory: `$VIKRAM_HOME/companion/`, where the runtime `draw` tool
/// writes its request and this controller writes the answer. The file names are the protocol
/// shared with `vikram-runtime`'s draw tool.
#[cfg(target_os = "linux")]
fn draw_queue_dir() -> std::path::PathBuf {
    vikram_runtime::config::vikram_home().join("companion")
}

/// The id a draw request is waiting on, read from the request file's text. `None` when there
/// is no usable id — absent, not a string, empty, or carrying a path separator (the id also
/// names the temp file below, so it must never be a path).
#[cfg(target_os = "linux")]
fn draw_request_id(request_text: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(request_text).ok()?;
    let id = value.get("id")?.as_str()?;
    (!id.is_empty() && !id.contains(['/', '\\'])).then(|| id.to_owned())
}

/// Answer a waiting `draw` call: write `draw-response.json` ({id, x, y}) for the request in
/// `dir`, atomically (temp file, then rename). No readable request, no answer — a click near
/// drawn marks answers nothing when no tool is waiting, and the tool ignores any response
/// whose id is not the one it is waiting on.
#[cfg(target_os = "linux")]
fn write_draw_response_in(dir: &std::path::Path, point: vikram_companion_overlay::layout::Point) {
    if !point.x.is_finite() || !point.y.is_finite() {
        return;
    }
    let Ok(request) = std::fs::read_to_string(dir.join("draw-request.json")) else {
        return;
    };
    let Some(id) = draw_request_id(&request) else {
        return;
    };
    let body = serde_json::json!({"id": id, "x": point.x, "y": point.y});
    let Ok(text) = serde_json::to_string(&body) else {
        return;
    };
    let tmp = dir.join(format!("draw-response.json.tmp.{id}"));
    if std::fs::write(&tmp, format!("{text}\n")).is_err() {
        return;
    }
    if let Err(error) = std::fs::rename(&tmp, dir.join("draw-response.json")) {
        eprintln!("companion: could not answer the draw click ({error})");
        let _ = std::fs::remove_file(&tmp);
    }
}

#[cfg(target_os = "linux")]
fn write_draw_response(point: vikram_companion_overlay::layout::Point) {
    write_draw_response_in(&draw_queue_dir(), point);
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
                    Control::AskArea { rect } => match session.as_ref() {
                        Some(id) => {
                            if let Err(error) = ask_about_area(&backend, id, &rect) {
                                eprintln!("companion: ask about area failed ({error})");
                            }
                        }
                        None => eprintln!("companion: no session to ask from"),
                    },
                    // No session needed: the answer goes to the waiting tool's file queue,
                    // matched by the request id the tool is polling for.
                    Control::DrawClicked { point } => write_draw_response(point),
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
    commands: Option<std::sync::mpsc::Receiver<vikram_companion_overlay::surface::OverlayCmd>>,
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
        form: match args.form {
            CompanionForm::Sphere => vikram_companion_overlay::Form::Sphere,
            CompanionForm::Cursor => vikram_companion_overlay::Form::Cursor,
        },
        look: args.look.overlay(),
        body_size: if args.small {
            vikram_companion_overlay::Size::Small
        } else {
            vikram_companion_overlay::Size::Default
        },
        reset_pin: args.reset_pin,
        auto_hide: args.auto_hide,
        voice: Some(voice),
        control,
        capture,
        web_url: args.web_url.clone(),
        commands,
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
    commands: Option<std::sync::mpsc::Receiver<vikram_companion_overlay::surface::OverlayCmd>>,
) -> Result<(), String> {
    use vikram_companion_overlay::surface;

    let started = std::time::Instant::now();
    let report = surface::run(spec_for(
        args, mode, source, voice, control, capture, commands,
    ))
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
            "--form",
            "cursor",
            "--look",
            "ember",
            "--small",
            "--talk",
            "--output",
            "HDMI-A-1",
            "--tray",
        ]);
        assert!(args.tray, "--tray asks for the system tray icon");
        assert_eq!(args.output.as_deref(), Some("HDMI-A-1"));
        assert_eq!(args.mode, "cursor");
        assert_eq!(args.form, CompanionForm::Cursor);
        assert_eq!(
            args.look,
            CompanionLook::Ember,
            "--look selects the palette sent to the overlay"
        );
        assert!(
            args.small,
            "--small halves the body, like the reference's size pick"
        );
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
        assert!(
            args.talk,
            "--talk arms push-to-talk in the running companion"
        );
    }

    #[test]
    fn every_companion_look_parses_and_maps_to_the_overlay_look() {
        for (name, expected) in [
            (
                "vikram",
                (
                    CompanionLook::Vikram,
                    vikram_companion_overlay::Look::Vikram,
                ),
            ),
            (
                "ember",
                (CompanionLook::Ember, vikram_companion_overlay::Look::Ember),
            ),
            (
                "tide",
                (CompanionLook::Tide, vikram_companion_overlay::Look::Tide),
            ),
            (
                "orchid",
                (
                    CompanionLook::Orchid,
                    vikram_companion_overlay::Look::Orchid,
                ),
            ),
            (
                "glacier",
                (
                    CompanionLook::Glacier,
                    vikram_companion_overlay::Look::Glacier,
                ),
            ),
            (
                "solar",
                (CompanionLook::Solar, vikram_companion_overlay::Look::Solar),
            ),
            (
                "rose",
                (CompanionLook::Rose, vikram_companion_overlay::Look::Rose),
            ),
            (
                "cobalt",
                (
                    CompanionLook::Cobalt,
                    vikram_companion_overlay::Look::Cobalt,
                ),
            ),
        ] {
            let args = companion(&["--look", name]);
            assert_eq!(args.look, expected.0, "{name}");
            assert_eq!(args.look.overlay(), expected.1, "{name}");
        }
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
        assert!(!args.talk, "push-to-talk is off unless asked");
        assert_eq!(
            args.form,
            CompanionForm::Sphere,
            "the globe is the default body"
        );
        assert_eq!(
            args.look,
            CompanionLook::Vikram,
            "the original teal palette is the default look"
        );
        assert!(!args.small, "at full size unless asked for small");
        assert_eq!(
            args.output, None,
            "the compositor picks the output unless asked"
        );
        assert!(!args.tray, "no tray icon unless asked for");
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
            Source::GatewayV2(url) => {
                panic!("the default run must not follow a gateway URL, got {url}")
            }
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
            Source::GatewayV2(_) => panic!("--connect must follow the URL it was given"),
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

    #[cfg(target_os = "linux")]
    #[test]
    fn the_toggle_draws_the_saved_form_and_size() {
        let mut config = Config::default();
        assert_eq!(
            toggle_overlay_args(&config),
            ["--mode", "docked", "--form", "sphere"],
            "defaults draw the globe at full size"
        );
        config.companion_form = vikram_runtime::config::CompanionForm::Cursor;
        config.companion_small = true;
        assert_eq!(
            toggle_overlay_args(&config),
            ["--mode", "docked", "--form", "cursor", "--small"],
            "the saved reticle form and small size reach the spawned overlay"
        );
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
            "--talk",
            "--form <FORM>",
            "--look <LOOK>",
            "--small",
            "--output <NAME_OR_INDEX>",
            "--tray",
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

    #[cfg(target_os = "linux")]
    #[test]
    fn grim_geometry_rounds_the_circled_area_to_whole_pixels() {
        use vikram_companion_overlay::layout::Rect;
        assert_eq!(
            grim_geometry(&Rect::new(10.4, 20.6, 99.5, 50.2)),
            "10,21 100x50",
            "grim wants whole pixels, x/y/w/h in that order"
        );
        assert_eq!(
            grim_geometry(&Rect::new(-100.0, 0.0, 0.4, 0.4)),
            "-100,0 1x1",
            "a monitor left of the primary keeps its negative origin; a sub-pixel box is 1x1"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_draw_click_answers_only_a_readable_waiting_request() {
        use std::sync::atomic::{AtomicU32, Ordering};
        use vikram_companion_overlay::layout::Point;
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "vikram-draw-response-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let point = Point::new(640.0, 480.0);

        // No request file: nobody is waiting, so nothing is written.
        write_draw_response_in(&dir, point);
        assert!(
            !dir.join("draw-response.json").exists(),
            "no request, no answer"
        );

        // An unreadable request and an id that is really a path are both refused.
        std::fs::write(dir.join("draw-request.json"), "not json").unwrap();
        write_draw_response_in(&dir, point);
        assert!(
            !dir.join("draw-response.json").exists(),
            "unreadable request, no answer"
        );
        std::fs::write(dir.join("draw-request.json"), r#"{"id":"../escape"}"#).unwrap();
        write_draw_response_in(&dir, point);
        assert!(
            !dir.join("draw-response.json").exists(),
            "a path id answers nothing"
        );

        // A waiting request is answered under its own id, atomically.
        std::fs::write(
            dir.join("draw-request.json"),
            r#"{"id":"draw-7-42","points":[[640,480],[700,480]]}"#,
        )
        .unwrap();
        write_draw_response_in(&dir, point);
        let text = std::fs::read_to_string(dir.join("draw-response.json")).unwrap();
        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["id"], "draw-7-42");
        assert_eq!(value["x"], 640.0);
        assert_eq!(value["y"], 480.0);
        assert!(
            !dir.join("draw-response.json.tmp.draw-7-42").exists(),
            "the temp file was renamed into place"
        );

        // A non-finite click point is never written over the answer.
        write_draw_response_in(&dir, Point::new(f64::NAN, 0.0));
        let after: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(dir.join("draw-response.json")).unwrap())
                .unwrap();
        assert_eq!(after["x"], 640.0);

        let _ = std::fs::remove_dir_all(&dir);
    }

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

    fn voice_status_with(
        capture: vikram_voice::StageStatus,
        asr: vikram_voice::StageStatus,
        tts: vikram_voice::StageStatus,
        playback: vikram_voice::StageStatus,
    ) -> vikram_voice::VoiceStatus {
        vikram_voice::VoiceStatus {
            enabled: true,
            degraded: false,
            notes: Vec::new(),
            capture,
            asr,
            tts,
            playback,
        }
    }

    fn ready_stage() -> vikram_voice::StageStatus {
        vikram_voice::StageStatus::Ready("ready".to_owned())
    }

    #[test]
    fn voice_hint_is_none_when_every_stage_is_ready() {
        let status = voice_status_with(ready_stage(), ready_stage(), ready_stage(), ready_stage());
        assert_eq!(voice_setup_hint(&status), None);
    }

    #[test]
    fn voice_hint_names_a_missing_asr_stage_and_the_setup_command() {
        let status = voice_status_with(
            ready_stage(),
            vikram_voice::StageStatus::Missing("no whisper model".to_owned()),
            ready_stage(),
            ready_stage(),
        );
        let hint = voice_setup_hint(&status).expect("a missing ASR stage earns a hint");
        assert!(hint.contains("asr: no whisper model"), "{hint}");
        assert!(hint.contains("`vikram voice setup`"), "{hint}");
        for stage in ["capture:", "tts:", "playback:"] {
            assert!(
                !hint.contains(stage),
                "only missing stages are named: {hint}"
            );
        }
    }

    #[test]
    fn voice_hint_names_a_missing_tts_stage_on_the_speaker_side() {
        let status = voice_status_with(
            ready_stage(),
            ready_stage(),
            vikram_voice::StageStatus::Missing("no piper voice".to_owned()),
            ready_stage(),
        );
        let hint = voice_setup_hint(&status).expect("a missing TTS stage earns a hint");
        assert!(hint.contains("tts: no piper voice"), "{hint}");
        assert!(hint.contains("`vikram voice setup`"), "{hint}");
        for stage in ["capture:", "asr:", "playback:"] {
            assert!(
                !hint.contains(stage),
                "only missing stages are named: {hint}"
            );
        }
    }

    #[test]
    fn voice_hint_names_every_missing_stage() {
        let status = voice_status_with(
            vikram_voice::StageStatus::Missing("no microphone".to_owned()),
            ready_stage(),
            ready_stage(),
            vikram_voice::StageStatus::Missing("no output device".to_owned()),
        );
        let hint = voice_setup_hint(&status).expect("missing stages earn a hint");
        assert!(hint.contains("capture: no microphone"), "{hint}");
        assert!(hint.contains("playback: no output device"), "{hint}");
        assert!(hint.contains("`vikram voice setup`"), "{hint}");
        let capture_at = hint.find("capture:").expect("capture is named");
        let playback_at = hint.find("playback:").expect("playback is named");
        assert!(capture_at < playback_at, "stages keep status order: {hint}");
    }

    #[test]
    fn voice_hint_is_none_for_degraded_stages() {
        // Degraded has a working fallback (the probe reports helper engines that way), so a
        // degraded stage is usable voice, not missing setup.
        let degraded = || vikram_voice::StageStatus::Degraded("fallback helper".to_owned());
        let status = voice_status_with(ready_stage(), degraded(), ready_stage(), ready_stage());
        assert_eq!(voice_setup_hint(&status), None);
        let status = voice_status_with(degraded(), degraded(), degraded(), degraded());
        assert_eq!(voice_setup_hint(&status), None);
    }

    #[test]
    fn voice_hint_is_none_for_disabled_stages() {
        // Disabled is not Missing: the companion forces voice on in memory (`voice_on`) and
        // probes with that forced config, so a stage the switches would turn on is judged by
        // its probe result rather than the saved switch. A Disabled stage in a constructed
        // status therefore never earns a setup hint on its own.
        let disabled = || vikram_voice::StageStatus::Disabled("off".to_owned());
        let status = voice_status_with(disabled(), disabled(), disabled(), disabled());
        assert_eq!(voice_setup_hint(&status), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_filler_is_due_once_after_a_slow_turn_starts() {
        let mut filler = Filler::default();
        assert!(!filler.due(10_000), "no turn, no filler");
        filler.on_user(1_000);
        assert!(!filler.due(1_000 + FILLER_DELAY_MS - 1), "too soon still");
        assert!(
            filler.due(1_000 + FILLER_DELAY_MS),
            "due once the delay passes"
        );
        filler.on_filler_spoken();
        assert!(
            !filler.due(1_000 + FILLER_DELAY_MS * 4),
            "one filler per turn, not a loop"
        );
        filler.on_reply();
        assert!(
            !filler.due(1_000 + FILLER_DELAY_MS * 8),
            "a reply spends the wait"
        );
        filler.on_user(50_000);
        assert!(
            filler.due(50_000 + FILLER_DELAY_MS),
            "the next turn earns its own filler"
        );
    }

    #[cfg(target_os = "linux")]
    fn wav_samples(wav: &[u8]) -> Vec<i16> {
        wav[44..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| i16::from_le_bytes(*pair))
            .collect()
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn chime_wav_writes_a_valid_22050hz_mono_pcm16_header() {
        let wav = chime_wav(&[(440.0, 100), (660.0, 50)]);
        // 100 ms + 50 ms at 22050 Hz, truncated per segment by integer ms math.
        let expected_samples = 2205 + 1102;
        assert_eq!(wav.len(), 44 + expected_samples * 2);
        assert_eq!(&wav[0..4], b"RIFF");
        assert_eq!(
            u32::from_le_bytes(wav[4..8].try_into().unwrap()) as usize,
            wav.len() - 8,
            "RIFF chunk size covers everything after itself"
        );
        assert_eq!(&wav[8..12], b"WAVE");
        assert_eq!(&wav[12..16], b"fmt ");
        assert_eq!(u32::from_le_bytes(wav[16..20].try_into().unwrap()), 16);
        assert_eq!(
            u16::from_le_bytes(wav[20..22].try_into().unwrap()),
            1,
            "PCM"
        );
        assert_eq!(
            u16::from_le_bytes(wav[22..24].try_into().unwrap()),
            1,
            "mono"
        );
        assert_eq!(
            u32::from_le_bytes(wav[24..28].try_into().unwrap()),
            22_050,
            "sample rate"
        );
        assert_eq!(
            u32::from_le_bytes(wav[28..32].try_into().unwrap()),
            44_100,
            "byte rate is rate * channels * bytes-per-sample"
        );
        assert_eq!(u16::from_le_bytes(wav[32..34].try_into().unwrap()), 2);
        assert_eq!(u16::from_le_bytes(wav[34..36].try_into().unwrap()), 16);
        assert_eq!(&wav[36..40], b"data");
        assert_eq!(
            u32::from_le_bytes(wav[40..44].try_into().unwrap()) as usize,
            expected_samples * 2,
            "data size matches the sample count"
        );
        assert_eq!(wav_samples(&wav).len(), expected_samples);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn chime_wav_with_no_notes_is_a_header_only_wav() {
        let wav = chime_wav(&[]);
        assert_eq!(wav.len(), 44);
        assert_eq!(&wav[0..4], b"RIFF");
        assert_eq!(u32::from_le_bytes(wav[4..8].try_into().unwrap()), 36);
        assert_eq!(u32::from_le_bytes(wav[40..44].try_into().unwrap()), 0);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn chime_wav_zero_and_non_finite_frequencies_are_silence_of_the_right_length() {
        for freq in [0.0f32, f32::NAN, f32::INFINITY] {
            let wav = chime_wav(&[(freq, 100)]);
            let samples = wav_samples(&wav);
            assert_eq!(samples.len(), 2205, "freq {freq} keeps its duration");
            assert!(
                samples.iter().all(|sample| *sample == 0),
                "freq {freq} renders silence, never a blown-up sine"
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn chime_wav_440hz_for_100ms_crosses_upward_about_44_times_bounded_and_click_free() {
        let wav = chime_wav(&[(440.0, 100)]);
        let samples = wav_samples(&wav);
        assert_eq!(samples.len(), 2205);
        let upward = samples
            .windows(2)
            .filter(|pair| pair[0] <= 0 && pair[1] > 0)
            .count();
        assert!(
            (40..=48).contains(&upward),
            "440 Hz for 100 ms is 44 upward zero crossings, got {upward}"
        );
        let peak = samples
            .iter()
            .map(|sample| sample.unsigned_abs())
            .max()
            .unwrap_or(0);
        assert!(peak > 5_000, "the tone is actually audible, peak {peak}");
        assert!(
            peak <= 12_000,
            "the tone leaves headroom instead of clipping at full scale, peak {peak}"
        );
        assert_eq!(samples[0], 0, "attack starts at silence");
        assert_eq!(*samples.last().unwrap(), 0, "release ends at silence");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn tone_due_allows_the_first_tone_then_at_most_one_per_interval() {
        assert_eq!(TONE_MIN_INTERVAL_MS, 1_500);
        assert!(tone_due(None, 0), "no tone yet is always due");
        assert!(tone_due(None, 123_456));
        assert!(!tone_due(Some(1_000), 1_000), "same instant is too soon");
        assert!(!tone_due(Some(1_000), 2_499), "1 ms early is too soon");
        assert!(
            tone_due(Some(1_000), 2_500),
            "exactly one interval later is due"
        );
        assert!(tone_due(Some(1_000), 60_000), "long after is due");
        assert!(
            !tone_due(Some(5_000), 4_000),
            "a backwards clock saturates instead of reading as long-overdue"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn tone_for_event_maps_only_the_act_events_to_a_tone() {
        type Outcome = vikram_runtime::types::TurnOutcome;
        type State = vikram_runtime::types::TurnState;
        let session = SessionId::new("ses_1");
        let finished = |outcome| EventKind::TurnFinished {
            session: session.clone(),
            turn: vikram_contracts::TurnId::new("turn_1"),
            state: State::Idle,
            outcome,
        };
        assert_eq!(
            tone_for_event(&finished(Outcome::Completed)),
            Some(SUCCESS_CHIME),
            "a completed turn chimes"
        );
        assert_eq!(
            tone_for_event(&finished(Outcome::Failed)),
            None,
            "a failed turn is not a success chime (its Error event buzzes)"
        );
        assert_eq!(
            tone_for_event(&EventKind::Error {
                text: "boom".to_owned()
            }),
            Some(ERROR_BUZZ)
        );
        let tool = |ok: bool| EventKind::ToolFinished {
            session: session.clone(),
            call: vikram_contracts::ToolCallId::new("call_1"),
            name: "shell.run".to_owned(),
            ok,
            summary: String::new(),
            content: String::new(),
            resource: String::new(),
            arguments: String::new(),
            cwd: String::new(),
            duration_ms: 1,
        };
        assert_eq!(tone_for_event(&tool(false)), Some(ERROR_BUZZ));
        assert_eq!(tone_for_event(&tool(true)), None, "a passing tool is quiet");
        assert_eq!(
            tone_for_event(&EventKind::ApprovalRequested(
                vikram_link::wire::ApprovalRow {
                    approval: vikram_contracts::ApprovalId::new("apr_1"),
                    session: session.clone(),
                    verb: "run".to_owned(),
                    resource: "ls".to_owned(),
                    reason: String::new(),
                    amendment: None,
                    preview: None,
                }
            )),
            Some(APPROVAL_PING)
        );
        assert_eq!(
            tone_for_event(&EventKind::Shutdown),
            None,
            "unrelated events stay silent"
        );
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

    #[test]
    fn wake_match_takes_the_remainder_after_the_wake_phrase() {
        assert_eq!(
            wake_match("Hey Vikram, what time is it", "vikram"),
            Some("what time is it".to_owned())
        );
        assert_eq!(
            wake_match("vikram what time is it", "vikram"),
            Some("what time is it".to_owned())
        );
        assert_eq!(
            wake_match("VIKRAM: what time is it?", "vikram"),
            Some("what time is it?".to_owned())
        );
        assert_eq!(
            wake_match("  ...hey vikram, hello there", "vikram"),
            Some("hello there".to_owned())
        );
        for greeting in ["hey vikram", "hi vikram", "ok vikram", "okay vikram"] {
            assert_eq!(
                wake_match(&format!("{greeting} do it"), "vikram"),
                Some("do it".to_owned()),
                "{greeting}"
            );
        }
        // A multi-word configured phrase is matched whole.
        assert_eq!(
            wake_match("assistant vikram, do it", "assistant vikram"),
            Some("do it".to_owned())
        );
    }

    #[test]
    fn wake_match_bare_wake_is_some_and_empty() {
        assert_eq!(wake_match("vikram", "vikram"), Some(String::new()));
        assert_eq!(wake_match("hey vikram", "vikram"), Some(String::new()));
        assert_eq!(wake_match("  Vikram.  ", "vikram"), Some(String::new()));
    }

    #[test]
    fn wake_match_requires_whole_words_at_the_start() {
        assert_eq!(wake_match("what time is it vikram", "vikram"), None);
        assert_eq!(wake_match("hey viking", "vikram"), None);
        // Not a prefix match leaving "ji ...": the boundary is after the word.
        assert_eq!(wake_match("vikramji hello", "vikram"), None);
        assert_eq!(wake_match("hey vikramji hello", "vikram"), None);
        assert_eq!(wake_match("vikramji", "vikram"), None);
        assert_eq!(wake_match("hey there vikram", "vikram"), None);
        assert_eq!(wake_match("hey", "vikram"), None);
        assert_eq!(wake_match("", "vikram"), None);
        assert_eq!(wake_match("   ", "vikram"), None);
    }

    #[test]
    fn wake_match_never_matches_an_empty_wake_word() {
        assert_eq!(wake_match("vikram hello", ""), None);
        assert_eq!(wake_match("vikram hello", "   "), None);
        assert_eq!(wake_match("hey vikram hello", ""), None);
    }

    #[test]
    fn wake_gate_when_disabled_submits_as_is() {
        let mut awake = false;
        assert_eq!(
            wake_gate("hello there", false, "vikram", &mut awake, false),
            WakeDecision::Submit("hello there".to_owned())
        );
        assert!(!awake);
        // Even a wake-prefixed utterance is the operator's text when the gate is off.
        assert_eq!(
            wake_gate("vikram hello", false, "vikram", &mut awake, false),
            WakeDecision::Submit("vikram hello".to_owned())
        );
        assert!(!awake);
        // The mid-take latch is ignored when the gate is off: still the identity.
        assert_eq!(
            wake_gate("vikram hello", false, "vikram", &mut awake, true),
            WakeDecision::Submit("vikram hello".to_owned())
        );
        assert!(!awake);
    }

    #[test]
    fn wake_gate_drops_unaddressed_speech_and_submits_the_remainder() {
        let mut awake = false;
        assert_eq!(
            wake_gate("hello there", true, "vikram", &mut awake, false),
            WakeDecision::Drop
        );
        assert!(!awake);
        assert_eq!(
            wake_gate(
                "hey vikram, what time is it",
                true,
                "vikram",
                &mut awake,
                false
            ),
            WakeDecision::Submit("what time is it".to_owned())
        );
        assert!(!awake, "a wake with a remainder does not stay armed");
    }

    #[test]
    fn wake_gate_bare_wake_arms_exactly_the_next_take() {
        let mut awake = false;
        assert_eq!(
            wake_gate("hey vikram", true, "vikram", &mut awake, false),
            WakeDecision::ArmAwake
        );
        assert!(awake);
        assert_eq!(
            wake_gate("what time is it", true, "vikram", &mut awake, false),
            WakeDecision::Submit("what time is it".to_owned())
        );
        assert!(!awake, "the one-shot flag clears after one submit");
        assert_eq!(
            wake_gate("and tomorrow", true, "vikram", &mut awake, false),
            WakeDecision::Drop,
            "speech after that take is unaddressed again"
        );
    }

    #[test]
    fn wake_gate_rearms_on_a_bare_wake_and_clears_on_a_woken_remainder() {
        let mut awake = true;
        assert_eq!(
            wake_gate("vikram", true, "vikram", &mut awake, false),
            WakeDecision::ArmAwake
        );
        assert!(
            awake,
            "a bare wake while awake stays armed, submitting nothing"
        );
        assert_eq!(
            wake_gate("vikram do it", true, "vikram", &mut awake, false),
            WakeDecision::Submit("do it".to_owned())
        );
        assert!(!awake);
    }

    #[test]
    fn wake_gate_never_opens_for_a_blank_wake_word() {
        let mut awake = false;
        assert_eq!(
            wake_gate("vikram hello", true, "  ", &mut awake, false),
            WakeDecision::Drop
        );
        assert!(!awake);
    }

    #[test]
    fn wake_gate_midtake_woke_submits_the_plain_final_as_is() {
        // A partial during this take matched the wake phrase, but the final ASR
        // dropped the greeting: the full final text is the operator's turn.
        let mut awake = false;
        assert_eq!(
            wake_gate("what time is it", true, "vikram", &mut awake, true),
            WakeDecision::Submit("what time is it".to_owned())
        );
        assert!(!awake, "a mid-take submit spends the one-shot flag");
        // Also spends a previously armed flag, exactly like an armed submit.
        let mut awake = true;
        assert_eq!(
            wake_gate("what time is it", true, "vikram", &mut awake, true),
            WakeDecision::Submit("what time is it".to_owned())
        );
        assert!(!awake);
    }

    #[test]
    fn wake_gate_midtake_woke_lets_a_wake_prefixed_final_win() {
        // The final text still carries the wake phrase, so its remainder is
        // submitted — the final match takes precedence over the latch.
        let mut awake = false;
        assert_eq!(
            wake_gate(
                "hey vikram, what time is it",
                true,
                "vikram",
                &mut awake,
                true
            ),
            WakeDecision::Submit("what time is it".to_owned())
        );
        assert!(!awake);
    }

    #[test]
    fn wake_gate_without_midtake_woke_still_drops_plain_unarmed_speech() {
        let mut awake = false;
        assert_eq!(
            wake_gate("what time is it", true, "vikram", &mut awake, false),
            WakeDecision::Drop
        );
        assert!(!awake);
    }

    #[test]
    fn wake_gate_bare_final_with_midtake_woke_arms_not_submits_empty() {
        // Pinned: the final-match branch takes precedence over the latch, so a
        // bare final wake phrase arms the next take instead of submitting "".
        let mut awake = false;
        assert_eq!(
            wake_gate("hey vikram", true, "vikram", &mut awake, true),
            WakeDecision::ArmAwake
        );
        assert!(awake);
    }

    #[test]
    fn ptt_take_bypasses_the_wake_gate_when_armed_or_latched() {
        assert!(ptt_take(true, false), "armed between takes submits as-is");
        assert!(ptt_take(false, true), "latched mid-take submits as-is");
        assert!(ptt_take(true, true));
        assert!(
            !ptt_take(false, false),
            "neither goes through the wake gate"
        );
    }

    #[test]
    fn live_window_open_only_for_a_question_inside_the_window() {
        let end = std::time::Instant::now();
        assert_eq!(LIVE_WINDOW, Duration::from_secs(60), "the 60s idle window");
        assert!(!live_window_open(None, end), "no reply recorded, no window");
        assert!(
            live_window_open(Some((end, true)), end),
            "a question reply that just ended opens the window"
        );
        assert!(
            live_window_open(
                Some((end, true)),
                end + LIVE_WINDOW - Duration::from_millis(1)
            ),
            "still inside the window"
        );
        assert!(
            !live_window_open(Some((end, true)), end + LIVE_WINDOW),
            "exactly at the window boundary the window is closed: now-end < window"
        );
        assert!(
            !live_window_open(
                Some((end, true)),
                end + LIVE_WINDOW + Duration::from_secs(1)
            ),
            "past the window it is closed"
        );
        assert!(
            !live_window_open(Some((end, false)), end),
            "a non-question reply never opens the window"
        );
        assert!(
            !live_window_open(
                Some((end, false)),
                end + LIVE_WINDOW - Duration::from_millis(1)
            ),
            "a non-question reply stays closed inside the window too"
        );
        // Clock skew: an end stamped in the future saturates to zero elapsed,
        // so it reads as just-ended rather than panicking or wrapping.
        let future = end + Duration::from_secs(10);
        assert!(
            live_window_open(Some((future, true)), end),
            "a future question end saturates to zero elapsed and is open"
        );
        assert!(
            !live_window_open(Some((future, false)), end),
            "a future non-question end is still not a question"
        );
    }

    #[test]
    fn ends_with_question_uses_the_last_non_space_char() {
        assert!(ends_with_question("Ready?"));
        assert!(ends_with_question("Ready?  \n\t"));
        assert!(!ends_with_question("Ready."));
        assert!(
            ends_with_question("Ready? "),
            "trailing space is not the last char"
        );
        assert!(!ends_with_question(""));
        assert!(!ends_with_question("   \n"));
    }

    #[test]
    fn live_window_bypasses_the_gate_only_for_a_real_followup() {
        let end = std::time::Instant::now();
        let recorded = Some((end, true));
        assert!(
            live_window_bypasses_gate("yes please", true, "vikram", recorded, end),
            "a plain follow-up inside a question window submits as-is"
        );
        assert!(
            !live_window_bypasses_gate("vikram", true, "vikram", recorded, end),
            "a bare wake phrase still arms via the wake gate, even inside the window"
        );
        assert!(
            live_window_bypasses_gate("vikram yes please", true, "vikram", recorded, end),
            "a wake-prefixed follow-up is a real submit, not a bare arm"
        );
        assert!(
            !live_window_bypasses_gate("yes please", false, "vikram", recorded, end),
            "with the wake gate off the window is irrelevant: everything submits anyway"
        );
        assert!(
            !live_window_bypasses_gate("yes please", true, "vikram", Some((end, false)), end),
            "a non-question reply opens no bypass"
        );
        assert!(
            !live_window_bypasses_gate("yes please", true, "vikram", recorded, end + LIVE_WINDOW),
            "an expired window opens no bypass"
        );
        assert!(
            !live_window_bypasses_gate("yes please", true, "vikram", None, end),
            "no recorded reply opens no bypass"
        );
    }

    #[test]
    fn talk_reply_toggles_and_answers_unknown_lines() {
        assert_eq!(talk_reply("toggle\n", false), ("armed\n".to_owned(), true));
        assert_eq!(
            talk_reply("toggle\n", true),
            ("disarmed\n".to_owned(), false)
        );
        assert_eq!(
            talk_reply("  toggle \r\n", false),
            ("armed\n".to_owned(), true),
            "surrounding whitespace and CRLF are not part of the command"
        );
        assert_eq!(talk_reply("hello\n", false), ("?\n".to_owned(), false));
        assert_eq!(talk_reply("hello\n", true), ("?\n".to_owned(), true));
        assert_eq!(talk_reply("", true), ("?\n".to_owned(), true));
        assert_eq!(talk_reply("\n", false), ("?\n".to_owned(), false));
    }

    #[test]
    fn tray_action_ids_round_trip_and_unknown_ids_name_nothing() {
        let mut ids = Vec::new();
        for action in TrayAction::ALL {
            assert_eq!(
                TrayAction::from_id(action.id()),
                Some(action),
                "{}",
                action.id()
            );
            ids.push(action.id());
        }
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), 3, "every menu item carries its own id");
        assert_eq!(TrayAction::from_id(" quit \n"), Some(TrayAction::Quit));
        for unknown in ["", "Show", "SHOW", "show sphere", "exit", "toggle"] {
            assert_eq!(TrayAction::from_id(unknown), None, "{unknown:?}");
        }
    }

    #[test]
    fn tray_menu_enables_only_the_meaningful_visibility_row() {
        let shown = tray_menu(true);
        assert_eq!(
            shown.map(|item| (item.action, item.label, item.enabled)),
            [
                (TrayAction::Show, "Show sphere", false),
                (TrayAction::Hide, "Hide sphere", true),
                (TrayAction::Quit, "Quit", true),
            ],
            "already shown: Hide is the pick, Quit always works"
        );
        let hidden = tray_menu(false);
        assert_eq!(
            hidden.map(|item| (item.action, item.enabled)),
            [
                (TrayAction::Show, true),
                (TrayAction::Hide, false),
                (TrayAction::Quit, true),
            ],
            "hidden: Show is the pick, Quit always works"
        );
        for item in shown.into_iter().chain(hidden) {
            assert_eq!(
                TrayAction::from_id(item.action.id()),
                Some(item.action),
                "every row's id names its action"
            );
        }
    }

    #[test]
    fn tray_icon_is_a_gold_disc_on_transparency() {
        assert_eq!(tray_icon_argb(0), (0, 0, Vec::new()));

        let (width, height, data) = tray_icon_argb(32);
        assert_eq!((width, height), (32, 32));
        assert_eq!(data.len(), 32 * 32 * 4, "one ARGB32 pixel per cell");
        let pixel = |x: usize, y: usize| {
            let at = (y * 32 + x) * 4;
            [data[at], data[at + 1], data[at + 2], data[at + 3]]
        };
        assert_eq!(
            pixel(15, 15),
            [0xFF, 0xD9, 0xA4, 0x41],
            "the centre is opaque gold"
        );
        assert_eq!(
            pixel(16, 16),
            [0xFF, 0xD9, 0xA4, 0x41],
            "and so is its neighbour"
        );
        assert_eq!(pixel(0, 0), [0, 0, 0, 0], "the corners stay transparent");
        assert_eq!(pixel(31, 0), [0, 0, 0, 0]);
        assert_eq!(pixel(0, 31), [0, 0, 0, 0]);
        assert_eq!(pixel(31, 31), [0, 0, 0, 0]);

        let (width, height, data) = tray_icon_argb(1);
        assert_eq!((width, height), (1, 1));
        assert_eq!(data, vec![0xFF, 0xD9, 0xA4, 0x41], "a 1px icon is all disc");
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

    #[cfg(target_os = "linux")]
    #[test]
    fn speaker_turn_state_streams_sentences_flushes_remainder_and_resets_on_cancel() {
        let mut state = SpeakerTurnState::new();
        assert_eq!(state.duplex.phase(), vikram_voice::DuplexPhase::Idle);

        state.on_turn_start();
        assert_eq!(state.duplex.phase(), vikram_voice::DuplexPhase::Thinking);

        // Partial delta below min_chars / without terminal punctuation stays buffered.
        assert!(state.on_delta("First complete sentence").is_empty());
        let chunks = state.on_delta(". Trailing fragment");
        assert_eq!(chunks, vec!["First complete sentence."]);

        state.begin_speaking();
        assert_eq!(state.duplex.phase(), vikram_voice::DuplexPhase::Speaking);
        state.on_spoken("First complete sentence.");

        // MessageCommitted after streaming only flushes the trailing fragment, never re-speaking.
        let committed = state.on_message_committed("First complete sentence. Trailing fragment");
        assert_eq!(committed, vec!["Trailing fragment"]);
        assert!(state.flush_turn_end().is_none());

        state.finish_turn();
        assert_eq!(state.duplex.phase(), vikram_voice::DuplexPhase::Listening);

        // Non-streamed MessageCommitted speaks the full committed message.
        state.on_turn_start();
        let unstreamed = state.on_message_committed("Hello without deltas.");
        assert_eq!(unstreamed, vec!["Hello without deltas."]);

        // StreamReset clears buffered text.
        state.on_turn_start();
        assert!(state.on_delta("Discarded partial").is_empty());
        state.on_stream_reset();
        assert!(state.flush_turn_end().is_none());

        // Barge-in / cancellation clears buffer, transitions to Listening, and ignores later deltas.
        state.on_turn_start();
        assert!(state.on_delta("Interrupted partial").is_empty());
        state.begin_speaking();
        state.on_cancelled();
        assert_eq!(state.duplex.phase(), vikram_voice::DuplexPhase::Listening);
        assert!(state.on_delta(" should not speak.").is_empty());
        assert!(state.flush_turn_end().is_none());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn speaker_turn_state_flushes_remainder_on_turn_end_without_commit() {
        let mut state = SpeakerTurnState::new();
        state.on_turn_start();
        assert!(state.on_delta("Short trailing clause").is_empty());
        assert_eq!(
            state.flush_turn_end(),
            Some("Short trailing clause".to_string())
        );
        assert!(state.flush_turn_end().is_none());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn eot_tracker_fast_endpoints_and_holds_incomplete_pauses_until_continuation() {
        let mut tracker = EotTracker::new(0.01);
        let t0 = std::time::Instant::now();

        // Simulate 300ms of speech + 260ms of silence on a complete question.
        tracker.begin_take();
        assert!(!tracker.on_level(0.05, t0));
        assert!(!tracker.on_level(0.05, t0 + Duration::from_millis(300)));
        tracker.on_partial("What time is it?");
        assert!(!tracker.on_level(0.001, t0 + Duration::from_millis(560)));
        assert_eq!(
            tracker.on_final_take("What time is it?", t0 + Duration::from_millis(560)),
            Some("What time is it?".to_string())
        );

        // Simulate mid-sentence pause: "I want to" with 800ms silence (< max_hold 1400ms) holds.
        let t1 = t0 + Duration::from_secs(2);
        tracker.begin_take();
        assert!(!tracker.on_level(0.05, t1));
        assert!(!tracker.on_level(0.05, t1 + Duration::from_millis(300)));
        tracker.on_partial("I want to");
        assert!(!tracker.on_level(0.001, t1 + Duration::from_millis(1100)));
        assert_eq!(
            tracker.on_final_take("I want to", t1 + Duration::from_millis(1100)),
            None
        );

        // Continuation arrives and completes the sentence.
        let t2 = t1 + Duration::from_millis(1300);
        tracker.begin_take();
        assert!(!tracker.on_level(0.05, t2));
        assert!(!tracker.on_level(0.05, t2 + Duration::from_millis(300)));
        assert!(!tracker.on_level(0.001, t2 + Duration::from_millis(600)));
        assert_eq!(
            tracker.on_final_take("check the logs.", t2 + Duration::from_millis(600)),
            Some("I want to check the logs.".to_string())
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn eot_tracker_dispatches_held_utterance_at_max_hold_and_drops_brief_noise() {
        let mut tracker = EotTracker::new(0.01);
        let t0 = std::time::Instant::now();

        // Brief noise below min_speech_ms (180ms) is dropped rather than held.
        tracker.begin_take();
        assert!(!tracker.on_level(0.05, t0));
        assert!(!tracker.on_level(0.05, t0 + Duration::from_millis(50)));
        assert!(!tracker.on_level(0.001, t0 + Duration::from_millis(500)));
        assert_eq!(
            tracker.on_final_take("uh", t0 + Duration::from_millis(500)),
            None
        );
        assert_eq!(tracker.take_held_on_timeout(), None);

        // Real speech with incomplete trailing word is held, then released at max_hold_silence_ms.
        let t1 = t0 + Duration::from_secs(2);
        tracker.begin_take();
        assert!(!tracker.on_level(0.05, t1));
        assert!(!tracker.on_level(0.05, t1 + Duration::from_millis(300)));
        assert!(!tracker.on_level(0.001, t1 + Duration::from_millis(1100)));
        let held_at = t1 + Duration::from_millis(1100);
        assert_eq!(tracker.on_final_take("Tell me about the", held_at), None);

        tracker.begin_take();
        assert!(!tracker.on_level(0.001, held_at + Duration::from_millis(500)));
        assert!(tracker.on_level(0.001, held_at + Duration::from_millis(1400)));
        assert_eq!(
            tracker.take_held_on_timeout(),
            Some("Tell me about the".to_string())
        );

        // PTT flush_or_join immediately returns combined text.
        tracker.begin_take();
        assert!(!tracker.on_level(0.05, t1 + Duration::from_secs(5)));
        assert!(!tracker.on_level(
            0.05,
            t1 + Duration::from_secs(5) + Duration::from_millis(300)
        ));
        assert_eq!(
            tracker.on_final_take("Wait", t1 + Duration::from_secs(6)),
            None
        );
        assert_eq!(
            tracker.flush_or_join("never mind"),
            Some("Wait never mind".to_string())
        );
    }
}
