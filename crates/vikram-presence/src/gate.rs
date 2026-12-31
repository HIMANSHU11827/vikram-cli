//! 4-state proactive attention gate protecting user flow while escalating critical HITL signals.

use crate::gum::{FlowState, GumSnapshot};
use crate::reflex::{AmbientSignal, AmbientSource};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use vikram_kernel::BeliefSnapshot;

const NOISE_FLOOR_URGENCY: u8 = 20;
const DEEP_FOCUS_INTERRUPT_URGENCY: u8 = 85;
const CRITICAL_URGENCY: u8 = 90;
const MEDIUM_BATCH_URGENCY: u8 = 55;

/// Proactive interruption decision produced by the Plane 0 Attention Gate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "decision", rename_all = "snake_case")]
pub enum GateDecision {
    Silence {
        reason: String,
    },
    AmbientSurface {
        badge: String,
        mood_hint: String,
    },
    BatchDigest {
        item_summary: String,
    },
    InterruptNow {
        prompt: String,
        priority: u8,
        awakeable_id: Option<String>,
    },
}

/// Stateless 4-state proactive interruption gate combining signal urgency, GUM flow state,
/// and runtime belief state (including pending HITL awakeables).
#[derive(Debug, Default, Clone, Copy)]
pub struct AttentionGate;

impl AttentionGate {
    /// Decide whether a promoted ambient signal should stay silent, surface ambiently,
    /// batch into a digest, or interrupt immediately.
    pub fn decide(
        signal: &AmbientSignal,
        gum: &GumSnapshot,
        belief: &BeliefSnapshot,
    ) -> GateDecision {
        let matched_awakeable = find_matching_awakeable(signal, belief);
        let is_critical_event = signal.urgency >= CRITICAL_URGENCY || is_critical_signal(signal);

        // 1. Pending awakeables and critical signals (>= 90 or critical HITL/prod error)
        if let Some(awakeable_id) = matched_awakeable {
            if gum.flow_state == FlowState::InCall && !is_critical_event {
                return GateDecision::AmbientSurface {
                    badge: format!("HITL pending ({awakeable_id})"),
                    mood_hint: "alert".to_owned(),
                };
            }
            return GateDecision::InterruptNow {
                prompt: signal.summary.clone(),
                priority: signal.urgency.max(85),
                awakeable_id: Some(awakeable_id),
            };
        }

        if is_critical_event {
            if gum.flow_state == FlowState::InCall && signal.urgency < CRITICAL_URGENCY {
                return GateDecision::AmbientSurface {
                    badge: truncate_badge(&signal.summary),
                    mood_hint: "alert".to_owned(),
                };
            }
            return GateDecision::InterruptNow {
                prompt: signal.summary.clone(),
                priority: signal.urgency.max(CRITICAL_URGENCY),
                awakeable_id: None,
            };
        }

        // 2. Drop low-urgency noise
        if signal.urgency < NOISE_FLOOR_URGENCY {
            return GateDecision::Silence {
                reason: format!(
                    "signal `{}` below noise floor (urgency {} < {})",
                    signal.id, signal.urgency, NOISE_FLOOR_URGENCY
                ),
            };
        }

        // Check if the user previously dismissed notifications for this source
        let source_dismissed = is_source_suppressed(signal.source, gum);

        // 3. Protect DeepFocus and InCall below the interruption threshold (< 85)
        if matches!(gum.flow_state, FlowState::DeepFocus | FlowState::InCall)
            && signal.urgency < DEEP_FOCUS_INTERRUPT_URGENCY
        {
            if signal.urgency < 30 || source_dismissed {
                return GateDecision::Silence {
                    reason: format!(
                        "protecting {:?} flow from low-priority {:?} signal",
                        gum.flow_state, signal.source
                    ),
                };
            }
            return GateDecision::AmbientSurface {
                badge: truncate_badge(&signal.summary),
                mood_hint: mood_hint_for_signal(signal),
            };
        }

        // 4. Active / Idle routing (or >= 85 in DeepFocus/InCall)
        if signal.urgency >= DEEP_FOCUS_INTERRUPT_URGENCY {
            return GateDecision::InterruptNow {
                prompt: signal.summary.clone(),
                priority: signal.urgency,
                awakeable_id: None,
            };
        }

        if signal.urgency >= MEDIUM_BATCH_URGENCY && !source_dismissed {
            return GateDecision::BatchDigest {
                item_summary: signal.summary.clone(),
            };
        }

        if source_dismissed {
            return GateDecision::Silence {
                reason: format!("suppressed dismissed source {:?}", signal.source),
            };
        }

        GateDecision::AmbientSurface {
            badge: truncate_badge(&signal.summary),
            mood_hint: mood_hint_for_signal(signal),
        }
    }
}

