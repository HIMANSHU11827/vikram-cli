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
    BTN_LEFT, PointerEvent, PointerEventKind, PointerHandler,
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
use vikram_companion::{CompanionState, Emote, Frame, Mood};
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
use crate::{bridge, layout_for, panel, sphere_radius, window_side};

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

/// How often the in-process forwarder looks up from its channel to check whether it should stop.
const BUS_POLL: Duration = Duration::from_millis(100);

/// The proximity menu: two honest actions. Approval rows join it when an approval is pending.
const MENU_ROWS: [&str; 2] = ["Type a message", "Stop turn"];
/// While a reply is being read aloud the stop row says so: Stop then also hushes the speech,
/// which is the barge-in a tap on the sphere can honestly offer (the microphone cannot tell
/// the operator's voice from the reply echoing off the room).
const MENU_ROWS_SPEAKING: [&str; 2] = ["Type a message", "Stop turn & speech"];

/// The rows for the current state. Three at most, because the panel's card budget is three
/// bullets; an approval replaces the ordinary actions rather than growing past the card.
fn menu_rows_for(pending: bool, capture: bool, speaking: bool) -> &'static [&'static str] {
    if pending {
        if speaking {
            &["Allow", "Deny", "Stop turn & speech"]
        } else {
            &["Allow", "Deny", "Stop turn"]
        }
    } else if capture {
        if speaking {
            &["Type a message", "Look at screen", "Stop turn & speech"]
        } else {
            &["Type a message", "Look at screen", "Stop turn"]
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

/// A command the sphere can send back to the runtime it is attached to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Control {
    /// A typed line from the composer.
    Submit(String),
    /// Stop the current turn.
    Stop,
    /// Capture the screen once and ask the runtime about it.
    Look,
    /// Answer a waiting approval.
    Approval { id: String, allow: bool },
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
    /// The same [`WireEvent`]s from this process's own runtime bus, already projected: no port, no
    /// token, no URL parsing, and no reconnect.
    Channel(Receiver<WireEvent>),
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
    pub size: Option<u32>,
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

    let (globals, event_queue) = registry_queue_init(&connection).map_err(|error| {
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
    let surface = compositor.create_surface(&qh);
    let layer =
        layer_shell.create_layer_surface(&qh, surface, Layer::Overlay, Some(NAMESPACE), None);
    layer.set_layer(Layer::Overlay);
    layer.set_anchor(Anchor::TOP | Anchor::LEFT);
    layer.set_exclusive_zone(0);
    layer.set_keyboard_interactivity(KeyboardInteractivity::None);
    layer.set_size(panel_size.0, panel_size.1);
    // The window is transparent by design; saying so explicitly keeps the compositor from
    // treating the unlit pixels as opaque if the default ever changes.
    layer.set_opaque_region(None);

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
        shm,
        qh,
        layer,
        pool,
        buffers: Vec::new(),
        panel: panel_size,
        sphere_side: side,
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
        composer: None,
        pending_approvals: Vec::new(),
        dismissed_plan: None,
        keyboard: None,
        keyboard_focused: false,
        keyboard_on: false,
        input_key: None,
        cleared: false,
        last_mood: Mood::Neutral,
        last_emote: Emote::None,
        emote_changed_at: f32::NEG_INFINITY,
        look_x: 0.0,
        look_y: 0.0,
        tracker,
        cursor_note,
        output: None,
        configured: false,
        placed: false,
        placed_mode: spec.mode,
        frames: 0,
        cache_misses: 0,
        window: Rect::default(),
        degraded_logged: false,
        link: None,
        bus: None,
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

    overlay.ensure_buffers().map_err(OverlayError::Shm)?;
    // The input region is stated before the first commit. Until the seat offers a pointer it is
    // empty — the panel stays wholly click-through, as it always was — and it becomes the sphere's
    // rect the moment a pointer is bound, which `new_capability` does below.
    overlay
        .apply_input_region()
        .map_err(OverlayError::Protocol)?;
    overlay.layer.commit();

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
            let url = bridge::with_token(&url, std::env::var("VIKRAM_LINK_TOKEN").ok().as_deref());
            // The thread gets the URL as given; the face keeps only the printable route, so nothing
            // that is printed later can carry the token in the query.
            overlay.link_url = Some(bridge::redact_url(&url));
            overlay.link = Some(bridge::Link::spawn(url, sender));
        }
        Source::Channel(receiver) => {
            // In process: the bus is already live, and there is no address to name or reconnect
            // to. The state is set here rather than sent as `Ready`, because `Ready` prints the
            // endpoint it follows — and this path follows none.
            overlay.link_state = Some(bridge::BridgeState::idle());
            overlay.bus = Some(Bus::spawn(receiver, sender));
        }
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
    shm: Shm,
    qh: QueueHandle<Self>,
    layer: LayerSurface,
    pool: SlotPool,
    buffers: Vec<Buffer>,
    /// The whole surface, in logical pixels: sphere, bubble and card.
    panel: (u32, u32),
    /// The sphere's own square inside that panel, in logical pixels.
    sphere_side: u32,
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
    /// The emote drawn last frame, and when it changed on the animation clock, so its fade-in
    /// can be stamped the same way the mood's blend is.
    last_emote: Emote,
    emote_changed_at: f32,
    /// The look drawn last frame, smoothed toward where the pointer is so the globe's gaze
    /// travels instead of snapping with every cursor sample.
    look_x: f32,
    look_y: f32,
    tracker: Option<CursorTracker>,
    cursor_note: Option<String>,
    output: Option<wl_output::WlOutput>,
    configured: bool,
    placed: bool,
    placed_mode: Mode,
    frames: u64,
    cache_misses: u64,
    window: Rect,
    degraded_logged: bool,
    /// The bridge's thread, when the feed is a followed link server.
    link: Option<bridge::Link>,
    /// The forwarder's thread, when the feed is this process's own bus.
    bus: Option<Bus>,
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
        if !self.configured {
            if self.started.elapsed() > OUTPUT_GRACE {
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
            menu_visible: self.menu_visible,
            bubble: self.hits.bubble,
            card_close: self.hits.card_close,
            menu_rows: &menu_rows,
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
        self.layer.set_input_region(Some(region.wl_region()));
        self.layer.commit();
        self.input_key = Some(key);
        Ok(())
    }

    /// A left press on the surface. `local` is in panel pixels, which are surface pixels.
    fn pointer_press(&mut self, local: Point) {
        // A press is the one input that can arrive while the sphere is faded out, so it is what
        // wakes the presence. Nothing else is needed for an entrance: `activity` starts one.
        self.presence.activity(Instant::now());
        self.bubble_click = false;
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

    /// The pointer moved while it is on the surface.
    fn pointer_motion(&mut self, local: Point) {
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
    fn pointer_release(&mut self) {
        let bubble_click = std::mem::take(&mut self.bubble_click);
        let Some(drag) = self.drag.take() else {
            return;
        };
        if !drag.moved() {
            if bubble_click {
                // A bubble click that never travelled is the handoff, exactly as a bubble
                // press behaved before a bubble press could become a drag.
                self.handoff();
                return;
            }
            // A click without travel is the universal way in, for compositors where the global
            // pointer is not readable (hover is the Hyprland path).
            if self.control.is_some() && !self.menu_visible && self.composer.is_none() {
                self.menu_visible = true;
                self.menu_left_at = None;
                self.wants_keyboard(true);
                if let Err(error) = self.apply_input_region() {
                    eprintln!("vikram-companion-overlay: {error}");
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
        if self.control.is_none() {
            self.menu_visible = false;
            return;
        }
        if self.composer.is_some() {
            self.menu_visible = false;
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
        let approval = self
            .pending_approval()
            .map(|prompt| prompt.approval.as_str().to_owned());
        match (approval.as_deref(), row) {
            (Some(id), 0) => self.send_control(Control::Approval {
                id: id.to_owned(),
                allow: true,
            }),
            (Some(id), 1) => self.send_control(Control::Approval {
                id: id.to_owned(),
                allow: false,
            }),
            (Some(_), 2) | (None, 2) => {
                self.menu_visible = false;
                self.send_control(Control::Stop);
                self.wants_keyboard(false);
                let _ = self.apply_input_region();
                self.request_redraw();
            }
            (None, 1) => {
                self.menu_visible = false;
                self.send_control(Control::Look);
                self.wants_keyboard(false);
                let _ = self.apply_input_region();
                self.request_redraw();
            }
            (None, 0) => self.open_composer(),
            _ => {}
        }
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
        self.layer.set_keyboard_interactivity(if on {
            KeyboardInteractivity::OnDemand
        } else {
            KeyboardInteractivity::None
        });
        self.layer.commit();
    }

    fn send_control(&self, control: Control) {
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
            if self.started.elapsed() > OUTPUT_GRACE {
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
            || self.drag.is_some();
        let presence = self.presence.observe(now, busy);

        if let Some(tracker) = &self.tracker {
            tracker.set_mode(self.tracking_mode(presence.draw()));
        }

        if !presence.draw() {
            // A hidden presence has no menu and no composer: release both before the blank frame.
            if self.composer.is_some() || self.menu_visible {
                self.composer = None;
                self.menu_visible = false;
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

        let placement = layout::place(
            self.mode,
            cursor,
            screen,
            self.config,
            self.radius,
            &mut self.side_memory,
        );
        // Cursor mode stops following once the pointer is near enough to press the sphere (see
        // `proximity_frozen`): at follow equilibrium the pointer rests `radius + gap` from the
        // centre, outside the grab rect, so the sphere evaded every press. Frozen, it stands
        // still for the press; a drag then pins it where it was dropped.
        self.cursor_frozen = proximity_frozen(
            self.cursor_frozen,
            self.mode == Mode::Cursor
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
        let hold = self.drag.is_some() || self.cursor_frozen;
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
        let approval_text = match (self.pending_approval(), &self.composer) {
            (Some(row), None) => Some(approval_caption(row)),
            _ => None,
        };
        let view = self.stream.view(now_ms);
        let (text, visible_chars) = match &approval_text {
            Some(caption) => (caption.as_str(), caption.chars().count()),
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
        if takes_margins(&mut self.last_margins, wanted) {
            self.layer.set_margin(wanted.0, 0, 0, wanted.1);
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
            self.last_mood = state.mood;
        }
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
        let (look_x, look_y) = layout::look_at(position, cursor);
        self.look_x += (look_x - self.look_x) * 0.3;
        self.look_y += (look_y - self.look_y) * 0.3;
        state.look_x = self.look_x;
        state.look_y = self.look_y;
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
        let sphere: Frame =
            vikram_companion::render(&state, self.sphere_side, self.sphere_side, self.unit);

        let content = panel::Content {
            sphere: &sphere,
            sphere_lift: presence.lift,
            text,
            visible_chars,
            level: voice_level,
            plan: plan.as_ref().map(|plan| panel::Plan {
                title: &plan.title,
                steps: &plan.steps,
            }),
        };
        let composer_display = self.composer.as_ref().map(|text| format!("> {text}_"));
        let extra = panel::Extra {
            menu: menu_visible.then_some(menu_rows),
            menu_title: &menu_title,
            composer: composer_display.as_deref(),
        };
        let composed = panel::compose_with(self.panel, &content, extra);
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
        let stride = buffer::stride_for(self.panel.0);
        for index in 0..self.buffers.len() {
            let buffer = &mut self.buffers[index];
            let Some(canvas) = buffer.canvas(&mut self.pool) else {
                continue;
            };
            buffer::write_at(frame, canvas, stride, intensity)
                .map_err(|error| error.to_string())?;
            let wl_surface = self.layer.wl_surface();
            buffer
                .attach_to(wl_surface)
                .map_err(|error| format!("cannot attach the buffer: {error}"))?;
            wl_surface.damage(0, 0, self.panel.0 as i32, self.panel.1 as i32);
            wl_surface.frame(&self.qh, wl_surface.clone());
            self.layer.commit();
            return Ok(true);
        }
        Ok(false)
    }

    /// Blank the surface once, when the presence hides. The surface is not unmapped: the
    /// compositor keeps a mapped, transparent layer, and the next event draws into it again.
    /// `Ok(false)` means every buffer is still in flight; the caller tries again next frame.
    fn clear_surface(&mut self) -> Result<bool, String> {
        for index in 0..self.buffers.len() {
            let buffer = &mut self.buffers[index];
            let Some(canvas) = buffer.canvas(&mut self.pool) else {
                continue;
            };
            canvas.fill(0);
            buffer
                .attach_to(self.layer.wl_surface())
                .map_err(|error| format!("cannot attach the blank buffer: {error}"))?;
            self.layer
                .wl_surface()
                .damage(0, 0, self.panel.0 as i32, self.panel.1 as i32);
            self.layer.commit();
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

    fn screen_rect(&self) -> Option<Rect> {
        let info = self.output_info()?;
        let (width, height) = info.logical_size?;
        let (x, y) = info.logical_position.unwrap_or((0, 0));
        Some(Rect::new(
            f64::from(x),
            f64::from(y),
            f64::from(width),
            f64::from(height),
        ))
    }

    fn output_info(&self) -> Option<smithay_client_toolkit::output::OutputInfo> {
        if let Some(output) = self.output.as_ref()
            && let Some(info) = self.output_state.info(output)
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

/// What one feed event does to the face: the state it leaves, the words it adds, and the reaction
/// it earns. The host keeps the clock and the wake-up, and everything else is here, so the event
/// path can be driven without a compositor.
fn absorb_event(
    link_state: &mut Option<bridge::BridgeState>,
    stream: &mut crate::stream::Stream,
    pending: &mut Vec<ApprovalRow>,
    wire: &WireEvent,
) -> presence::Reaction {
    let prev = link_state.unwrap_or_default();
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
        _surface: &wl_surface::WlSurface,
        output: &wl_output::WlOutput,
    ) {
        self.output = Some(output.clone());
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
    }

    fn update_output(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _output: wl_output::WlOutput,
    ) {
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
    }
}

impl LayerShellHandler for Overlay {
    fn closed(&mut self, _conn: &Connection, _qh: &QueueHandle<Self>, _layer: &LayerSurface) {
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
                self.pointer_release();
                continue;
            }
            if &event.surface != self.layer.wl_surface() {
                continue;
            }
            let local = Point::new(event.position.0, event.position.1);
            match event.kind {
                PointerEventKind::Enter { .. } | PointerEventKind::Motion { .. } => {
                    self.pointer_motion(local);
                }
                // Only the left button moves the sphere; a right click on it does nothing (the
                // options a right-click seems to raise are the proximity menu, which needs no
                // button at all), and there is no menu here for it to open instead.
                PointerEventKind::Press { button, .. } if button == BTN_LEFT => {
                    self.button_down = true;
                    self.pointer_press(local);
                }
                PointerEventKind::Release { button, .. } if button == BTN_LEFT => {
                    self.button_down = false;
                    self.pointer_release();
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
            &["Type a message", "Look at screen", "Stop turn"]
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
        assert_eq!(menu_rows_for(false, true, true)[2], "Stop turn & speech");
        assert_eq!(menu_rows_for(true, false, true)[2], "Stop turn & speech");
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
