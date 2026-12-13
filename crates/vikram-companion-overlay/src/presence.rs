//! When the presence is on screen, and what it does when something happens.
//!
//! The overlay is a presence, not wallpaper: it draws while the runtime is doing something and
//! leaves the screen alone when nothing is happening. This module owns that clock — the idle
//! threshold, the 200 ms exit fade, the entrance that plays on the first frame and again on a
//! wake, and the two short reactions a finished tool and a failed turn earn.
//!
//! Everything here is arithmetic on an [`Instant`] the caller passes in: no clock is read, no
//! frame is drawn, so every transition is tested without a display or a sleep.
//!
//! # Hidden is not unmapped
//!
//! [`Phase::Hidden`] means "draw nothing": the surface stays mapped and its last committed buffer
//! stays transparent. The host uploads one blank frame on the way in and then stops rendering
//! until [`Presence::activity`] wakes it. Unmapping and recreating the layer surface would fight
//! the compositor (and the live instance on screen) for no gain.
//!
//! # What is the overlay's job and what is the renderer's
//!
//! The renderer owns the shape of an entrance and how long each kind takes
//! (`vikram_companion::Entrance::duration_ms`); this module owns *when* it plays and the progress
//! fed to `CompanionState::entrance_t`. The exit fade is the overlay's, because a layer surface
//! cannot be un-rendered by the renderer: the panel dims to transparent over [`EXIT_DURATION`].

use std::fmt;
use std::time::{Duration, Instant};

use vikram_companion::Mood;
use vikram_link::wire::EventKind;
use vikram_runtime::types::TurnOutcome;

use crate::bridge::BridgeState;
use crate::mode::Mode;

/// How long the runtime may be quiet before the sphere fades out.
pub const IDLE_AFTER: Duration = Duration::from_millis(1_500);

/// How long the exit fade takes, once the idle threshold has passed.
pub const EXIT_DURATION: Duration = Duration::from_millis(200);

/// How long a successful tool's bounce runs.
pub const BOUNCE_DURATION: Duration = Duration::from_millis(240);

/// How far the sphere rises at the top of a bounce, in logical pixels.
pub const BOUNCE_PIXELS: f64 = 6.0;

/// How long a failed turn dims the panel.
pub const DIM_DURATION: Duration = Duration::from_millis(120);

/// How much of the panel's brightness the dim takes off at its deepest, 0..1.
pub const DIM_DEPTH: f32 = 0.45;

/// The entrance played on the first frame and after a wake.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Entrance {
    /// The sphere condenses out of the panel.
    #[default]
    Materialize,
    /// A scanline switch-on.
    Crt,
    /// Falls into place from above.
    Drop,
    /// No entrance: the static start the overlay has always had.
    None,
}

impl Entrance {
    /// Every name `--entrance` accepts, in the order the usage text lists them.
    pub const NAMES: [&'static str; 4] = ["materialize", "crt", "drop", "none"];

    /// The command-line spelling of this entrance.
    pub fn as_str(self) -> &'static str {
        match self {
            Entrance::Materialize => "materialize",
            Entrance::Crt => "crt",
            Entrance::Drop => "drop",
            Entrance::None => "none",
        }
    }

    /// Parse one of [`Entrance::NAMES`], ignoring surrounding whitespace and case.
    pub fn parse(text: &str) -> Option<Entrance> {
        let text = text.trim();
        Entrance::NAMES
            .iter()
            .zip([
                Entrance::Materialize,
                Entrance::Crt,
                Entrance::Drop,
                Entrance::None,
            ])
            .find(|(name, _)| name.eq_ignore_ascii_case(text))
            .map(|(_, entrance)| entrance)
    }

    /// Whether this entrance is the static start.
    pub fn is_static(self) -> bool {
        self == Entrance::None
    }

    /// The renderer's own kind for this flag, so the two cannot drift.
    pub fn render(self) -> vikram_companion::Entrance {
        match self {
            Entrance::Materialize => vikram_companion::Entrance::Materialize,
            Entrance::Crt => vikram_companion::Entrance::Crt,
            Entrance::Drop => vikram_companion::Entrance::Drop,
            Entrance::None => vikram_companion::Entrance::None,
        }
    }

