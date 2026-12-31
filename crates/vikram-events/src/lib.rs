//! Unified event bus and event taxonomy for VIKRAM COMPANION.
//!
//! All subsystems (voice, computer use, memory, agent, companion) communicate through a single
//! broadcast channel of [`VikramEvent`]s. Events carry session/turn/task correlation ids so that
//! background work and foreground conversation stay coherent.

use serde::{Deserialize, Serialize};
use std::sync::Arc;
use tokio::sync::broadcast;
use uuid::Uuid;
use vikram_contracts::SessionId;

pub type EventId = Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventKind {
    Voice,
    Task,
    Computer,
    Memory,
    Companion,
    Agent,
    Permission,
    System,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EventContext {
    pub session_id: Option<SessionId>,
    pub turn_id: Option<Uuid>,
    pub task_id: Option<Uuid>,
}

impl EventContext {
    pub fn new(
        session_id: Option<SessionId>,
        turn_id: Option<Uuid>,
        task_id: Option<Uuid>,
    ) -> Self {
        Self {
            session_id,
            turn_id,
            task_id,
        }
    }
    pub fn empty() -> Self {
        Self {
            session_id: None,
            turn_id: None,
            task_id: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VikramEvent {
    pub id: EventId,
    pub kind: EventKind,
    pub name: String,
    pub context: EventContext,
    pub payload: serde_json::Value,
}

impl VikramEvent {
    pub fn new(
        kind: EventKind,
        name: impl Into<String>,
        context: EventContext,
        payload: serde_json::Value,
    ) -> Self {
        Self {
            id: Uuid::new_v4(),
            kind,
            name: name.into(),
            context,
            payload,
        }
    }

    pub fn voice_ready(context: EventContext) -> Self {
        Self::new(
            EventKind::Voice,
            "voice_ready",
            context,
            serde_json::json!({}),
        )
    }

    pub fn voice_state(context: EventContext, state: impl Into<String>) -> Self {
        Self::new(
            EventKind::Voice,
            "voice_state",
            context,
            serde_json::json!({"state": state.into()}),
        )
    }

    pub fn task_created(context: EventContext, task_id: Uuid) -> Self {
        Self::new(
            EventKind::Task,
            "task_created",
            context,
            serde_json::json!({"task_id": task_id}),
        )
    }

    pub fn task_completed(context: EventContext, task_id: Uuid) -> Self {
        Self::new(
            EventKind::Task,
            "task_completed",
            context,
            serde_json::json!({"task_id": task_id}),
        )
    }

    pub fn computer_captured(context: EventContext) -> Self {
        Self::new(
            EventKind::Computer,
            "computer_captured",
            context,
            serde_json::json!({}),
        )
    }

    pub fn memory_fact_added(context: EventContext, fact: impl Into<String>) -> Self {
        Self::new(
            EventKind::Memory,
            "memory_fact_added",
            context,
            serde_json::json!({"fact": fact.into()}),
        )
    }

    pub fn companion_notification(context: EventContext, message: impl Into<String>) -> Self {
        Self::new(
            EventKind::Companion,
            "companion_notification",
            context,
            serde_json::json!({"message": message.into()}),
        )
    }

    pub fn permission_request(context: EventContext, permission: impl Into<String>) -> Self {
        Self::new(
            EventKind::Permission,
            "permission_request",
            context,
            serde_json::json!({"permission": permission.into()}),
        )
    }
}

pub trait EventSubscriber {
    fn handle(&self, event: &VikramEvent);
}

/// Append-only journal of events for replay/audit.
pub trait EventJournal: Send + Sync {
    fn append(&self, event: VikramEvent);
    fn replay(&self) -> Vec<VikramEvent>;
    fn clear(&self);
    fn len(&self) -> usize;

    fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// In-memory implementation of [`EventJournal`].
#[derive(Default)]
pub struct InMemoryEventJournal {
    events: std::sync::Mutex<Vec<VikramEvent>>,
}

impl InMemoryEventJournal {
    pub fn new() -> Self {
        Self {
            events: std::sync::Mutex::new(Vec::new()),
        }
    }
}

impl EventJournal for InMemoryEventJournal {
    fn append(&self, event: VikramEvent) {
        self.events.lock().unwrap().push(event);
    }

    fn replay(&self) -> Vec<VikramEvent> {
        self.events.lock().unwrap().clone()
    }

    fn clear(&self) {
        self.events.lock().unwrap().clear();
    }

    fn len(&self) -> usize {
        self.events.lock().unwrap().len()
    }
}

#[derive(Default)]
pub struct SubscriberRegistry {
    subscribers: Vec<Box<dyn EventSubscriber + Send + Sync>>,
}

impl SubscriberRegistry {
    pub fn new() -> Self {
        Self {
            subscribers: Vec::new(),
        }
    }

    pub fn register(&mut self, subscriber: Box<dyn EventSubscriber + Send + Sync>) {
        self.subscribers.push(subscriber);
    }

    pub fn dispatch(&self, event: &VikramEvent) {
        for sub in &self.subscribers {
            sub.handle(event);
        }
    }
}

/// In-process broadcast event bus. Cheap to clone (Arc).
#[derive(Clone)]
pub struct EventBus {
    tx: broadcast::Sender<VikramEvent>,
    journal: Option<Arc<dyn EventJournal + Send + Sync>>,
}

impl EventBus {
    pub fn new(capacity: usize) -> Self {
        Self::new_with_journal(capacity, None)
    }

    pub fn new_with_journal(
        capacity: usize,
        journal: Option<Arc<dyn EventJournal + Send + Sync>>,
    ) -> Self {
        let (tx, _) = broadcast::channel(capacity);
        Self { tx, journal }
    }

    pub fn publish(&self, event: VikramEvent) -> usize {
        if let Some(journal) = &self.journal {
            journal.append(event.clone());
        }
        self.tx.send(event).unwrap_or(0)
    }

    pub fn subscribe(&self) -> broadcast::Receiver<VikramEvent> {
        self.tx.subscribe()
    }

    pub fn sender(&self) -> broadcast::Sender<VikramEvent> {
        self.tx.clone()
    }
}

impl Default for EventBus {
    fn default() -> Self {
        Self::new(1024)
    }
}

pub type SharedEventBus = Arc<EventBus>;

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn publish_and_receive() {
        let bus = EventBus::new(16);
        let mut rx = bus.subscribe();
        let ev = VikramEvent::new(
            EventKind::System,
            "ping",
            EventContext::empty(),
            serde_json::json!({}),
        );
        bus.publish(ev.clone());
        let got = rx.recv().await.unwrap();
        assert_eq!(got.name, "ping");
        assert_eq!(got.kind, EventKind::System);
    }

    #[test]
    fn default_capacity() {
        let bus = EventBus::default();
        let _ = bus.subscribe();
    }

    #[test]
    fn constructor_helpers() {
        let ctx = EventContext::empty();
        let e = VikramEvent::voice_ready(ctx.clone());
        assert_eq!(e.name, "voice_ready");
        assert_eq!(e.kind, EventKind::Voice);

        let e = VikramEvent::voice_state(ctx.clone(), "listening");
        assert_eq!(e.name, "voice_state");
        assert_eq!(e.payload["state"], "listening");

        let id = Uuid::new_v4();
        let e = VikramEvent::task_created(ctx.clone(), id);
        assert_eq!(e.name, "task_created");
        assert_eq!(e.payload["task_id"], id.to_string());

        let e = VikramEvent::task_completed(ctx.clone(), id);
        assert_eq!(e.name, "task_completed");

        let e = VikramEvent::computer_captured(ctx.clone());
        assert_eq!(e.name, "computer_captured");
        assert_eq!(e.kind, EventKind::Computer);

        let e = VikramEvent::memory_fact_added(ctx.clone(), "fact");
        assert_eq!(e.name, "memory_fact_added");
        assert_eq!(e.payload["fact"], "fact");

        let e = VikramEvent::companion_notification(ctx.clone(), "hi");
        assert_eq!(e.name, "companion_notification");
        assert_eq!(e.payload["message"], "hi");

        let e = VikramEvent::permission_request(ctx, "mic");
        assert_eq!(e.name, "permission_request");
        assert_eq!(e.payload["permission"], "mic");
    }

    #[test]
    fn registry_dispatch() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct Counter(Arc<AtomicUsize>);
        impl EventSubscriber for Counter {
            fn handle(&self, _event: &VikramEvent) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }

        let mut reg = SubscriberRegistry::new();
        let c = Arc::new(AtomicUsize::new(0));
        reg.register(Box::new(Counter(c.clone())));
        reg.dispatch(&VikramEvent::voice_ready(EventContext::empty()));
        assert_eq!(c.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn in_memory_journal() {
        let j = InMemoryEventJournal::new();
        assert!(j.is_empty());
        let ev = VikramEvent::new(
            EventKind::System,
            "ping",
            EventContext::empty(),
            serde_json::json!({}),
        );
        j.append(ev.clone());
        assert_eq!(j.len(), 1);
        let replayed = j.replay();
        assert_eq!(replayed.len(), 1);
        assert_eq!(replayed[0].name, "ping");
        j.clear();
        assert_eq!(j.len(), 0);
        assert!(j.replay().is_empty());
    }

    #[tokio::test]
    async fn bus_publish_appends_journal() {
        let journal = Arc::new(InMemoryEventJournal::new());
        let bus = EventBus::new_with_journal(16, Some(journal.clone()));
        let ev = VikramEvent::new(
            EventKind::System,
            "ping",
            EventContext::empty(),
            serde_json::json!({}),
        );
        let mut rx = bus.subscribe();
        bus.publish(ev.clone());
        let got = rx.recv().await.unwrap();
        assert_eq!(got.name, "ping");
        assert_eq!(journal.len(), 1);
        assert_eq!(journal.replay()[0].name, "ping");
    }

    #[test]
    fn bus_without_journal() {
        let bus = EventBus::default();
        let ev = VikramEvent::new(
            EventKind::System,
            "ping",
            EventContext::empty(),
            serde_json::json!({}),
        );
        bus.publish(ev);
        // no panic
    }
}
