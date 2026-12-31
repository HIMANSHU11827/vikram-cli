//! Persistent companion runtime: identity, onboarding flow, notifications, and skills.

use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use vikram_events::EventBus;

use crate::identity::Identity;
use crate::notification_center::NotificationCenter;
use crate::notifications::Notification;
use crate::onboarding::{IntroFlow, IntroState};
use crate::skills::{InMemorySkillStore, Skill, SkillStore, should_learn, sounds_right};

const RUNTIME_FILE: &str = "runtime.json";
const NOTIFICATIONS_FILE: &str = "notifications.json";

#[derive(Debug, Default, Serialize, Deserialize)]
struct RuntimeState {
    #[serde(default)]
    user_name: Option<String>,
    #[serde(default)]
    intro: IntroFlow,
}

/// Companion runtime used by `vikram companion`: records notifications in a bounded,
/// persisted center and tracks first-run onboarding state across launches.
#[derive(Debug)]
pub struct CompanionRuntime {
    home: Option<PathBuf>,
    identity: Identity,
    intro: IntroFlow,
    notifications: NotificationCenter,
    skills: InMemorySkillStore,
}

impl Default for CompanionRuntime {
    fn default() -> Self {
        Self::new()
    }
}

impl CompanionRuntime {
    pub fn new() -> Self {
        Self {
            home: None,
            identity: Identity::new(None),
            intro: IntroFlow::new(),
            notifications: NotificationCenter::new(),
            skills: InMemorySkillStore::new(),
        }
    }

    /// Load persisted state from `<home>/companion/`. Missing files start fresh.
    pub fn load(home: Option<&Path>) -> Self {
        let Some(home) = home else {
            return Self::new();
        };
        let state = std::fs::read_to_string(runtime_state_path(home))
            .ok()
            .and_then(|raw| serde_json::from_str::<RuntimeState>(&raw).ok())
            .unwrap_or_default();
        Self {
            home: Some(home.to_path_buf()),
            identity: Identity::new(state.user_name),
            intro: state.intro,
            notifications: NotificationCenter::load(&notifications_path(home)),
            skills: InMemorySkillStore::new(),
        }
    }

    /// Persist state and notifications. Best-effort no-op for an in-memory runtime.
    pub fn save(&self) -> io::Result<()> {
        let Some(home) = &self.home else {
            return Ok(());
        };
        let dir = home.join("companion");
        std::fs::create_dir_all(&dir)?;
        let state = RuntimeState {
            user_name: self.identity.user_name.clone(),
            intro: self.intro.clone(),
        };
        let json = serde_json::to_vec_pretty(&state)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
        crate::write_json_atomic(&runtime_state_path(home), &json)?;
        self.notifications.save(&notifications_path(home))
    }

    pub fn identity(&self) -> &Identity {
        &self.identity
    }

    pub fn set_user_name(&mut self, name: Option<String>) -> io::Result<()> {
        self.identity = Identity::new(name);
        self.save()
    }

    pub fn intro(&self) -> &IntroFlow {
        &self.intro
    }

    pub fn intro_state(&self) -> IntroState {
        self.intro.state
    }

    pub fn advance_intro(&mut self) -> io::Result<IntroState> {
        self.intro.advance();
        self.save()?;
        Ok(self.intro.state)
    }

    /// Advance first-run onboarding and record the welcome notification once.
    pub fn begin_onboarding(&mut self, greeting: &str) -> io::Result<IntroState> {
        if self.intro.state == IntroState::Welcome {
            self.notify("Welcome", greeting)?;
            self.intro.advance();
        }
        if self.intro.state == IntroState::AskName && self.identity.user_name.is_some() {
            self.intro.advance();
        }
        self.save()?;
        Ok(self.intro.state)
    }

    pub fn notifications(&self) -> &[Notification] {
        self.notifications.list()
    }

    /// Record a notification and persist the bounded center.
    pub fn notify(&mut self, title: impl Into<String>, body: impl Into<String>) -> io::Result<()> {
        self.notifications.push(Notification {
            title: title.into(),
            body: body.into(),
        });
        self.save()
    }

    /// Publish every queued notification onto the companion event bus and clear the queue.
    pub fn deliver_notifications(&mut self, bus: &EventBus) -> io::Result<()> {
        self.notifications.deliver_all(bus);
        self.save()
    }

    pub fn skills(&self) -> &InMemorySkillStore {
        &self.skills
    }

    pub fn save_skill(&self, skill: Skill) {
        self.skills.save(skill);
    }