    /// How long this entrance runs, from the renderer's own table.
    pub fn duration(self) -> Duration {
        Duration::from_millis(u64::from(self.render().duration_ms()))
    }
}

impl fmt::Display for Entrance {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Where the presence is in its own animation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    /// The entrance is playing.
    Entering,
    /// On screen; the idle clock is running.
    Showing,
    /// The idle threshold passed; the exit fade is playing.
    Exiting,
    /// Not drawn at all; the surface stays mapped and transparent.
    Hidden,
}

/// One reading of the presence, for the frame about to be composed.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PresenceFrame {
    pub phase: Phase,
    /// The panel's opacity, 0..1: one while the presence is visible, the exit fade on the way
    /// out. The entrance is the renderer's own shape, not an opacity ramp.
    pub alpha: f32,
    /// How far the entrance has run, 0..1. One once the entrance is over, and always one for
    /// [`Entrance::None`].
    pub entrance_t: f32,
    /// How far the sphere is lifted off its rest position, in logical pixels.
    pub lift: i32,
    /// A brightness scale for the whole panel, 0..1. One except during a dim.
    pub intensity: f32,
}

impl PresenceFrame {
    /// Whether this frame should be drawn at all.
    pub fn draw(&self) -> bool {
        self.phase != Phase::Hidden
    }
}

/// What one wire event asks of the presence, beyond what it does to the face.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reaction {
    /// Nothing beyond waking the presence.
    None,
    /// A short rise-and-settle: a tool finished successfully.
    Bounce,
    /// A 120 ms dim: a turn failed or was cancelled.
    Dim,
}

/// The reaction an event earns. The upset shake is not here: it is [`Mood::Upset`], which
/// [`crate::bridge::absorb`] already sets for an error, a failed tool, an approval and a
/// question, and which the renderer draws as its own tremor.
pub fn reaction(kind: &EventKind) -> Reaction {
    match kind {
        EventKind::ToolFinished { ok: true, .. } => Reaction::Bounce,
        EventKind::TurnFinished {
            outcome: TurnOutcome::Failed | TurnOutcome::Indeterminate | TurnOutcome::Cancelled,
            ..
        } => Reaction::Dim,
        _ => Reaction::None,
    }
}

/// Whether the runtime is busy enough that the presence must stay on screen.
///
/// A running turn or tool, an approval or a question (an upset with no deadline: the runtime is
/// blocked on a person), a temporary mood that has not expired yet (the upset hold), and an open
/// bubble all keep the idle clock at zero.
///
/// Only a feed that says it is connected is believed: a turn that was running when the stream died
/// would otherwise hold the presence on screen forever, claiming work that is no longer happening.
pub fn busy(feed: Option<&BridgeState>, bubble_open: bool, now_ms: u64) -> bool {
    if bubble_open {
        return true;
    }
    let Some(feed) = feed.filter(|feed| feed.connected) else {
        return false;
    };
    feed.thinking
        || (feed.until_ms.is_none() && feed.mood == Mood::Upset)
        || feed.until_ms.is_some_and(|until| now_ms < until)
}

/// The idle clock and the one-shot animations. Pure: every method takes the instant to act on.
#[derive(Clone, Debug)]
pub struct Presence {
    entrance: Entrance,
    phase: Phase,
    mode: Mode,
    /// When the current entrance began. `None` until the first frame, which is what makes the
    /// startup entrance play exactly once.
    entrance_at: Option<Instant>,
    /// When the exit fade began.
    exit_at: Option<Instant>,
    /// When the idle clock was last reset.
    last_activity: Instant,
    /// When the last bounce began.
    bounce_at: Option<Instant>,
    /// When the last dim began.
    dim_at: Option<Instant>,
    /// Whether an idle sphere fades away. Off unless asked for: a companion the user turned on
    /// is meant to stay where they put it, and vanishing one and a half seconds later reads as a
    /// crash, not as presence.
    auto_hide: bool,
    /// Whether the operator has explicitly put this presence away (tray Hide): while held, no
    /// event or busy clock wakes it — only [`Presence::show`] does. Distinct from auto-hide,
    /// which is the idle clock's own doing and any activity undoes.
    held: bool,
}

