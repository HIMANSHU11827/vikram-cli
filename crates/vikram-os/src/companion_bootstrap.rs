//! Companion bootstrap: wires the new VIKRAM COMPANION foundation crates into the OS runtime.

use std::sync::Arc;
use vikram_companion::default_persona;
use vikram_events::EventBus;
use vikram_tasks::TaskManager;

pub struct CompanionContext {
    pub event_bus: Arc<EventBus>,
    pub task_manager: Arc<TaskManager>,
    pub persona: vikram_companion::Persona,
}

impl CompanionContext {
    pub fn new() -> Self {
        let bus = Arc::new(EventBus::default());
        let tm = Arc::new(TaskManager::new((*bus).clone()));
        Self {
            event_bus: bus,
            task_manager: tm,
            persona: default_persona(),
        }
    }

    pub fn persona_name(&self) -> &str {
        &self.persona.name
    }

    /// Greeting shown/spoken once when the companion starts (`Persona::hello`).
    pub fn startup_greeting(&self) -> String {
        self.persona.hello()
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
        assert_eq!(ctx.persona_name(), "Vikram");
        assert_eq!(ctx.persona.appearance.skin, "orb");
        assert_eq!(ctx.startup_greeting(), "Hey, I'm Vikram.");
        let t = ctx.task_manager.create("smoke", "test", None).await;
        assert_eq!(t.state, vikram_tasks::TaskState::Queued);
    }
}
