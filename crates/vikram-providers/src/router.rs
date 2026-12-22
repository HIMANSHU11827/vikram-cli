//! Model routing by prefix or named provider key, plus ordered fallback provider wrapper.

use async_trait::async_trait;
use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;
use vikram_loop::{CompletionRequest, Provider, ProviderError, ProviderStream};

/// Routes completion requests to an `Arc<dyn Provider>` by exact provider key,
/// longest matching model prefix, or an optional default provider.
#[derive(Clone, Default)]
pub struct ModelRouter {
    named: HashMap<String, Arc<dyn Provider>>,
    prefixes: Vec<(String, Arc<dyn Provider>)>,
    default_provider: Option<Arc<dyn Provider>>,
}

impl fmt::Debug for ModelRouter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let named_keys: Vec<&str> = self.named.keys().map(String::as_str).collect();
        let prefix_keys: Vec<&str> = self.prefixes.iter().map(|(p, _)| p.as_str()).collect();
        f.debug_struct("ModelRouter")
            .field("named", &named_keys)
            .field("prefixes", &prefix_keys)
            .field("has_default", &self.default_provider.is_some())
            .finish()
    }
}

impl ModelRouter {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_default(mut self, provider: Arc<dyn Provider>) -> Self {
        self.default_provider = Some(provider);
        self
    }

    pub fn set_default(&mut self, provider: Arc<dyn Provider>) {
        self.default_provider = Some(provider);
    }

    pub fn register_named(&mut self, key: impl Into<String>, provider: Arc<dyn Provider>) {
        self.named.insert(key.into(), provider);
    }

    pub fn register_prefix(&mut self, prefix: impl Into<String>, provider: Arc<dyn Provider>) {
        let prefix = prefix.into();
        if let Some((_, existing)) = self.prefixes.iter_mut().find(|(p, _)| *p == prefix) {
            *existing = provider;
        } else {
            self.prefixes.push((prefix, provider));
        }
    }

    /// Resolves a provider for `model_or_key`:
    /// 1. Exact named provider key
    /// 2. Longest matching model prefix
    /// 3. Default provider (if configured)
    pub fn resolve(&self, model_or_key: &str) -> Option<Arc<dyn Provider>> {
        if let Some(exact) = self.named.get(model_or_key) {
            return Some(Arc::clone(exact));
        }

        let mut best: Option<(&str, &Arc<dyn Provider>)> = None;
        for (prefix, provider) in &self.prefixes {
            if model_or_key.starts_with(prefix.as_str()) {
                let replace = match best {
                    None => true,
                    Some((best_prefix, _)) => prefix.len() > best_prefix.len(),
                };
                if replace {
                    best = Some((prefix.as_str(), provider));
                }
            }
        }

        if let Some((_, provider)) = best {
            return Some(Arc::clone(provider));
        }

        self.default_provider.as_ref().map(Arc::clone)
    }

    /// Resolves a provider or returns [`ProviderError::Stream`] if none matches.
    pub fn provider_for(&self, model_or_key: &str) -> Result<Arc<dyn Provider>, ProviderError> {
        self.resolve(model_or_key).ok_or_else(|| {
            ProviderError::Stream(format!("no provider registered for '{model_or_key}'"))
        })
    }

    /// Dispatches a completion stream using the provider resolved for `model_or_key`.
    pub async fn stream_for(
        &self,
        model_or_key: &str,
        req: CompletionRequest,
        cancel: CancellationToken,
    ) -> Result<ProviderStream, ProviderError> {
        let provider = self.provider_for(model_or_key)?;
        provider.stream(req, cancel).await
    }

    /// Returns a [`Provider`] handle bound to `model_or_key`.
    pub fn target(self: &Arc<Self>, model_or_key: impl Into<String>) -> RoutedProvider {
        RoutedProvider {
            router: Arc::clone(self),
            target: model_or_key.into(),
        }
    }
}