impl Presence {
    /// A presence that will play `entrance` on its first frame, in `mode`.
    pub fn new(now: Instant, entrance: Entrance, mode: Mode) -> Self {
        Self {
            entrance,
            phase: if entrance.is_static() {
                Phase::Showing
            } else {
                Phase::Entering
            },
            mode,
            entrance_at: None,
            exit_at: None,
            last_activity: now,
            bounce_at: None,
            dim_at: None,
            auto_hide: false,
            held: false,
        }
    }

    /// Ask the idle sphere to fade away (or stop doing that). Turning it back on does not hide a
    /// visible sphere: the idle clock is read only from the next frame on.
    pub fn set_auto_hide(&mut self, on: bool) {
        self.auto_hide = on;
    }

    pub fn auto_hide(&self) -> bool {
        self.auto_hide
    }

    pub fn entrance(&self) -> Entrance {
        self.entrance
    }

    pub fn phase(&self) -> Phase {
        self.phase
    }

    pub fn mode(&self) -> Mode {
        self.mode
    }

    /// The placement mode changed. The spring carries the sphere across; the entrance is not
    /// replayed, because nothing appeared or disappeared.
    pub fn set_mode(&mut self, mode: Mode) {
        self.mode = mode;
    }

    /// Something arrived: reset the idle clock, and wake from a fade or a hide if one is running.
    /// The startup entrance is not restarted by an event that lands while it is still playing.
    /// While held (see [`Presence::dismiss`]) activity only resets the clock: the operator put
    /// this presence away on purpose, and a turn happening elsewhere is not a summons.
    pub fn activity(&mut self, now: Instant) {
        self.last_activity = now;
        if self.held {
            return;
        }
        if matches!(self.phase, Phase::Exiting | Phase::Hidden) {
            self.begin_entrance(now);
        }
    }

    /// Whether the operator has explicitly put this presence away.
    pub fn held(&self) -> bool {
        self.held
    }

    /// Put the presence away now, whatever it was doing: fade out at once (an entrance is cut
    /// short), then stay hidden — busy clocks and incoming events no longer wake it — until
    /// [`Presence::show`]. Distinct from auto-hide, which needs the idle threshold and any
    /// activity undoes.
    pub fn dismiss(&mut self, now: Instant) {
        self.held = true;
        if matches!(self.phase, Phase::Entering | Phase::Showing) {
            self.phase = Phase::Exiting;
            self.exit_at = Some(now);
        }
    }

    /// Bring a dismissed presence back: clear the hold and wake as any activity would.
    pub fn show(&mut self, now: Instant) {
        self.held = false;
        self.activity(now);
    }

    /// A tool finished successfully: bump the bounce.
    pub fn bounce(&mut self, now: Instant) {
        self.bounce_at = Some(now);
    }

    /// A turn failed: start the short dim.
    pub fn dim(&mut self, now: Instant) {
        self.dim_at = Some(now);
    }

    /// Advance the state machine to `now` and report what this frame looks like. `busy` holds
    /// the idle clock at zero; it does not by itself wake a hidden presence — that takes an event.
    pub fn observe(&mut self, now: Instant, busy: bool) -> PresenceFrame {
        if self.entrance_at.is_none() {
            self.entrance_at = Some(now);
        }
        if busy {
            self.last_activity = now;
        }
        match self.phase {
            Phase::Entering => {
                if self.elapsed(now, self.entrance_at) >= self.entrance.duration() {
                    self.phase = Phase::Showing;
                }
            }
            Phase::Showing => {
                if self.auto_hide && now.saturating_duration_since(self.last_activity) > IDLE_AFTER
                {
                    self.phase = Phase::Exiting;
                    self.exit_at = Some(now);
                }
            }
            Phase::Exiting => {
                if self.elapsed(now, self.exit_at) >= EXIT_DURATION {
                    self.phase = Phase::Hidden;
                }
            }
            Phase::Hidden => {}
        }
        PresenceFrame {
            phase: self.phase,
            alpha: self.alpha(now),
            entrance_t: self.entrance_t(now),
            lift: self.lift(now),
            intensity: self.intensity(now),
        }
    }