fn find_matching_awakeable(signal: &AmbientSignal, belief: &BeliefSnapshot) -> Option<String> {
    if belief.pending_awakeables.is_empty() {
        return None;
    }

    if let Some(explicit_id) = signal
        .payload
        .get("awakeable_id")
        .and_then(serde_json::Value::as_str)
    {
        return belief
            .pending_awakeables
            .iter()
            .find(|a| a.awakeable_id == explicit_id)
            .map(|a| a.awakeable_id.clone());
    }

    let summary_lower = signal.summary.to_ascii_lowercase();
    let is_approval_or_awakeable = summary_lower.contains("approval")
        || summary_lower.contains("approve")
        || summary_lower.contains("awakeable")
        || summary_lower.contains("hitl")
        || signal
            .payload
            .get("requires_approval")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);

    if is_approval_or_awakeable
        && let Some(session_id) = signal
            .payload
            .get("session_id")
            .and_then(serde_json::Value::as_str)
        && let Some(found) = belief
            .pending_awakeables
            .iter()
            .find(|a| a.session_id == session_id)
    {
        return Some(found.awakeable_id.clone());
    }

    None
}

fn is_critical_signal(signal: &AmbientSignal) -> bool {
    let lower = signal.summary.to_ascii_lowercase();
    let payload_critical = signal
        .payload
        .get("critical")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    payload_critical
        || lower.contains("prod error")
        || lower.contains("production outage")
        || lower.contains("critical hitl")
}

fn is_source_suppressed(source: AmbientSource, gum: &GumSnapshot) -> bool {
    let key = match source {
        AmbientSource::AudioVad => "source:audio_vad",
        AmbientSource::ScreenA11y => "source:screen_a11y",
        AmbientSource::GitWatch => "source:git_watch",
        AmbientSource::CiWebhook => "source:ci_webhook",
        AmbientSource::HiveEvent => "source:hive_event",
        AmbientSource::CronHeartbeat => "source:cron_heartbeat",
        AmbientSource::Messaging => "source:messaging",
    };
    gum.proposition(key)
        .is_some_and(|prop| prop.confidence < 0.3)
}

fn mood_hint_for_signal(signal: &AmbientSignal) -> String {
    if signal.urgency >= 70 {
        "alert".to_owned()
    } else if matches!(
        signal.source,
        AmbientSource::CiWebhook | AmbientSource::GitWatch
    ) {
        "working".to_owned()
    } else {
        "calm".to_owned()
    }
}

fn truncate_badge(summary: &str) -> String {
    const MAX_CHARS: usize = 48;
    let mut chars = summary.chars();
    let head: String = chars.by_ref().take(MAX_CHARS).collect();
    if chars.next().is_some() {
        format!("{head}...")
    } else {
        head
    }
}

/// Urgency level for proactive announcements gated by [`AnnouncementWindow`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Urgency {
    Low,
    Normal,
    High,
    Critical,
}

