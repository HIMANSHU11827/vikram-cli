use std::time::Duration;

/// Backoff/recovery state for a reconnecting voice session.
#[derive(Clone, Debug)]
pub struct RecoveryContext {
    /// Base backoff that grows exponentially (capped at 30s).
    pub reconnect_backoff: Duration,
    /// Number of consecutive failures recorded.
    pub attempts: u32,
    /// Last recorded error, if any.
    pub last_error: Option<String>,
    initial_backoff: Duration,
}

impl Default for RecoveryContext {
    fn default() -> Self {
        Self::new()
    }
}

impl RecoveryContext {
    pub const CAP_MS: u64 = 30_000;
    pub const INITIAL_MS: u64 = 1_000;

    pub fn new() -> Self {
        Self {
            reconnect_backoff: Duration::from_millis(Self::INITIAL_MS),
            attempts: 0,
            last_error: None,
            initial_backoff: Duration::from_millis(Self::INITIAL_MS),
        }
    }

    pub fn with_initial_backoff(ms: u64) -> Self {
        let ms = ms.max(1).min(Self::CAP_MS);
        Self {
            reconnect_backoff: Duration::from_millis(ms),
            attempts: 0,
            last_error: None,
            initial_backoff: Duration::from_millis(ms),
        }
    }

    pub fn record_failure<E: Into<String>>(&mut self, error: E) {
        self.attempts = self.attempts.saturating_add(1);
        self.last_error = Some(error.into());
        let next = self.reconnect_backoff.as_millis().saturating_mul(2) as u64;
        self.reconnect_backoff = Duration::from_millis(next.min(Self::CAP_MS));
    }

    pub fn reset(&mut self) {
        self.attempts = 0;
        self.last_error = None;
        self.reconnect_backoff = self.initial_backoff;
    }

    pub fn backoff_ms(&self) -> u64 {
        self.reconnect_backoff.as_millis() as u64
    }
}

/// In-memory journal of session events.
#[derive(Clone, Debug, Default)]
pub struct SessionJournal {
    events: Vec<String>,
}

impl SessionJournal {
    pub fn new() -> Self {
        Self { events: Vec::new() }
    }

    pub fn append<S: Into<String>>(&mut self, event_json: S) {
        self.events.push(event_json.into());
    }

    pub fn replay(&self) -> Vec<String> {
        self.events.clone()
    }

    pub fn clear(&mut self) {
        self.events.clear();
    }

    pub fn len(&self) -> usize {
        self.events.len()
    }

    pub fn is_empty(&self) -> bool {
        self.events.is_empty()
    }
}

/// Restore recent conversation messages.
#[derive(Clone, Debug, Default)]
pub struct RestoreRecentConversation {
    messages: Vec<String>,
}

impl RestoreRecentConversation {
    pub fn new() -> Self {
        Self {
            messages: Vec::new(),
        }
    }

    pub fn store(&mut self, messages: Vec<String>) {
        self.messages = messages;
    }

    pub fn store_message<S: Into<String>>(&mut self, message: S) {
        self.messages.push(message.into());
    }

    pub fn push<S: Into<String>>(&mut self, message: S) {
        self.store_message(message);
    }

    pub fn add<S: Into<String>>(&mut self, message: S) {
        self.store_message(message);
    }

    pub fn restore(&self) -> Vec<String> {
        self.messages.clone()
    }

    pub fn messages(&self) -> &[String] {
        &self.messages
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovery_backoff_exponential_cap() {
        let mut ctx = RecoveryContext::new();
        assert_eq!(ctx.backoff_ms(), 1000);
        ctx.record_failure("boom");
        assert_eq!(ctx.attempts, 1);
        assert_eq!(ctx.last_error.as_deref(), Some("boom"));
        assert_eq!(ctx.backoff_ms(), 2000);
        for _ in 0..10 {
            ctx.record_failure("again");
        }
        assert!(ctx.backoff_ms() <= 30_000);
        ctx.reset();
        assert_eq!(ctx.attempts, 0);
        assert!(ctx.last_error.is_none());
        assert_eq!(ctx.backoff_ms(), 1000);
    }

    #[test]
    fn journal_roundtrip() {
        let mut j = SessionJournal::new();
        j.append("{\"a\":1}");
        j.append("{\"b\":2}".to_string());
        assert_eq!(
            j.replay(),
            vec!["{\"a\":1}".to_string(), "{\"b\":2}".to_string()]
        );
        j.clear();
        assert!(j.is_empty());
    }

    #[test]
    fn restore_conversation() {
        let mut r = RestoreRecentConversation::new();
        r.store(vec!["hi".into(), "hello".into()]);
        assert_eq!(r.restore(), vec!["hi".to_string(), "hello".to_string()]);
        r.store_message("bye");
        assert_eq!(r.restore().len(), 3);
    }
}