    /// The panel's opacity at `now`: one while showing, the exit fade afterwards. The entrance
    /// is the renderer's shape, carried by [`PresenceFrame::entrance_t`], not by opacity.
    pub fn alpha(&self, now: Instant) -> f32 {
        match self.phase {
            Phase::Entering | Phase::Showing => 1.0,
            Phase::Exiting => (1.0 - progress(now, self.exit_at, EXIT_DURATION)).clamp(0.0, 1.0),
            Phase::Hidden => 0.0,
        }
    }

    /// How far the entrance has run, 0..1.
    pub fn entrance_t(&self, now: Instant) -> f32 {
        if self.entrance.is_static() || self.phase != Phase::Entering {
            return 1.0;
        }
        self.entrance_progress(now)
    }

    /// The sphere's lift above its rest position at `now`, in logical pixels.
    pub fn lift(&self, now: Instant) -> i32 {
        let Some(started) = self.bounce_at else {
            return 0;
        };
        let elapsed = now.saturating_duration_since(started);
        if elapsed >= BOUNCE_DURATION {
            return 0;
        }
        let phase = elapsed.as_secs_f64() / BOUNCE_DURATION.as_secs_f64();
        (BOUNCE_PIXELS * (std::f64::consts::PI * phase).sin()).round() as i32
    }

    /// The panel's brightness scale at `now`: one, except during a dim, which starts at its
    /// deepest and recovers over [`DIM_DURATION`].
    pub fn intensity(&self, now: Instant) -> f32 {
        let Some(started) = self.dim_at else {
            return 1.0;
        };
        let elapsed = now.saturating_duration_since(started);
        if elapsed >= DIM_DURATION {
            return 1.0;
        }
        let progress = 1.0 - elapsed.as_secs_f32() / DIM_DURATION.as_secs_f32();
        1.0 - DIM_DEPTH * progress.clamp(0.0, 1.0)
    }

    fn begin_entrance(&mut self, now: Instant) {
        self.exit_at = None;
        self.entrance_at = Some(now);
        self.phase = if self.entrance.is_static() {
            Phase::Showing
        } else {
            Phase::Entering
        };
    }

    fn entrance_progress(&self, now: Instant) -> f32 {
        progress(now, self.entrance_at, self.entrance.duration())
    }

    fn elapsed(&self, now: Instant, started: Option<Instant>) -> Duration {
        started
            .map(|started| now.saturating_duration_since(started))
            .unwrap_or_default()
    }
}

