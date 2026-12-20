//! The Wayland host: one layer-shell surface, `wl_shm` buffers, a 60 fps timer, and a pointer that
//! can drag the sphere.

use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::time::{Duration, Instant};

use calloop::EventLoop;
use calloop::channel;
use calloop::timer::{TimeoutAction, Timer};
use smithay_client_toolkit::compositor::{CompositorHandler, CompositorState, Region};
use smithay_client_toolkit::output::{OutputHandler, OutputState};
use smithay_client_toolkit::reexports::calloop_wayland_source::WaylandSource;
use smithay_client_toolkit::reexports::client::globals::registry_queue_init;
use smithay_client_toolkit::reexports::client::protocol::{
    wl_keyboard, wl_output, wl_pointer, wl_seat, wl_shm, wl_surface,
};
use smithay_client_toolkit::reexports::client::{Connection, QueueHandle};
use smithay_client_toolkit::registry::{ProvidesRegistryState, RegistryState};
use smithay_client_toolkit::seat::keyboard::{
    KeyEvent, KeyboardHandler, Keysym, Modifiers, RawModifiers,
};
use smithay_client_toolkit::seat::pointer::{
    BTN_LEFT, BTN_RIGHT, PointerEvent, PointerEventKind, PointerHandler,
};
use smithay_client_toolkit::seat::{Capability, SeatHandler, SeatState};
use smithay_client_toolkit::shell::WaylandSurface;
use smithay_client_toolkit::shell::wlr_layer::{
    Anchor, KeyboardInteractivity, Layer, LayerShell, LayerShellHandler, LayerSurface,
    LayerSurfaceConfigure,
};
use smithay_client_toolkit::shm::slot::{Buffer, SlotPool};
use smithay_client_toolkit::shm::{Shm, ShmHandler};
use smithay_client_toolkit::{
    delegate_compositor, delegate_keyboard, delegate_layer, delegate_output, delegate_pointer,
    delegate_registry, delegate_seat, delegate_shm, registry_handlers,
};
use vikram_companion::{CompanionState, Emote, Form, Frame, Look, Mood, Size};
use vikram_link::wire::{ApprovalRow, EventKind, WireEvent};

use crate::buffer;
use crate::drag::{self, Clicks, Drag};
use crate::hypr::{Availability, CursorTracker, Hyprland, TrackingMode};
use crate::instance;
use crate::layout::{self, Config, Point, Rect, SideMemory};
use crate::mode::Mode;
use crate::pin;
use crate::presence::{self, Entrance, Presence};
use crate::spring::Spring;
use crate::voice::VoiceLevels;
use crate::{bridge, layout_for, panel, sphere_cell_px, sphere_radius, window_side};

/// The layer-shell namespace: what `hyprctl layers` shows.
pub const NAMESPACE: &str = "vikram-companion";

/// 60 fps.
pub const FRAME_INTERVAL: Duration = Duration::from_micros(16_667);

/// Ambient idle cadence when the sphere is visible and settled (10 fps).
pub const IDLE_FRAME_INTERVAL: Duration = Duration::from_millis(100);

/// Cheap cursor-change poll cadence when settled idle in cursor-follow mode (~30 Hz).
pub const IDLE_CURSOR_POLL_INTERVAL: Duration = Duration::from_millis(33);

/// Slow timer cadence while the presence is hidden and blanked (4 Hz).
pub const HIDDEN_POLL_INTERVAL: Duration = Duration::from_millis(250);

/// Buffers in flight; enough that the compositor always has one free.
const BUFFER_RING: usize = 3;

/// How long cursor mode waits for a first pointer position before it complains and docks.
const CURSOR_GRACE: Duration = Duration::from_millis(750);

/// How long the compositor has to send its first configure and its output geometry.
const OUTPUT_GRACE: Duration = Duration::from_secs(2);

/// How long a layer `closed` (with a `--output` selector) waits for the matching
/// `output_destroyed` to turn it into a move, before it is the old unconditional exit. The
/// two events are sent back to back, so this only covers a queue split across reads.
const CLOSED_MOVE_GRACE: Duration = Duration::from_millis(250);

/// How often the in-process forwarder looks up from its channel to check whether it should stop.
const BUS_POLL: Duration = Duration::from_millis(100);

/// The proximity menu: two honest actions. Approval rows join it when an approval is pending.
const MENU_ROWS: [&str; 2] = ["Type a message", "Stop turn"];
/// While a reply is being read aloud the stop row says so: Stop then also hushes the speech,
/// which is the barge-in a tap on the sphere can honestly offer (the microphone cannot tell
/// the operator's voice from the reply echoing off the room).
const MENU_ROWS_SPEAKING: [&str; 2] = ["Type a message", "Stop turn & speech"];

/// The rows for the current state. Four at most, the panel's hit-rect cap: an approval replaces
/// the ordinary actions rather than growing past it, and Ask about area joins only in the
/// capture branch beside Look — both need a screenshot, so both hide without `grim`.
fn menu_rows_for(pending: bool, capture: bool, speaking: bool) -> &'static [&'static str] {
    if pending {
        if speaking {
            &["Allow", "Deny", "Stop turn & speech"]
        } else {
            &["Allow", "Deny", "Stop turn"]
        }
    } else if capture {
        if speaking {
            &[
                "Type a message",
                "Look at screen",
                "Ask about area",
                "Stop turn & speech",
            ]
        } else {
            &[
                "Type a message",
                "Look at screen",
                "Ask about area",
                "Stop turn",
            ]
        }
    } else if speaking {
        &MENU_ROWS_SPEAKING
    } else {
        &MENU_ROWS
    }
}

/// What the bubble says while an approval waits: the verb, what it would act on, and why it
/// asked — the three facts a decision needs, which the menu title (one short line) cannot
/// carry. Shown whole and at once: a waiting approval is not a caption to type out.
fn approval_caption(row: &ApprovalRow) -> String {
    format!("{}\n{}\n{}", row.verb, row.resource, row.reason)
}

/// The smallest box, in panel pixels, a draw-to-talk stroke must span in both dimensions
/// before it counts as circling an area rather than a tap.
const ASK_AREA_MIN_PX: f64 = 8.0;

/// The box a stroke circles, in panel pixels: the extremes of its points, when there are at
/// least two points and the box is at least `min_size` wide and tall. A tap, a dot, or a wiggle
/// smaller than the minimum is `None` — the caller cancels draw mode without asking.
fn stroke_rect(points: &[(f64, f64)], min_size: f64) -> Option<Rect> {
    if points.len() < 2 {
        return None;
    }
    let mut points_iter = points.iter();
    let (mut min_x, mut min_y) = *points_iter.next()?;
    let (mut max_x, mut max_y) = (min_x, min_y);
    for (x, y) in points_iter {
        min_x = min_x.min(*x);
        min_y = min_y.min(*y);
        max_x = max_x.max(*x);
        max_y = max_y.max(*y);
    }
    let (w, h) = (max_x - min_x, max_y - min_y);
    if w >= min_size && h >= min_size {
        Some(Rect::new(min_x, min_y, w, h))
    } else {
        None
    }
}

/// The asked-about area in GLOBAL logical pixels: the stroke's panel-local box shifted by the
/// panel's own top-left (`window`). This is exactly the geometry `grim -g "x,y wxh"` consumes,
/// so the runtime slice that screenshots the area needs no further offset arithmetic.
fn ask_area_rect(window: Rect, points: &[(f64, f64)], min_size: f64) -> Option<Rect> {
    stroke_rect(points, min_size)
        .map(|local| Rect::new(window.x + local.x, window.y + local.y, local.w, local.h))
}

/// How close, in global logical pixels, a click must land to any of the agent's marks to count
/// as the walkthrough answer.
const DRAW_CLICK_RADIUS_PX: f64 = 48.0;

/// Whether `point` (global) is within `radius` of any mark in `ink` (global). A non-finite
/// point or mark is never near: its distance is NaN, which compares false.
fn near_ink(point: Point, ink: &[Point], radius: f64) -> bool {
    ink.iter()
        .any(|mark| (point.x - mark.x).hypot(point.y - mark.y) <= radius)
}

/// The walkthrough answer a release earns, if any: a click that never travelled, outside the
/// operator's own draw-to-talk mode, landing near a standing agent mark. `click` is global.
fn draw_clicked_point(click: Point, ink: &[Point], moved: bool, drawing: bool) -> Option<Point> {
    if moved || drawing {
        return None;
    }
    near_ink(click, ink, DRAW_CLICK_RADIUS_PX).then_some(click)
}

/// A command the sphere can send back to the runtime it is attached to. No `Eq`: an
/// [`Control::AskArea`] rect carries `f64`s.
#[derive(Clone, Debug, PartialEq)]
pub enum Control {
    /// A typed line from the composer.
    Submit(String),
    /// Stop the current turn.
    Stop,
    /// Capture the screen once and ask the runtime about it.
    Look,
    /// Answer a waiting approval.
    Approval { id: String, allow: bool },
    /// The operator circled an area to ask about: `rect` is in global logical pixels (the
    /// panel's top-left plus the stroke's panel-local box), ready for `grim -g`.
    AskArea { rect: Rect },
    /// The operator clicked near the agent's drawn marks while a `draw` walkthrough waits:
    /// `point` is in global logical pixels. Only clicks the overlay itself receives (its
    /// input region) can produce this; a click on the application underneath never arrives.
    DrawClicked { point: Point },
}

/// Where the face's events come from.
///
/// Both arms end at the same calloop channel and the same handler, so a mood, a bubble, a
/// reaction and a closed feed behave identically whichever one was chosen. What differs is what it
/// takes to reach the events: a URL and a socket, or nothing at all.
#[derive(Debug)]
pub enum Source {
    /// A link server's `/events` stream, followed by [`bridge::Link`]: backoff, redaction, and the
    /// `VIKRAM_LINK_TOKEN` query the server authenticates.
    Link(String),
    /// A V3 Gateway v2 `/v2/events` SSE stream, followed by [`crate::gateway_v2::GatewayV2`].
    GatewayV2(String),
    /// The same [`WireEvent`]s from this process's own runtime bus, already projected: no port, no
    /// token, no URL parsing, and no reconnect.
    Channel(Receiver<WireEvent>),
}

/// A command from the host's other surfaces into the overlay: the tray's Show/Hide/Quit.
/// The reverse direction of [`Spec::control`] (which carries what the sphere sends back):
/// this one carries what the operator asks of the sphere from outside it. Forwarded into
/// the event loop on its own channel by a thread mirroring [`Bus`], so Show/Hide/Quit read
/// exactly like feed events from the loop's point of view.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OverlayCmd {
    /// Bring the sphere back (clearing a tray Hide; a no-op wake otherwise).
    Show,
    /// Put the sphere away until Show: no event or busy clock wakes it while held.
    Hide,
    /// End the run: the event loop stops and the host reports as usual.
    Quit,
}

/// What to draw and for how long.
#[derive(Debug)]
pub struct Spec {
    pub mode: Mode,
    /// Where the events come from: a followed server, or this process's own bus.
    pub source: Source,
    pub exit_after: Option<Duration>,
    /// The entrance played once on the first frame, and again on every wake.
    pub entrance: Entrance,
    pub unit: f32,
    /// The window's side in logical pixels, when one was asked for. Not the body's scale:
    /// that is `body_size` below, and the frame stays globe-sized whichever body is drawn.
    pub size: Option<u32>,
    /// Which body is drawn inside the frame. This is the form, not the placement: `mode`
    /// above still decides where the frame lives.
    pub form: Form,
    /// Palette look for the drawn body and its panels.
    pub look: Look,
    /// The body's scale inside the frame (`--small`): the renderer enum itself, so the
    /// overlay cannot drift from the drawing. Named apart from the window `size` above.
    pub body_size: Size,
    /// Forget the saved pin: delete the file and dock bottom-right.
    pub reset_pin: bool,
    /// Fade the sphere away when nothing has happened for [`presence::IDLE_AFTER`]. Off by
    /// default: a sphere the user asked for stays where they put it.
    pub auto_hide: bool,
    /// The voice envelopes, when the host owns the audio in this process (`vikram companion`).
    /// `None` is silence: the standalone binary has no microphone and no speaker, so its levels
    /// stay at zero and the sphere draws exactly what it always did.
    pub voice: Option<Arc<VoiceLevels>>,
    /// The way back to the runtime: typed text, Stop and Look. `None` is a read-only face (the
    /// standalone overlay and a `--connect` run have no runtime in this process).
    pub control: Option<Sender<Control>>,
    /// Whether this host can capture the screen (`grim` is on `PATH`). The Look row is hidden
    /// when it is false rather than offering an action that cannot work.
    pub capture: bool,
    /// Where the web interface lives, when the host runs one (`vikram web`): a bubble click
    /// that cannot focus a terminal window opens this in the browser instead of spawning a
    /// new terminal. `None` keeps the spawn fallback.
    pub web_url: Option<String>,
    /// Commands from the host's tray (Show/Hide/Quit), forwarded into the event loop.
    /// `None` is a sphere nobody outside can put away: the standalone binary's behaviour.
    pub commands: Option<Receiver<OverlayCmd>>,
}

/// What actually happened, for the caller to report.
#[derive(Clone, Debug)]
pub struct Report {
    pub frames: u64,
    pub cache_misses: u64,
    /// The panel's box: the sphere's corner, plus the room the bubble and card take above it.
    pub window: Rect,
    pub mode: Mode,
    pub cursor: Availability,
    pub output: String,
    /// The regions this build hit-tests, in the panel's own pixels — which are the layer
    /// surface's coordinates. Only the sphere is in the input region; the rest is recorded.
    pub hits: panel::Hits,
    /// The sphere's centre when the run ended: the pin that a drag last wrote, if any.
    pub pinned: Option<Point>,
}

/// The overlay could not exist.
#[derive(Debug)]
pub enum OverlayError {
    /// No Wayland connection at all.
    NoCompositor(String),
    /// `zwlr_layer_shell_v1` is not offered.
    NoLayerShell(String),
    /// Another protocol object is missing.
    MissingGlobal(String),
    /// Shared memory is unusable.
    Shm(String),
    /// The surface or the event loop failed.
    Protocol(String),
}

impl fmt::Display for OverlayError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            OverlayError::NoCompositor(reason) => write!(f, "no Wayland compositor: {reason}"),
            OverlayError::NoLayerShell(reason) => write!(f, "{reason}"),
            OverlayError::MissingGlobal(reason) => write!(f, "{reason}"),
            OverlayError::Shm(reason) => write!(f, "shared memory is unusable: {reason}"),
            OverlayError::Protocol(reason) => write!(f, "surface error: {reason}"),
        }
    }
}

impl std::error::Error for OverlayError {}

