//! Companion personality, identity, and experience layer for VIKRAM COMPANION.

pub mod identity;
pub mod identity_store;
pub mod notification_center;
pub mod notifications;
pub mod onboarding;
pub mod personality;

pub use identity_store::{identity_path, load_identity, save_identity};
pub mod reminders;
pub mod runtime;
pub mod skills;

pub use identity::Identity;
pub use notification_center::NotificationCenter;
pub use notifications::Notification;
pub use onboarding::{IntroFlow, IntroState};
pub use personality::{Appearance, Persona};
pub use runtime::CompanionRuntime;
pub use skills::{InMemorySkillStore, Skill, SkillStore};

/// Write `bytes` to a sibling temp file and rename it over `path`.
pub(crate) fn write_json_atomic(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    let tmp = path.with_extension(format!("json.tmp-{}", std::process::id()));
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, path)
}

/// Default Vikram persona.
pub fn default_persona() -> Persona {
    Persona {
        name: "Vikram".to_string(),
        tone: "calm, helpful, concise".to_string(),
        cues: vec![
            "ready".to_string(),
            "thinking".to_string(),
            "done".to_string(),
        ],
        greeting: "Hey, I'm Vikram.".to_string(),
        appearance: Appearance::default(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn default_persona_name() {
        assert_eq!(default_persona().name, "Vikram");
    }

    #[test]
    fn persona_greeting_and_appearance_round_trip() {
        let mut p = default_persona();
        assert_eq!(p.hello(), "Hey, I'm Vikram.");
        p.greeting.clear();
        assert_eq!(p.hello(), "Hi, I'm Vikram.");
        p.appearance.skin = "cat".into();
        p.appearance.size = "small".into();
        p.appearance.pet_name = Some("Momo".into());
        let json = serde_json::to_string(&p).unwrap();
        let back: Persona = serde_json::from_str(&json).unwrap();
        assert_eq!(back.appearance.skin, "cat");
        assert_eq!(back.appearance.display_name(&back.name), "Momo");
    }

    #[test]
    fn appearance_defaults_when_missing_from_old_persona_json() {
        let p: Persona =
            serde_json::from_str(r#"{"name":"Vikram","tone":"calm","cues":["done"]}"#).unwrap();
        assert_eq!(p.appearance.skin, "orb");
        assert_eq!(p.greeting, "");
        assert_eq!(p.hello(), "Hi, I'm Vikram.");
    }
}