impl Urgency {
    /// Classify a 0..=100 urgency score using the AttentionGate thresholds.
    pub fn from_score(score: u8) -> Self {
        if score >= CRITICAL_URGENCY {
            Self::Critical
        } else if score >= DEEP_FOCUS_INTERRUPT_URGENCY {
            Self::High
        } else if score >= MEDIUM_BATCH_URGENCY {
            Self::Normal
        } else {
            Self::Low
        }
    }

    pub fn is_critical(self) -> bool {
        matches!(self, Self::Critical)
    }
}

/// Live duplex and attentional state observed by [`AnnouncementWindow`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct AnnouncementWindowState {
    pub user_speaking: bool,
    pub turn_pending: bool,
    pub audio_playing: bool,
    pub flow: FlowState,
}

/// Proactive announcement held until a clean duplex insertion window opens.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueuedAnnouncement {
    pub id: String,
    pub message: String,
    pub urgency: Urgency,
}

/// Duplex-safe announcement window inspired by `qwen-audio-agent`.
///
/// Blocks non-critical announcements while `user_speaking || turn_pending || audio_playing`
/// or during `FlowState::DeepFocus` / `FlowState::InCall`, queueing them until a clean
/// insertion window opens.
#[derive(Debug, Clone, Default)]
pub struct AnnouncementWindow {
    state: AnnouncementWindowState,
    queue: VecDeque<QueuedAnnouncement>,
}

impl AnnouncementWindow {
    pub fn new(state: AnnouncementWindowState) -> Self {
        Self {
            state,
            queue: VecDeque::new(),
        }
    }

    pub fn state(&self) -> AnnouncementWindowState {
        self.state
    }

    pub fn update_state(&mut self, state: AnnouncementWindowState) {
        self.state = state;
    }

    pub fn set_user_speaking(&mut self, user_speaking: bool) {
        self.state.user_speaking = user_speaking;
    }

    pub fn set_turn_pending(&mut self, turn_pending: bool) {
        self.state.turn_pending = turn_pending;
    }

    pub fn set_audio_playing(&mut self, audio_playing: bool) {
        self.state.audio_playing = audio_playing;
    }

    pub fn set_flow(&mut self, flow: FlowState) {
        self.state.flow = flow;
    }

    /// Whether an announcement of `urgency` can be spoken right now.
    pub fn can_announce(&self, urgency: Urgency) -> bool {
        if urgency.is_critical() {
            return true;
        }
        let duplex_busy =
            self.state.user_speaking || self.state.turn_pending || self.state.audio_playing;
        let flow_protected = matches!(self.state.flow, FlowState::DeepFocus | FlowState::InCall);
        !duplex_busy && !flow_protected
    }

    /// Deliver immediately if [`Self::can_announce`] is true; otherwise queue for later.
    pub fn submit(&mut self, announcement: QueuedAnnouncement) -> Option<QueuedAnnouncement> {
        if self.can_announce(announcement.urgency) {
            Some(announcement)
        } else {
            self.queue.push_back(announcement);
            None
        }
    }

    /// Pop the next queued announcement if the current window allows announcing it.
    pub fn pop_ready(&mut self) -> Option<QueuedAnnouncement> {
        let index = self
            .queue
            .iter()
            .position(|item| self.can_announce(item.urgency))?;
        self.queue.remove(index)
    }

    /// Drain all queued announcements that are currently allowed to be announced.
    pub fn drain_ready(&mut self) -> Vec<QueuedAnnouncement> {
        let mut ready = Vec::new();
        let mut remaining = VecDeque::with_capacity(self.queue.len());
        while let Some(item) = self.queue.pop_front() {
            if self.can_announce(item.urgency) {
                ready.push(item);
            } else {
                remaining.push_back(item);
            }
        }
        self.queue = remaining;
        ready
    }

    pub fn queued_len(&self) -> usize {
        self.queue.len()
    }

    pub fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }
}