/// Run the overlay until `spec.exit_after` elapses, the compositor closes the surface, or
/// something breaks.
pub fn run(spec: Spec) -> Result<Report, OverlayError> {
    let connection = Connection::connect_to_env().map_err(|error| {
        OverlayError::NoCompositor(format!(
            "cannot open the Wayland socket ({error}); WAYLAND_DISPLAY={:?}, XDG_RUNTIME_DIR={:?}",
            std::env::var("WAYLAND_DISPLAY").ok(),
            std::env::var("XDG_RUNTIME_DIR").ok()
        ))
    })?;

    let (globals, mut event_queue) = registry_queue_init(&connection).map_err(|error| {
        OverlayError::NoCompositor(format!(
            "cannot enumerate the compositor's globals: {error}"
        ))
    })?;
    let qh = event_queue.handle();

    let compositor = CompositorState::bind(&globals, &qh).map_err(|error| {
        OverlayError::MissingGlobal(format!("the compositor offers no wl_compositor ({error})"))
    })?;
    let layer_shell = LayerShell::bind(&globals, &qh).map_err(|error| {
        OverlayError::NoLayerShell(format!(
            "the compositor does not offer zwlr_layer_shell_v1 (wlr-layer-shell), so a floating \
             overlay cannot exist here: {error}. Nothing was drawn. The alternatives on this \
             machine are a gtk4-layer-shell client (the same protocol, via libgtk-4) or an \
             XWayland override-redirect window."
        ))
    })?;
    let shm = Shm::bind(&globals, &qh).map_err(|error| {
        OverlayError::MissingGlobal(format!("the compositor offers no wl_shm ({error})"))
    })?;
    // The advertised format list is filled by `wl_shm.format` events, so it is still empty until
    // the first dispatch; only a list that exists and lacks ARGB8888 is a real refusal.
    let formats = shm.formats();
    if !formats.is_empty() && !formats.contains(&wl_shm::Format::Argb8888) {
        return Err(OverlayError::Shm(format!(
            "the compositor does not advertise WL_SHM_FORMAT_ARGB8888; it offers {formats:?}"
        )));
    }
    // A seat is what a pointer arrives on. Without one the sphere still draws; it just cannot be
    // dragged, and the input region stays empty so a click on the sphere still lands on whatever is
    // underneath instead of on a drag that can never happen.
    let seat_state = SeatState::new(&globals, &qh);

    let side = window_side(spec.unit, spec.size);
    let panel_size = panel::panel_size(side);
    let config = layout_for(spec.unit, spec.size);
    // Checked: a panel whose buffers do not fit in a `usize` is refused, not wrapped around into a
    // tiny allocation that the compositor would then be asked to display.
    let bytes = pool_bytes(panel_size).ok_or_else(|| {
        OverlayError::Shm(format!(
            "the {}x{} panel is too large for the shared-memory pool",
            panel_size.0, panel_size.1
        ))
    })?;
    let pool = SlotPool::new(bytes, &shm)
        .map_err(|error| OverlayError::Shm(format!("cannot create the buffer pool: {error}")))?;

    // One sphere: claiming the record stops an overlay another launch path left running, and the
    // guard releases it however this run ends — return, `?`, or a panic. See [`crate::instance`].
    let instance = instance::claim();
    if let Some(pid) = instance.replaced {
        eprintln!("vikram-companion-overlay: replaced instance {pid}");
    }
    // The layer surface is created later, once the `Overlay` exists: when a `--output`
    // selector was given, the startup roundtrip below has to fill in the outputs' names and
    // geometry first, because layer-shell fixes a surface's output at creation and offers no
    // way to move it afterwards — a later move is a destroy-and-recreate (see
    // `Overlay::move_to_desired_output`). With no selector, creation is unchanged in effect
    // — output `None`, the compositor's pick — it merely happens a few lines later.

    // The pin is read once, before the first frame: `--reset-pin` deletes it and docks.
    let pin_path = pin::path();
    if let Err(error) = pin::migrate() {
        eprintln!(
            "vikram-companion-overlay: cannot move the pin into {}: {error}",
            pin_path.display()
        );
    }
    let saved_pin = if spec.reset_pin {
        if let Err(error) = pin::clear(&pin_path) {
            eprintln!(
                "vikram-companion-overlay: cannot delete the pin at {}: {error}",
                pin_path.display()
            );
        }
        None
    } else {
        let saved = pin::load(&pin_path);
        if let Some(centre) = saved {
            eprintln!(
                "vikram-companion-overlay: pinned at {:.0},{:.0} from {}",
                centre.x,
                centre.y,
                pin_path.display()
            );
        }
        saved
    };

    let initial_tracking = tracking_mode_for(true, spec.mode, false, spec.control.is_some());
    let (tracker, cursor_note) = match Hyprland::detect() {
        Ok(hyprland) => (
            Some(CursorTracker::spawn_in_mode(hyprland, initial_tracking)),
            None,
        ),
        Err(error) => (
            None,
            Some(format!(
                "Hyprland IPC is not configured ({error}), so the pointer is unknown"
            )),
        ),
    };

    let now = Instant::now();
    let mut overlay = Overlay {
        registry_state: RegistryState::new(&globals),
        output_state: OutputState::new(&globals, &qh),
        seat_state,
        pointer: None,
        compositor,
        layer_shell,
        shm,
        qh,
        layer: None,
        pool,
        buffers: Vec::new(),
        panel: panel_size,
        sphere_side: side,
        form: spec.form,
        look: spec.look,
        size: spec.body_size,
        unit: spec.unit,
        radius: sphere_radius(spec.unit),
        config,
        reduced_motion: crate::args::requested_reduced_motion(),
        mode: spec.mode,
        exit_after: spec.exit_after,
        started: now,
        last_frame: now,
        next_frame: now + FRAME_INTERVAL,
        pacer: FramePacer::new(),
        last_activity: FrameActivity::Active,
        last_menu_visible: false,
        last_blink_active: false,
        spring: Spring::new(Point::default()),
        side_memory: SideMemory::default(),
        presence: {
            let mut presence = Presence::new(now, spec.entrance, spec.mode);
            presence.set_auto_hide(spec.auto_hide);
            presence
        },
        voice: spec.voice,
        control: spec.control,
        capture: spec.capture,
        web_url: spec.web_url,
        menu_visible: false,
        menu_left_at: None,
        drawing: false,
        stroke: Vec::new(),
        composer: None,
        pending_approvals: Vec::new(),
        dismissed_plan: None,
        keyboard: None,
        keyboard_focused: false,
        keyboard_on: false,
        input_key: None,
        cleared: false,
        last_mood: Mood::Neutral,
        mood_changed_at: f32::NEG_INFINITY,
        last_emote: Emote::None,
        emote_changed_at: f32::NEG_INFINITY,
        look_x: 0.0,
        look_y: 0.0,
        spin_yaw: 0.0,
        tool_resource_seen: None,
        tool_centre: None,
        tracker,
        cursor_note,
        output: None,
        layer_output: None,
        layer_since: now,
        closed_move_since: None,
        output_selector: crate::args::requested_output(),
        configured: false,
        placed: false,
        placed_mode: spec.mode,
        frames: 0,
        cache_misses: 0,
        window: Rect::default(),
        degraded_logged: false,
        link: None,
        gateway_v2: None,
        gateway_v2_url: None,
        gateway_v2_token: None,
        bus: None,
        cmds: None,
        link_state: None,
        link_url: None,
        stream: crate::stream::Stream::new(),
        hits: panel::Hits::default(),
        input: Rect::default(),
        drag: None,
        bubble_click: false,
        button_down: false,
        cursor_frozen: false,
        clicks: Clicks::default(),
        last_margins: None,
        pinned: match spec.mode {
            // Cursor mode follows the pointer: a saved pin waits for a `--mode docked` run, or for
            // a drag to switch this run over to it.
            Mode::Cursor => None,
            Mode::Docked => saved_pin,
        },
        pin_path,
        exit: false,
        error: None,
    };

    // With a `--output` selector, roundtrip once before creating the layer surface, so the
    // bound outputs' names and logical geometry have arrived and the selector can name its
    // `wl_output` at creation. No surface exists yet, so nothing can draw or be committed on
    // the wrong monitor meanwhile (the seat may bind a pointer; with no layer, restating the
    // input region is a no-op). A failed roundtrip — or a selector matching nothing right now
    // — falls back to the compositor's pick, logged once here. After creation, a chosen
    // output is still followed across hot-plug by recreating the surface (layer-shell has
    // no rebind; `move_to_desired_output` below), and `output_info` keeps preferring the
    // output the surface actually entered.
    if overlay.output_selector.is_some()
        && let Err(error) = event_queue.roundtrip(&mut overlay)
    {
        eprintln!(
            "vikram-companion-overlay: cannot enumerate outputs before placing the sphere \
             ({error}); the compositor's default output is used"
        );
    }
    let chosen_output = overlay.chosen_output();
    if let Some(selector) = overlay.output_selector.as_deref()
        && chosen_output.is_none()
    {
        let available: Vec<String> = overlay
            .output_descriptors()
            .iter()
            .map(|(_, descriptor)| {
                if descriptor.name.is_empty() {
                    "(unnamed)".to_owned()
                } else {
                    descriptor.name.clone()
                }
            })
            .collect();
        if !available.is_empty() {
            eprintln!(
                "vikram-companion-overlay: output {selector:?} not found among [{}]; using \
                 the first output",
                available.join(", ")
            );
        }
    }
    overlay.create_layer(chosen_output.as_ref());

    overlay.ensure_buffers().map_err(OverlayError::Shm)?;
    // The input region is stated before the first commit. Until the seat offers a pointer it is
    // empty — the panel stays wholly click-through, as it always was — and it becomes the sphere's
    // rect the moment a pointer is bound, which `new_capability` does below.
    overlay
        .apply_input_region()
        .map_err(OverlayError::Protocol)?;
    if let Some(layer) = overlay.layer.as_ref() {
        layer.commit();
    }

    let mut event_loop = EventLoop::<Overlay>::try_new()
        .map_err(|error| OverlayError::Protocol(format!("cannot start the event loop: {error}")))?;
    let loop_handle = event_loop.handle();
    WaylandSource::new(connection.clone(), event_queue)
        .insert(loop_handle.clone())
        .map_err(|error| {
            OverlayError::Protocol(format!("cannot watch the Wayland socket: {error}"))
        })?;
    loop_handle
        .insert_source(Timer::from_deadline(overlay.next_frame), |_, _, state| {
            state.tick();
            TimeoutAction::ToInstant(state.next_frame)
        })
        .map_err(|error| {
            OverlayError::Protocol(format!("cannot start the frame timer: {error}"))
        })?;

    // One channel from whichever producer the spec named into the one handler, so a mood, a
    // bubble and a closed feed read the same on both paths.
    let source = spec.source;
    let (sender, feed) = channel::channel();
    loop_handle
        .insert_source(feed, |event, _, state: &mut Overlay| {
            state.link_event(event)
        })
        .map_err(|error| OverlayError::Protocol(format!("cannot watch the feed: {error}")))?;
    match source {
        Source::Link(url) => {
            let url = bridge::with_token(&url, bridge::env_token().as_deref());
            // The thread gets the URL as given; the face keeps only the printable route, so nothing
            // that is printed later can carry the token in the query.
            overlay.link_url = Some(bridge::redact_url(&url));
            overlay.link = Some(bridge::Link::spawn(url, sender));
        }
        Source::GatewayV2(url) => {
            let token = std::env::var("VIKRAM_GATEWAY_TOKEN")
                .ok()
                .or_else(|| std::env::var("VIKRAM_LINK_TOKEN").ok());
            overlay.link_url = Some(bridge::redact_url(&url));
            overlay.gateway_v2_url = Some(url.clone());
            overlay.gateway_v2_token = token.clone();
            overlay.gateway_v2 = Some(crate::gateway_v2::GatewayV2::spawn(url, token, sender));
        }
        Source::Channel(receiver) => {
            // In process: the bus is already live, and there is no address to name or reconnect
            // to. The state is set here rather than sent as `Ready`, because `Ready` prints the
            // endpoint it follows — and this path follows none.
            overlay.link_state = Some(bridge::BridgeState::idle());
            overlay.bus = Some(Bus::spawn(receiver, sender));
        }
    }

    // The host's tray commands ride their own channel into the same loop, forwarded by a
    // thread mirroring the bus above: Show/Hide/Quit are just more things that arrive.
    if let Some(receiver) = spec.commands {
        let (cmd_sender, cmd_feed) = channel::channel();
        loop_handle
            .insert_source(cmd_feed, |cmd, _, state: &mut Overlay| {
                if let channel::Event::Msg(cmd) = cmd {
                    state.overlay_cmd(cmd);
                }
            })
            .map_err(|error| {
                OverlayError::Protocol(format!("cannot watch the command channel: {error}"))
            })?;
        overlay.cmds = Some(CmdForwarder::spawn(receiver, cmd_sender));
    }

    while !overlay.exit {
        event_loop
            .dispatch(Some(HIDDEN_POLL_INTERVAL), &mut overlay)
            .map_err(|error| OverlayError::Protocol(format!("the event loop stopped: {error}")))?;
    }
    let _ = connection.flush();

    if let Some(error) = overlay.error.take() {
        return Err(OverlayError::Protocol(error));
    }

    let output = overlay
        .output_info()
        .map(|info| match info.name {
            Some(name) => name,
            None if info.model.is_empty() => "unknown".to_string(),
            None => info.model,
        })
        .unwrap_or_else(|| "unknown".to_string());
    Ok(Report {
        frames: overlay.frames,
        cache_misses: overlay.cache_misses,
        window: overlay.window,
        mode: overlay.placed_mode,
        cursor: overlay.cursor_availability(),
        output,
        hits: overlay.hits,
        pinned: overlay.effective_pin(),
    })
}

/// How much visual motion the surface needs right now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FrameActivity {
    /// Presence is hidden and its blank frame has been committed.
    HiddenCleared,
    /// Visible, settled idle, and `reduced_motion` freezes ambient animation.
    IdleStatic,
    /// Visible and settled idle with gentle ambient spin/breath.
    IdleAmbient,
    /// Dragging, spring in flight, entrance/exit/reaction, blink, speech, typing, or menu/composer.
    Active,
}

fn classify_activity(active: bool, reduced_motion: bool) -> FrameActivity {
    if active {
        FrameActivity::Active
    } else if reduced_motion {
        FrameActivity::IdleStatic
    } else {
        FrameActivity::IdleAmbient
    }
}

fn tracking_mode_for(visible: bool, mode: Mode, pinned: bool, has_control: bool) -> TrackingMode {
    if !visible {
        TrackingMode::Paused
    } else if mode == Mode::Cursor && !pinned {
        TrackingMode::Active
    } else if has_control {
        TrackingMode::Hover
    } else {
        TrackingMode::Paused
    }
}

/// Whether the reticle sits on the pointer tip: the cursor form in cursor mode. Every
/// other form/mode combination keeps the beside-the-pointer placement.
fn reticle_at_tip(form: Form, mode: Mode) -> bool {
    form == Form::Cursor && mode == Mode::Cursor
}

/// Whether mere proximity to the sphere may open the menu. A reticle glued to the
/// pointer is always within reach, so there the menu opens by click instead.
fn menu_auto_show(form: Form, mode: Mode) -> bool {
    !reticle_at_tip(form, mode)
}

/// Whether the proximity freeze may hold cursor-follow still. A reticle follows the
/// pointer every frame; only a drag or a pin holds it (through `drag::anchor_centre`).
fn freeze_applies(form: Form, mode: Mode) -> bool {
    mode == Mode::Cursor && !reticle_at_tip(form, mode)
}

/// The menu's visibility after a no-travel click on the sphere. Off the tip a click
/// only ever opens (proximity owns closing); on the tip a click toggles.
fn menu_after_click(form: Form, mode: Mode, visible: bool) -> bool {
    if reticle_at_tip(form, mode) {
        !visible
    } else {
        true
    }
}

/// Whether a right click on the companion should toggle the options menu, or ignore the press
/// when the companion is read-only, held, drawing, or composing.
fn menu_after_right_click(
    has_control: bool,
    held: bool,
    drawing: bool,
    composing: bool,
    visible: bool,
) -> Option<bool> {
    if !has_control || held || drawing || composing {
        return None;
    }
    Some(!visible)
}

/// The hotspot's offset from the frame centre in logical pixels: `draw_hotspot` seats
/// its first tick at (-TIP.x, -TIP.y) cells from the heart, TIP being the renderer's
/// `CURSOR_TIP`, so the tip sits left and up from the centre at the drawing's pitch.
fn cursor_hotspot_offset(unit: f32) -> Point {
    let pitch = sphere_cell_px(unit);
    let (dx, dy) = vikram_companion::CURSOR_TIP;
    Point::new(-f64::from(dx) * pitch, -f64::from(dy) * pitch)
}

/// Whether cursor-follow should hold still this frame because the pointer is near the sphere.
///
/// At follow equilibrium the pointer rests `radius + gap` from the centre — outside the grab
/// rect (`radius + GRAB_MARGIN`) — so the sphere retreated from every press and could never be
/// clicked or dragged. Within the same `radius + 60` reach that raises the proximity menu the
/// sphere stops following instead, and the press lands on a still sphere. Hysteresis: once
/// frozen it stays frozen out to 30 px further, so a pointer resting at the boundary does not
/// make the sphere flicker between following and standing still. Ineligible frames (pinned,
/// dragging, docked, not yet placed, no cursor sample) are never frozen.
fn proximity_frozen(
    frozen: bool,
    eligible: bool,
    cursor: Option<Point>,
    centre: Point,
    radius: f64,
) -> bool {
    if !eligible {
        return false;
    }
    let Some(cursor) = cursor else {
        return false;
    };
    let distance = (cursor.x - centre.x).hypot(cursor.y - centre.y);
    let reach = radius + 60.0;
    if frozen {
        distance <= reach + 30.0
    } else {
        distance <= reach
    }
}

/// Wayland `wl_surface.frame` and idle redraw pacer.
#[derive(Clone, Copy, Debug)]
struct FramePacer {
    frame_pending: bool,
    dirty: bool,
    last_draw: Option<Instant>,
    last_activity: FrameActivity,
}

impl FramePacer {
    fn new() -> Self {
        Self {
            frame_pending: false,
            dirty: true,
            last_draw: None,
            last_activity: FrameActivity::Active,
        }
    }

    fn mark_dirty(&mut self) {
        self.dirty = true;
    }

    fn frame_pending(&self) -> bool {
        self.frame_pending
    }

    fn on_frame_submitted(&mut self, now: Instant, activity: FrameActivity) {
        self.frame_pending = true;
        self.dirty = false;
        self.last_draw = Some(now);
        self.last_activity = activity;
    }

    fn on_frame_done(&mut self) {
        self.frame_pending = false;
    }

    fn on_cleared(&mut self) {
        self.frame_pending = false;
        self.dirty = false;
        self.last_activity = FrameActivity::HiddenCleared;
    }

    fn should_draw(&self, now: Instant, activity: FrameActivity, has_free_buffer: bool) -> bool {
        if self.frame_pending || !has_free_buffer {
            return false;
        }
        match activity {
            FrameActivity::HiddenCleared => false,
            FrameActivity::Active => true,
            FrameActivity::IdleStatic => {
                self.dirty
                    || self.last_draw.is_none()
                    || self.last_activity == FrameActivity::Active
            }
            FrameActivity::IdleAmbient => {
                self.dirty
                    || self.last_activity == FrameActivity::Active
                    || match self.last_draw {
                        None => true,
                        Some(last) => now.saturating_duration_since(last) >= IDLE_FRAME_INTERVAL,
                    }
            }
        }
    }

    fn should_draw_on_frame_callback(&self, activity: FrameActivity) -> bool {
        self.dirty || activity == FrameActivity::Active
    }

    fn next_interval(&self, activity: FrameActivity, cursor_follow: bool) -> Duration {
        match activity {
            FrameActivity::HiddenCleared => HIDDEN_POLL_INTERVAL,
            FrameActivity::Active => FRAME_INTERVAL,
            FrameActivity::IdleStatic | FrameActivity::IdleAmbient => {
                if cursor_follow {
                    IDLE_CURSOR_POLL_INTERVAL
                } else {
                    IDLE_FRAME_INTERVAL
                }
            }
        }
    }
}