    /// Learn a skill only when user feedback asks to remember it and sounds positive.
    pub fn learn_skill_from_feedback(
        &self,
        feedback: &str,
        title: &str,
        steps: Vec<String>,
    ) -> Option<String> {
        if !should_learn(feedback) || !sounds_right(feedback) {
            return None;
        }
        let slug: String = title
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() {
                    c.to_ascii_lowercase()
                } else {
                    '-'
                }
            })
            .collect();
        let slug = slug.trim_matches('-').to_string();
        if slug.is_empty() {
            return None;
        }
        self.skills.save(Skill {
            slug: slug.clone(),
            title: title.to_string(),
            steps,
            learned: true,
        });
        Some(slug)
    }
}

fn runtime_state_path(home: &Path) -> PathBuf {
    home.join("companion").join(RUNTIME_FILE)
}

fn notifications_path(home: &Path) -> PathBuf {
    home.join("companion").join(NOTIFICATIONS_FILE)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::notification_center::MAX_CAPACITY;

    fn temp_home(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "vikram-companion-runtime-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn notifications_persist_across_loads_and_stay_bounded() {
        let home = temp_home("notifications");
        let mut runtime = CompanionRuntime::load(Some(&home));
        for i in 0..(MAX_CAPACITY + 20) {
            runtime.notify(format!("t{i}"), "body").unwrap();
        }
        assert_eq!(runtime.notifications().len(), MAX_CAPACITY);

        let reloaded = CompanionRuntime::load(Some(&home));
        assert_eq!(reloaded.notifications().len(), MAX_CAPACITY);
        assert_eq!(
            reloaded.notifications()[0].title,
            format!("t{}", 20),
            "oldest entries are dropped"
        );
        assert_eq!(
            reloaded.notifications().last().unwrap().title,
            format!("t{}", MAX_CAPACITY + 19)
        );
    }

    #[test]
    fn deliver_notifications_publishes_and_clears_persisted_queue() {
        let home = temp_home("deliver");
        let mut runtime = CompanionRuntime::load(Some(&home));
        runtime.notify("Reminder", "stand up").unwrap();
        let bus = EventBus::new(16);
        let mut rx = bus.subscribe();
        runtime.deliver_notifications(&bus).unwrap();
        let event = rx.try_recv().expect("notification event");
        assert_eq!(event.kind, vikram_events::EventKind::Companion);
        assert_eq!(event.payload["title"], "Reminder");
        assert_eq!(event.payload["body"], "stand up");
        assert!(runtime.notifications().is_empty());
        assert!(
            CompanionRuntime::load(Some(&home))
                .notifications()
                .is_empty()
        );
    }

    #[test]
    fn onboarding_flow_persists_and_completes_with_user_name() {
        let home = temp_home("onboarding");
        let mut runtime = CompanionRuntime::load(Some(&home));
        assert_eq!(runtime.intro_state(), IntroState::Welcome);
        assert_eq!(
            runtime.begin_onboarding("Hey, I'm Vikram.").unwrap(),
            IntroState::AskName
        );
        assert_eq!(runtime.notifications().len(), 1);
        // Repeating does not duplicate the welcome notification.
        assert_eq!(
            runtime.begin_onboarding("Hey, I'm Vikram.").unwrap(),
            IntroState::AskName
        );
        assert_eq!(runtime.notifications().len(), 1);

        runtime.set_user_name(Some("Asha".into())).unwrap();
        assert_eq!(
            runtime.begin_onboarding("Hey, I'm Vikram.").unwrap(),
            IntroState::Done
        );
        let reloaded = CompanionRuntime::load(Some(&home));
        assert_eq!(reloaded.intro_state(), IntroState::Done);
        assert_eq!(reloaded.identity().fold_name(), "Asha");
    }

    #[test]
    fn skill_learning_requires_positive_remember_feedback() {
        let runtime = CompanionRuntime::new();
        assert!(
            runtime
                .learn_skill_from_feedback("wrong", "Deploy", vec!["run".into()])
                .is_none()
        );
        assert!(
            runtime
                .learn_skill_from_feedback(
                    "remember this failed",
                    "Deploy Release",
                    vec!["run".into()]
                )
                .is_none()
        );
        let slug = runtime.learn_skill_from_feedback(
            "that worked, remember this",
            "Deploy Release",
            vec!["run tests".into()],
        );
        assert_eq!(slug.as_deref(), Some("deploy-release"));
        let skill = runtime.skills().read("deploy-release").unwrap();
        assert!(skill.learned);
        assert_eq!(skill.steps, vec!["run tests".to_string()]);
    }
}
