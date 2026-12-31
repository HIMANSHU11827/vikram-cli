use serde::{Deserialize, Serialize};
use vikram_events::{EventBus, EventContext, EventKind, VikramEvent};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Notification {
    pub title: String,
    pub body: String,
}

impl Notification {
    pub fn publish(&self, bus: &EventBus) {
        let ev = VikramEvent::new(
            EventKind::Companion,
            "notification",
            EventContext::empty(),
            serde_json::json!({"title": self.title, "body": self.body}),
        );
        bus.publish(ev);
    }
}