#[async_trait]
impl Provider for ModelRouter {
    async fn stream(
        &self,
        req: CompletionRequest,
        cancel: CancellationToken,
    ) -> Result<ProviderStream, ProviderError> {
        let provider = self.default_provider.as_ref().ok_or_else(|| {
            ProviderError::Stream("no default provider configured in ModelRouter".to_owned())
        })?;
        provider.stream(req, cancel).await
    }
}

/// A [`Provider`] view bound to a specific route target in a [`ModelRouter`].
#[derive(Clone, Debug)]
pub struct RoutedProvider {
    router: Arc<ModelRouter>,
    target: String,
}

#[async_trait]
impl Provider for RoutedProvider {
    async fn stream(
        &self,
        req: CompletionRequest,
        cancel: CancellationToken,
    ) -> Result<ProviderStream, ProviderError> {
        self.router.stream_for(&self.target, req, cancel).await
    }
}

/// Controls which [`ProviderError`] variants trigger fallback to the next provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FallbackPolicy {
    pub on_stream_error: bool,
    pub on_refused: bool,
    pub on_context_overflow: bool,
    /// When set (and non-zero), a provider that fails stream setup with a
    /// fallback-eligible error is skipped for this long on subsequent requests,
    /// then retried automatically.
    pub provider_cooldown: Option<std::time::Duration>,
}

impl Default for FallbackPolicy {
    fn default() -> Self {
        Self {
            on_stream_error: true,
            on_refused: false,
            on_context_overflow: false,
            provider_cooldown: None,
        }
    }
}

impl FallbackPolicy {
    pub fn all_errors() -> Self {
        Self {
            on_stream_error: true,
            on_refused: true,
            on_context_overflow: true,
            provider_cooldown: None,
        }
    }

    pub fn with_refused(mut self, enabled: bool) -> Self {
        self.on_refused = enabled;
        self
    }

    pub fn with_context_overflow(mut self, enabled: bool) -> Self {
        self.on_context_overflow = enabled;
        self
    }

    pub fn with_provider_cooldown(mut self, cooldown: std::time::Duration) -> Self {
        self.provider_cooldown = Some(cooldown);
        self
    }

    pub fn should_fallback(&self, err: &ProviderError) -> bool {
        match err {
            ProviderError::Cancelled => false,
            ProviderError::Stream(_) => self.on_stream_error,
            ProviderError::Refused(_) => self.on_refused,
            ProviderError::ContextOverflow(_) => self.on_context_overflow,
        }
    }
}

/// Retries stream setup across an ordered list of providers when configured
/// terminal or rate-limit errors occur.
#[derive(Clone)]
pub struct FallbackProvider {
    providers: Vec<Arc<dyn Provider>>,
    policy: FallbackPolicy,
    cooldowns: Arc<Vec<std::sync::Mutex<Option<std::time::Instant>>>>,
}

impl fmt::Debug for FallbackProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FallbackProvider")
            .field("provider_count", &self.providers.len())
            .field("policy", &self.policy)
            .finish()
    }
}

impl FallbackProvider {
    pub fn new(providers: Vec<Arc<dyn Provider>>) -> Self {
        let cooldowns = Arc::new(
            (0..providers.len())
                .map(|_| std::sync::Mutex::new(None))
                .collect(),
        );
        Self {
            providers,
            policy: FallbackPolicy::default(),
            cooldowns,
        }
    }

    fn cooldown_duration(&self) -> Option<std::time::Duration> {
        self.policy
            .provider_cooldown
            .filter(|duration| !duration.is_zero())
    }

    fn is_cooling(&self, idx: usize) -> bool {
        if self.cooldown_duration().is_none() {
            return false;
        }
        self.cooldowns
            .get(idx)
            .and_then(|slot| slot.lock().ok())
            .is_some_and(|until| until.is_some_and(|deadline| std::time::Instant::now() < deadline))
    }

    fn record_cooldown(&self, idx: usize) {
        if let Some(duration) = self.cooldown_duration()
            && let Some(slot) = self.cooldowns.get(idx)
            && let Ok(mut until) = slot.lock()
        {
            *until = Some(std::time::Instant::now() + duration);
        }
    }

