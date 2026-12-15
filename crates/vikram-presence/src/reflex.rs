//! Plane 0 deterministic reflex filter and ambient signal broadcast bus.

use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::sync::broadcast;

/// Default minimum urgency required for an ambient event to pass the Plane 0 reflex filter.
pub const DEFAULT_MIN_SALIENCE_URGENCY: u8 = 40;

/// Default capacity of the promoted ambient signal broadcast bus.
pub const AMBIENT_BUS_CAPACITY: usize = 512;

/// Origin of an ambient observation entering Plane 0.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AmbientSource {
    AudioVad,
    ScreenA11y,
    GitWatch,
    CiWebhook,
    HiveEvent,
    CronHeartbeat,
    Messaging,
}

/// Raw ambient event prior to Plane 0 deterministic filtering.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AmbientEvent {
    pub id: String,
    pub source: AmbientSource,
    pub summary: String,
    pub urgency: u8,
    pub payload: serde_json::Value,
    pub ts_ms: u64,
    pub is_routine_heartbeat: bool,
}

/// Salient signal promoted past Plane 0 for GUM/Gate/Talker consumption.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AmbientSignal {
    pub id: String,
    pub source: AmbientSource,
    pub summary: String,
    pub urgency: u8,
    pub payload: serde_json::Value,
    pub ts_ms: u64,
}

impl From<AmbientEvent> for AmbientSignal {
    fn from(event: AmbientEvent) -> Self {
        Self {
            id: event.id,
            source: event.source,
            summary: event.summary,
            urgency: event.urgency,
            payload: event.payload,
            ts_ms: event.ts_ms,
        }
    }
}

/// Outcome of deterministic Plane 0 reflex evaluation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum ReflexAction {
    DropHeartbeatOk,
    PromoteSignal(AmbientSignal),
}

/// Deterministic 0-token reflex router filtering routine/low-urgency events.
#[derive(Debug)]
pub struct ReflexRouter {
    min_salience_urgency: u8,
    dropped_count: AtomicU64,
    promoted_count: AtomicU64,
}

impl Default for ReflexRouter {
    fn default() -> Self {
        Self::new(DEFAULT_MIN_SALIENCE_URGENCY)
    }
}

impl ReflexRouter {
    /// Create a router dropping routine heartbeats and events below `min_salience_urgency`.
    pub fn new(min_salience_urgency: u8) -> Self {
        Self {
            min_salience_urgency,
            dropped_count: AtomicU64::new(0),
            promoted_count: AtomicU64::new(0),
        }
    }

    pub fn min_salience_urgency(&self) -> u8 {
        self.min_salience_urgency
    }

    pub fn dropped_count(&self) -> u64 {
        self.dropped_count.load(Ordering::Relaxed)
    }

    pub fn promoted_count(&self) -> u64 {
        self.promoted_count.load(Ordering::Relaxed)
    }

    /// Deterministically classify an ambient event with zero LLM involvement.
    pub fn evaluate(&self, event: AmbientEvent) -> ReflexAction {
        if event.is_routine_heartbeat || event.urgency < self.min_salience_urgency {
            self.dropped_count.fetch_add(1, Ordering::Relaxed);
            tracing::trace!(
                id = %event.id,
                source = ?event.source,
                urgency = event.urgency,
                routine = event.is_routine_heartbeat,
                "plane 0 dropped ambient heartbeat/noise"
            );
            return ReflexAction::DropHeartbeatOk;
        }

        self.promoted_count.fetch_add(1, Ordering::Relaxed);
        let signal = AmbientSignal::from(event);
        tracing::debug!(
            id = %signal.id,
            source = ?signal.source,
            urgency = signal.urgency,
            "plane 0 promoted salient ambient signal"
        );
        ReflexAction::PromoteSignal(signal)
    }
}

/// Plane 0 ambient event bus combining a `ReflexRouter` with a live broadcast channel
/// for promoted signals.
#[derive(Debug)]
pub struct AmbientEventBus {
    router: ReflexRouter,
    tx: broadcast::Sender<AmbientSignal>,
}

impl Default for AmbientEventBus {
    fn default() -> Self {
        Self::new(DEFAULT_MIN_SALIENCE_URGENCY)
    }
}

impl AmbientEventBus {
    pub fn new(min_salience_urgency: u8) -> Self {
        let (tx, _) = broadcast::channel(AMBIENT_BUS_CAPACITY);
        Self {
            router: ReflexRouter::new(min_salience_urgency),
            tx,
        }
    }

    pub fn router(&self) -> &ReflexRouter {
        &self.router
    }

    pub fn subscribe(&self) -> broadcast::Receiver<AmbientSignal> {
        self.tx.subscribe()
    }

    /// Evaluate `event` via the reflex router and broadcast promoted signals.
    pub fn ingest(&self, event: AmbientEvent) -> ReflexAction {
        let action = self.router.evaluate(event);
        if let ReflexAction::PromoteSignal(ref signal) = action {
            let _ = self.tx.send(signal.clone());
        }
        action
    }
}