struct Overlay {
    registry_state: RegistryState,
    output_state: OutputState,
    seat_state: SeatState,
    /// The pointer, once the seat offers one. No pointer means no dragging, not a crash.
    pointer: Option<wl_pointer::WlPointer>,
    /// Kept to mint the `wl_region` every time the input region has to be re-stated.
    compositor: CompositorState,
    /// Kept to recreate the layer surface on another output when a chosen `--output`
    /// appears or disappears after startup: layer-shell fixes the output at creation, so
    /// following a monitor means destroying the surface and making a new one on it.
    layer_shell: LayerShell,
    shm: Shm,
    qh: QueueHandle<Self>,
    /// Created after the optional startup output roundtrip in `run`, so a `--output`
    /// selector can name its output at creation, and recreated by hot-plug moves since.
    /// `None` only in the startup window before the first creation: restating the input
    /// region and the draw paths treat a missing layer as "nothing to commit yet".
    layer: Option<LayerSurface>,
    pool: SlotPool,
    buffers: Vec<Buffer>,
    /// The whole surface, in logical pixels: sphere, bubble and card.
    panel: (u32, u32),
    /// The sphere's own square inside that panel, in logical pixels.
    sphere_side: u32,
    /// Which body is drawn inside that square: globe or reticle. Set at launch; the frame
    /// itself (panel, `sphere_side`, window) is sized the same either way, so the reticle
    /// sits centred in a globe-sized frame.
    form: Form,
    /// Palette look used for every frame drawn on this surface.
    look: Look,
    /// The body's scale inside the frame. Renderer `Size`, not a pixel side: `sphere_side`
    /// above is the frame, and it does not shrink when the body does.
    size: Size,
    unit: f32,
    radius: f64,
    config: Config,
    /// Freeze spin, ripple, breath and the thinking scan. Read once at start-up from the flag or
    /// `VIKRAM_REDUCED_MOTION`, so every frame draws from the same value.
    reduced_motion: bool,
    mode: Mode,
    exit_after: Option<Duration>,
    started: Instant,
    last_frame: Instant,
    next_frame: Instant,
    pacer: FramePacer,
    last_activity: FrameActivity,
    last_menu_visible: bool,
    last_blink_active: bool,
    spring: Spring,
    side_memory: SideMemory,
    /// The idle clock, the entrance and the reactions. Pure; the host only reads it per frame.
    presence: Presence,
    /// Whether the surface has been blanked since the presence hid. The surface stays mapped,
    /// so one transparent frame is enough to leave nothing on screen.
    cleared: bool,
    /// The mood drawn last frame, so a change can be stamped for the renderer's blend.
    last_mood: Mood,
    /// When the drawn mood last changed, on the animation clock — the squash impulse runs
    /// from here long after the renderer's 120 ms mood blend is done.
    mood_changed_at: f32,
    /// The emote drawn last frame, and when it changed on the animation clock, so its fade-in
    /// can be stamped the same way the mood's blend is.
    last_emote: Emote,
    emote_changed_at: f32,
    /// The look drawn last frame, smoothed toward where the pointer is so the globe's gaze
    /// travels instead of snapping with every cursor sample.
    look_x: f32,
    look_y: f32,
    /// The accumulated spin angle, advanced per drawn frame at the mood's rate (see
    /// [`advance_spin`]) so mode switches change the speed without snapping the globe.
    spin_yaw: f32,
    /// The tool resource the gaze was last resolved for, and where its window sits: resolved
    /// once per distinct resource (one bounded IPC request on the draw thread), so a turn's
    /// worth of tool events costs one `clients` call, not one per frame.
    tool_resource_seen: Option<String>,
    tool_centre: Option<Point>,
    tracker: Option<CursorTracker>,
    cursor_note: Option<String>,
    output: Option<wl_output::WlOutput>,
    /// The output named at the current layer surface's creation (`None` for the
    /// compositor's pick). Between a recreation and the new surface's `enter`, this is
    /// where the surface is heading, so a second hot-plug event in that window does not
    /// mistake "not entered yet" for "entered output gone" and recreate pointlessly.
    layer_output: Option<wl_output::WlOutput>,
    /// When the current layer surface was created, for the configure/output grace in
    /// `tick` and `draw` — reset on every recreation, since the old surface's age says
    /// nothing about the new one's first configure.
    layer_since: Instant,
    /// When the current layer surface was closed while a `--output` selector is set: a
    /// chosen output going away can close the surface just before `output_destroyed`
    /// arrives to say why, and that callback then recreates instead of exiting. Cleared
    /// by the move it enables; `tick` exits once [`CLOSED_MOVE_GRACE`] passes with no move.
    closed_move_since: Option<Instant>,
    /// The `--output` selector this run was launched with, if any, so `output_info` can
    /// re-resolve the intended monitor as outputs arrive, change, or vanish — and so a
    /// hot-plug move can follow it: the surface is recreated on the output this now
    /// resolves to whenever that differs from where the surface actually is.
    output_selector: Option<String>,
    configured: bool,
    placed: bool,
    placed_mode: Mode,
    frames: u64,
    cache_misses: u64,
    window: Rect,
    degraded_logged: bool,
    /// The bridge's thread, when the feed is a followed link server.
    link: Option<bridge::Link>,
    /// The Gateway v2 SSE reader's thread, when the feed is `/v2/events`.
    gateway_v2: Option<crate::gateway_v2::GatewayV2>,
    /// Raw Gateway v2 URL and optional Bearer token for `POST /v2/approvals/resolve`.
    gateway_v2_url: Option<String>,
    gateway_v2_token: Option<String>,
    /// The forwarder's thread, when the feed is this process's own bus.
    bus: Option<Bus>,
    /// The forwarder's thread, when the host gave this run a tray command channel.
    cmds: Option<CmdForwarder>,
    /// What the feed believes, once it has connected. `None` is "no live feed", which is not the
    /// same thing as "idle": the face says nothing about a stream it cannot see.
    link_state: Option<bridge::BridgeState>,
    /// The endpoint of a followed link server, kept for the one-line notes and redacted when it is
    /// stored, so no path that prints it can leak the token in its query. `None` while the feed is
    /// this process's own bus, which has no address: the notes say so instead of naming one.
    link_url: Option<String>,
    /// The bubble's text and the plan's card, from the same event stream.
    stream: crate::stream::Stream,
    /// The rects the last frame produced. The bubble and the card are recorded, not acted on: the
    /// input region is the sphere's rect alone, so a click on either still falls through.
    hits: panel::Hits,
    /// The one rect the surface takes pointer input on, in panel pixels.
    input: Rect,
    /// The voice envelopes the host feeds, when it owns the audio in this process.
    voice: Option<Arc<VoiceLevels>>,
    /// Where typed text, Stop and Look go. `None` keeps the sphere read-only.
    control: Option<Sender<Control>>,
    /// Whether the Look row is offered.
    capture: bool,
    /// The web interface URL, when the host runs one: bubble-click handoff opens it when no
    /// terminal window can be focused (see `Spec::web_url`).
    web_url: Option<String>,
    /// The proximity menu, and the point the pointer last left it.
    menu_visible: bool,
    menu_left_at: Option<Instant>,
    /// Draw-to-talk is armed (see [`Control::AskArea`]): the next press anywhere on the panel
    /// starts a stroke. Pointer-only: keyboard interactivity stays off here, so there is no
    /// Esc-to-cancel — a tap that circles nothing cancels, as a release does.
    drawing: bool,
    /// The stroke in progress, in panel pixels, from the press that started it until the
    /// release that ends it (or the presence hiding, which frees it like the composer).
    stroke: Vec<(f64, f64)>,
    /// The one-line composer, when the operator is typing.
    composer: Option<String>,
    /// Approvals the runtime is waiting on, oldest first. The menu turns into Allow/Deny
    /// for the head of the queue; resolving it promotes the next.
    pending_approvals: Vec<ApprovalRow>,
    /// The plan card the operator closed, by title and steps: hidden until the plan changes,
    /// so a dismissed card does not fight its way back on the next frame.
    dismissed_plan: Option<(String, Vec<String>)>,
    /// The seat's keyboard, once it offers one.
    keyboard: Option<wl_keyboard::WlKeyboard>,
    keyboard_focused: bool,
    /// Whether this surface is currently asking for keyboard focus.
    keyboard_on: bool,
    /// The input-region signature last sent, so an unchanged frame does not recommit it.
    input_key: Option<Vec<(i32, i32, i32, i32)>>,
    /// The drag in progress, when the left button is held on the sphere.
    drag: Option<Drag>,
    /// The press in progress started on the bubble: a click (no travel) hands off to the
    /// terminal on release, as a bubble press always did; travel makes it a drag instead.
    bubble_click: bool,
    /// The left button is down on this surface, as far as events delivered here (or a release
    /// delivered anywhere) have said. A release that arrives off-surface still ends the drag.
    button_down: bool,
    /// Cursor mode: the pointer is near enough that the sphere has stopped following it, so it
    /// can actually be pressed. Cleared by distance, by a pin, or by a drag.
    cursor_frozen: bool,
    /// The last press of the sphere, for the double click that resets the pin.
    clicks: Clicks,
    /// The margins last sent to the compositor, so a frame that did not move the panel does not
    /// re-send the same request at 60 fps.
    last_margins: Option<(i32, i32)>,
    /// Where the sphere was pinned, in logical compositor pixels: the saved pin, or the spot a
    /// drag last dropped it on. `None` means the mode's own placement decides.
    pinned: Option<Point>,
    /// `$VIKRAM_HOME/companion/pin.json`, or the `~/.vikram` fallback.
    pin_path: PathBuf,
    exit: bool,
    error: Option<String>,
}

impl Overlay {
    fn tick(&mut self) {
        let now = Instant::now();
        if self
            .exit_after
            .is_some_and(|limit| self.started.elapsed() >= limit)
        {
            self.exit = true;
            return;
        }
        // A closed surface with a selector gets one grace window for the
        // `output_destroyed` that explains it to recreate the surface; with none
        // forthcoming, the close stands as the exit it always was.
        if let Some(since) = self.closed_move_since
            && since.elapsed() >= CLOSED_MOVE_GRACE
        {
            self.closed_move_since = None;
            self.exit = true;
            return;
        }
        if !self.configured {
            if self.layer_since.elapsed() > OUTPUT_GRACE {
                self.fail("the compositor never configured the layer surface");
            }
            self.schedule_next(now);
            return;
        }
        self.draw();
        self.schedule_next(Instant::now());
    }

    fn schedule_next(&mut self, now: Instant) {
        let cursor_follow = self.mode == Mode::Cursor && self.pinned.is_none();
        let interval = self.pacer.next_interval(self.last_activity, cursor_follow);
        let mut next = if self.last_activity == FrameActivity::Active {
            let fixed = self.next_frame + interval;
            if fixed <= now { now + interval } else { fixed }
        } else {
            now + interval
        };
        if let Some(limit) = self.exit_after {
            let exit_at = self.started + limit;
            if exit_at < next {
                next = exit_at;
            }
        }
        self.next_frame = next;
    }

    fn request_redraw(&mut self) {
        self.pacer.mark_dirty();
        if self.configured && !self.exit && !self.pacer.frame_pending() {
            self.draw();
        }
    }

    fn tracking_mode(&self, visible: bool) -> TrackingMode {
        tracking_mode_for(
            visible,
            self.mode,
            self.pinned.is_some(),
            self.control.is_some(),
        )
    }

    fn has_free_buffer(&mut self) -> bool {
        self.buffers
            .iter_mut()
            .any(|buffer| buffer.canvas(&mut self.pool).is_some())
    }

    fn fail(&mut self, reason: impl Into<String>) {
        if self.error.is_none() {
            self.error = Some(reason.into());
        }
        self.exit = true;
    }

    /// State the surface's input region: every rect [`drag::region_rects`] names for this frame
    /// — the sphere's grab rect when a pointer can use it, the whole panel while a drag owns it,
    /// plus the bubble (tail included), the card's close cross and any visible menu rows.
    ///
    /// Called before the first commit, on every pointer capability change, whenever the panel is
    /// reconfigured, and after every composed frame, so a bubble that appears or vanishes, a
    /// bounce that lifts the sphere, or a menu that opens or closes restates the region the same
    /// frame it is drawn. It commits, so the region takes effect whether or not a frame is being
    /// drawn — a hidden presence draws nothing.
    fn apply_input_region(&mut self) -> Result<(), String> {
        let Some(layer) = self.layer.as_ref() else {
            return Ok(());
        };
        let menu_rows: Vec<Rect> = if self.menu_visible {
            self.hits.menu_rows.iter().flatten().copied().collect()
        } else {
            Vec::new()
        };
        let lift = self.presence.lift(Instant::now());
        let spec = drag::RegionSpec {
            panel_size: self.panel,
            sphere_side: self.sphere_side,
            radius: self.radius,
            lift,
            has_pointer: self.pointer.is_some(),
            dragging: self.drag.is_some(),
            drawing: self.drawing,
            menu_visible: self.menu_visible,
            bubble: self.hits.bubble,
            card_close: self.hits.card_close,
            menu_rows: &menu_rows,
            approval_yes: self.hits.approval_yes,
            approval_no: self.hits.approval_no,
        };
        let rects = drag::region_rects(&spec);
        let key: Vec<(i32, i32, i32, i32)> = rects
            .iter()
            .map(|rect| {
                (
                    rect.x.round() as i32,
                    rect.y.round() as i32,
                    rect.w.round() as i32,
                    rect.h.round() as i32,
                )
            })
            .collect();
        self.input = drag::grab_rect(self.panel, self.sphere_side, self.radius, lift);
        if self.input_key.as_ref() == Some(&key) {
            return Ok(());
        }
        let region = Region::new(&self.compositor)
            .map_err(|error| format!("cannot create the companion's input region: {error}"))?;
        for rect in rects {
            region.add(
                rect.x.round() as i32,
                rect.y.round() as i32,
                rect.w.round() as i32,
                rect.h.round() as i32,
            );
        }
        layer.set_input_region(Some(region.wl_region()));
        layer.commit();
        self.input_key = Some(key);
        Ok(())
    }

    /// A left press on the surface. `local` is in panel pixels, which are surface pixels.
    fn pointer_press(&mut self, local: Point) {
        // Held (tray Hide): the sphere is away on purpose; a press where it was must not
        // start a drag, a stroke or a menu on an invisible presence. Show brings it back.
        if self.presence.held() {
            return;
        }
        // A press is the one input that can arrive while the sphere is faded out, so it is what
        // wakes the presence. Nothing else is needed for an entrance: `activity` starts one.
        self.presence.activity(Instant::now());
        self.bubble_click = false;
        // Draw mode owns every press: anywhere on the panel starts the stroke (the input
        // region is the whole panel), and no menu row, bubble or drag sees this press.
        if self.drawing {
            self.stroke = vec![(local.x, local.y)];
            self.request_redraw();
            return;
        }
        // The menu is hit-tested before the sphere: a row is a button, not a drag handle.
        if self.menu_visible {
            for (row, rect) in self.hits.menu_rows.iter().flatten().copied().enumerate() {
                if local.x >= rect.x
                    && local.x < rect.x + rect.w
                    && local.y >= rect.y
                    && local.y < rect.y + rect.h
                {
                    self.menu_action(row);
                    return;
                }
            }
        }
        // The card's close cross: on the menu card it just closes the menu; on the plan
        // card it dismisses that plan until the plan changes.
        if let Some(close) = self.hits.card_close
            && local.x >= close.x
            && local.x < close.x + close.w
            && local.y >= close.y
            && local.y < close.y + close.h
        {
            if self.menu_visible {
                self.menu_visible = false;
                self.menu_left_at = None;
                self.wants_keyboard(false);
                if let Err(error) = self.apply_input_region() {
                    eprintln!("vikram-companion-overlay: {error}");
                }
            } else {
                self.dismiss_plan();
            }
            self.request_redraw();
            return;
        }
        // Approval `[Yes]` / `[No]` buttons inside the speech bubble take precedence over
        // bubble-click / drag so left-clicking them resolves the pending approval immediately.
        if let Some(yes) = self.hits.approval_yes
            && yes.contains(local)
        {
            self.resolve_pending_approval(true);
            return;
        }
        if let Some(no) = self.hits.approval_no
            && no.contains(local)
        {
            self.resolve_pending_approval(false);
            return;
        }
        // A click on the bubble is the way in: focus the terminal the interface runs in
        // (or open one). The press starts a potential drag here too, tail included: travel
        // makes it a drag, and a click that never travelled hands off on release instead (see
        // `pointer_release`). With the composer open the bubble is a text field instead.
        if self.composer.is_none()
            && let Some(bubble) = self.hits.bubble
            && local.x >= bubble.x
            && local.x < bubble.x + bubble.w
            && local.y >= bubble.y
            && local.y < bubble.y + bubble.h + f64::from(panel::TAIL_PX)
        {
            self.bubble_click = true;
            self.drag = Some(Drag::start(local));
            if let Err(error) = self.apply_input_region() {
                eprintln!("vikram-companion-overlay: {error}");
            }
            self.request_redraw();
            return;
        }
        // A click inside the composer is for the text field, never a drag.
        if self.composer.is_some()
            && let Some(bubble) = self.hits.bubble
            && local.x >= bubble.x
            && local.x < bubble.x + bubble.w
            && local.y >= bubble.y
            && local.y < bubble.y + bubble.h + f64::from(panel::TAIL_PX)
        {
            return;
        }
        // Before the first frame the panel has no box to drag from, and a press cannot be on a
        // sphere that has not been placed yet.
        if !self.placed || !drag::hits_sphere(self.input, local) {
            return;
        }
        // A press beside the agent's marks is the walkthrough answer, decided on release: it
        // starts the same potential drag as any sphere press (so travel still makes it a
        // drag), but it must not arm the double click above — a second such press would
        // reset the pin before the release could answer.
        let global = Point::new(self.window.x + local.x, self.window.y + local.y);
        let near_marks = self.link_state.as_ref().is_some_and(|state| {
            draw_clicked_point(global, &state.agent_ink, false, self.drawing).is_some()
        });
        if near_marks {
            self.drag = Some(Drag::start(local));
            if let Err(error) = self.apply_input_region() {
                eprintln!("vikram-companion-overlay: {error}");
            }
            self.request_redraw();
            return;
        }
        let now_ms = self.millis();
        if self.clicks.press(now_ms, local) {
            // Two clicks, one spot, no drag between them: home, and forget the pin.
            self.drag = None;
            self.reset_pin();
            return;
        }
        self.drag = Some(Drag::start(local));
        // Widen the input region now, not on the next frame: the first motion already leaves the
        // sphere's small rect.
        if let Err(error) = self.apply_input_region() {
            eprintln!("vikram-companion-overlay: {error}");
        }
        self.request_redraw();
    }

    /// A right press on the companion: toggles the options menu without touching left-click,
    /// drag, or double-click state.
    fn pointer_right_click(&mut self, local: Point) {
        let Some(visible) = menu_after_right_click(
            self.control.is_some(),
            self.presence.held(),
            self.drawing,
            self.composer.is_some(),
            self.menu_visible,
        ) else {
            return;
        };
        let on_bubble = self.hits.bubble.is_some_and(|bubble| {
            local.x >= bubble.x
                && local.x < bubble.x + bubble.w
                && local.y >= bubble.y
                && local.y < bubble.y + bubble.h + f64::from(panel::TAIL_PX)
        });
        if !self.placed
            || (!drag::hits_sphere(self.input, local) && !on_bubble && !self.menu_visible)
        {
            return;
        }
        self.presence.activity(Instant::now());
        self.menu_visible = visible;
        self.menu_left_at = None;
        self.wants_keyboard(visible);
        if let Err(error) = self.apply_input_region() {
            eprintln!("vikram-companion-overlay: {error}");
        }
        self.request_redraw();
    }

    /// The pointer moved while it is on the surface.
    /// Move the docked sphere to follow `pin_avatar` or keep `draw` marks inside the panel.
    fn follow_agent_target(&mut self, wire: &vikram_link::wire::WireEvent) {
        if self.mode != Mode::Docked || self.drag.is_some() {
            return;
        }
        let vikram_link::wire::EventKind::ToolStarted {
            name, arguments, ..
        } = &wire.event
        else {
            return;
        };
        let panel_w = f64::from(self.panel.0);
        let panel_h = f64::from(self.panel.1);

        if name == "pin_avatar"
            && let Ok(val) = serde_json::from_str::<serde_json::Value>(arguments)
            && let (Some(x), Some(y)) = (
                val.get("x").and_then(|v| v.as_f64()),
                val.get("y").and_then(|v| v.as_f64()),
            )
        {
            self.pinned = Some(Point::new(x, y));
            return;
        }

        if name == "draw"
            && let Some(state) = &self.link_state
            && !state.agent_ink.is_empty()
        {
            let inside = state.agent_ink.iter().all(|pt| {
                pt.x >= self.window.x
                    && pt.x <= self.window.x + panel_w
                    && pt.y >= self.window.y
                    && pt.y <= self.window.y + panel_h
            });
            if !inside {
                let count = state.agent_ink.len() as f64;
                let cx = state.agent_ink.iter().map(|p| p.x).sum::<f64>() / count;
                let cy = state.agent_ink.iter().map(|p| p.y).sum::<f64>() / count;
                self.pinned = Some(Point::new(cx, cy));
            }
        }
    }

    fn pointer_motion(&mut self, local: Point) {
        if self.drawing {
            // Motion before the press that starts a stroke (an enter, a hover) draws nothing.
            if self.stroke.is_empty() {
                return;
            }
            self.presence.activity(Instant::now());
            let point = (local.x, local.y);
            if self.stroke.last() != Some(&point) {
                self.stroke.push(point);
            }
            self.request_redraw();
            return;
        }
        let Some(mut drag) = self.drag else {
            return;
        };
        let Some(screen) = self.screen_rect() else {
            return;
        };
        // A slow drag is still a hand on the sphere: the idle clock must not fade it out midway.
        self.presence.activity(Instant::now());
        let panel = drag.follow(self.window, local, screen, self.config.window);
        if drag.moved() {
            // A press that travelled is a drag, not half of a double click.
            self.clicks.cancel();
        }
        self.pinned = Some(drag::centre_of(panel, self.config.window));
        self.drag = Some(drag);
        self.request_redraw();
    }

    /// The left button came up on the sphere or the bubble — on this surface, or anywhere at
    /// all: the frame handler ends the drag on a release delivered off-surface too.
    ///
    /// A press that never moved is a click and pins nothing: on the bubble it hands off to the
    /// terminal, on the sphere it opens the menu. A drag writes its drop point to the pin file,
    /// so the next run can start there. Leaving the surface is *not* a release — see
    /// [`Self::pointer_leave`].
    fn pointer_release(&mut self, local: Option<Point>) {
        let bubble_click = std::mem::take(&mut self.bubble_click);
        if self.drawing {
            // The stroke ends however the release arrived (on- or off-surface). A box big
            // enough in both dimensions asks about its area; anything smaller is a tap, which
            // cancels draw mode silently — that tap is the Esc of this pointer-only mode.
            self.drawing = false;
            let stroke = std::mem::take(&mut self.stroke);
            if let Some(rect) = ask_area_rect(self.window, &stroke, ASK_AREA_MIN_PX) {
                self.send_control(Control::AskArea { rect });
            }
            if let Err(error) = self.apply_input_region() {
                eprintln!("vikram-companion-overlay: {error}");
            }
            self.request_redraw();
            return;
        }
        let Some(drag) = self.drag.take() else {
            return;
        };
        if !drag.moved() {
            // A still click beside the agent's marks answers its waiting `draw` call instead
            // of the usual behaviour below (handoff, menu toggle). The click point is the
            // release's panel position, or the press's when the release arrived off-surface
            // (its coordinates belong to another surface); with no travel the panel has not
            // moved, so either names the same global spot.
            let at = local.unwrap_or_else(|| drag.grab().at);
            let global = Point::new(self.window.x + at.x, self.window.y + at.y);
            let clicked = self.link_state.as_ref().and_then(|state| {
                draw_clicked_point(global, &state.agent_ink, false, self.drawing)
            });
            if let Some(point) = clicked {
                self.send_control(Control::DrawClicked { point });
                self.request_redraw();
                return;
            }
            if bubble_click {
                // A bubble click that never travelled is the handoff, exactly as a bubble
                // press behaved before a bubble press could become a drag.
                self.handoff();
                return;
            }
            // A click without travel is the universal way in, for compositors where the global
            // pointer is not readable (hover is the Hyprland path). On the reticle at the
            // tip it toggles instead of only opening: proximity never opened it there.
            if self.control.is_some() && self.composer.is_none() {
                let visible = menu_after_click(self.form, self.mode, self.menu_visible);
                if visible != self.menu_visible {
                    self.menu_visible = visible;
                    self.menu_left_at = None;
                    self.wants_keyboard(visible);
                    if let Err(error) = self.apply_input_region() {
                        eprintln!("vikram-companion-overlay: {error}");
                    }
                }
            }
            self.request_redraw();
            return;
        }
        if let Some(centre) = self.pinned {
            self.save_pin(centre);
        }
        self.request_redraw();
    }

