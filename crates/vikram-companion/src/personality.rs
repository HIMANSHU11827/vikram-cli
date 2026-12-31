use serde::{Deserialize, Serialize};

/// How the companion presents itself on screen — data, not code, so a user can
/// pick a look (skin, size) the way Roamies lets you pick your buddy.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Appearance {
    pub skin: String,
    pub size: String,
    pub pet_name: Option<String>,
}

impl Default for Appearance {
    fn default() -> Self {
        Self {
            skin: "orb".to_string(),
            size: "medium".to_string(),
            pet_name: None,
        }
    }
}

impl Appearance {
    pub fn display_name<'a>(&'a self, fallback: &'a str) -> &'a str {
        self.pet_name.as_deref().unwrap_or(fallback)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Persona {
    pub name: String,
    pub tone: String,
    pub cues: Vec<String>,
    #[serde(default)]
    pub greeting: String,
    #[serde(default)]
    pub appearance: Appearance,
}

impl Persona {
    /// Deterministic prompt block describing who the companion is. Rendered
    /// once at coordinator build so the prompt prefix stays byte-identical for
    /// its lifetime (no timestamps, no map iteration).
    pub fn persona_block(&self) -> String {
        let cues = if self.cues.is_empty() {
            "none".to_string()
        } else {
            self.cues.join(", ")
        };
        format!(
            "You are {}. Tone: {}. Behavioral cues: {}.",
            self.name,
            if self.tone.is_empty() {
                "neutral"
            } else {
                &self.tone
            },
            cues
        )
    }

    /// First line the companion says when it shows up.
    pub fn hello(&self) -> String {
        if self.greeting.is_empty() {
            format!("Hi, I'm {}.", self.name)
        } else {
            self.greeting.clone()
        }
    }
}
