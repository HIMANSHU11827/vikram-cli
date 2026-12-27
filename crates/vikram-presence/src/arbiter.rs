//! Tiered priority Arbiter deciding whether autonomous execution may proceed,
//! pause, resume, or stop across competing signal sources (stop, user input, UI buttons, voice).

use serde::{Deserialize, Serialize};
use std::fmt;

/// Highest priority: hard stop ends the run permanently.
pub const STOP_PRIORITY: u8 = 100;
/// Human mouse or keyboard preemption priority.
pub const USER_INPUT_PRIORITY: u8 = 50;
/// UI pause/resume button priority.
pub const BUTTON_PRIORITY: u8 = 40;
/// Voice pause/soft-hold/resume priority (cannot override user input or button holds).
pub const VOICE_PRIORITY: u8 = 30;

/// Requested control transition sent to [`Arbiter`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArbiterAction {
    Pause,
    Resume,
    Stop,
    Steer,
}

/// Origin of an [`ArbiterSignal`].
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArbiterSource {
    Stop,
    UserInput,
    PauseButton,
    ResumeButton,
    Voice,
    VoiceSoft,
    Custom(String),
}

impl fmt::Display for ArbiterSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Stop => write!(f, "stop"),
            Self::UserInput => write!(f, "user_input"),
            Self::PauseButton => write!(f, "pause_button"),
            Self::ResumeButton => write!(f, "resume_button"),
            Self::Voice => write!(f, "voice"),
            Self::VoiceSoft => write!(f, "voice_soft"),
            Self::Custom(s) => write!(f, "{s}"),
        }
    }
}

/// A single prioritized control request to [`Arbiter`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArbiterSignal {
    pub source: ArbiterSource,
    pub action: ArbiterAction,
    pub priority: u8,
    pub reason: String,
    pub text: Option<String>,
}

impl ArbiterSignal {
    /// Hard stop signal (`STOP_PRIORITY = 100`).
    pub fn stop() -> Self {
        Self {
            source: ArbiterSource::Stop,
            action: ArbiterAction::Stop,
            priority: STOP_PRIORITY,
            reason: "stopped".to_owned(),
            text: None,
        }
    }

    /// Human mouse/keyboard preemption pause (`USER_INPUT_PRIORITY = 50`).
    pub fn user_input(reason: impl Into<String>) -> Self {
        Self {
            source: ArbiterSource::UserInput,
            action: ArbiterAction::Pause,
            priority: USER_INPUT_PRIORITY,
            reason: reason.into(),
            text: None,
        }
    }

    /// UI pause button (`BUTTON_PRIORITY = 40`).
    pub fn pause_button(reason: impl Into<String>) -> Self {
        Self {
            source: ArbiterSource::PauseButton,
            action: ArbiterAction::Pause,
            priority: BUTTON_PRIORITY,
            reason: reason.into(),
            text: None,
        }
    }

    /// UI resume button (`USER_INPUT_PRIORITY = 50`, strong enough to clear hands or button pause).
    pub fn resume_button() -> Self {
        Self {
            source: ArbiterSource::ResumeButton,
            action: ArbiterAction::Resume,
            priority: USER_INPUT_PRIORITY,
            reason: String::new(),
            text: None,
        }
    }

    /// Spoken pause request (`VOICE_PRIORITY = 30`).
    pub fn voice_pause() -> Self {
        Self {
            source: ArbiterSource::Voice,
            action: ArbiterAction::Pause,
            priority: VOICE_PRIORITY,
            reason: "Paused by voice".to_owned(),
            text: None,
        }
    }

    /// Soft hold while the user is speaking (`VOICE_PRIORITY = 30`).
    pub fn voice_soft_hold() -> Self {
        Self {
            source: ArbiterSource::VoiceSoft,
            action: ArbiterAction::Pause,
            priority: VOICE_PRIORITY,
            reason: "Holding while speaking".to_owned(),
            text: None,
        }
    }

    /// Spoken resume request (`VOICE_PRIORITY = 30`).
    /// Clears only voice holds; cannot override higher-priority holds.
    pub fn voice_resume() -> Self {
        Self {
            source: ArbiterSource::Voice,
            action: ArbiterAction::Resume,
            priority: VOICE_PRIORITY,
            reason: String::new(),
            text: None,
        }
    }

    /// Mid-run steer instruction (`VOICE_PRIORITY = 30`).
    pub fn steer(text: impl Into<String>) -> Self {
        Self {
            source: ArbiterSource::Custom("follow_up".to_owned()),
            action: ArbiterAction::Steer,
            priority: VOICE_PRIORITY,
            reason: String::new(),
            text: Some(text.into()),
        }
    }
}

/// Tiered priority arbiter coordinating pause, resume, and stop signals.
///
/// Lower-priority sources (e.g. `VOICE = 30`) cannot override or resume a pause
/// established by a higher-priority source (e.g. `BUTTON = 40`, `USER_INPUT = 50`, `STOP = 100`).
#[derive(Debug, Default, Clone)]
pub struct Arbiter {
    hold: Option<ArbiterSignal>,
    stopped: bool,
    confirming: bool,
    epoch: u64,
}