    /// The pointer left the surface. A drag that has travelled survives it: the sphere sits in
    /// the panel's bottom-right corner, so dragging right or down outruns the panel edge within
    /// a few pixels of frame lag, and ending the drag there made most real drags die at the
    /// edge, a few pixels from where they started. The panel (and `pinned`) does not move while
    /// the pointer is outside, so the next enter — delivered to `pointer_motion` like any
    /// motion — resumes it at exactly the hand's position.
    ///
    /// A press that never travelled is an aborted click, not a drag and not a menu: it is
    /// cancelled outright, and the input region shrinks back to the sphere's rect.
    fn pointer_leave(&mut self) {
        // A stroke survives leaving, like a travelled drag: the points collected so far stand,
        // the next motion inside appends, and the release — wherever the compositor delivers
        // it — ends the stroke over exactly the box drawn.
        if self.drawing {
            return;
        }
        let Some(drag) = self.drag else {
            return;
        };
        if drag.moved() {
            self.presence.activity(Instant::now());
            return;
        }
        self.drag = None;
        self.bubble_click = false;
        self.button_down = false;
        self.clicks.cancel();
        if let Err(error) = self.apply_input_region() {
            eprintln!("vikram-companion-overlay: {error}");
        }
        self.request_redraw();
    }

    /// The terminal emulator to open a fresh interface in: `$TERMINAL` when set, else the
    /// first of the usual suspects found on `PATH`.
    fn terminal_program() -> Option<PathBuf> {
        if let Ok(term) = std::env::var("TERMINAL")
            && !term.trim().is_empty()
        {
            return Some(PathBuf::from(term));
        }
        let paths = std::env::var_os("PATH")?;
        [
            "foot",
            "kitty",
            "alacritty",
            "ghostty",
            "wezterm",
            "gnome-terminal",
        ]
        .iter()
        .find_map(|name| {
            std::env::split_paths(&paths)
                .map(|dir| dir.join(name))
                .find(|candidate| candidate.is_file())
        })
    }

    /// Dismiss the live plan card until the plan itself changes.
    fn dismiss_plan(&mut self) {
        if let Some(plan) = self.stream.plan() {
            self.dismissed_plan = Some((plan.title.clone(), plan.steps.clone()));
        }
    }

    /// Hand the operator back to the terminal interface: focus the window it already runs
    /// in, or — when no ancestor process owns one — open a new terminal on it.
    fn handoff(&mut self) {
        match crate::hypr::focus_ancestor_window() {
            Ok(true) => {}
            Ok(false) => self.handoff_fallback(),
            Err(error) => {
                eprintln!("vikram-companion-overlay: cannot focus the terminal window ({error})");
                self.handoff_fallback();
            }
        }
        self.request_redraw();
    }

    /// No terminal window to focus: the web interface when this host runs one, else a new
    /// terminal. The browser route is the quieter of the two for a host that already
    /// serves pages.
    fn handoff_fallback(&mut self) {
        if let Some(url) = &self.web_url
            && self.open_browser(url)
        {
            return;
        }
        self.spawn_terminal();
    }