/// Sliding-window cap on proactive spoken interruptions per hour (`< 3/hr`).
pub const MAX_PROACTIVE_INTERRUPTIONS_PER_HOUR: usize = 3;
/// One-hour sliding window in milliseconds.
pub const SLIDING_WINDOW_HOUR_MS: u64 = 3_600_000;
const URGENT_REPEAT_COOLDOWN_MS: u64 = 3 * 3_600_000;
const DEFAULT_REPEAT_COOLDOWN_MS: u64 = 20 * 3_600_000;

/// Quiet/activity modes evaluated by [`Attention::allow`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuietMode {
    #[default]
    None,
    Quiet,
    DoNotDisturb,
    Recording,
    Meeting,
    Gaming,
    Privacy,
    Break,
}

/// Severity level for [`Attention::allow`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttentionSeverity {
    Info,
    Attention,
    Urgent,
}

/// Presence snapshot consumed by [`Attention::allow`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct AttentionPresence {
    pub recording_now: bool,
    pub in_meeting: bool,
    pub in_gaming: bool,
    pub quiet_override: Option<QuietMode>,
    pub personal_time: bool,
}

/// Decision returned by [`Attention::allow`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttentionVerdict {
    pub speak: bool,
    pub show: bool,
    pub why: String,
}

/// Conservative proactive attention gate ported from ITACHI's `Attention::Allow`.
///
/// Suppresses proactive interruptions during recording, meeting, gaming, DND/privacy,
/// break, and quiet states, deduplicates repeated keys, and enforces a strict `< 3/hr`
/// sliding-window cap for non-urgent proactive interruptions.
#[derive(Debug, Default, Clone)]
pub struct Attention {
    spoken_by_key: HashMap<String, u64>,
    spoken_timestamps_ms: VecDeque<u64>,
}

impl Attention {
    /// Creates a new [`Attention`] gate with empty history.
    pub fn new() -> Self {
        Self::default()
    }

    /// Resolves the effective [`QuietMode`] and explanation from `presence`.
    pub fn mode(presence: &AttentionPresence) -> (QuietMode, &'static str) {
        if let Some(override_mode) = presence.quiet_override
            && override_mode != QuietMode::None
        {
            return (override_mode, "you asked for it");
        }
        if presence.recording_now {
            return (QuietMode::Recording, "a recording is running");
        }
        if presence.in_meeting {
            return (QuietMode::Meeting, "you're on a call");
        }
        if presence.in_gaming {
            return (QuietMode::Gaming, "you're in a game");
        }
        (QuietMode::None, "useful now")
    }

    fn prune_window(&mut self, now_ms: u64) {
        let cutoff = now_ms.saturating_sub(SLIDING_WINDOW_HOUR_MS);
        while let Some(&front) = self.spoken_timestamps_ms.front() {
            if front <= cutoff {
                self.spoken_timestamps_ms.pop_front();
            } else {
                break;
            }
        }
    }

    /// Returns the number of spoken interruptions within the past 1-hour sliding window.
    pub fn recent_count(&mut self, now_ms: u64) -> usize {
        self.prune_window(now_ms);
        self.spoken_timestamps_ms.len()
    }

