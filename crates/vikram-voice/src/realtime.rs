//! Qwen-pattern realtime voice session runtime types.

use async_trait::async_trait;
use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use uuid::Uuid;
use vikram_events::{EventBus, EventContext, EventKind, VikramEvent};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnState {
    Idle,
    Listening,
    UserSpeaking,
    Processing,
    Responding,
    Manual,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TurnCorrelation {
    map: HashMap<String, Uuid>,
}

impl TurnCorrelation {
    pub fn new() -> Self {
        Self {
            map: HashMap::new(),
        }
    }

    pub fn insert(&mut self, item_id: impl Into<String>, turn_id: Uuid) {
        self.map.insert(item_id.into(), turn_id);
    }

    pub fn get(&self, item_id: &str) -> Option<Uuid> {
        self.map.get(item_id).copied()
    }

    pub fn remove(&mut self, item_id: &str) -> Option<Uuid> {
        self.map.remove(item_id)
    }

    pub fn clear(&mut self) {
        self.map.clear();
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RealtimeTurnState {
    pub state: TurnState,
    pub turn_id: u64,
    pub boundary_advanced: u64,
    pub correlation: TurnCorrelation,
}

impl Default for RealtimeTurnState {
    fn default() -> Self {
        Self {
            state: TurnState::Idle,
            turn_id: 0,
            boundary_advanced: 0,
            correlation: TurnCorrelation::default(),
        }
    }
}

impl RealtimeTurnState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn begin_voice(&mut self) {
        self.state = TurnState::Listening;
    }

    pub fn end_speech(&mut self) {
        self.state = TurnState::Processing;
    }

    pub fn begin_manual(&mut self) {
        self.state = TurnState::Manual;
    }

    pub fn commit(&mut self) {
        self.state = TurnState::Responding;
        self.turn_id = self.turn_id.wrapping_add(1);
    }

    pub fn advance_boundary(&mut self) {
        self.boundary_advanced = self.boundary_advanced.wrapping_add(1);
    }

    pub fn correlate(&mut self, item_id: impl Into<String>, turn_id: Uuid) {
        self.correlation.insert(item_id, turn_id);
    }

    pub fn turn_for(&self, item_id: &str) -> Option<Uuid> {
        self.correlation.get(item_id)
    }

    pub fn began_after_turn(&self, item_id: &str, boundary_turn: Uuid) -> bool {
        self.turn_for(item_id).map_or(false, |t| t > boundary_turn)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArbitrationStatus {
    Active,
    Suspended,
    Expired,
}

#[derive(Debug)]
pub struct InputArbitration {
    status: Mutex<ArbitrationStatus>,
}

impl Default for InputArbitration {
    fn default() -> Self {
        Self {
            status: Mutex::new(ArbitrationStatus::Active),
        }
    }
}

impl InputArbitration {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn suspend(&self) {
        *self.status.lock().unwrap_or_else(|e| e.into_inner()) = ArbitrationStatus::Suspended;
    }

    pub fn resume(&self) {
        *self.status.lock().unwrap_or_else(|e| e.into_inner()) = ArbitrationStatus::Active;
    }

    pub fn expire(&self) {
        *self.status.lock().unwrap_or_else(|e| e.into_inner()) = ArbitrationStatus::Expired;
    }

    pub fn status(&self) -> ArbitrationStatus {
        *self.status.lock().unwrap_or_else(|e| e.into_inner())
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct CapabilityFlags {
    pub audio_input: bool,
    pub audio_output: bool,
    pub text_input: bool,
    pub manual_commit: bool,
    pub barge_in: bool,
}

#[async_trait]
pub trait RealtimeVoiceProvider: Send + Sync {
    async fn connect(&self) -> Result<(), String>;
    async fn send(&self, payload: &str) -> Result<(), String>;
    async fn cancel(&self) -> Result<(), String>;
    async fn append_audio(&self, bytes: &[u8]) -> Result<(), String>;
    async fn send_user_input(&self, text: &str) -> Result<(), String>;
    async fn speak(&self, text: &str) -> Result<(), String>;
    async fn ensure_response(&self) -> Result<(), String>;
    async fn when_idle(&self);
    fn ready(&self) -> bool;
}

/// Turn correlation helper: maps a turn id to a correlation key.
pub fn correlate_turn(turn_id: u64, session_id: &str) -> String {
    format!("{session_id}:{turn_id}")
}

static TURN_COUNTER: AtomicU64 = AtomicU64::new(0);

pub fn next_turn_id() -> u64 {
    TURN_COUNTER.fetch_add(1, Ordering::SeqCst) + 1
}

#[derive(Debug)]
pub struct RecoveryContext {
    pub attempt: u64,
    pub base_delay: Duration,
    pub cap: Duration,
    pub current_delay: Duration,
}

impl Default for RecoveryContext {
    fn default() -> Self {
        Self {
            attempt: 0,
            base_delay: Duration::from_millis(100),
            cap: Duration::from_secs(30),
            current_delay: Duration::from_millis(100),
        }
    }
}

impl RecoveryContext {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn next_backoff(&mut self) -> Duration {
        self.attempt = self.attempt.wrapping_add(1);
        let delay = self.base_delay * (1u32 << self.attempt.min(16) as u32);
        self.current_delay = delay.min(self.cap);
        self.current_delay
    }

    pub fn reset(&mut self) {
        self.attempt = 0;
        self.current_delay = self.base_delay;
    }
}

#[derive(Debug)]
pub struct SleepController {
    sleeping: Mutex<bool>,
}

impl Default for SleepController {
    fn default() -> Self {
        Self {
            sleeping: Mutex::new(false),
        }
    }
}

impl SleepController {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn sleep(&self) {
        *self.sleeping.lock().unwrap_or_else(|e| e.into_inner()) = true;
    }
    pub fn wake(&self) {
        *self.sleeping.lock().unwrap_or_else(|e| e.into_inner()) = false;
    }
    pub fn is_sleeping(&self) -> bool {
        *self.sleeping.lock().unwrap_or_else(|e| e.into_inner())
    }
}

pub struct RealtimeSessionRuntime {
    pub turn: Mutex<RealtimeTurnState>,
    pub arbitration: InputArbitration,
    pub recovery: Mutex<RecoveryContext>,
    pub sleep: SleepController,
    pub event_bus: EventBus,
    active: Mutex<bool>,
}

impl RealtimeSessionRuntime {
    pub fn new(event_bus: EventBus) -> Self {
        Self {
            turn: Mutex::new(RealtimeTurnState::default()),
            arbitration: InputArbitration::new(),
            recovery: Mutex::new(RecoveryContext::new()),
            sleep: SleepController::new(),
            event_bus,
            active: Mutex::new(false),
        }
    }

    pub fn start(&self) {
        *self.active.lock().unwrap_or_else(|e| e.into_inner()) = true;
        self.emit("session_started");
    }

    pub fn deactivate(&self) {
        *self.active.lock().unwrap_or_else(|e| e.into_inner()) = false;
        self.emit("session_deactivated");
    }

    pub fn close(&self) {
        *self.active.lock().unwrap_or_else(|e| e.into_inner()) = false;
        self.emit("session_closed");
    }

    pub fn is_active(&self) -> bool {
        *self.active.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn emit(&self, name: &str) {
        let ev = VikramEvent::new(
            EventKind::Voice,
            name,
            EventContext::empty(),
            serde_json::json!({}),
        );
        self.event_bus.publish(ev);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn turn_state_transitions() {
        let mut t = RealtimeTurnState::new();
        t.begin_voice();
        assert_eq!(t.state, TurnState::Listening);
        t.end_speech();
        assert_eq!(t.state, TurnState::Processing);
        t.begin_manual();
        assert_eq!(t.state, TurnState::Manual);
        t.commit();
        assert_eq!(t.state, TurnState::Responding);
        t.advance_boundary();
        assert_eq!(t.boundary_advanced, 1);
    }

    #[test]
    fn arbitration_status() {
        let a = InputArbitration::new();
        assert_eq!(a.status(), ArbitrationStatus::Active);
        a.suspend();
        assert_eq!(a.status(), ArbitrationStatus::Suspended);
        a.resume();
        assert_eq!(a.status(), ArbitrationStatus::Active);
        a.expire();
        assert_eq!(a.status(), ArbitrationStatus::Expired);
    }

    #[test]
    fn correlate() {
        assert_eq!(correlate_turn(3, "s"), "s:3");
    }

    #[test]
    fn recovery_backoff() {
        let mut r = RecoveryContext::new();
        let d1 = r.next_backoff();
        assert!(d1 >= Duration::from_millis(200));
        let d2 = r.next_backoff();
        assert!(d2 >= d1);
        r.reset();
        assert_eq!(r.attempt, 0);
    }

    #[test]
    fn sleep_controller() {
        let s = SleepController::new();
        assert!(!s.is_sleeping());
        s.sleep();
        assert!(s.is_sleeping());
        s.wake();
        assert!(!s.is_sleeping());
    }

    #[test]
    fn runtime_lifecycle() {
        use vikram_events::EventBus;
        let bus = EventBus::new(16);
        let mut rx = bus.subscribe();
        let rt = RealtimeSessionRuntime::new(bus);
        rt.start();
        assert!(rt.is_active());
        let ev = rx.try_recv().unwrap();
        assert_eq!(ev.name, "session_started");
        rt.deactivate();
        assert!(!rt.is_active());
        rt.close();
    }
}