    fn open_browser(&self, url: &str) -> bool {
        let mut command = std::process::Command::new("xdg-open");
        command
            .arg(url)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }
        match command.spawn() {
            Ok(child) => {
                reap_in_background(child);
                true
            }
            Err(error) => {
                eprintln!("vikram-companion-overlay: cannot open {url} ({error})");
                false
            }
        }
    }

    fn spawn_terminal(&mut self) {
        let exe = std::env::current_exe().unwrap_or_default();
        let sibling = exe.parent().map(|dir| dir.join("vikram"));
        let program = match sibling {
            Some(path) if path.is_file() && path != exe => Some(path),
            _ if exe.file_name().is_some_and(|name| name == "vikram") => Some(exe.clone()),
            _ => None,
        };
        let Some(program) = program else {
            eprintln!("vikram-companion-overlay: no `vikram` binary beside this one to open");
            return;
        };
        let Some(terminal) = Self::terminal_program() else {
            eprintln!("vikram-companion-overlay: no terminal emulator found to open");
            return;
        };
        let mut command = std::process::Command::new(&terminal);
        command
            .arg("-e")
            .arg(&program)
            .arg("tui")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }
        match command.spawn() {
            Ok(child) => {
                reap_in_background(child);
            }
            Err(error) => {
                eprintln!(
                    "vikram-companion-overlay: cannot open {} ({error})",
                    terminal.display()
                );
            }
        }
    }

    /// Dock the sphere at the bottom-right corner again, and delete the pin.
    fn reset_pin(&mut self) {
        self.mode = Mode::Docked;
        self.pinned = None;
        // The next frame jumps rather than springs: a reset is meant to be instant.
        self.placed = false;
        if let Err(error) = pin::clear(&self.pin_path) {
            eprintln!(
                "vikram-companion-overlay: cannot delete the pin at {}: {error}",
                self.pin_path.display()
            );
        }
        self.request_redraw();
    }

    fn save_pin(&self, centre: Point) {
        if let Err(error) = pin::save(&self.pin_path, centre) {
            eprintln!(
                "vikram-companion-overlay: cannot save the pin at {}: {error}",
                self.pin_path.display()
            );
        }
    }

    /// The pin the sphere is actually sitting on, after the output clamp, for the summary line.
    fn effective_pin(&self) -> Option<Point> {
        self.pinned?;
        self.placed
            .then(|| drag::centre_of(self.window, self.config.window))
    }

    /// Milliseconds since the run started, for the double-click window. Monotonic, so a clock
    /// adjustment cannot fake a double click.
    fn millis(&self) -> u64 {
        self.started.elapsed().as_millis() as u64
    }

    /// The sphere's centre in the same global coordinates the compositor reports the pointer in.
    fn sphere_centre(&self) -> Point {
        let side = f64::from(self.sphere_side);
        Point {
            x: self.window.x + f64::from(self.panel.0) - side / 2.0,
            y: self.window.y + f64::from(self.panel.1) - side / 2.0,
        }
    }

    /// Show the menu when the pointer is near, hide it after it has been away for a moment.
    /// Hysteresis keeps a pointer resting at the edge from flickering it.
    fn update_menu(&mut self, cursor: Option<Point>) {
        if self.control.is_none() || self.presence.held() {
            // Held (tray Hide): the sphere is put away on purpose, so no menu stirs it back.
            self.menu_visible = false;
            return;
        }
        if self.composer.is_some() || self.drawing {
            self.menu_visible = false;
            return;
        }
        if !menu_auto_show(self.form, self.mode) {
            // The reticle rides the pointer, so proximity is always true and owns
            // neither opening nor timing out the menu: a click toggles it, and it
            // stays until toggled, acted on, or its card is closed.
            return;
        }
        let Some(cursor) = cursor else {
            return;
        };
        let centre = self.sphere_centre();
        let distance = ((cursor.x - centre.x).powi(2) + (cursor.y - centre.y).powi(2)).sqrt();
        if distance <= self.radius + 60.0 {
            if !self.menu_visible {
                self.menu_visible = true;
                // On-demand lets the click that follows focus this surface without taking the
                // keyboard from the window underneath until then.
                self.wants_keyboard(true);
                if let Err(error) = self.apply_input_region() {
                    eprintln!("vikram-companion-overlay: {error}");
                }
            }
            self.menu_left_at = None;
        } else if self.menu_visible {
            let left = *self.menu_left_at.get_or_insert_with(Instant::now);
            if left.elapsed() >= Duration::from_millis(1_500) {
                self.menu_visible = false;
                self.wants_keyboard(false);
                if let Err(error) = self.apply_input_region() {
                    eprintln!("vikram-companion-overlay: {error}");
                }
            }
        }
    }

    /// The approval at the head of the queue: the one the menu and bubble are deciding.
    fn pending_approval(&self) -> Option<&ApprovalRow> {
        self.pending_approvals.first()
    }

    /// Resolve the current pending approval via Gateway v2 (`POST /v2/approvals/resolve`) and/or
    /// in-process `Control::Approval`, then clear it from `stream` and `pending_approvals`.
    fn resolve_pending_approval(&mut self, allow: bool) {
        let pending = self.stream.pending_approval().cloned().or_else(|| {
            self.pending_approval()
                .map(|row| crate::stream::PendingApproval {
                    session_id: row.session.as_str().to_owned(),
                    request_id: row.approval.as_str().to_owned(),
                    tool: row.verb.clone(),
                    preview: row.reason.clone(),
                })
        });
        let Some(pending) = pending else {
            return;
        };
        if let Some(url) = self.gateway_v2_url.clone() {
            let token = self.gateway_v2_token.clone();
            let session_id = pending.session_id.clone();
            let request_id = pending.request_id.clone();
            std::thread::spawn(move || {
                if let Err(err) = crate::gateway_v2::resolve_approval(
                    &url,
                    token.as_deref(),
                    &session_id,
                    &request_id,
                    allow,
                ) {
                    eprintln!("vikram-companion-overlay: approval resolve failed: {err}");
                }
            });
        }
        if self.control.is_some() {
            self.send_control(Control::Approval {
                id: pending.request_id.clone(),
                allow,
            });
        }
        self.stream.clear_pending_approval();
        self.pending_approvals
            .retain(|row| row.approval.as_str() != pending.request_id);
        self.request_redraw();
    }

    /// The rows the menu shows now: two ordinary actions, or Allow/Deny plus them.
    fn menu_rows(&self) -> &'static [&'static str] {
        menu_rows_for(
            self.pending_approval().is_some(),
            self.capture,
            self.voice
                .as_ref()
                .is_some_and(|voice| voice.speaking() > 0.0),
        )
    }

    fn menu_title(&self) -> String {
        match self.pending_approval() {
            Some(prompt) => format!("allow {}?", prompt.verb),
            None => "companion".to_owned(),
        }
    }

    fn menu_action(&mut self, row: usize) {
        // Act on the row's label, not its index: the rows shift with the capabilities (Look
        // and Ask about area appear only with capture, an approval replaces the set), and an
        // index that meant Look in one branch meant Stop in another.
        let Some(label) = self.menu_rows().get(row).copied() else {
            return;
        };
        match label {
            "Allow" | "Deny" => {
                if let Some(prompt) = self.pending_approval() {
                    let id = prompt.approval.as_str().to_owned();
                    self.send_control(Control::Approval {
                        id,
                        allow: label == "Allow",
                    });
                }
            }
            "Type a message" => self.open_composer(),
            "Look at screen" => {
                self.dismiss_menu();
                self.send_control(Control::Look);
            }
            "Ask about area" => self.enter_draw_mode(),
            "Stop turn" | "Stop turn & speech" => {
                self.dismiss_menu();
                self.send_control(Control::Stop);
            }
            _ => {}
        }
    }

    /// Close the menu the ordinary way (keyboard off, region restated) before an action that
    /// sends a control: Look and Stop both did this inline, by row index, before.
    fn dismiss_menu(&mut self) {
        self.menu_visible = false;
        self.menu_left_at = None;
        self.wants_keyboard(false);
        let _ = self.apply_input_region();
        self.request_redraw();
    }

    /// Arm draw-to-talk: the menu closes and the whole panel takes pointer input (see
    /// [`drag::RegionSpec::drawing`]) so the next press anywhere starts the stroke the release
    /// will turn into an [`Control::AskArea`]. No keyboard is taken — drawing is pointer-only.
    fn enter_draw_mode(&mut self) {
        self.menu_visible = false;
        self.menu_left_at = None;
        self.drawing = true;
        self.stroke.clear();
        self.presence.activity(Instant::now());
        self.wants_keyboard(false);
        if let Err(error) = self.apply_input_region() {
            eprintln!("vikram-companion-overlay: {error}");
        }
        self.request_redraw();
    }

    fn open_composer(&mut self) {
        self.menu_visible = false;
        self.menu_left_at = None;
        self.composer = Some(String::new());
        self.presence.activity(Instant::now());
        self.wants_keyboard(true);
        if let Err(error) = self.apply_input_region() {
            eprintln!("vikram-companion-overlay: {error}");
        }
        self.request_redraw();
    }

    fn close_composer(&mut self) {
        self.composer = None;
        self.wants_keyboard(false);
        if let Err(error) = self.apply_input_region() {
            eprintln!("vikram-companion-overlay: {error}");
        }
        self.request_redraw();
    }

    fn wants_keyboard(&mut self, on: bool) {
        if self.keyboard_on == on {
            return;
        }
        self.keyboard_on = on;
        if let Some(layer) = self.layer.as_ref() {
            layer.set_keyboard_interactivity(if on {
                KeyboardInteractivity::OnDemand
            } else {
                KeyboardInteractivity::None
            });
            layer.commit();
        }
    }

    fn send_control(&self, control: Control) {
        if let Some(url) = self.gateway_v2_url.clone() {
            let token = self.gateway_v2_token.clone();
            let session_id = self
                .stream
                .session_id()
                .map(str::to_owned)
                .unwrap_or_else(|| "companion-default".to_owned());
            match &control {
                Control::Submit(text) => {
                    let text = text.clone();
                    std::thread::spawn(move || {
                        if let Err(err) = crate::gateway_v2::submit_prompt(
                            &url,
                            token.as_deref(),
                            &session_id,
                            &text,
                        ) {
                            eprintln!("vikram-companion-overlay: {err}");
                        }
                    });
                }
                Control::Look => {
                    std::thread::spawn(move || {
                        if let Err(err) = crate::gateway_v2::submit_prompt(
                            &url,
                            token.as_deref(),
                            &session_id,
                            "Take a screenshot of my desktop and tell me what you see.",
                        ) {
                            eprintln!("vikram-companion-overlay: {err}");
                        }
                    });
                }
                Control::AskArea { rect } => {
                    let prompt = format!(
                        "Take a screenshot and focus on screen region x={}, y={}, w={}, h={}. Explain what is there.",
                        rect.x.round() as i32,
                        rect.y.round() as i32,
                        rect.w.round() as i32,
                        rect.h.round() as i32,
                    );
                    std::thread::spawn(move || {
                        if let Err(err) = crate::gateway_v2::submit_prompt(
                            &url,
                            token.as_deref(),
                            &session_id,
                            &prompt,
                        ) {
                            eprintln!("vikram-companion-overlay: {err}");
                        }
                    });
                }
                Control::Stop => {
                    std::thread::spawn(move || {
                        if let Err(err) =
                            crate::gateway_v2::submit_interrupt(&url, token.as_deref(), &session_id)
                        {
                            eprintln!("vikram-companion-overlay: {err}");
                        }
                    });
                }
                _ => {}
            }
        }
        if let Some(sender) = &self.control {
            let _ = sender.send(control);
        }
    }

    fn key_typed(&mut self, event: KeyEvent) {
        if self.composer.is_none() {
            return;
        }
        match event.keysym {
            Keysym::Escape => self.close_composer(),
            Keysym::Return => {
                let text = self.composer.take().unwrap_or_default();
                self.wants_keyboard(false);
                if let Err(error) = self.apply_input_region() {
                    eprintln!("vikram-companion-overlay: {error}");
                }
                let text = text.trim();
                if !text.is_empty() {
                    self.send_control(Control::Submit(text.to_owned()));
                }
            }
            Keysym::BackSpace => {
                if let Some(composer) = self.composer.as_mut() {
                    composer.pop();
                }
            }
            _ => {
                if let (Some(text), Some(composer)) = (event.utf8, self.composer.as_mut()) {
                    for character in text.chars() {
                        if !character.is_control() && composer.chars().count() < 400 {
                            composer.push(character);
                        }
                    }
                }
            }
        }
        self.request_redraw();
    }

    fn draw(&mut self) {
        let now = Instant::now();

        let Some(screen) = self.screen_rect() else {
            if self.layer_since.elapsed() > OUTPUT_GRACE {
                self.fail("the compositor never reported an output geometry, so the sphere has nowhere to go");
            }
            return;
        };

        let cursor = self.tracker.as_ref().and_then(CursorTracker::sample);
        // Hover is read from the compositor's global pointer, so it works in both modes and does
        // not need a permanent input region around the sphere. The window is last frame's: a
        // frame of lag on a proximity menu is invisible.
        self.update_menu(cursor);
        self.log_degrade_once();

        // The presence decides whether anything is drawn at all, and it is asked before the answer
        // is read: `Stream::open` is a comparison on the hold, not a walk over the text, so a
        // hidden presence costs nothing however long the last answer was. Nothing below the hidden
        // return runs while hidden — no typing head, no window, no buffers, no margins.
        let now_ms = bridge::now_ms();
        // A hand holding the sphere still counts as busy: motion events refresh the idle clock,
        // a held-still drag sends none, and the sphere must not fade out from under the hand.
        let busy = presence::busy(self.link_state.as_ref(), self.stream.open(now_ms), now_ms)
            || self.drag.is_some()
            || !self.stroke.is_empty();
        let presence = self.presence.observe(now, busy);

        if let Some(tracker) = &self.tracker {
            tracker.set_mode(self.tracking_mode(presence.draw()));
        }

        if !presence.draw() {
            // A hidden presence has no menu, no composer and no stroke: release all three
            // before the blank frame (a stroke freed here asks about nothing).
            if self.composer.is_some() || self.menu_visible || self.drawing {
                self.composer = None;
                self.menu_visible = false;
                self.drawing = false;
                self.stroke.clear();
                self.wants_keyboard(false);
                if let Err(error) = self.apply_input_region() {
                    eprintln!("vikram-companion-overlay: {error}");
                }
            }
            // Hidden is transparent, not unmapped: one blank frame, then no more drawing until
            // an event wakes the presence.
            if !self.cleared {
                match self.clear_surface() {
                    // A buffer still held by the compositor is tried again next frame; the last
                    // drawn frame is already the end of the fade.
                    Ok(true) => {
                        self.cleared = true;
                        self.pacer.on_cleared();
                    }
                    Ok(false) => {}
                    Err(error) => self.fail(error),
                }
            }
            self.last_activity = FrameActivity::HiddenCleared;
            self.last_frame = now;
            return;
        }
        if self.cleared {
            self.cleared = false;
            self.pacer.mark_dirty();
        }

        let mut placement = layout::place(
            self.mode,
            cursor,
            screen,
            self.config,
            self.radius,
            &mut self.side_memory,
        );
        // The reticle form in cursor mode sits on the pointer tip instead of beside it:
        // the centre is offset by the hotspot's (-4, -7)-cell seat, clamped to the
        // output. A missing or non-finite pointer keeps `place`'s docked fallback, and a
        // pin or a drag still outranks this centre through `anchor_centre` below.
        if reticle_at_tip(self.form, self.mode)
            && let Some(cursor) = cursor.filter(|point| point.x.is_finite() && point.y.is_finite())
        {
            placement.rect = layout::on_tip(
                cursor,
                screen,
                self.config,
                cursor_hotspot_offset(self.unit),
            );
            placement.mode = Mode::Cursor;
        }
        // Cursor mode stops following once the pointer is near enough to press the sphere (see
        // `proximity_frozen`): at follow equilibrium the pointer rests `radius + gap` from the
        // centre, outside the grab rect, so the sphere evaded every press. Frozen, it stands
        // still for the press; a drag then pins it where it was dropped. The reticle on
        // the tip is exempt (`freeze_applies`): it follows the pointer every frame.
        self.cursor_frozen = proximity_frozen(
            self.cursor_frozen,
            freeze_applies(self.form, self.mode)
                && self.pinned.is_none()
                && self.drag.is_none()
                && self.placed,
            cursor,
            self.sphere_centre(),
            self.radius,
        );
        // A pin outranks the mode: docked placement at the saved spot, or at the spot a drag just
        // dropped the sphere on. A drag in progress or the proximity freeze outranks cursor
        // placement next: the sphere stays at the centre of the panel it already has until the
        // hand moves it (see `drag::anchor_centre`). The centre is clamped first so the whole
        // sphere stays on the output even when the monitors changed under an older pin.
        // Drawing holds the panel still too: a panel that followed the cursor mid-stroke would
        // move the ground under the ink and skew the global box the release reports.
        let hold = self.drag.is_some() || self.cursor_frozen || self.drawing;
        let target = drag::anchor_centre(
            self.pinned,
            hold,
            self.window,
            placement.rect.centre(),
            self.config.window,
            self.panel,
            screen,
        );
        let mode = if self.pinned.is_some() {
            Mode::Docked
        } else {
            placement.mode
        };
        if mode != self.placed_mode {
            // A mode change — the launch flag, a pin, or cursor mode degrading to docked because
            // the pointer is gone — is carried by the spring below. Nothing appears or disappears,
            // so the entrance is not replayed.
            self.presence.set_mode(mode);
            self.placed_mode = mode;
            self.pacer.mark_dirty();
        }

        let t = self.started.elapsed().as_secs_f32();
        let speaking = self.voice.as_ref().map_or(0.0, |voice| voice.speaking());
        let listening = self.voice.as_ref().map_or(0.0, |voice| voice.listening());
        let blink_active = presence.entrance_t >= 1.0 && blink_t(t) > 0.0;
        if blink_active != self.last_blink_active || self.menu_visible != self.last_menu_visible {
            self.pacer.mark_dirty();
        }

        let moving = !self.placed || self.drag.is_some() || !self.spring.is_settled(target, 0.05);
        let mood_changed = self
            .link_state
            .as_ref()
            .is_some_and(|feed| feed.mood_at(now_ms) != self.last_mood);
        let active = moving
            || busy
            || presence.phase != presence::Phase::Showing
            || presence.lift != 0
            || presence.intensity < 1.0
            || speaking > 0.0
            || listening > 0.0
            || blink_active
            || mood_changed
            || self.menu_visible
            || self.composer.is_some()
            || self.pending_approval().is_some();
        let activity = classify_activity(active, self.reduced_motion);
        self.last_activity = activity;

        if self.pacer.frame_pending() {
            return;
        }
        if !self.pacer.should_draw(now, activity, true) {
            self.last_frame = now;
            return;
        }
        if !self.has_free_buffer() {
            self.cache_misses += 1;
            return;
        }

        let delta = now.duration_since(self.last_frame).as_secs_f64();
        self.last_frame = now;

        // On screen, so the bubble is read now: the typing head advances and the answer's tail is
        // windowed to the room the panel has. The equalizer's level is the host's speaking
        // envelope — the bubble belongs to the words being read aloud, so listening does not move
        // it — and silence (no voice feed) is the zero it always drew.
        self.stream.set_voice(speaking);
        let menu_visible = self.menu_visible;
        let menu_rows = self.menu_rows();
        let menu_title = self.menu_title();
        let plan = self.stream.plan().cloned().filter(|plan| {
            self.dismissed_plan
                .as_ref()
                .is_none_or(|(title, steps)| title != &plan.title || steps != &plan.steps)
        });
        // A waiting approval takes the bubble over: the menu row names the verb, but the
        // decision needs the resource and the reason too, and those are the bubble's whole
        // job. The caption resumes underneath once the approval resolves. Computed before
        // the stream view borrows the stream.
        let approval_text = match (
            self.pending_approval(),
            self.stream.pending_approval(),
            &self.composer,
        ) {
            (Some(row), _, None) => Some(approval_caption(row)),
            (None, Some(pending), None) => Some(format!("{}\n{}", pending.tool, pending.preview)),
            _ => None,
        };
        let approval_buttons = self.stream.pending_approval().is_some() && self.composer.is_none();
        let view = self.stream.view(now_ms);
        // The thought cloud: while the turn is thinking and no character has arrived yet,
        // the bubble carries cycling dots instead of staying empty above the sphere. The
        // first streamed characters replace them — the bubble morphs by swapping its text.
        let thinking_bare = self.link_state.as_ref().is_some_and(|feed| feed.thinking)
            && view.is_none_or(|view| view.visible_chars == 0);
        let dots = thinking_dots(t);
        // The agent's draw caption rides the bubble while its marks stand and no streamed
        // text has arrived — the marks say "this", the caption says what "this" is.
        let agent_label = self
            .link_state
            .as_ref()
            .filter(|state| !state.agent_ink.is_empty())
            .and_then(|state| state.agent_ink_label.clone());
        let (text, visible_chars) = match &approval_text {
            Some(caption) => (caption.as_str(), caption.chars().count()),
            None if agent_label.is_some() && thinking_bare => {
                let label = agent_label.as_deref().unwrap_or_default();
                (label, label.chars().count())
            }
            None if thinking_bare => (dots, dots.len()),
            None => (
                view.map(|view| view.text).unwrap_or_default(),
                view.map(|view| view.visible_chars).unwrap_or(0),
            ),
        };
        let voice_level = view.map(|view| view.level).unwrap_or(0.0);

        if !self.placed {
            self.spring.snap_to(target);
            self.placed = true;
        }
        // A drag is 1:1 with the pointer: the damped spring is for placement, not for the hand.
        if self.drag.is_some() {
            self.spring.snap_to(target);
        }
        let position = self.spring.step(target, delta);
        let sphere_rect = Rect::centred(position, self.config.window);
        // The panel hangs off the sphere's bottom-right corner, which is the point the mode's
        // placement has always pinned: docked, that corner is the corner the sphere always had.
        let panel_rect = layout::anchored_at(sphere_rect, self.panel, screen);
        self.window = panel_rect;

        // Layer-shell margins are relative to the output's own edge, not to the
        // global layout: on a second monitor at x=1920, sending the global x
        // placed the panel 1920 px to the right of where it belongs.
        let wanted = margins_for(panel_rect, screen);
        if takes_margins(&mut self.last_margins, wanted)
            && let Some(layer) = self.layer.as_ref()
        {
            layer.set_margin(wanted.0, 0, 0, wanted.1);
        }

        let mut state = match &self.link_state {
            Some(feed) => bridge::companion(feed, now_ms, t),
            None => CompanionState {
                t,
                ..CompanionState::default()
            },
        };
        // The renderer blends from the previous mood for 120 ms; it needs the frame the change
        // happened on. A mood that expires on its own is a change like any other.
        if state.mood != self.last_mood {
            state.prev_mood = self.last_mood;
            state.mood_changed_at = t;
            self.mood_changed_at = t;
            self.last_mood = state.mood;
        }
        // The mood change's squash impulse, damped over the next couple of seconds; reduced
        // motion stills it like every other movement.
        state.squash = if self.reduced_motion {
            0.0
        } else {
            squash_impulse(t - self.mood_changed_at)
        };
        state.entrance = self.presence.entrance().render();
        state.entrance_t = presence.entrance_t;
        state.reduced_motion = self.reduced_motion;
        // The emote's fade-in is stamped on the animation clock, like the mood blend above.
        if state.emote != self.last_emote {
            self.last_emote = state.emote;
            self.emote_changed_at = t;
        }
        state.emote_t = bridge::emote_fade(t, self.emote_changed_at);
        // The globe looks at the pointer: the raw look, smoothed per drawn frame so the gaze
        // travels toward the cursor instead of teleporting with each Hyprland sample. No
        // pointer sample (non-Hyprland wlroots) decays the look back to straight ahead.
        // While a tool runs, the gaze goes to its window instead (see
        // [`effective_look_point`]); resolving it costs one bounded `clients` request per
        // distinct resource, on the change only.
        let tool_resource = self
            .link_state
            .as_ref()
            .and_then(|state| state.tool_resource.clone());
        if tool_resource != self.tool_resource_seen {
            self.tool_resource_seen = tool_resource.clone();
            self.tool_centre = tool_resource.and_then(|needle| {
                Hyprland::detect()
                    .ok()
                    .and_then(|hypr| hypr.clients())
                    .and_then(|clients| {
                        crate::hypr::find_window(&clients, &needle).map(|w| w.centre)
                    })
            });
        }
        let (look_x, look_y) =
            layout::look_at(position, effective_look_point(cursor, self.tool_centre));
        self.look_x += (look_x - self.look_x) * 0.3;
        self.look_y += (look_y - self.look_y) * 0.3;
        state.look_x = self.look_x;
        state.look_y = self.look_y;
        // Accumulated spin: advance at this frame's mood rate and hand the renderer the
        // angle, so switching mood changes the speed instead of snapping the globe to
        // rate*t's new value mid-turn.
        self.spin_yaw = advance_spin(
            self.spin_yaw,
            state.mood,
            state.thinking,
            delta as f32,
            self.reduced_motion,
        );
        state.accumulate_spin = true;
        state.spin_yaw = self.spin_yaw;
        // The voice envelopes are the host's, not the feed's: `vikram companion` raises them from
        // its speaker and ears threads, and a run with no audio leaves both at zero. Read every
        // frame so a level that drops mid-word is seen on the next one.
        if self.voice.is_some() {
            state.speaking = speaking;
            state.listening = listening;
        }
        // The sphere blinks on its own clock once the entrance has settled; during the entrance
        // the lid belongs to the entrance's picture and stays open.
        state.blink_t = if state.entrance_t >= 1.0 {
            blink_t(t)
        } else {
            0.0
        };
        // The drawn form is a launch choice, not the feed's: `bridge::companion` and the
        // default state both leave the globe, so stamp it last, like voice/look/emote above.
        // The cursor form is reticle-only in the renderer: emote, readout, entrance and
        // squash are drawn inside its Sphere arm, so none of them appear there (a blink
        // still reaches it through `blink_t`, which the cursor draw reads itself). The panel
        // bubble/card are this crate's own drawing, anchored to the frame's measured top, so
        // they are untouched by the form drawn inside the sphere's square.
        state.form = self.form;
        state.size = self.size;
        state.look = self.look;
        let sphere: Frame =
            vikram_companion::render(&state, self.sphere_side, self.sphere_side, self.unit);

        // Marks the agent drew for the operator this turn, shifted from global logical
        // pixels into this frame's panel pixels. They take the ink layer over the user's
        // own in-progress stroke: the two are never on screen together in practice (the
        // operator draws between turns, the agent during one), and if they were, the
        // agent's instructions are the ones that must stay readable.
        let agent_ink: Vec<(f64, f64)> = self
            .link_state
            .as_ref()
            .map(|state| {
                state
                    .agent_ink
                    .iter()
                    .map(|point| (point.x - self.window.x, point.y - self.window.y))
                    .collect()
            })
            .unwrap_or_default();
        let ink: &[(f64, f64)] = if agent_ink.is_empty() {
            &self.stroke
        } else {
            &agent_ink
        };

        let content = panel::Content {
            sphere: &sphere,
            sphere_lift: presence.lift,
            text,
            visible_chars,
            level: voice_level,
            plan: plan.as_ref().map(|plan| panel::Plan {
                title: &plan.title,
                steps: &plan.steps,
                done: &plan.done,
                active_index: plan.active_index,
            }),
            // The user's stroke while drawing (empty whenever not: every exit path —
            // release, presence hide — clears it), or the agent's marks while a turn drew.
            ink,
        };
        let composer_display = self.composer.as_ref().map(|text| format!("> {text}_"));
        let extra = panel::Extra {
            menu: menu_visible.then_some(menu_rows),
            menu_title: &menu_title,
            composer: composer_display.as_deref(),
            approval_buttons,
        };
        let composed = panel::compose_with_look(self.panel, &content, extra, self.look);
        self.hits = composed.hits;
        if let Err(error) = self.apply_input_region() {
            eprintln!("vikram-companion-overlay: {error}");
        }
        let intensity = presence.intensity * presence.alpha;
        match self.upload(&composed.frame, intensity) {
            Ok(true) => {
                self.frames += 1;
                self.last_menu_visible = self.menu_visible;
                self.last_blink_active = blink_active;
                self.pacer.on_frame_submitted(now, activity);
            }
            Ok(false) => self.cache_misses += 1,
            Err(error) => self.fail(error),
        }
    }

    fn upload(&mut self, frame: &Frame, intensity: f32) -> Result<bool, String> {
        let Some(layer) = self.layer.clone() else {
            return Ok(false);
        };
        let stride = buffer::stride_for(self.panel.0);
        for index in 0..self.buffers.len() {
            let buffer = &mut self.buffers[index];
            let Some(canvas) = buffer.canvas(&mut self.pool) else {
                continue;
            };
            buffer::write_at(frame, canvas, stride, intensity)
                .map_err(|error| error.to_string())?;
            let wl_surface = layer.wl_surface().clone();
            buffer
                .attach_to(&wl_surface)
                .map_err(|error| format!("cannot attach the buffer: {error}"))?;
            wl_surface.damage(0, 0, self.panel.0 as i32, self.panel.1 as i32);
            wl_surface.frame(&self.qh, wl_surface.clone());
            layer.commit();
            return Ok(true);
        }
        Ok(false)
    }

    /// Blank the surface once, when the presence hides. The surface is not unmapped: the
    /// compositor keeps a mapped, transparent layer, and the next event draws into it again.
    /// `Ok(false)` means every buffer is still in flight; the caller tries again next frame.
    fn clear_surface(&mut self) -> Result<bool, String> {
        let Some(layer) = self.layer.clone() else {
            return Ok(false);
        };
        for index in 0..self.buffers.len() {
            let buffer = &mut self.buffers[index];
            let Some(canvas) = buffer.canvas(&mut self.pool) else {
                continue;
            };
            canvas.fill(0);
            buffer
                .attach_to(layer.wl_surface())
                .map_err(|error| format!("cannot attach the blank buffer: {error}"))?;
            layer
                .wl_surface()
                .damage(0, 0, self.panel.0 as i32, self.panel.1 as i32);
            layer.commit();
            return Ok(true);
        }
        Ok(false)
    }

    fn ensure_buffers(&mut self) -> Result<(), String> {
        let stride = buffer::stride_for(self.panel.0) as i32;
        let needed = pool_bytes(self.panel).ok_or_else(|| {
            format!(
                "the {}x{} panel is too large for the shared-memory pool",
                self.panel.0, self.panel.1
            )
        })?;
        if self.pool.len() < needed {
            self.pool
                .resize(needed)
                .map_err(|error| format!("cannot grow the buffer pool: {error}"))?;
        }
        while self.buffers.len() < BUFFER_RING {
            let (buffer, _canvas) = self
                .pool
                .create_buffer(
                    self.panel.0 as i32,
                    self.panel.1 as i32,
                    stride,
                    wl_shm::Format::Argb8888,
                )
                .map_err(|error| format!("cannot allocate a frame buffer: {error}"))?;
            self.buffers.push(buffer);
        }
        Ok(())
    }

    /// Create the layer surface on `output` with the fixed launch state, and remember
    /// both the target and the moment: the target stands in for the not-yet-arrived
    /// `enter`, and the moment restarts the configure grace. Used once at startup (after
    /// the roundtrip that names a chosen output) and by every hot-plug recreation.
    fn create_layer(&mut self, output: Option<&wl_output::WlOutput>) {
        let layer_output = output.cloned();
        let surface = self.compositor.create_surface(&self.qh);
        let layer = self.layer_shell.create_layer_surface(
            &self.qh,
            surface,
            Layer::Overlay,
            Some(NAMESPACE),
            output,
        );
        configure_layer(&layer, self.panel);
        self.layer = Some(layer);
        self.layer_output = layer_output;
        self.layer_since = Instant::now();
        self.configured = false;
    }

    /// Recreate the layer surface on the output a `--output` selector now resolves to,
    /// when that differs from where the surface is. Returns whether it recreated.
    ///
    /// Layer-shell offers no rebind, so a move destroys the old `wl_surface` and makes a
    /// new one; SCTK's drop does exactly that (the layer object, then the surface). What
    /// survives the move is everything that is not tied to that surface: the pin (kept
    /// verbatim, and clamped into the new output by the draw path's existing logic), the
    /// buffer pool and its buffers (pool objects are surface-independent; a buffer still
    /// attached to the dead surface simply has no canvas until the compositor releases
    /// it), the stream, approvals, mood and animation state. What is cancelled, mirroring
    /// the presence-hide cleanup in `draw`, is the transient input state whose
    /// coordinates named the old surface: drag, draw stroke, composer (typed text is
    /// lost, like a presence hide loses it), menu and its keyboard ask. Per-surface
    /// caches (input-region key, margins, frame-pending, entered output, placed) are
    /// reset so the new surface restates its region and margins and snaps — springs do
    /// not travel across monitors — to the clamped pin or the new output's placement.
    ///
    /// `gone` is an output being destroyed right now: SCTK calls `output_destroyed`
    /// before removing it from `OutputState`, so positions taken from the live list
    /// would still name the dead output as both current and desired. Callers outside
    /// that callback pass `None`.
    fn move_to_desired_output(&mut self, gone: Option<&wl_output::WlOutput>) -> bool {
        // Only an established surface moves: before the first configure/enter the
        // startup choice in `run` still owns placement, and re-deciding from a
        // not-yet-entered surface would recreate on every early output event.
        if self.layer.is_none() || self.exit || (!self.configured && self.output.is_none()) {
            return false;
        }
        let Some(selector) = self.output_selector.clone() else {
            return false;
        };
        let pairs: Vec<(wl_output::WlOutput, layout::OutputInfo)> = self
            .output_descriptors()
            .into_iter()
            .filter(|(output, _)| gone.is_none_or(|gone| output != gone))
            .collect();
        let descriptors: Vec<layout::OutputInfo> = pairs
            .iter()
            .map(|(_, descriptor)| descriptor.clone())
            .collect();
        let position_of =
            |needle: &wl_output::WlOutput| pairs.iter().position(|(output, _)| output == needle);
        let resolved = layout::resolve_output(&descriptors, Some(&selector));
        let matched = resolved.as_ref().is_some_and(|resolved| resolved.matched);
        let desired = resolved.and_then(|resolved| {
            descriptors
                .iter()
                .position(|descriptor| std::ptr::eq(descriptor, resolved.info))
        });
        // The entered output wins while it still exists; the creation target covers
        // the window after a recreation, before the new surface's `enter`.
        let current = self
            .output
            .as_ref()
            .and_then(&position_of)
            .or_else(|| self.layer_output.as_ref().and_then(position_of));
        if !layout::output_move_needed(current, desired) {
            return false;
        }
        let desired_output = desired
            .and_then(|index| pairs.get(index))
            .map(|(output, _)| output.clone());
        let where_to = match desired
            .and_then(|index| pairs.get(index))
            .map(|(_, descriptor)| descriptor.name.clone())
        {
            Some(name) if !name.is_empty() => format!("output {name}"),
            _ if matched => "the chosen output".to_owned(),
            _ => "the first available output".to_owned(),
        };

        self.composer = None;
        self.menu_visible = false;
        self.menu_left_at = None;
        self.drawing = false;
        self.stroke.clear();
        self.drag = None;
        self.bubble_click = false;
        self.button_down = false;
        self.clicks.cancel();
        self.cursor_frozen = false;
        self.keyboard_on = false;
        self.keyboard_focused = false;
        self.hits = panel::Hits::default();
        self.output = None;
        self.input_key = None;
        self.last_margins = None;
        // The dead surface's frame callback will never arrive; leaving it pending
        // would gate every draw on the new surface forever.
        self.pacer.frame_pending = false;
        self.pacer.mark_dirty();
        self.closed_move_since = None;
        self.placed = false;

        // Dropping the layer destroys the layer object and its `wl_surface` once the
        // last clone drops; a dispatch frame holding one (the `closed` path) defers
        // that destroy only until the handler returns, which is still before any new
        // event is dispatched.
        self.layer.take();
        self.create_layer(desired_output.as_ref());
        if let Err(error) = self.ensure_buffers() {
            self.fail(error);
            return true;
        }
        // The new surface starts with keyboard interactivity `None` (`configure_layer`)
        // and no input region: restate the sphere's region on it now, as at startup.
        if let Err(error) = self.apply_input_region() {
            eprintln!("vikram-companion-overlay: {error}");
        }
        if let Some(layer) = self.layer.as_ref() {
            layer.commit();
        }
        eprintln!(
            "vikram-companion-overlay: moved the sphere to {where_to} for --output {selector:?}"
        );
        true
    }

    fn screen_rect(&self) -> Option<Rect> {
        rect_of(&self.output_info()?)
    }

    /// Every output the toolkit currently knows, paired with its pure descriptor, in the
    /// toolkit's order — the order a numeric `--output` index counts in.
    fn output_descriptors(&self) -> Vec<(wl_output::WlOutput, layout::OutputInfo)> {
        self.output_state
            .outputs()
            .map(|output| {
                let info = self.output_state.info(&output);
                let descriptor = layout::OutputInfo {
                    name: info
                        .as_ref()
                        .and_then(|info| info.name.clone())
                        .unwrap_or_default(),
                    rect: info.as_ref().and_then(rect_of).unwrap_or_default(),
                };
                (output, descriptor)
            })
            .collect()
    }

    /// The output a `--output` selector genuinely matched, if this run has one. `None` for no
    /// selector and for a miss (the miss is logged once, at startup in `run`); a miss never
    /// masks the entered output or the first one, which `output_info` falls through to.
    fn chosen_output(&self) -> Option<wl_output::WlOutput> {
        let selector = self.output_selector.as_deref()?;
        let pairs = self.output_descriptors();
        let descriptors: Vec<layout::OutputInfo> = pairs
            .iter()
            .map(|(_, descriptor)| descriptor.clone())
            .collect();
        let resolved = layout::resolve_output(&descriptors, Some(selector))?;
        if !resolved.matched {
            return None;
        }
        let index = descriptors
            .iter()
            .position(|descriptor| std::ptr::eq(descriptor, resolved.info))?;
        pairs.get(index).map(|(output, _)| output.clone())
    }

    fn output_info(&self) -> Option<smithay_client_toolkit::output::OutputInfo> {
        // The output the surface actually entered wins: it is where the compositor put the
        // layer, selector or not. Before that enter arrives, a matched `--output` selector
        // names the intended monitor; failing both, the first output, as before. Placement,
        // margins and the pin clamp all read through `screen_rect`, so they follow whichever
        // output this settles on — a pin saved for another monitor clamps inside this one.
        if let Some(output) = self.output.as_ref()
            && let Some(info) = self.output_state.info(output)
        {
            return Some(info);
        }
        if let Some(chosen) = self.chosen_output()
            && let Some(info) = self.output_state.info(&chosen)
        {
            return Some(info);
        }
        self.output_state
            .outputs()
            .find_map(|output| self.output_state.info(&output))
    }

    fn cursor_availability(&self) -> Availability {
        match self.tracker.as_ref() {
            Some(tracker) => tracker.availability(),
            None => Availability::Unavailable(
                self.cursor_note
                    .clone()
                    .unwrap_or_else(|| "no cursor source".to_string()),
            ),
        }
    }

    fn log_degrade_once(&mut self) {
        if self.degraded_logged || self.mode == Mode::Docked {
            return;
        }
        if let Some(note) = self.cursor_note.clone() {
            eprintln!(
                "vikram-companion-overlay: {note}; docked at the output's bottom-right corner instead"
            );
            self.degraded_logged = true;
            return;
        }
        let Some(tracker) = self.tracker.as_ref() else {
            return;
        };
        if tracker.sample().is_some() || self.started.elapsed() < CURSOR_GRACE {
            return;
        }
        let reason = match tracker.availability() {
            Availability::Unavailable(reason) => reason,
            Availability::Waiting => {
                format!("no cursorpos reply within {} ms", CURSOR_GRACE.as_millis())
            }
            Availability::Live(_) => return,
        };
        eprintln!(
            "vikram-companion-overlay: the pointer position is unavailable ({reason}); docked at the \
             output's bottom-right corner instead"
        );
        self.degraded_logged = true;
    }

    /// One command from the host's tray: show or put away the presence, or end the run.
    /// Show and Hide go through the presence's own hold, so a shown sphere plays its
    /// entrance and a hidden one stays hidden through whatever the feed does next.
    fn overlay_cmd(&mut self, cmd: OverlayCmd) {
        let now = Instant::now();
        match cmd {
            OverlayCmd::Show => self.presence.show(now),
            OverlayCmd::Hide => self.presence.dismiss(now),
            OverlayCmd::Quit => self.exit = true,
        }
        self.request_redraw();
    }

    /// One thing the feed said: the only place a mood reaches the face.
    fn link_event(&mut self, event: channel::Event<bridge::LinkEvent>) {
        // No endpoint on the in-process path: nothing there has an address, and naming the default
        // one would describe a server this process never opened.
        let local = self.link_url.is_none();
        let url = self
            .link_url
            .clone()
            .unwrap_or_else(|| bridge::DEFAULT_URL.to_string());
        let channel::Event::Msg(event) = event else {
            // Every sender is gone, so nothing further will arrive: the face must stop claiming a
            // live feed and the bubble must let go of words from a stream that is not there.
            if feed_closed(&mut self.link_state, &mut self.stream) {
                eprintln!("{}", closed_line(local, &url));
            }
            return;
        };
        if let Some(note) = event.note(&url) {
            eprintln!("vikram-companion-overlay: {note}");
        }
        match event {
            bridge::LinkEvent::Ready => {
                self.link_state = Some(bridge::BridgeState::idle());
                self.presence.activity(Instant::now());
            }
            bridge::LinkEvent::Event(wire) => {
                // Every event is activity: it resets the idle clock and wakes a hidden presence.
                // Two of them also earn a short animation; the upset shake is the mood the
                // bridge already set, not a separate one.
                let now = Instant::now();
                self.presence.activity(now);
                match absorb_event(
                    &mut self.link_state,
                    &mut self.stream,
                    &mut self.pending_approvals,
                    &wire,
                ) {
                    presence::Reaction::Bounce => self.presence.bounce(now),
                    presence::Reaction::Dim => self.presence.dim(now),
                    presence::Reaction::None => {}
                }
                self.follow_agent_target(&wire);
            }
            // The stream ended, or the budget is spent and the bridge is retrying at the cap:
            // there is no feed right now, so the face stops claiming one and the bubble stops
            // showing words from a stream that is gone. A later `Ready` claims a feed again.
            bridge::LinkEvent::Lost(_) | bridge::LinkEvent::Gave(_) => {
                feed_closed(&mut self.link_state, &mut self.stream);
            }
            _ => {}
        }
        self.request_redraw();
    }
}

