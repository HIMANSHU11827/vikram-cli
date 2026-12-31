//! Realtime provider registry for VIKRAM voice.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RealtimeProviderKind {
    Qwen,
    OpenAI,
    Gemini,
    Local,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RealtimeProviderConfig {
    pub name: String,
    pub kind: RealtimeProviderKind,
    pub endpoint: String,
    pub api_key_env: String,
}

impl RealtimeProviderConfig {
    pub fn new(name: impl Into<String>, kind: RealtimeProviderKind) -> Self {
        Self {
            name: name.into(),
            kind,
            endpoint: String::new(),
            api_key_env: String::new(),
        }
    }
}

#[derive(Debug, Default)]
pub struct RealtimeProviderRegistry {
    providers: BTreeMap<String, RealtimeProviderConfig>,
}

impl RealtimeProviderRegistry {
    pub fn new() -> Self {
        Self {
            providers: BTreeMap::new(),
        }
    }

    pub fn default_registry() -> Self {
        let mut r = Self::new();
        r.register(RealtimeProviderConfig {
            name: "local".to_string(),
            kind: RealtimeProviderKind::Local,
            endpoint: String::new(),
            api_key_env: String::new(),
        });
        r
    }

    pub fn register(&mut self, config: RealtimeProviderConfig) {
        self.providers.insert(config.name.clone(), config);
    }

    pub fn get(&self, name: &str) -> Option<&RealtimeProviderConfig> {
        self.providers.get(name)
    }

    pub fn list(&self) -> Vec<&RealtimeProviderConfig> {
        self.providers.values().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_has_local() {
        let r = RealtimeProviderRegistry::default_registry();
        assert!(r.get("local").is_some());
        assert_eq!(r.list().len(), 1);
    }

    #[test]
    fn register_get_list() {
        let mut r = RealtimeProviderRegistry::new();
        r.register(RealtimeProviderConfig::new(
            "openai",
            RealtimeProviderKind::OpenAI,
        ));
        assert!(r.get("openai").is_some());
        assert_eq!(r.list().len(), 1);
    }
}
