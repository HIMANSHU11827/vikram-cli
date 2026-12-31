//! Realtime provider session wrapper.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectionState {
    Disconnected,
    Connecting,
    Ready,
    Failed,
}

#[derive(Debug, Clone)]
pub struct SessionConfig {
    pub provider: String,
    pub endpoint: String,
}

impl Default for SessionConfig {
    fn default() -> Self {
        Self {
            provider: "local".into(),
            endpoint: String::new(),
        }
    }
}

#[derive(Debug)]
pub struct RealtimeProviderSession {
    pub provider: String,
    pub state: ConnectionState,
    pub config: SessionConfig,
}

impl RealtimeProviderSession {
    pub fn new(provider: impl Into<String>) -> Self {
        let p = provider.into();
        Self {
            provider: p.clone(),
            state: ConnectionState::Disconnected,
            config: SessionConfig {
                provider: p,
                endpoint: String::new(),
            },
        }
    }

    pub fn connect(&mut self) {
        self.state = ConnectionState::Connecting;
        // Simulated immediate readiness for local; could be extended.
        self.state = ConnectionState::Ready;
    }

    pub fn disconnect(&mut self) {
        self.state = ConnectionState::Disconnected;
    }

    pub fn is_ready(&self) -> bool {
        self.state == ConnectionState::Ready
    }

    pub fn update_config(&mut self, config: SessionConfig) {
        self.provider = config.provider.clone();
        self.config = config;
    }

    pub fn fail(&mut self) {
        self.state = ConnectionState::Failed;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_lifecycle() {
        let mut s = RealtimeProviderSession::new("local");
        assert!(!s.is_ready());
        s.connect();
        assert!(s.is_ready());
        s.disconnect();
        assert!(!s.is_ready());
    }

    #[test]
    fn config_update() {
        let mut s = RealtimeProviderSession::new("local");
        s.update_config(SessionConfig {
            provider: "openai".into(),
            endpoint: "x".into(),
        });
        assert_eq!(s.provider, "openai");
    }
}