/// The sphere's own blink: every few seconds the lid closes and opens over ~160 ms, a smooth
/// sine so the eye shuts rather than snaps. A pure function of the animation clock — no producer,
/// no state — so it costs nothing per frame and is identical on every run.
fn blink_t(t: f32) -> f32 {
    /// Seconds between blinks.
    const PERIOD: f32 = 3.7;
    /// How long the lid takes to close and open again, in seconds.
    const SPAN: f32 = 0.16;
    let phase = t.rem_euclid(PERIOD);
    if phase >= SPAN {
        return 0.0;
    }
    (phase / SPAN * std::f32::consts::PI).sin()
}

/// The squash impulse a mood change earns, `elapsed` seconds after the change on the
/// animation clock: a damped spring in closed form — wide first, overshooting tall, settling
/// within a couple of seconds. The reference springs its squash from the body's bounces; a
/// mood flip is our bounce. Pure, like the blink.
fn squash_impulse(elapsed: f32) -> f32 {
    if !elapsed.is_finite() || elapsed <= 0.0 {
        return 0.0;
    }
    ((elapsed * 14.0).sin() * (-elapsed * 3.5).exp()).clamp(-1.0, 1.0)
}

/// The thought cloud's text while a turn is thinking but has said nothing yet: one dot per
/// 0.4 s, wrapping. The reference shows a thinking cloud before the speech bubble morphs in;
/// here the bubble itself carries the dots until the first real characters arrive.
fn thinking_dots(t: f32) -> &'static str {
    if !t.is_finite() || t <= 0.0 {
        return ".";
    }
    match (t / 0.4).floor() as i64 % 3 {
        0 => ".",
        1 => "..",
        _ => "...",
    }
}

/// Advance the accumulated spin by one frame's worth: the renderer's rate for this mood
/// over `dt` seconds, wrapped into one turn so the angle never grows without bound. Reduced
/// motion freezes it, a backwards or non-finite step is no step. Pure, like the blink.
fn advance_spin(yaw: f32, mood: Mood, thinking: bool, dt: f32, reduced_motion: bool) -> f32 {
    if reduced_motion || !dt.is_finite() || dt <= 0.0 || !yaw.is_finite() {
        return yaw;
    }
    (yaw + vikram_companion::spin_rate(mood, thinking) * dt).rem_euclid(std::f32::consts::TAU)
}

/// Where the globe looks this frame: the window a tool is working in, while one is known,
/// over the pointer. The reference hops to its tool's spot; ours stays planted and glances —
/// the placement (spring, pin, panel anchor) is never disturbed by a tool it cannot see.
fn effective_look_point(cursor: Option<Point>, tool_centre: Option<Point>) -> Option<Point> {
    tool_centre.or(cursor)
}

/// What one feed event does to the face: the state it leaves, the words it adds, and the reaction
/// it earns. The host keeps the clock and the wake-up, and everything else is here, so the event
/// path can be driven without a compositor.
fn absorb_event(
    link_state: &mut Option<bridge::BridgeState>,
    stream: &mut crate::stream::Stream,
    pending: &mut Vec<ApprovalRow>,
    wire: &WireEvent,
) -> presence::Reaction {
    let prev = link_state.clone().unwrap_or_default();
    *link_state = Some(bridge::absorb(&prev, wire));
    stream.absorb(wire);
    // The menu turns into Allow/Deny only while the runtime is actually blocked. Approvals
    // queue oldest-first (a second request must not hide the first), and a resolved one
    // leaves the queue however it was answered (this sphere, the TUI, or an allow-list rule).
    match &wire.event {
        EventKind::ApprovalRequested(row) => {
            if !pending.iter().any(|queued| queued.approval == row.approval) {
                pending.push(row.clone());
            }
        }
        EventKind::ApprovalResolved { approval, .. } => {
            pending.retain(|queued| &queued.approval != approval);
        }
        _ => {}
    }
    presence::reaction(&wire.event)
}

/// The in-process feed's thread.
///
/// It stands where the socket used to: each [`WireEvent`] the runtime published becomes one
/// [`bridge::LinkEvent::Event`] on the same channel [`bridge::Link`] writes to, so the face reads
/// both feeds through one path. There is nothing to reconnect to — when the bus's senders are gone
/// the thread returns, the channel closes, and the face behaves exactly as it does for a stream
/// that ended.
struct Bus {
    stop: Arc<AtomicBool>,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl Bus {
    /// Start forwarding `receiver` into `out`, on a thread of its own: the overlay owns the main
    /// one.
    fn spawn(receiver: Receiver<WireEvent>, out: channel::Sender<bridge::LinkEvent>) -> Bus {
        let stop = Arc::new(AtomicBool::new(false));
        let asked = Arc::clone(&stop);
        let worker = std::thread::Builder::new()
            .name("vikram-companion-bus".to_owned())
            .spawn(move || {
                loop {
                    match receiver.recv_timeout(BUS_POLL) {
                        Ok(wire) => {
                            if out.send(bridge::LinkEvent::Event(Box::new(wire))).is_err() {
                                return;
                            }
                        }
                        // Nothing is waiting: the one moment a stop request can be honoured
                        // without dropping an event that is already on its way.
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                            if asked.load(Ordering::Relaxed) {
                                return;
                            }
                        }
                        // Every sender is gone: the bus is closed, and so is this feed.
                        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return,
                    }
                }
            })
            .ok();
        Bus { stop, worker }
    }
}

impl Drop for Bus {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(worker) = self.worker.take() {
            // Ends at the first moment the channel is quiet, so nothing already forwarded is
            // dropped on the way out; a closed bus ends it at once.
            let _ = worker.join();
        }
    }
}

/// The tray-command forwarder's thread: the [`Bus`] pattern for [`OverlayCmd`] — a std
/// receiver from the host, polled on the same cadence, forwarded into the event loop. When
/// every sender is gone (the host's tray died with its process) the thread returns and the
/// sphere simply has no outside commands any more, exactly like a closed feed.
struct CmdForwarder {
    stop: Arc<AtomicBool>,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl CmdForwarder {
    fn spawn(
        receiver: std::sync::mpsc::Receiver<OverlayCmd>,
        out: channel::Sender<OverlayCmd>,
    ) -> CmdForwarder {
        let stop = Arc::new(AtomicBool::new(false));
        let asked = Arc::clone(&stop);
        let worker = std::thread::Builder::new()
            .name("vikram-companion-cmds".to_owned())
            .spawn(move || {
                loop {
                    match receiver.recv_timeout(BUS_POLL) {
                        Ok(cmd) => {
                            if out.send(cmd).is_err() {
                                return;
                            }
                        }
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                            if asked.load(Ordering::Relaxed) {
                                return;
                            }
                        }
                        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return,
                    }
                }
            })
            .ok();
        CmdForwarder { stop, worker }
    }
}

impl Drop for CmdForwarder {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

/// An output's box in global logical pixels, from its advertised logical geometry. `None`
/// while the compositor has not reported one — the same not-yet-known the draw path waits out.
fn rect_of(info: &smithay_client_toolkit::output::OutputInfo) -> Option<Rect> {
    let (width, height) = info.logical_size?;
    let (x, y) = info.logical_position.unwrap_or((0, 0));
    Some(Rect::new(
        f64::from(x),
        f64::from(y),
        f64::from(width),
        f64::from(height),
    ))
}

/// The layer surface's fixed launch state, applied in the one place it is created (`run`),
/// after the optional startup output roundtrip has named the chosen output.
fn configure_layer(layer: &LayerSurface, panel_size: (u32, u32)) {
    layer.set_layer(Layer::Overlay);
    layer.set_anchor(Anchor::TOP | Anchor::LEFT);
    layer.set_exclusive_zone(0);
    layer.set_keyboard_interactivity(KeyboardInteractivity::None);
    layer.set_size(panel_size.0, panel_size.1);
    // The window is transparent by design; saying so explicitly keeps the compositor from
    // treating the unlit pixels as opaque if the default ever changes.
    layer.set_opaque_region(None);
}

/// Top/left layer-shell margins for a global panel rect on `screen`. Margins are
/// output-relative; a global coordinate on a non-zero-origin output is off by the
/// output's origin.
fn margins_for(panel: Rect, screen: Rect) -> (i32, i32) {
    // Signed: the panel may extend past the output so the sphere can reach the top and left edges.
    // Layer-shell takes i32 margins; a negative one moves the surface off-screen to be clipped.
    let top = (panel.y - screen.y).round() as i32;
    let left = (panel.x - screen.x).round() as i32;
    (top, left)
}

/// Wait for a detached child on a thread of its own, so it does not linger as a zombie
/// under this long-lived process. The child keeps its own process group (set by the
/// caller), so reaping it here never hangs the overlay on a terminal the operator is
/// still using. `None` when the thread itself could not start: the child is dropped,
/// which is the pre-existing behaviour.
fn reap_in_background(
    mut child: std::process::Child,
) -> Option<std::thread::JoinHandle<std::io::Result<std::process::ExitStatus>>> {
    std::thread::Builder::new()
        .name("vikram-companion-child".to_owned())
        .spawn(move || child.wait())
        .ok()
}

/// The bytes a buffer pool needs for `panel`, or `None` when the product does not fit in a
/// `usize`. Checked so a huge side cannot wrap into a small allocation the compositor is then
/// asked to display.
fn pool_bytes(panel: (u32, u32)) -> Option<usize> {
    buffer::stride_for(panel.0)
        .checked_mul(panel.1 as usize)
        .and_then(|bytes| bytes.checked_mul(BUFFER_RING))
}

/// Whether the compositor needs a new margin request: only when the numbers changed. The cache is
/// updated in place, so the caller sends exactly the move, never the frame that repeats it.
fn takes_margins(last: &mut Option<(i32, i32)>, wanted: (i32, i32)) -> bool {
    if *last == Some(wanted) {
        return false;
    }
    *last = Some(wanted);
    true
}

/// The one line a closed feed earns. A followed server is named by its redacted URL; this
/// process's own bus has no address, so it is named as what it is rather than by a URL nobody
/// opened.
fn closed_line(local: bool, url: &str) -> String {
    if local {
        "vikram-companion-overlay: the in-process feed is closed; the sphere idles without one"
            .to_owned()
    } else {
        format!(
            "vikram-companion-overlay: vikram link: the feed at {} was closed; the sphere idles \
             without one",
            bridge::redact_url(url)
        )
    }
}

/// The feed is gone — the sender closed, the stream ended, or the bridge gave up. Nothing about a
/// stream that is not there may stay on screen: the face stops claiming a live feed and the bubble
/// lets go of the words that came from it. Returns whether a live feed had been claimed, so the
/// caller prints one honest note instead of one per retry.
fn feed_closed(
    link_state: &mut Option<bridge::BridgeState>,
    stream: &mut crate::stream::Stream,
) -> bool {
    let claimed = link_state.take().is_some();
    stream.clear();
    claimed
}

impl CompositorHandler for Overlay {
    fn scale_factor_changed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _new_factor: i32,
    ) {
    }

    fn transform_changed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _new_transform: wl_output::Transform,
    ) {
    }

    fn frame(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _time: u32,
    ) {
        self.pacer.on_frame_done();
        if self.configured
            && !self.exit
            && self.pacer.should_draw_on_frame_callback(self.last_activity)
        {
            self.draw();
        }
    }

    fn surface_enter(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        surface: &wl_surface::WlSurface,
        output: &wl_output::WlOutput,
    ) {
        // An enter queued for a surface a hot-plug move just destroyed must not claim
        // the new surface sits on the old surface's output.
        if self
            .layer
            .as_ref()
            .is_some_and(|layer| layer.wl_surface() == surface)
        {
            self.output = Some(output.clone());
        }
        self.request_redraw();
    }

    fn surface_leave(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _output: &wl_output::WlOutput,
    ) {
    }
}

impl OutputHandler for Overlay {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.output_state
    }

    fn new_output(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _output: wl_output::WlOutput,
    ) {
        // `OutputState` has already stored this output's info; redraw so placement and the
        // pin clamp re-resolve against the current list instead of the settled frame. With
        // a selector, a chosen output that only appeared now is also a move: the surface
        // was created on the fallback output because this one did not exist yet.
        self.move_to_desired_output(None);
        self.request_redraw();
    }

    fn update_output(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _output: wl_output::WlOutput,
    ) {
        // A refresh is the other snapshot a move can be decided from (a name or geometry
        // landing after the output first appeared); the decision helper no-ops when the
        // surface already sits on the desired output.
        self.move_to_desired_output(None);
        self.request_redraw();
    }

    fn output_destroyed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        output: wl_output::WlOutput,
    ) {
        if self.output.as_ref() == Some(&output) {
            self.output = None;
        }
        // SCTK is still listing this output inside this callback (it removes it after
        // the handler returns), so it is passed as `gone`: a chosen output that just
        // disappeared moves the surface to the first remaining one, here, rather than
        // drawing one more frame against the dead monitor's geometry.
        self.move_to_desired_output(Some(&output));
        self.request_redraw();
    }
}