    pub fn with_policy(mut self, policy: FallbackPolicy) -> Self {
        self.policy = policy;
        self
    }
}

#[async_trait]
impl Provider for FallbackProvider {
    async fn stream(
        &self,
        req: CompletionRequest,
        cancel: CancellationToken,
    ) -> Result<ProviderStream, ProviderError> {
        if cancel.is_cancelled() {
            return Err(ProviderError::Cancelled);
        }
        if self.providers.is_empty() {
            return Err(ProviderError::Stream(
                "FallbackProvider configured with zero providers".to_owned(),
            ));
        }

        let any_ready = (0..self.providers.len()).any(|idx| !self.is_cooling(idx));
        // Keep the configured order; converge on cooling providers only when every
        // provider is cooling down so a turn never fails solely because of cooldowns.
        let order: Vec<usize> = (0..self.providers.len())
            .filter(|idx| !any_ready || !self.is_cooling(*idx))
            .collect();

        for (position, &idx) in order.iter().enumerate() {
            if cancel.is_cancelled() {
                return Err(ProviderError::Cancelled);
            }
            let provider = &self.providers[idx];
            let is_last = position + 1 == order.len();

            match provider.stream(req.clone(), cancel.clone()).await {
                Ok(stream) => return Ok(stream),
                Err(err) => {
                    let eligible = !matches!(err, ProviderError::Cancelled)
                        && self.policy.should_fallback(&err);
                    if eligible {
                        self.record_cooldown(idx);
                    }
                    if !eligible || is_last {
                        return Err(err);
                    }
                    tracing::warn!(
                        provider_index = idx,
                        error = %err,
                        "provider stream setup failed; falling back to next provider"
                    );
                }
            }
        }

        unreachable!("order covers at least one provider")
    }
}

/// Thread-safe, hot-swappable [`Provider`] wrapper allowing live `/provider` and `/model`
/// switching inside an active runtime or TUI session without restarting.
pub struct SwappableProvider {
    inner: std::sync::RwLock<Arc<dyn Provider>>,
}

impl fmt::Debug for SwappableProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SwappableProvider").finish_non_exhaustive()
    }
}

impl SwappableProvider {
    pub fn new(initial: Arc<dyn Provider>) -> Self {
        Self {
            inner: std::sync::RwLock::new(initial),
        }
    }

    pub fn swap(&self, next: Arc<dyn Provider>) {
        let mut guard = self
            .inner
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = next;
    }

    pub fn current(&self) -> Arc<dyn Provider> {
        let guard = self
            .inner
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Arc::clone(&guard)
    }
}

#[async_trait]
impl Provider for SwappableProvider {
    async fn stream(
        &self,
        req: CompletionRequest,
        cancel: CancellationToken,
    ) -> Result<ProviderStream, ProviderError> {
        let provider = self.current();
        provider.stream(req, cancel).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;
    use vikram_loop::{ChatMessage, ReasoningMode};

    fn sample_req() -> CompletionRequest {
        CompletionRequest {
            session_id: "ses-router-test".into(),
            prefix: vec![ChatMessage::system("system")],
            transcript: vec![ChatMessage::user("hello")],
            volatile_suffix: vec![],
            tools: vec![],
            max_output_tokens: 256,
            reasoning: ReasoningMode::default(),
        }
    }

    struct FakeProvider {
        calls: Arc<AtomicUsize>,
        fail: bool,
    }

    #[async_trait]
    impl Provider for FakeProvider {
        async fn stream(
            &self,
            _req: CompletionRequest,
            _cancel: CancellationToken,
        ) -> Result<ProviderStream, ProviderError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if self.fail {
                return Err(ProviderError::Stream("provider down".into()));
            }
            Ok(Box::pin(futures_util::stream::empty()))
        }
    }