impl Arbiter {
    /// Creates a new unpaused, unstopped [`Arbiter`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Resets pause/stop state for a new run.
    pub fn begin(&mut self) {
        self.hold = None;
        self.stopped = false;
    }

    /// Sets whether an interactive confirmation prompt is open (during which `UserInput`
    /// does not pause the run).
    pub fn set_confirming(&mut self, confirming: bool) {
        self.confirming = confirming;
    }

    /// Returns `true` when any pause hold is active.
    pub fn is_paused(&self) -> bool {
        self.hold.is_some()
    }

    /// Returns `true` when a `Stop` signal has permanently ended the run.
    pub fn is_stopped(&self) -> bool {
        self.stopped
    }

    /// Returns `true` when the next step may be admitted (neither paused nor stopped).
    pub fn is_free(&self) -> bool {
        self.hold.is_none() && !self.stopped
    }

    /// Returns the active hold's source, if paused.
    pub fn holder(&self) -> Option<&ArbiterSource> {
        self.hold.as_ref().map(|h| &h.source)
    }

    /// Returns the monotonically increasing hold/stop epoch.
    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    /// Applies `signal` to the arbiter state. Returns `true` if state changed.
    pub fn signal(&mut self, signal: ArbiterSignal, running: bool) -> bool {
        match signal.action {
            ArbiterAction::Stop => {
                self.stopped = true;
                self.epoch += 1;
                true
            }
            ArbiterAction::Pause => {
                if !running || self.stopped {
                    return false;
                }
                if signal.source == ArbiterSource::UserInput && self.confirming {
                    return false;
                }
                if let Some(current) = &self.hold {
                    // VoiceSoft yields to any non-VoiceSoft pause.
                    let gives_way = if current.source == ArbiterSource::VoiceSoft {
                        signal.source != ArbiterSource::VoiceSoft
                    } else {
                        signal.priority > current.priority
                    };
                    if !gives_way {
                        return false;
                    }
                    self.hold = Some(signal);
                    self.epoch += 1;
                    return true;
                }
                if signal.source != ArbiterSource::VoiceSoft {
                    self.epoch += 1;
                }
                self.hold = Some(signal);
                true
            }
            ArbiterAction::Resume => {
                if !running || self.stopped {
                    return false;
                }
                let Some(current) = &self.hold else {
                    return false;
                };
                if signal.priority < current.priority {
                    return false;
                }
                if signal.source == ArbiterSource::Voice
                    && !matches!(
                        current.source,
                        ArbiterSource::Voice | ArbiterSource::VoiceSoft
                    )
                {
                    return false;
                }
                self.hold = None;
                true
            }
            ArbiterAction::Steer => running && !self.stopped,
        }
    }

    /// Ends a `VoiceSoft` hold without acting as a full resume for higher-priority holds.
    pub fn let_go_of_speaking(&mut self) -> bool {
        if self.stopped {
            return false;
        }
        if matches!(
            self.hold.as_ref().map(|h| &h.source),
            Some(ArbiterSource::VoiceSoft)
        ) {
            self.hold = None;
            return true;
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn voice_cannot_resume_user_input_or_button_pause() {
        let mut arbiter = Arbiter::new();
        assert!(arbiter.is_free());

        assert!(arbiter.signal(ArbiterSignal::user_input("pointer moved"), true));
        assert!(arbiter.is_paused());
        assert_eq!(arbiter.holder(), Some(&ArbiterSource::UserInput));

        // Voice (30) cannot resume UserInput (50)
        assert!(!arbiter.signal(ArbiterSignal::voice_resume(), true));
        assert!(arbiter.is_paused());

        // ResumeButton (50) can resume UserInput (50)
        assert!(arbiter.signal(ArbiterSignal::resume_button(), true));
        assert!(arbiter.is_free());

        // PauseButton (40) cannot be resumed by Voice (30)
        assert!(arbiter.signal(ArbiterSignal::pause_button("clicked pause"), true));
        assert!(!arbiter.signal(ArbiterSignal::voice_resume(), true));
        assert!(arbiter.is_paused());
    }

    #[test]
    fn voice_soft_hold_yields_to_higher_priority_and_stop_is_permanent() {
        let mut arbiter = Arbiter::new();
        assert!(arbiter.signal(ArbiterSignal::voice_soft_hold(), true));
        assert_eq!(arbiter.epoch(), 0); // soft hold does not bump epoch

        assert!(arbiter.signal(ArbiterSignal::user_input("key pressed"), true));
        assert_eq!(arbiter.holder(), Some(&ArbiterSource::UserInput));
        assert_eq!(arbiter.epoch(), 1);
        assert!(!arbiter.let_go_of_speaking());

        assert!(arbiter.signal(ArbiterSignal::stop(), true));
        assert!(arbiter.is_stopped());
        assert!(!arbiter.is_free());
        assert!(!arbiter.signal(ArbiterSignal::resume_button(), true));
    }
}
