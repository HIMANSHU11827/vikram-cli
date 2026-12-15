//! 4-state proactive attention gate protecting user flow while escalating critical HITL signals.

use crate::gum::{FlowState, GumSnapshot};
use crate::reflex::{AmbientSignal, AmbientSource};
use serde::{Deserialize, Serialize};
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