impl LayerShellHandler for Overlay {
    fn closed(&mut self, _conn: &Connection, _qh: &QueueHandle<Self>, layer: &LayerSurface) {
        // A close for a surface a move already replaced is stale and says nothing.
        if self.layer.as_ref() != Some(layer) {
            return;
        }
        if self.output_selector.is_some() {
            // A chosen output going away can close the surface just before its
            // `output_destroyed` arrives; that callback (with the output passed as
            // gone) recreates the surface elsewhere and clears this. If the destroy
            // never comes, `tick` exits after `CLOSED_MOVE_GRACE`, as a close always
            // did. When the destroy came first instead, the move already dropped
            // this surface and SCTK never dispatches this `closed` at all, because
            // its weak handle to the destroyed surface no longer upgrades.
            self.closed_move_since.get_or_insert_with(Instant::now);
            return;
        }
        self.exit = true;
    }

    fn configure(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _layer: &LayerSurface,
        configure: LayerSurfaceConfigure,
        _serial: u32,
    ) {
        let (width, height) = configure.new_size;
        let wanted = if width > 0 && height > 0 {
            (width, height)
        } else {
            self.panel
        };
        if wanted != self.panel {
            self.panel = wanted;
            self.buffers.clear();
            if let Err(error) = self.ensure_buffers() {
                self.fail(error);
                return;
            }
            // The sphere's rect inside the panel moved with the panel, so the part of the surface
            // that takes input is restated. The draw that follows commits it.
            if let Err(error) = self.apply_input_region() {
                self.fail(error);
                return;
            }
        }
        self.configured = true;
        self.last_frame = Instant::now();
        self.request_redraw();
    }
}

impl SeatHandler for Overlay {
    fn seat_state(&mut self) -> &mut SeatState {
        &mut self.seat_state
    }

    fn new_seat(&mut self, _conn: &Connection, _qh: &QueueHandle<Self>, _seat: wl_seat::WlSeat) {}

    fn new_capability(
        &mut self,
        _conn: &Connection,
        qh: &QueueHandle<Self>,
        seat: wl_seat::WlSeat,
        capability: Capability,
    ) {
        if capability == Capability::Keyboard {
            if self.keyboard.is_some() {
                return;
            }
            match self.seat_state.get_keyboard(qh, &seat, None) {
                Ok(keyboard) => {
                    self.keyboard = Some(keyboard);
                    eprintln!(
                        "vikram-companion-overlay: keyboard bound; the menu can type into the \
                         presence session"
                    );
                }
                Err(error) => eprintln!(
                    "vikram-companion-overlay: the seat offers no keyboard, so the composer \
                     cannot type ({error})"
                ),
            }
            return;
        }
        if capability != Capability::Pointer || self.pointer.is_some() {
            return;
        }
        match self.seat_state.get_pointer(qh, &seat) {
            Ok(pointer) => {
                self.pointer = Some(pointer);
                // The sphere becomes the one interactive part of the panel now that something can
                // actually act on a press.
                if let Err(error) = self.apply_input_region() {
                    eprintln!("vikram-companion-overlay: {error}");
                }
                eprintln!(
                    "vikram-companion-overlay: pointer bound; the sphere can be dragged (double \
                     click docks it)"
                );
            }
            Err(error) => eprintln!(
                "vikram-companion-overlay: the seat offers no pointer, so the sphere cannot be \
                 dragged ({error})"
            ),
        }
    }

    fn remove_capability(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _seat: wl_seat::WlSeat,
        capability: Capability,
    ) {
        if capability == Capability::Keyboard
            && let Some(keyboard) = self.keyboard.take()
        {
            keyboard.release();
            self.keyboard_focused = false;
            return;
        }
        if capability == Capability::Pointer
            && let Some(pointer) = self.pointer.take()
        {
            pointer.release();
            self.drag = None;
            self.bubble_click = false;
            self.button_down = false;
            self.clicks.cancel();
            // Back to a wholly click-through panel: there is no longer anything that could use a
            // press.
            if let Err(error) = self.apply_input_region() {
                eprintln!("vikram-companion-overlay: {error}");
            }
        }
    }

    fn remove_seat(&mut self, _conn: &Connection, _qh: &QueueHandle<Self>, _seat: wl_seat::WlSeat) {
    }
}

impl KeyboardHandler for Overlay {
    fn enter(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _keyboard: &wl_keyboard::WlKeyboard,
        _surface: &wl_surface::WlSurface,
        _serial: u32,
        _raw: &[u32],
        _keysyms: &[Keysym],
    ) {
        self.keyboard_focused = true;
    }

    fn leave(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _keyboard: &wl_keyboard::WlKeyboard,
        _surface: &wl_surface::WlSurface,
        _serial: u32,
    ) {
        self.keyboard_focused = false;
    }

    fn press_key(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _keyboard: &wl_keyboard::WlKeyboard,
        _serial: u32,
        event: KeyEvent,
    ) {
        self.key_typed(event);
    }

    fn repeat_key(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _keyboard: &wl_keyboard::WlKeyboard,
        _serial: u32,
        event: KeyEvent,
    ) {
        self.key_typed(event);
    }

    fn release_key(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _keyboard: &wl_keyboard::WlKeyboard,
        _serial: u32,
        _event: KeyEvent,
    ) {
    }

    fn update_modifiers(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _keyboard: &wl_keyboard::WlKeyboard,
        _serial: u32,
        _modifiers: Modifiers,
        _raw_modifiers: RawModifiers,
        _layout: u32,
    ) {
    }
}

impl PointerHandler for Overlay {
    fn pointer_frame(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _pointer: &wl_pointer::WlPointer,
        events: &[PointerEvent],
    ) {
        for event in events {
            // A left release ends the drag wherever the compositor delivers it. Without an
            // implicit button grab a release off-surface arrives against the surface now under
            // the pointer; dropping it on the surface filter left the drag alive on hover.
            if matches!(event.kind, PointerEventKind::Release { button, .. } if button == BTN_LEFT)
                && (self.button_down || self.drag.is_some())
            {
                self.button_down = false;
                // Off-surface: the event's position belongs to another surface, so the
                // release falls back to the press point inside `pointer_release`.
                self.pointer_release(None);
                continue;
            }
            let on_surface = self
                .layer
                .as_ref()
                .is_some_and(|layer| &event.surface == layer.wl_surface());
            if !on_surface {
                continue;
            }
            let local = Point::new(event.position.0, event.position.1);
            match event.kind {
                PointerEventKind::Enter { .. } | PointerEventKind::Motion { .. } => {
                    self.pointer_motion(local);
                }
                // Only the left button moves the sphere; a right click toggles the options menu.
                PointerEventKind::Press { button, .. } if button == BTN_LEFT => {
                    self.button_down = true;
                    self.pointer_press(local);
                }
                PointerEventKind::Press { button, .. } if button == BTN_RIGHT => {
                    self.pointer_right_click(local);
                }
                PointerEventKind::Release { button, .. } if button == BTN_LEFT => {
                    self.button_down = false;
                    self.pointer_release(Some(local));
                }
                PointerEventKind::Leave { .. } => self.pointer_leave(),
                _ => {}
            }
        }
    }
}

impl ShmHandler for Overlay {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}

impl ProvidesRegistryState for Overlay {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry_state
    }

    registry_handlers!(OutputState, SeatState);
}

