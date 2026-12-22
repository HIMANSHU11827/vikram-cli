//! Companion bootstrap: wires the new VIKRAM COMPANION foundation crates into the OS runtime.

use std::sync::Arc;
use vikram_companion::default_persona;
use vikram_events::EventBus;
use vikram_tasks::TaskManager;

pub struct CompanionContext {
    pub event_bus: Arc<EventBus>,
    pub task_manager: Arc<TaskManager>,
    pub persona_name: String,
}

impl CompanionContext {
    pub fn new() -> Self {
        let bus = Arc::new(EventBus::default());
        let tm = Arc::new(TaskManager::new((*bus).clone()));
        Self {
            event_bus: bus,
            task_manager: tm,
            persona_name: default_persona().name,
        }
    }
}

impl Default for CompanionContext {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn bootstrap_creates_context() {
        let ctx = CompanionContext::new();
        assert_eq!(ctx.persona_name, "Vikram");
        let t = ctx.task_manager.create("smoke", "test", None).await;
        assert_eq!(t.state, vikram_tasks::TaskState::Queued);
    }
}