    fn fallback(
        failing: Arc<AtomicUsize>,
        healthy: Arc<AtomicUsize>,
        cooldown: Option<Duration>,
    ) -> FallbackProvider {
        let providers: Vec<Arc<dyn Provider>> = vec![
            Arc::new(FakeProvider {
                calls: failing,
                fail: true,
            }),
            Arc::new(FakeProvider {
                calls: healthy,
                fail: false,
            }),
        ];
        let mut policy = FallbackPolicy::default();
        if let Some(cooldown) = cooldown {
            policy = policy.with_provider_cooldown(cooldown);
        }
        FallbackProvider::new(providers).with_policy(policy)
    }

    #[tokio::test]
    async fn failing_provider_is_skipped_while_cooling_down() {
        let failing = Arc::new(AtomicUsize::new(0));
        let healthy = Arc::new(AtomicUsize::new(0));
        let fallback = fallback(
            failing.clone(),
            healthy.clone(),
            Some(Duration::from_secs(60)),
        );

        assert!(
            fallback
                .stream(sample_req(), CancellationToken::new())
                .await
                .is_ok()
        );
        assert_eq!(failing.load(Ordering::SeqCst), 1);
        assert_eq!(healthy.load(Ordering::SeqCst), 1);

        assert!(
            fallback
                .stream(sample_req(), CancellationToken::new())
                .await
                .is_ok()
        );
        assert_eq!(
            failing.load(Ordering::SeqCst),
            1,
            "cooling provider skipped"
        );
        assert_eq!(healthy.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn provider_is_retried_after_cooldown_expires() {
        let failing = Arc::new(AtomicUsize::new(0));
        let healthy = Arc::new(AtomicUsize::new(0));
        let fallback = fallback(
            failing.clone(),
            healthy.clone(),
            Some(Duration::from_millis(20)),
        );

        assert!(
            fallback
                .stream(sample_req(), CancellationToken::new())
                .await
                .is_ok()
        );
        assert_eq!(failing.load(Ordering::SeqCst), 1);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            fallback
                .stream(sample_req(), CancellationToken::new())
                .await
                .is_ok()
        );
        assert_eq!(failing.load(Ordering::SeqCst), 2, "retried after cooldown");
    }

    #[tokio::test]
    async fn all_providers_cooling_down_are_still_tried() {
        let first = Arc::new(AtomicUsize::new(0));
        let second = Arc::new(AtomicUsize::new(0));
        let providers: Vec<Arc<dyn Provider>> = vec![
            Arc::new(FakeProvider {
                calls: first.clone(),
                fail: true,
            }),
            Arc::new(FakeProvider {
                calls: second.clone(),
                fail: false,
            }),
        ];
        let fallback = FallbackProvider::new(providers)
            .with_policy(FallbackPolicy::default().with_provider_cooldown(Duration::from_secs(60)));
        // Warm the cooldown on the healthy provider too by failing it once through a
        // direct wrapper, then confirm the next call still reaches a provider.
        assert!(
            fallback
                .stream(sample_req(), CancellationToken::new())
                .await
                .is_ok()
        );
        {
            let mut until = fallback.cooldowns[1].lock().unwrap();
            *until = Some(std::time::Instant::now() + Duration::from_secs(60));
        }

        assert!(
            fallback
                .stream(sample_req(), CancellationToken::new())
                .await
                .is_ok()
        );
        assert!(second.load(Ordering::SeqCst) >= 2);
    }

    #[tokio::test]
    async fn no_cooldown_keeps_existing_retry_every_call_behavior() {
        let failing = Arc::new(AtomicUsize::new(0));
        let healthy = Arc::new(AtomicUsize::new(0));
        let fallback = fallback(failing.clone(), healthy.clone(), None);

        assert!(
            fallback
                .stream(sample_req(), CancellationToken::new())
                .await
                .is_ok()
        );
        assert!(
            fallback
                .stream(sample_req(), CancellationToken::new())
                .await
                .is_ok()
        );
        assert_eq!(failing.load(Ordering::SeqCst), 2);
    }
}