delegate_compositor!(Overlay);
delegate_output!(Overlay);
delegate_layer!(Overlay);
delegate_seat!(Overlay);
delegate_keyboard!(Overlay);
delegate_pointer!(Overlay);
delegate_shm!(Overlay);
delegate_registry!(Overlay);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bridge::BridgeState;
    use crate::stream::Stream;

    fn a_stream_with_words() -> Stream {
        let mut stream = Stream::new();
        stream.absorb(&vikram_link::wire::WireEvent::from(
            &vikram_runtime::types::RuntimeEvent::StreamDelta {
                session: vikram_contracts::SessionId::new("ses_1"),
                turn: vikram_contracts::TurnId::new("turn_1"),
                text: "a live answer".into(),
            },
        ));
        stream
    }

    fn delta(text: &str) -> vikram_link::wire::WireEvent {
        vikram_link::wire::WireEvent::from(&vikram_runtime::types::RuntimeEvent::StreamDelta {
            session: vikram_contracts::SessionId::new("ses_1"),
            turn: vikram_contracts::TurnId::new("turn_1"),
            text: text.into(),
        })
    }

    fn a_failed_turn() -> vikram_link::wire::WireEvent {
        vikram_link::wire::WireEvent::from(&vikram_runtime::types::RuntimeEvent::TurnFinished {
            session: vikram_contracts::SessionId::new("ses_1"),
            turn: vikram_contracts::TurnId::new("turn_1"),
            state: vikram_runtime::types::TurnState::Idle,
            outcome: vikram_runtime::types::TurnOutcome::Failed,
        })
    }

    #[test]
    fn a_channel_source_carries_an_event_onto_the_face() {
        // The in-process path end to end, minus the compositor: a bus channel, [`Source::Channel`]'s
        // one forwarder thread, the same calloop channel `Source::Link` writes to, and the same
        // handler `link_event` uses.
        let (out, feed) = channel::channel();
        let (bus, receiver) = std::sync::mpsc::channel();
        let forwarder = Bus::spawn(receiver, out);
        bus.send(delta("a live answer")).expect("the bus is open");
        bus.send(a_failed_turn()).expect("the bus is open");
        // Closing both ends before reading is what makes this deterministic: the forwarder drains
        // what is queued, then sees the disconnect and ends.
        drop(bus);
        drop(forwarder);

        // The state the run sets for a channel source: connected, idle, no endpoint to name.
        let mut link_state = Some(BridgeState::idle());
        let mut stream = Stream::new();
        let mut pending: Vec<ApprovalRow> = Vec::new();
        let mut thoughts = Vec::new();
        loop {
            match feed.try_recv() {
                Ok(bridge::LinkEvent::Event(wire)) => {
                    thoughts.push(absorb_event(
                        &mut link_state,
                        &mut stream,
                        &mut pending,
                        &wire,
                    ));
                }
                Ok(other) => {
                    panic!("the in-process feed forwards events and nothing else: {other:?}")
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => break,
                Err(std::sync::mpsc::TryRecvError::Empty) => {
                    panic!("the forwarder has ended, so nothing is still in flight")
                }
            }
        }
        assert_eq!(thoughts.len(), 2, "one event in, one event out");
        assert_eq!(
            thoughts,
            [presence::Reaction::None, presence::Reaction::Dim],
            "the reaction is the same one a socket event earns"
        );

        let state = link_state.expect("the feed is still live");
        assert!(state.connected, "in process is a live feed");
        assert_eq!(
            state.mood_at(bridge::now_ms()),
            Mood::Upset,
            "a failed turn is the mood the bridge maps it to"
        );
        assert!(!state.thinking, "a finished turn is not thinking");
        assert!(
            stream.open(bridge::now_ms()),
            "the bubble has the words the delta carried"
        );
    }

    #[test]
    fn a_dropped_channel_closes_the_feed_with_one_note_and_no_reconnect() {
        let (out, feed) = channel::channel();
        let (bus, receiver) = std::sync::mpsc::channel();
        let forwarder = Bus::spawn(receiver, out);
        let mut link_state = Some(BridgeState::idle());
        let mut stream = a_stream_with_words();
        assert!(
            stream.open(bridge::now_ms()),
            "the bubble starts with words"
        );

        // The bus ends: the runtime stopped, or this process is the last thing holding it.
        drop(bus);
        drop(forwarder);

        // The sender is gone, which the event loop reports as `Event::Closed`; reading it twice is
        // the same fact, and the handler answers only the first.
        assert!(
            matches!(
                feed.try_recv(),
                Err(std::sync::mpsc::TryRecvError::Disconnected)
            ),
            "nothing is left to deliver, so nothing reconnects"
        );

        let mut notes = 0;
        for _ in 0..2 {
            if feed_closed(&mut link_state, &mut stream) {
                notes += 1;
            }
        }
        assert_eq!(notes, 1, "a closed feed is one note, not one per check");
        assert_eq!(link_state, None, "no feed may be claimed after it closed");
        assert!(!stream.open(bridge::now_ms()), "the words go with it");

        // The note names no endpoint: there is none to name on this path.
        let line = closed_line(true, bridge::DEFAULT_URL);
        assert!(line.contains("in-process"), "{line}");
        assert!(!line.contains("ws://"), "{line}");
        assert!(!line.contains("token"), "{line}");
        assert_eq!(line.lines().count(), 1, "{line}");
    }

    #[test]
    fn a_link_source_still_names_its_endpoint_in_the_note() {
        // The socket path keeps its own wording, token redacted, so the two sources stay
        // distinguishable in a log.
        let line = closed_line(false, "ws://127.0.0.1:7717/events?token=vlink_deadbeef");
        assert!(line.contains("ws://127.0.0.1:7717/events"), "{line}");
        assert!(!line.contains("vlink_deadbeef"), "{line}");
    }

    #[test]
    fn a_closed_feed_stops_claiming_to_be_live() {
        let mut state = Some(BridgeState::idle());
        let mut stream = a_stream_with_words();
        assert!(stream.open(bridge::now_ms()), "the bubble has words");

        assert!(
            feed_closed(&mut state, &mut stream),
            "it was claiming a feed, so this earns one note"
        );
        assert_eq!(state, None, "no feed may be claimed after it closed");
        assert!(!stream.open(bridge::now_ms()), "and the words go with it");
        assert_eq!(stream.view(bridge::now_ms()), None);
        assert!(
            !feed_closed(&mut state, &mut stream),
            "a second close is the same fact, not a second note"
        );
    }

    #[test]
    fn the_menu_rows_follow_the_capabilities() {
        assert_eq!(
            menu_rows_for(false, false, false),
            &["Type a message", "Stop turn"]
        );
        assert_eq!(
            menu_rows_for(false, true, false),
            &[
                "Type a message",
                "Look at screen",
                "Ask about area",
                "Stop turn"
            ]
        );
        assert_eq!(
            menu_rows_for(true, true, false),
            &["Allow", "Deny", "Stop turn"]
        );
        assert!(menu_rows_for(true, false, false).len() <= 3);
        // While a reply is being read aloud the stop row promises the hush too.
        assert_eq!(
            menu_rows_for(false, false, true),
            &["Type a message", "Stop turn & speech"]
        );
        assert_eq!(menu_rows_for(false, true, true)[3], "Stop turn & speech");
        assert_eq!(menu_rows_for(true, false, true)[2], "Stop turn & speech");
        // Ask-about-area needs a screenshot, exactly like Look: capture gates both.
        for pending in [false, true] {
            for speaking in [false, true] {
                assert!(
                    !menu_rows_for(pending, false, speaking).contains(&"Ask about area"),
                    "pending={pending} speaking={speaking} offers Ask without capture"
                );
                assert!(
                    menu_rows_for(pending, false, speaking).len() <= 4,
                    "pending={pending} speaking={speaking} exceeds the four-row cap"
                );
                assert!(menu_rows_for(pending, true, speaking).len() <= 4);
            }
        }
        assert!(
            menu_rows_for(false, true, false).contains(&"Ask about area"),
            "capture offers Ask about area beside Look"
        );
        assert!(
            !menu_rows_for(true, true, false).contains(&"Ask about area"),
            "an approval keeps its three rows: Ask joins only where Look does"
        );
    }

    #[test]
    fn a_stroke_becomes_its_bounding_box_once_it_is_big_enough() {
        assert_eq!(stroke_rect(&[], ASK_AREA_MIN_PX), None);
        assert_eq!(stroke_rect(&[(10.0, 10.0)], ASK_AREA_MIN_PX), None);
        assert_eq!(
            stroke_rect(&[(10.0, 10.0), (30.0, 40.0)], ASK_AREA_MIN_PX),
            Some(Rect::new(10.0, 10.0, 20.0, 30.0))
        );
        // Order is irrelevant: the box is over the extremes, not first-to-last.
        assert_eq!(
            stroke_rect(&[(30.0, 40.0), (25.0, 15.0), (10.0, 10.0)], ASK_AREA_MIN_PX),
            Some(Rect::new(10.0, 10.0, 20.0, 30.0))
        );
        // Exactly the minimum in both dimensions counts.
        assert_eq!(
            stroke_rect(&[(10.0, 10.0), (18.0, 18.0)], ASK_AREA_MIN_PX),
            Some(Rect::new(10.0, 10.0, 8.0, 8.0))
        );
        // Too narrow or too short in either dimension is a tap, not a circle.
        assert_eq!(
            stroke_rect(&[(10.0, 10.0), (17.0, 50.0)], ASK_AREA_MIN_PX),
            None
        );
        assert_eq!(
            stroke_rect(&[(10.0, 10.0), (50.0, 17.0)], ASK_AREA_MIN_PX),
            None
        );
        // The caller's minimum is honoured, not the constant baked in.
        assert_eq!(stroke_rect(&[(10.0, 10.0), (28.0, 40.0)], 20.0), None);
    }

    #[test]
    fn near_ink_answers_within_and_beyond_the_radius() {
        let ink = [Point::new(100.0, 100.0), Point::new(300.0, 200.0)];
        assert!(near_ink(Point::new(100.0, 100.0), &ink, 48.0), "on a mark");
        assert!(
            near_ink(Point::new(148.0, 100.0), &ink, 48.0),
            "exactly at the radius"
        );
        assert!(
            near_ink(Point::new(130.0, 130.0), &ink, 48.0),
            "hypot(30, 30) is inside"
        );
        assert!(
            near_ink(Point::new(260.0, 200.0), &ink, 48.0),
            "near the second mark, not just the first"
        );
        assert!(
            !near_ink(Point::new(149.0, 100.0), &ink, 48.0),
            "just past the radius"
        );
        assert!(
            !near_ink(Point::new(200.0, 150.0), &ink, 48.0),
            "between the marks but far from both"
        );
        assert!(
            !near_ink(Point::new(100.0, 100.0), &[], 48.0),
            "no marks, no near"
        );
        assert!(
            !near_ink(Point::new(f64::NAN, 100.0), &ink, 48.0),
            "a non-finite click is never near"
        );
        assert!(
            !near_ink(
                Point::new(100.0, 100.0),
                &[Point::new(f64::INFINITY, 100.0)],
                48.0
            ),
            "a non-finite mark matches nothing"
        );
    }

    #[test]
    fn a_draw_click_needs_no_travel_no_drawing_mode_and_a_nearby_mark() {
        let ink = [Point::new(100.0, 100.0)];
        let click = Point::new(120.0, 110.0);
        assert_eq!(
            draw_clicked_point(click, &ink, false, false),
            Some(click),
            "a still click beside the marks is the walkthrough answer"
        );
        assert_eq!(
            draw_clicked_point(click, &ink, true, false),
            None,
            "travel made it a drag, not a click"
        );
        assert_eq!(
            draw_clicked_point(click, &ink, false, true),
            None,
            "the user's own draw-to-talk stroke is never mistaken for the answer"
        );
        assert_eq!(
            draw_clicked_point(Point::new(500.0, 500.0), &ink, false, false),
            None,
            "a click far from every mark answers nothing"
        );
        assert_eq!(
            draw_clicked_point(click, &[], false, false),
            None,
            "with no marks standing there is nothing to answer"
        );
    }

    #[test]
    fn an_asked_area_is_reported_in_global_pixels() {
        // The panel's top-left in global logical pixels, as the surface knows it.
        let window = Rect::new(1000.0, 500.0, 560.0, 500.0);
        assert_eq!(
            ask_area_rect(window, &[(10.0, 10.0), (30.0, 40.0)], ASK_AREA_MIN_PX),
            Some(Rect::new(1010.0, 510.0, 20.0, 30.0)),
            "grim's -g geometry takes this global box verbatim"
        );
        assert_eq!(
            ask_area_rect(window, &[(10.0, 10.0)], ASK_AREA_MIN_PX),
            None,
            "a tap asks about nothing"
        );
    }

    #[test]
    fn the_approval_caption_carries_the_decision_detail() {
        use vikram_contracts::{ApprovalId, SessionId};

        let row = ApprovalRow {
            approval: ApprovalId::new("ap-1"),
            session: SessionId::new("ses-1"),
            verb: "shell.run".to_owned(),
            resource: "cargo test".to_owned(),
            reason: "runs a process".to_owned(),
            amendment: None,
            preview: None,
        };
        assert_eq!(
            approval_caption(&row),
            "shell.run\ncargo test\nruns a process"
        );
    }

    #[test]
    fn an_approval_becomes_allow_deny_and_clears_when_resolved() {
        use vikram_contracts::ApprovalId;
        use vikram_runtime::types::{ApprovalPrompt, RuntimeEvent};

        let mut link_state = None;
        let mut stream = Stream::new();
        let mut pending: Vec<ApprovalRow> = Vec::new();
        let requested = |id: &str, verb: &str| {
            WireEvent::from(&RuntimeEvent::ApprovalRequested(ApprovalPrompt {
                approval: ApprovalId::new(id),
                session: vikram_contracts::SessionId::new("ses_1"),
                verb: verb.into(),
                resource: "/tmp/work/a.txt".into(),
                reason: "write a file".into(),
                amendment: None,
                preview: None,
            }))
        };
        absorb_event(
            &mut link_state,
            &mut stream,
            &mut pending,
            &requested("apv_1", "fs.write"),
        );
        let row = pending.first().expect("the approval is pending");
        assert_eq!(row.verb, "fs.write");
        assert_eq!(row.approval.as_str(), "apv_1");

        // A second request queues behind the first instead of replacing it.
        absorb_event(
            &mut link_state,
            &mut stream,
            &mut pending,
            &requested("apv_2", "shell.run"),
        );
        assert_eq!(pending.len(), 2);
        assert_eq!(
            pending[0].approval.as_str(),
            "apv_1",
            "the first still heads the queue"
        );

        let resolved = |id: &str| {
            WireEvent::from(&RuntimeEvent::ApprovalResolved {
                approval: ApprovalId::new(id),
                allowed: true,
            })
        };
        absorb_event(
            &mut link_state,
            &mut stream,
            &mut pending,
            &resolved("apv_1"),
        );
        assert_eq!(
            pending.first().map(|row| row.approval.as_str()),
            Some("apv_2"),
            "resolving the head promotes the next approval"
        );
        absorb_event(
            &mut link_state,
            &mut stream,
            &mut pending,
            &resolved("apv_2"),
        );
        assert!(pending.is_empty(), "a resolved approval leaves the menu");
    }

    #[test]
    fn the_sphere_blinks_on_its_own_clock() {
        assert_eq!(blink_t(0.0), 0.0, "the lid starts open");
        assert!(blink_t(0.08) > 0.9, "mid-blink the lid is nearly shut");
        assert_eq!(blink_t(0.16), 0.0, "and opens again");
        assert_eq!(blink_t(1.0), 0.0, "most of the period is open");
        // One full period later the same phase draws the same lid.
        assert_eq!(blink_t(3.7 + 0.08), blink_t(0.08));
    }

    #[test]
    fn a_mood_change_squashes_the_globe_then_settles() {
        assert_eq!(squash_impulse(0.0), 0.0, "the impulse starts unsquashed");
        assert!(
            squash_impulse(0.12) > 0.3,
            "just after the change the globe stretches wide: {}",
            squash_impulse(0.12)
        );
        assert!(
            squash_impulse(0.35) < 0.0,
            "the spring overshoots the other way: {}",
            squash_impulse(0.35)
        );
        assert!(
            squash_impulse(2.0).abs() < 0.01,
            "and settles within a couple of seconds: {}",
            squash_impulse(2.0)
        );
        assert_eq!(squash_impulse(-1.0), 0.0, "before the stamp, nothing");
        assert_eq!(
            squash_impulse(f32::INFINITY),
            0.0,
            "an unstamped change (the far past) has long settled"
        );
    }

    #[test]
    fn thinking_dots_cycle_while_the_turn_is_bare() {
        assert_eq!(thinking_dots(0.0), ".");
        assert_eq!(thinking_dots(0.39), ".");
        assert_eq!(thinking_dots(0.41), "..");
        assert_eq!(thinking_dots(0.81), "...");
        assert_eq!(thinking_dots(1.21), ".", "the cycle wraps");
        assert_eq!(
            thinking_dots(-3.0),
            ".",
            "a clock before the start reads as the first dot"
        );
    }

    #[test]
    fn accumulated_spin_advances_at_the_moods_rate_and_wraps() {
        use vikram_companion::Mood;
        let advanced = advance_spin(1.0, Mood::Neutral, false, 0.5, false);
        assert!(
            (advanced - 1.16).abs() < 1e-6,
            "rest rate 0.32 for half a second: {advanced}"
        );
        let thinking = advance_spin(0.0, Mood::Neutral, true, 1.0, false);
        assert!((thinking - 1.6).abs() < 1e-6, "thinking rate: {thinking}");
        let wrapped = advance_spin(6.0, Mood::Hype, false, 1.0, false);
        assert!(
            (0.0..std::f32::consts::TAU).contains(&wrapped),
            "the yaw wraps into one turn instead of growing forever: {wrapped}"
        );
        assert_eq!(
            advance_spin(2.0, Mood::Hype, false, 1.0, true),
            2.0,
            "reduced motion freezes the accumulation"
        );
        assert_eq!(
            advance_spin(2.0, Mood::Hype, false, -1.0, false),
            2.0,
            "a backwards step is no step"
        );
        assert_eq!(advance_spin(2.0, Mood::Hype, false, f32::NAN, false), 2.0);
    }

    #[test]
    fn the_globe_glances_at_the_tools_window_over_the_pointer() {
        let pointer = Point::new(10.0, 20.0);
        let window = Point::new(900.0, 400.0);
        assert_eq!(
            effective_look_point(Some(pointer), Some(window)),
            Some(window),
            "while a tool runs, its window wins the gaze"
        );
        assert_eq!(
            effective_look_point(Some(pointer), None),
            Some(pointer),
            "no tool window, the pointer again"
        );
        assert_eq!(effective_look_point(None, None), None, "neither, no look");
        assert_eq!(
            effective_look_point(None, Some(window)),
            Some(window),
            "a tool window alone still earns the glance"
        );
    }

    #[test]
    fn a_panel_too_large_for_memory_is_refused_instead_of_overflowing_the_pool() {
        assert_eq!(
            pool_bytes((64, 64)),
            Some(64 * 4 * 64 * BUFFER_RING),
            "an ordinary panel has a pool"
        );
        assert_eq!(
            pool_bytes((u32::MAX, u32::MAX)),
            None,
            "the product is checked, not wrapped around into a small allocation"
        );
    }

    #[test]
    fn margins_are_measured_from_the_output_origin() {
        let panel = Rect::new(1980.0, 740.0, 560.0, 420.0);
        let screen = Rect::new(1920.0, 0.0, 1920.0, 1080.0);
        assert_eq!(margins_for(panel, screen), (740, 60));

        let primary = margins_for(
            Rect::new(24.0, 24.0, 10.0, 10.0),
            Rect::new(0.0, 0.0, 1920.0, 1080.0),
        );
        assert_eq!(primary, (24, 24));
    }

    #[test]
    fn a_detached_child_is_reaped_in_the_background() {
        let child = std::process::Command::new("true")
            .stdin(std::process::Stdio::null())
            .spawn()
            .expect("true runs");
        let reaper = reap_in_background(child).expect("the reaper thread starts");
        let status = reaper
            .join()
            .expect("the reaper reports")
            .expect("wait succeeds");
        assert!(status.success(), "true exits 0: {status}");
    }

    #[test]
    fn the_margin_cache_sends_a_request_only_when_the_position_moves() {
        let mut last = None;
        assert!(
            takes_margins(&mut last, (120, 640)),
            "the first frame states the margins"
        );
        assert!(
            !takes_margins(&mut last, (120, 640)),
            "a resting panel does not re-send the same margins"
        );
        assert_eq!(last, Some((120, 640)));
        assert!(takes_margins(&mut last, (121, 640)), "one pixel is a move");
        assert_eq!(last, Some((121, 640)));
        assert!(takes_margins(&mut last, (121, 639)));
    }

    #[test]
    fn frame_pacer_waits_for_wayland_frame_callback_and_free_buffers() {
        let t0 = Instant::now();
        let mut pacer = FramePacer::new();

        assert!(pacer.should_draw(t0, FrameActivity::Active, true));
        assert!(
            !pacer.should_draw(t0, FrameActivity::Active, false),
            "when all shm buffers are busy, rendering is skipped"
        );

        pacer.on_frame_submitted(t0, FrameActivity::Active);
        assert!(pacer.frame_pending());
        assert!(
            !pacer.should_draw(t0 + FRAME_INTERVAL, FrameActivity::Active, true),
            "pending wl_surface.frame callback gates the next draw"
        );

        pacer.on_frame_done();
        assert!(!pacer.frame_pending());
        assert!(pacer.should_draw(t0 + FRAME_INTERVAL, FrameActivity::Active, true));
        assert!(pacer.should_draw_on_frame_callback(FrameActivity::Active));
    }

    #[test]
    fn frame_pacer_skips_redraws_when_hidden_or_static_idle() {
        let t0 = Instant::now();
        let mut pacer = FramePacer::new();

        pacer.on_frame_submitted(t0, FrameActivity::Active);
        pacer.on_frame_done();

        // Transitioning from Active to IdleStatic draws one final settled frame...
        assert!(pacer.should_draw(t0 + FRAME_INTERVAL, FrameActivity::IdleStatic, true));
        pacer.on_frame_submitted(t0 + FRAME_INTERVAL, FrameActivity::IdleStatic);
        pacer.on_frame_done();

        // ...then skips all further redraws while settled static idle.
        assert!(!pacer.should_draw(t0 + Duration::from_secs(5), FrameActivity::IdleStatic, true));
        assert!(!pacer.should_draw_on_frame_callback(FrameActivity::IdleStatic));

        // Marking dirty wakes it immediately.
        pacer.mark_dirty();
        assert!(pacer.should_draw(t0 + Duration::from_secs(5), FrameActivity::IdleStatic, true));
        assert!(pacer.should_draw_on_frame_callback(FrameActivity::IdleStatic));

        // Hidden and cleared never draws until woken.
        pacer.on_cleared();
        assert!(!pacer.frame_pending());
        assert!(!pacer.should_draw(
            t0 + Duration::from_secs(10),
            FrameActivity::HiddenCleared,
            true
        ));
    }

    #[test]
    fn frame_pacer_throttles_idle_ambient_frames_and_adapts_timer_intervals() {
        let t0 = Instant::now();
        let mut pacer = FramePacer::new();

        pacer.on_frame_submitted(t0, FrameActivity::IdleAmbient);
        pacer.on_frame_done();

        // Too soon after the last ambient frame: skipped instead of rendering at 60 Hz.
        assert!(!pacer.should_draw(t0 + FRAME_INTERVAL, FrameActivity::IdleAmbient, true));
        assert!(!pacer.should_draw_on_frame_callback(FrameActivity::IdleAmbient));

        // Once IDLE_FRAME_INTERVAL elapses, one ambient frame is allowed.
        assert!(pacer.should_draw(t0 + IDLE_FRAME_INTERVAL, FrameActivity::IdleAmbient, true));

        assert_eq!(
            pacer.next_interval(FrameActivity::Active, false),
            FRAME_INTERVAL
        );
        assert_eq!(
            pacer.next_interval(FrameActivity::IdleAmbient, false),
            IDLE_FRAME_INTERVAL
        );
        assert_eq!(
            pacer.next_interval(FrameActivity::IdleAmbient, true),
            IDLE_CURSOR_POLL_INTERVAL
        );
        assert_eq!(
            pacer.next_interval(FrameActivity::HiddenCleared, true),
            HIDDEN_POLL_INTERVAL
        );
        assert_eq!(classify_activity(true, true), FrameActivity::Active);
        assert_eq!(classify_activity(false, true), FrameActivity::IdleStatic);
        assert_eq!(classify_activity(false, false), FrameActivity::IdleAmbient);
    }

    #[test]
    fn frame_pacer_defers_dirty_redraw_until_frame_callback_arrives() {
        let t0 = Instant::now();
        let mut pacer = FramePacer::new();

        pacer.on_frame_submitted(t0, FrameActivity::IdleAmbient);
        pacer.mark_dirty();
        assert!(
            !pacer.should_draw(t0 + FRAME_INTERVAL, FrameActivity::IdleAmbient, true),
            "pending frame callback gates even a dirty redraw"
        );

        pacer.on_frame_done();
        assert!(pacer.should_draw_on_frame_callback(FrameActivity::IdleAmbient));
        assert!(pacer.should_draw(t0 + FRAME_INTERVAL, FrameActivity::IdleAmbient, true));
    }

    #[test]
    fn the_sphere_freezes_within_menu_reach_so_a_cursor_mode_press_can_land() {
        // Cursor-follow equilibrium puts the pointer `radius + gap` (73 px at the default
        // radius) from the centre, outside the grab rect — the sphere could never be pressed.
        // Within `radius + 60` it holds still instead, hysteresis keeping the boundary steady.
        let centre = Point::new(1000.0, 500.0);
        let radius = 51.0;
        let at = |distance: f64| Some(Point::new(centre.x + distance, centre.y));
        assert!(
            proximity_frozen(false, true, at(radius + 60.0), centre, radius),
            "at the reach the sphere stops following"
        );
        assert!(
            !proximity_frozen(false, true, at(radius + 61.0), centre, radius),
            "outside the reach it still follows"
        );
        assert!(
            proximity_frozen(true, true, at(radius + 85.0), centre, radius),
            "once frozen it stays frozen past the entry reach (hysteresis)"
        );
        assert!(
            !proximity_frozen(true, true, at(radius + 95.0), centre, radius),
            "and releases 30 px further out, resuming follow"
        );
        assert!(
            !proximity_frozen(false, false, at(0.0), centre, radius),
            "ineligible (pinned, dragging, docked) never freezes"
        );
        assert!(
            !proximity_frozen(true, true, None, centre, radius),
            "no cursor sample means no freeze"
        );
    }

    #[test]
    fn the_reticle_at_the_tip_keeps_the_menu_for_clicks_and_never_freezes() {
        // Only the cursor form in cursor mode sits on the pointer; every other
        // combination keeps the beside-the-pointer behaviour byte-identical.
        assert!(reticle_at_tip(Form::Cursor, Mode::Cursor));
        assert!(!reticle_at_tip(Form::Sphere, Mode::Cursor));
        assert!(!reticle_at_tip(Form::Cursor, Mode::Docked));
        assert!(!reticle_at_tip(Form::Sphere, Mode::Docked));

        assert!(
            !menu_auto_show(Form::Cursor, Mode::Cursor),
            "glued to the pointer, proximity would show the menu always"
        );
        assert!(menu_auto_show(Form::Sphere, Mode::Cursor));
        assert!(menu_auto_show(Form::Cursor, Mode::Docked));
        assert!(menu_auto_show(Form::Sphere, Mode::Docked));

        assert!(!freeze_applies(Form::Cursor, Mode::Cursor));
        assert!(freeze_applies(Form::Sphere, Mode::Cursor));
        assert!(!freeze_applies(Form::Cursor, Mode::Docked));
        assert!(!freeze_applies(Form::Sphere, Mode::Docked));
    }

    #[test]
    fn a_sphere_click_opens_the_menu_and_a_reticle_click_toggles_it() {
        assert!(menu_after_click(Form::Sphere, Mode::Cursor, false));
        assert!(
            menu_after_click(Form::Sphere, Mode::Cursor, true),
            "a globe click never closes what proximity opened"
        );
        assert!(menu_after_click(Form::Sphere, Mode::Docked, true));
        assert!(menu_after_click(Form::Cursor, Mode::Docked, false));
        assert!(menu_after_click(Form::Cursor, Mode::Docked, true));
        assert!(menu_after_click(Form::Cursor, Mode::Cursor, false));
        assert!(
            !menu_after_click(Form::Cursor, Mode::Cursor, true),
            "a reticle click toggles the click-opened menu closed"
        );
    }

    #[test]
    fn right_click_toggles_the_menu_without_interfering_with_left_click_drag_or_double_click() {
        assert_eq!(
            menu_after_right_click(true, false, false, false, false),
            Some(true),
            "right-click opens the options menu when closed"
        );
        assert_eq!(
            menu_after_right_click(true, false, false, false, true),
            Some(false),
            "a second right-click closes the options menu"
        );
        assert_eq!(
            menu_after_right_click(false, false, false, false, false),
            None,
            "read-only companion without control ignores right-click"
        );
        assert_eq!(
            menu_after_right_click(true, true, false, false, false),
            None,
            "held companion ignores right-click"
        );
        assert_eq!(
            menu_after_right_click(true, false, true, false, false),
            None,
            "draw mode ignores right-click"
        );
        assert_eq!(
            menu_after_right_click(true, false, false, true, false),
            None,
            "composer mode ignores right-click"
        );

        // Left-click, drag, and double-click behaviour remain unchanged.
        assert!(menu_after_click(Form::Sphere, Mode::Cursor, false));
        let mut drag = Drag::start(Point::new(10.0, 10.0));
        assert!(!drag.moved());
        let panel = Rect::new(0.0, 0.0, 200.0, 200.0);
        let screen = Rect::new(0.0, 0.0, 1920.0, 1080.0);
        let _ = drag.follow(panel, Point::new(25.0, 25.0), screen, 100.0);
        assert!(drag.moved());

        let mut clicks = Clicks::default();
        assert!(!clicks.press(100, Point::new(10.0, 10.0)));
        assert!(clicks.press(200, Point::new(10.0, 10.0)));
    }

    #[test]
    fn the_reticle_hotspot_sits_four_cells_left_and_seven_up_from_the_heart() {
        // `draw_hotspot` puts its first tick at (-TIP.x, -TIP.y) cells from the heart:
        // four left, seven up. At the default unit's 4 px pitch that is (-16, -28) px.
        assert_eq!(vikram_companion::CURSOR_TIP, (4.0, 7.0));
        assert_eq!(
            cursor_hotspot_offset(crate::args::DEFAULT_UNIT),
            Point::new(-16.0, -28.0)
        );
    }

    #[test]
    fn tracking_mode_matches_visibility_pin_and_control_capabilities() {
        assert_eq!(
            tracking_mode_for(false, Mode::Cursor, false, true),
            TrackingMode::Paused
        );
        assert_eq!(
            tracking_mode_for(true, Mode::Cursor, false, false),
            TrackingMode::Active
        );
        assert_eq!(
            tracking_mode_for(true, Mode::Cursor, true, true),
            TrackingMode::Hover
        );
        assert_eq!(
            tracking_mode_for(true, Mode::Cursor, true, false),
            TrackingMode::Paused
        );
        assert_eq!(
            tracking_mode_for(true, Mode::Docked, false, true),
            TrackingMode::Hover
        );
        assert_eq!(
            tracking_mode_for(true, Mode::Docked, false, false),
            TrackingMode::Paused
        );
    }
}