/// How far through `duration` `now` is since `started`, clamped to 0..1.
fn progress(now: Instant, started: Option<Instant>, duration: Duration) -> f32 {
    let Some(started) = started else {
        return 0.0;
    };
    if duration.is_zero() {
        return 1.0;
    }
    (now.saturating_duration_since(started).as_secs_f32() / duration.as_secs_f32()).clamp(0.0, 1.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use vikram_link::wire::WireEvent;
    use vikram_runtime::types::{RuntimeEvent, TurnOutcome, TurnState};

    fn base() -> Instant {
        Instant::now()
    }

    fn at(base: Instant, millis: u64) -> Instant {
        base + Duration::from_millis(millis)
    }

    fn showing(entrance: Entrance) -> (Instant, Presence) {
        let base = base();
        let mut presence = Presence::new(base, entrance, Mode::Docked);
        presence.set_auto_hide(true);
        // The first frame starts the entrance; then it is run to its end.
        presence.observe(base, false);
        presence.observe(at(base, entrance.duration().as_millis() as u64 + 1), false);
        (base, presence)
    }

    fn tool_finished(ok: bool) -> WireEvent {
        let event = RuntimeEvent::ToolFinished {
            session: vikram_contracts::SessionId::new("ses_1"),
            call: vikram_contracts::ToolCallId::new("call_1"),
            name: "shell.run".into(),
            ok,
            summary: "ran the tests".into(),
            content: "ok".into(),
            resource: "cargo test".into(),
            arguments: "{}".into(),
            cwd: "/tmp/work".into(),
            duration_ms: 900,
        };
        WireEvent::from(&event)
    }

    #[test]
    fn the_presence_fades_out_after_the_idle_threshold_and_returns_on_an_event() {
        let (base, mut presence) = showing(Entrance::Materialize);
        let start = at(base, 1_000);
        presence.activity(start);

        // Exactly the threshold is not yet idle; one millisecond past it is.
        let still = presence.observe(start + IDLE_AFTER, false);
        assert_eq!(still.phase, Phase::Showing);
        let fading = presence.observe(start + IDLE_AFTER + Duration::from_millis(1), false);
        assert_eq!(fading.phase, Phase::Exiting);
        assert_eq!(fading.alpha, 1.0, "the fade starts from full opacity");
        let half = presence.observe(
            start + IDLE_AFTER + EXIT_DURATION / 2 + Duration::from_millis(1),
            false,
        );
        assert!(half.alpha > 0.0 && half.alpha < 1.0, "{half:?}");

        let hidden = presence.observe(
            start + IDLE_AFTER + EXIT_DURATION + Duration::from_millis(1),
            false,
        );
        assert_eq!(hidden.phase, Phase::Hidden);
        assert!(!hidden.draw(), "a hidden presence draws no frames");
        assert_eq!(hidden.alpha, 0.0);

        // An event wakes it: the entrance replays and the panel comes back.
        let wake = start + IDLE_AFTER + EXIT_DURATION + Duration::from_millis(500);
        presence.activity(wake);
        let entering = presence.observe(wake, false);
        assert_eq!(entering.phase, Phase::Entering);
        assert_eq!(entering.entrance_t, 0.0);
        let back = presence.observe(wake + Entrance::Materialize.duration(), false);
        assert_eq!(back.phase, Phase::Showing);
        assert_eq!(back.alpha, 1.0);
        assert!(back.draw());
    }

    #[test]
    fn an_idle_sphere_stays_put_unless_auto_hide_is_asked_for() {
        // The default: a companion the user turned on is still there a minute later.
        let base = base();
        let mut presence = Presence::new(base, Entrance::None, Mode::Docked);
        assert!(!presence.auto_hide(), "auto-hide is opt-in");
        for minute in 0..=60u64 {
            let frame = presence.observe(base + Duration::from_secs(minute), false);
            assert_eq!(frame.phase, Phase::Showing, "after {minute}s");
            assert_eq!(frame.alpha, 1.0, "after {minute}s");
            assert!(frame.draw(), "after {minute}s");
        }

        // Asked for, the same idle minute puts it away within the fade.
        presence.set_auto_hide(true);
        assert!(presence.auto_hide());
        let faded = presence.observe(base + Duration::from_secs(62), false);
        assert_eq!(faded.phase, Phase::Exiting);
        let gone = presence.observe(base + Duration::from_secs(62) + EXIT_DURATION, false);
        assert_eq!(gone.phase, Phase::Hidden);
        assert!(!gone.draw());
    }

    #[test]
    fn a_busy_state_keeps_the_idle_clock_reset() {
        let (base, mut presence) = showing(Entrance::Drop);
        for step in 1..=6u64 {
            let frame = presence.observe(at(base, 1_000 + step * 500), true);
            assert_eq!(frame.phase, Phase::Showing, "step {step}");
            assert_eq!(frame.alpha, 1.0, "step {step}");
        }
        // Silence after the last busy frame still counts from that frame.
        let quiet = presence.observe(
            at(base, 1_000 + 6 * 500) + IDLE_AFTER + Duration::from_millis(1),
            false,
        );
        assert_eq!(quiet.phase, Phase::Exiting);
    }

    #[test]
    fn a_dismissed_presence_stays_gone_until_shown() {
        let base = base();
        // Static entrance so the presence starts Showing with no entrance to wait out.
        let mut presence = Presence::new(base, Entrance::None, Mode::Docked);
        let shown = presence.observe(base, false);
        assert_eq!(shown.phase, Phase::Showing);
        assert!(!presence.held());

        presence.dismiss(at(base, 1_000));
        assert!(presence.held(), "dismiss holds the presence down");
        let exiting = presence.observe(at(base, 1_000), true);
        assert_eq!(
            exiting.phase,
            Phase::Exiting,
            "dismiss fades immediately, busy or not"
        );
        let hidden = presence.observe(at(base, 1_000) + EXIT_DURATION, true);
        assert_eq!(
            hidden.phase,
            Phase::Hidden,
            "and stays hidden even while busy"
        );

        presence.activity(at(base, 5_000));
        let still = presence.observe(at(base, 5_000), false);
        assert_eq!(
            still.phase,
            Phase::Hidden,
            "events do not wake a held presence"
        );

        presence.show(at(base, 6_000));
        assert!(!presence.held());
        let back = presence.observe(at(base, 6_000), false);
        assert_eq!(
            back.phase,
            Phase::Showing,
            "show brings it back (static entrance)"
        );
        assert_eq!(back.alpha, 1.0);
    }

    #[test]
    fn a_dismissal_cuts_an_entrance_short() {
        let base = base();
        let mut presence = Presence::new(base, Entrance::Materialize, Mode::Docked);
        let _ = presence.observe(base, false);
        assert_eq!(presence.phase(), Phase::Entering);
        presence.dismiss(at(base, 10));
        assert_eq!(
            presence.phase(),
            Phase::Exiting,
            "dismissing mid-entrance exits at once"
        );
        let hidden = presence.observe(at(base, 10) + EXIT_DURATION, false);
        assert_eq!(hidden.phase, Phase::Hidden);
    }

    #[test]
    fn a_busy_clock_is_the_turn_an_approval_or_an_open_bubble() {
        let thinking = BridgeState {
            mood: Mood::Neutral,
            thinking: true,
            until_ms: None,
            connected: true,
            emote: Default::default(),
            last_event_ms: None,
            readout: Default::default(),
            readout_at_ms: None,
            tool_resource: None,
            tool_failed: false,
            agent_ink: Vec::new(),
            agent_ink_label: None,
        };
        assert!(busy(Some(&thinking), false, 10));

        let approval = BridgeState {
            mood: Mood::Upset,
            thinking: false,
            until_ms: None,
            connected: true,
            emote: Default::default(),
            last_event_ms: None,
            readout: Default::default(),
            readout_at_ms: None,
            tool_resource: None,
            tool_failed: false,
            agent_ink: Vec::new(),
            agent_ink_label: None,
        };
        assert!(busy(Some(&approval), false, 10));

        let upset_hold = BridgeState {
            mood: Mood::Upset,
            thinking: false,
            until_ms: Some(2_500),
            connected: true,
            emote: Default::default(),
            last_event_ms: None,
            readout: Default::default(),
            readout_at_ms: None,
            tool_resource: None,
            tool_failed: false,
            agent_ink: Vec::new(),
            agent_ink_label: None,
        };
        assert!(busy(Some(&upset_hold), false, 2_499));
        assert!(!busy(Some(&upset_hold), false, 2_500));

        let idle = BridgeState::idle();
        assert!(!busy(Some(&idle), false, 10));
        assert!(busy(None, true, 10), "an open bubble is busy");
        assert!(!busy(None, false, 10));
    }

    #[test]
    fn a_disconnected_state_cannot_hold_the_presence_on_screen() {
        // A turn that was running when the stream died: the face must not claim it forever.
        let stale = BridgeState {
            mood: Mood::Upset,
            thinking: true,
            until_ms: None,
            connected: false,
            emote: Default::default(),
            last_event_ms: None,
            readout: Default::default(),
            readout_at_ms: None,
            tool_resource: None,
            tool_failed: false,
            agent_ink: Vec::new(),
            agent_ink_label: None,
        };
        assert!(!busy(Some(&stale), false, 10));
        assert!(!busy(Some(&BridgeState::disconnected()), false, 10));
        // The words already on screen are still a reason to draw, but only while they are there.
        assert!(busy(Some(&stale), true, 10));
    }

    #[test]
    fn the_entrance_plays_once_on_the_first_frame() {
        // The first observe starts the clock; before it, nothing has played.
        let base = base();
        let mut presence = Presence::new(base, Entrance::Crt, Mode::Cursor);
        assert_eq!(presence.phase(), Phase::Entering);
        assert_eq!(presence.entrance_t(at(base, 5_000)), 0.0);

        let first = presence.observe(at(base, 5_000), false);
        assert_eq!(first.entrance_t, 0.0);
        let duration = Entrance::Crt.duration().as_millis() as u64;
        let half = presence.observe(at(base, 5_000 + duration / 2), false);
        assert!(half.entrance_t > 0.0 && half.entrance_t < 1.0, "{half:?}");
        let done = presence.observe(at(base, 5_000 + duration), false);
        assert_eq!(done.phase, Phase::Showing);
        assert_eq!(done.entrance_t, 1.0, "the entrance is over, not looping");
    }

    #[test]
    fn switching_modes_does_not_replay_the_entrance() {
        let (base, mut presence) = showing(Entrance::Materialize);
        assert_eq!(presence.mode(), Mode::Docked);
        assert_eq!(presence.phase(), Phase::Showing);
        presence.activity(at(base, 1_900));

        presence.set_mode(Mode::Cursor);
        let frame = presence.observe(at(base, 2_000), false);
        assert_eq!(presence.mode(), Mode::Cursor);
        assert_eq!(
            frame.phase,
            Phase::Showing,
            "a mode switch is not an entrance"
        );
        assert_eq!(frame.entrance_t, 1.0);

        presence.set_mode(Mode::Docked);
        let frame = presence.observe(at(base, 2_100), false);
        assert_eq!(frame.phase, Phase::Showing);
        assert_eq!(frame.entrance_t, 1.0);
    }

    #[test]
    fn a_successful_tool_bumps_the_bounce_timer() {
        let (base, mut presence) = showing(Entrance::Materialize);
        let start = at(base, 1_000);
        assert_eq!(presence.lift(start), 0, "a still sphere is at rest");

        presence.bounce(start);
        let middle = presence.lift(start + BOUNCE_DURATION / 2);
        assert_eq!(middle, BOUNCE_PIXELS as i32, "the top of the bounce");
        let early = presence.lift(start + BOUNCE_DURATION / 4);
        assert!(early > 0 && early < BOUNCE_PIXELS as i32, "rising");
        assert_eq!(
            presence.lift(start + BOUNCE_DURATION),
            0,
            "the bounce settles"
        );
    }

    #[test]
    fn a_failed_turn_sets_the_dim_for_its_120_ms() {
        let (base, mut presence) = showing(Entrance::Materialize);
        let start = at(base, 1_000);
        assert_eq!(presence.intensity(start), 1.0);
        presence.dim(start);
        let deepest = presence.intensity(start);
        assert!(
            (deepest - (1.0 - DIM_DEPTH)).abs() < f32::EPSILON,
            "{deepest}"
        );
        assert!(presence.intensity(start + DIM_DURATION / 2) > deepest);
        assert_eq!(
            presence.intensity(start + DIM_DURATION),
            1.0,
            "the dim recovers to full brightness"
        );
    }

    #[test]
    fn a_none_entrance_is_todays_static_start() {
        let base = base();
        let mut presence = Presence::new(base, Entrance::None, Mode::Docked);
        presence.set_auto_hide(true);
        assert_eq!(presence.phase(), Phase::Showing);
        let first = presence.observe(base, false);
        assert_eq!(first.entrance_t, 1.0, "nothing plays");
        assert_eq!(first.alpha, 1.0, "the sphere is there on the first frame");

        // It still fades out when idle, and a wake is equally static: no ramp, no wait.
        presence.observe(base + IDLE_AFTER + Duration::from_millis(1), false);
        let hidden_at = base + IDLE_AFTER + EXIT_DURATION + Duration::from_millis(2);
        let hidden = presence.observe(hidden_at, false);
        assert_eq!(hidden.phase, Phase::Hidden);
        assert!(!hidden.draw());

        presence.activity(hidden_at);
        let wake = presence.observe(hidden_at, false);
        assert_eq!(wake.phase, Phase::Showing);
        assert_eq!(wake.entrance_t, 1.0);
        assert_eq!(wake.alpha, 1.0);
    }

    #[test]
    fn the_reaction_mapping_names_the_two_short_animations() {
        assert_eq!(reaction(&tool_finished(true).event), Reaction::Bounce);
        assert_eq!(reaction(&tool_finished(false).event), Reaction::None);

        let failed = RuntimeEvent::TurnFinished {
            session: vikram_contracts::SessionId::new("ses_1"),
            turn: vikram_contracts::TurnId::new("turn_1"),
            state: TurnState::Idle,
            outcome: TurnOutcome::Failed,
        };
        assert_eq!(reaction(&WireEvent::from(&failed).event), Reaction::Dim);
        let cancelled = RuntimeEvent::TurnFinished {
            session: vikram_contracts::SessionId::new("ses_1"),
            turn: vikram_contracts::TurnId::new("turn_1"),
            state: TurnState::Idle,
            outcome: TurnOutcome::Cancelled,
        };
        assert_eq!(reaction(&WireEvent::from(&cancelled).event), Reaction::Dim);

        let done = RuntimeEvent::TurnFinished {
            session: vikram_contracts::SessionId::new("ses_1"),
            turn: vikram_contracts::TurnId::new("turn_1"),
            state: TurnState::Idle,
            outcome: TurnOutcome::Completed,
        };
        assert_eq!(reaction(&WireEvent::from(&done).event), Reaction::None);
    }

    #[test]
    fn an_upset_event_is_the_existing_shake_and_not_a_new_animation() {
        let error = WireEvent::from(&RuntimeEvent::Error {
            text: "it broke".into(),
        });
        assert_eq!(
            reaction(&error.event),
            Reaction::None,
            "no extra timer: the shake is Mood::Upset"
        );
        assert_eq!(
            crate::bridge::absorb(&BridgeState::idle(), &error).mood,
            Mood::Upset,
            "the bridge already turns the error into the tremor the renderer draws"
        );

        let approval = WireEvent::from(&RuntimeEvent::ApprovalRequested(
            vikram_runtime::types::ApprovalPrompt {
                approval: vikram_contracts::ApprovalId::new("apv_1"),
                session: vikram_contracts::SessionId::new("ses_1"),
                verb: "fs.write".into(),
                resource: "/tmp/a.txt".into(),
                reason: "wants to write".into(),
                amendment: None,
                preview: None,
            },
        ));
        assert_eq!(reaction(&approval.event), Reaction::None);
        assert_eq!(
            crate::bridge::absorb(&BridgeState::idle(), &approval).mood,
            Mood::Upset
        );
    }

    #[test]
    fn every_entrance_name_round_trips_and_case_does_not_matter() {
        for entrance in [
            Entrance::Materialize,
            Entrance::Crt,
            Entrance::Drop,
            Entrance::None,
        ] {
            assert_eq!(Entrance::parse(entrance.as_str()), Some(entrance));
        }
        assert_eq!(Entrance::parse("  CRT\n"), Some(Entrance::Crt));
        assert_eq!(Entrance::parse("fade"), None);
        assert!(Entrance::None.is_static());
        assert!(!Entrance::Drop.is_static());
    }
}