    /// Evaluates whether a proactive message with `key` and `severity` may speak and/or show.
    pub fn allow(
        &mut self,
        key: &str,
        severity: AttentionSeverity,
        presence: &AttentionPresence,
        now_ms: u64,
        repeat_after_ms: Option<u64>,
        routine: bool,
    ) -> AttentionVerdict {
        let (mode, why) = Self::mode(presence);

        if mode == QuietMode::Recording {
            return AttentionVerdict {
                speak: false,
                show: false,
                why: why.to_owned(),
            };
        }
        if matches!(mode, QuietMode::DoNotDisturb | QuietMode::Privacy) {
            return AttentionVerdict {
                speak: false,
                show: false,
                why: why.to_owned(),
            };
        }
        if matches!(
            mode,
            QuietMode::Meeting | QuietMode::Gaming | QuietMode::Break
        ) {
            return AttentionVerdict {
                speak: false,
                show: severity == AttentionSeverity::Urgent,
                why: why.to_owned(),
            };
        }

        let cooldown = repeat_after_ms.unwrap_or(if severity == AttentionSeverity::Urgent {
            URGENT_REPEAT_COOLDOWN_MS
        } else {
            DEFAULT_REPEAT_COOLDOWN_MS
        });
        if let Some(&last_ms) = self.spoken_by_key.get(key)
            && now_ms.saturating_sub(last_ms) < cooldown
        {
            return AttentionVerdict {
                speak: false,
                show: false,
                why: "already said".to_owned(),
            };
        }

        if !routine && presence.personal_time && severity != AttentionSeverity::Urgent {
            return AttentionVerdict {
                speak: false,
                show: false,
                why: "personal time".to_owned(),
            };
        }

        if !routine && severity == AttentionSeverity::Info {
            return AttentionVerdict {
                speak: false,
                show: true,
                why: "not worth interrupting for".to_owned(),
            };
        }

        let recent = self.recent_count(now_ms);
        if !routine
            && severity != AttentionSeverity::Urgent
            && recent >= MAX_PROACTIVE_INTERRUPTIONS_PER_HOUR
        {
            return AttentionVerdict {
                speak: false,
                show: true,
                why: "enough interruptions this hour".to_owned(),
            };
        }

        AttentionVerdict {
            speak: mode != QuietMode::Quiet,
            show: true,
            why: if mode == QuietMode::Quiet {
                "quiet mode".to_owned()
            } else {
                "useful now".to_owned()
            },
        }
    }

