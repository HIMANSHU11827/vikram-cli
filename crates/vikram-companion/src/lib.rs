//! Companion personality, identity, and experience layer for VIKRAM COMPANION.

pub mod identity;
pub mod notification_center;
pub mod notifications;
pub mod onboarding;
pub mod personality;
pub mod reminders;
pub mod skills;

pub use identity::Identity;
pub use notification_center::NotificationCenter;
pub use notifications::Notification;
pub use onboarding::IntroFlow;
pub use personality::Persona;
pub use skills::{Skill, SkillStore, InMemorySkillStore};

/// Default Vikram persona.
pub fn default_persona() -> Persona {
    Persona {
        name: "Vikram".to_string(),
        tone: "calm, helpful, concise".to_string(),
        cues: vec!["ready".to_string(), "thinking".to_string(), "done".to_string()],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn default_persona_name() {
        assert_eq!(default_persona().name, "Vikram");
    }
}