    /// Records that `key` was spoken at `now_ms`, updating both key cooldown and the
    /// 1-hour sliding window.
    pub fn record_said(&mut self, key: impl Into<String>, now_ms: u64) {
        self.prune_window(now_ms);
        self.spoken_by_key.insert(key.into(), now_ms);
        self.spoken_timestamps_ms.push_back(now_ms);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msg(id: &str, urgency: Urgency) -> QueuedAnnouncement {
        QueuedAnnouncement {
            id: id.to_owned(),
            message: format!("msg:{id}"),
            urgency,
        }
    }

    #[test]
    fn can_announce_blocks_non_critical_while_speaking_pending_or_playing() {
        let mut win = AnnouncementWindow::new(AnnouncementWindowState {
            user_speaking: true,
            turn_pending: false,
            audio_playing: false,
            flow: FlowState::Active,
        });
        assert!(!win.can_announce(Urgency::Normal));
        assert!(!win.can_announce(Urgency::High));
        assert!(win.can_announce(Urgency::Critical));

        win.set_user_speaking(false);
        win.set_turn_pending(true);
        assert!(!win.can_announce(Urgency::Normal));
        assert!(win.can_announce(Urgency::Critical));

        win.set_turn_pending(false);
        win.set_audio_playing(true);
        assert!(!win.can_announce(Urgency::Low));
        assert!(win.can_announce(Urgency::Critical));

        win.set_audio_playing(false);
        assert!(win.can_announce(Urgency::Normal));
    }

    #[test]
    fn can_announce_blocks_non_critical_during_deep_focus_and_in_call() {
        let mut win = AnnouncementWindow::new(AnnouncementWindowState {
            user_speaking: false,
            turn_pending: false,
            audio_playing: false,
            flow: FlowState::DeepFocus,
        });
        assert!(!win.can_announce(Urgency::High));
        assert!(win.can_announce(Urgency::Critical));

        win.set_flow(FlowState::InCall);
        assert!(!win.can_announce(Urgency::Normal));
        assert!(win.can_announce(Urgency::Critical));

        win.set_flow(FlowState::Idle);
        assert!(win.can_announce(Urgency::Normal));
    }

    #[test]
    fn queued_announcements_wait_for_clean_duplex_insertion_window() {
        let mut win = AnnouncementWindow::new(AnnouncementWindowState {
            user_speaking: true,
            turn_pending: false,
            audio_playing: true,
            flow: FlowState::Active,
        });

        // Non-critical is queued; critical passes immediately.
        assert_eq!(win.submit(msg("a1", Urgency::Normal)), None);
        assert_eq!(win.submit(msg("a2", Urgency::High)), None);
        assert_eq!(win.queued_len(), 2);
        assert!(win.pop_ready().is_none());

        let crit = win.submit(msg("c1", Urgency::Critical));
        assert_eq!(crit.as_ref().map(|m| m.id.as_str()), Some("c1"));
        assert_eq!(win.queued_len(), 2);

        // User stops speaking, but audio is still playing -> still blocked.
        win.set_user_speaking(false);
        assert!(win.drain_ready().is_empty());

        // Playback finishes -> clean insertion window opens.
        win.set_audio_playing(false);
        let first = win.pop_ready().expect("first queued item should pop");
        assert_eq!(first.id, "a1");
        assert_eq!(win.queued_len(), 1);

        let rest = win.drain_ready();
        assert_eq!(rest.len(), 1);
        assert_eq!(rest[0].id, "a2");
        assert!(win.is_empty());
    }

    #[test]
    fn attention_allow_suppresses_quiet_states_and_enforces_three_per_hour_cap() {
        let mut attention = Attention::new();
        let t0 = 10_000_000u64;

        // Recording suppresses both speak and show even for Urgent
        let rec = AttentionPresence {
            recording_now: true,
            ..Default::default()
        };
        let v = attention.allow("k1", AttentionSeverity::Urgent, &rec, t0, None, false);
        assert!(!v.speak && !v.show);

        // Meeting / Gaming suppress speak; show only for Urgent
        let meeting = AttentionPresence {
            in_meeting: true,
            ..Default::default()
        };
        let v_m_att = attention.allow(
            "k1",
            AttentionSeverity::Attention,
            &meeting,
            t0,
            None,
            false,
        );
        assert!(!v_m_att.speak && !v_m_att.show);
        let v_m_urg = attention.allow("k1", AttentionSeverity::Urgent, &meeting, t0, None, false);
        assert!(!v_m_urg.speak && v_m_urg.show);

        let gaming = AttentionPresence {
            in_gaming: true,
            ..Default::default()
        };
        assert!(
            !attention
                .allow("k1", AttentionSeverity::Attention, &gaming, t0, None, false)
                .show
        );

        // Quiet mode suppresses speak but allows show
        let quiet = AttentionPresence {
            quiet_override: Some(QuietMode::Quiet),
            ..Default::default()
        };
        let v_q = attention.allow("k1", AttentionSeverity::Attention, &quiet, t0, None, false);
        assert!(!v_q.speak && v_q.show);

        // Normal presence: < 3/hr sliding-window cap
        let normal = AttentionPresence::default();
        for i in 0..3 {
            let key = format!("msg-{i}");
            let ts = t0 + (i as u64) * 60_000;
            let allowed =
                attention.allow(&key, AttentionSeverity::Attention, &normal, ts, None, false);
            assert!(allowed.speak && allowed.show);
            attention.record_said(key, ts);
        }

        // 4th non-urgent interruption within the same hour is suppressed from speaking
        let capped = attention.allow(
            "msg-3",
            AttentionSeverity::Attention,
            &normal,
            t0 + 180_000,
            None,
            false,
        );
        assert!(!capped.speak && capped.show);
        assert_eq!(capped.why, "enough interruptions this hour");

        // Urgent still breaks through
        let urgent = attention.allow(
            "msg-urg",
            AttentionSeverity::Urgent,
            &normal,
            t0 + 180_000,
            None,
            false,
        );
        assert!(urgent.speak && urgent.show);

        // After 1 hour passes, sliding window opens again
        let after_hr = attention.allow(
            "msg-4",
            AttentionSeverity::Attention,
            &normal,
            t0 + SLIDING_WINDOW_HOUR_MS + 1,
            None,
            false,
        );
        assert!(after_hr.speak && after_hr.show);
    }
}
