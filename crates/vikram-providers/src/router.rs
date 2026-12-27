//! Model routing by prefix or named provider key, plus ordered fallback provider wrapper.

use async_trait::async_trait;
use std::collections::HashMap;
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tokio_util::sync::CancellationToken;
use vikram_loop::{CompletionRequest, Provider, ProviderError, ProviderStream, RequestOptions};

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
        self.stream_for_with_options(model_or_key, req, RequestOptions::default(), cancel)
            .await
    }

    /// Dispatches a completion stream with [`RequestOptions`] using the provider resolved
    /// for `model_or_key`.
    pub async fn stream_for_with_options(
        &self,
        model_or_key: &str,
        req: CompletionRequest,
        options: RequestOptions,
        cancel: CancellationToken,
    ) -> Result<ProviderStream, ProviderError> {
        let provider = self.provider_for(model_or_key)?;
        provider.stream_with_options(req, options, cancel).await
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
        self.stream_with_options(req, RequestOptions::default(), cancel)
            .await
    }

    async fn stream_with_options(
        &self,
        req: CompletionRequest,
        options: RequestOptions,
        cancel: CancellationToken,
    ) -> Result<ProviderStream, ProviderError> {
        let provider = self.default_provider.as_ref().ok_or_else(|| {
            ProviderError::Stream("no default provider configured in ModelRouter".to_owned())
        })?;
        provider.stream_with_options(req, options, cancel).await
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

    async fn stream_with_options(
        &self,
        req: CompletionRequest,
        options: RequestOptions,
        cancel: CancellationToken,
    ) -> Result<ProviderStream, ProviderError> {
        self.router
            .stream_for_with_options(&self.target, req, options, cancel)
            .await
    }
}

/// Controls which [`ProviderError`] variants trigger fallback to the next provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FallbackPolicy {
    pub on_stream_error: bool,
    pub on_refused: bool,
    pub on_context_overflow: bool,
}

impl Default for FallbackPolicy {
    fn default() -> Self {
        Self {
            on_stream_error: true,
            on_refused: false,
            on_context_overflow: false,
        }
    }
}

impl FallbackPolicy {
    pub fn all_errors() -> Self {
        Self {
            on_stream_error: true,
            on_refused: true,
            on_context_overflow: true,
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

    pub fn should_fallback(&self, err: &ProviderError) -> bool {
        match err {
            ProviderError::Cancelled => false,
            ProviderError::Stream(_) | ProviderError::Network(_) => self.on_stream_error,
            ProviderError::Refused(_) => self.on_refused,
            ProviderError::ContextOverflow(_) => self.on_context_overflow,
        }
    }
}

/// Retries stream setup across an ordered list of providers when configured
/// terminal or rate-limit errors occur. Once a side-effecting tool has executed
/// (`acted == true` or `RequestOptions::failover_locked`), failover is locked
/// to the active provider so we do not switch providers mid-mutation.
#[derive(Clone)]
pub struct FallbackProvider {
    providers: Vec<Arc<dyn Provider>>,
    policy: FallbackPolicy,
    acted: Arc<AtomicBool>,
    pinned_index: Arc<Mutex<Option<usize>>>,
}

impl fmt::Debug for FallbackProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FallbackProvider")
            .field("provider_count", &self.providers.len())
            .field("policy", &self.policy)
            .field("acted", &self.is_acted())
            .finish()
    }
}

impl FallbackProvider {
    pub fn new(providers: Vec<Arc<dyn Provider>>) -> Self {
        Self {
            providers,
            policy: FallbackPolicy::default(),
            acted: Arc::new(AtomicBool::new(false)),
            pinned_index: Arc::new(Mutex::new(None)),
        }
    }

    pub fn with_policy(mut self, policy: FallbackPolicy) -> Self {
        self.policy = policy;
        self
    }

    /// Marks that a side-effecting tool has executed, locking failover to the active provider.
    pub fn mark_acted(&self) {
        self.acted.store(true, Ordering::Release);
    }

    /// Returns `true` if failover is currently locked because `acted == true`.
    pub fn is_acted(&self) -> bool {
        self.acted.load(Ordering::Acquire)
    }

    /// Resets the `acted` failover lock and pinned provider index for a fresh turn/run.
    pub fn reset_acted(&self) {
        self.acted.store(false, Ordering::Release);
        let mut guard = self
            .pinned_index
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = None;
    }

    /// Returns the index of the provider currently pinned by a prior successful stream.
    pub fn active_provider_index(&self) -> Option<usize> {
        let guard = self
            .pinned_index
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard
    }
}

#[async_trait]
impl Provider for FallbackProvider {
    async fn stream(
        &self,
        req: CompletionRequest,
        cancel: CancellationToken,
    ) -> Result<ProviderStream, ProviderError> {
        self.stream_with_options(req, RequestOptions::default(), cancel)
            .await
    }

    async fn stream_with_options(
        &self,
        req: CompletionRequest,
        options: RequestOptions,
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

        if options.failover_locked {
            self.mark_acted();
        }

        if self.is_acted() {
            let idx = self
                .active_provider_index()
                .unwrap_or(0)
                .min(self.providers.len() - 1);
            return self.providers[idx]
                .stream_with_options(req, options, cancel)
                .await;
        }

        let last_idx = self.providers.len() - 1;
        for (idx, provider) in self.providers.iter().enumerate() {
            if cancel.is_cancelled() {
                return Err(ProviderError::Cancelled);
            }

            match provider
                .stream_with_options(req.clone(), options.clone(), cancel.clone())
                .await
            {
                Ok(stream) => {
                    let mut guard = self
                        .pinned_index
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    *guard = Some(idx);
                    return Ok(stream);
                }
                Err(err) => {
                    if matches!(err, ProviderError::Cancelled)
                        || idx == last_idx
                        || !self.policy.should_fallback(&err)
                    {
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

        unreachable!("providers is non-empty and last_idx always returns")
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

    async fn stream_with_options(
        &self,
        req: CompletionRequest,
        options: RequestOptions,
        cancel: CancellationToken,
    ) -> Result<ProviderStream, ProviderError> {
        let provider = self.current();
        provider.stream_with_options(req, options, cancel).await
    }
}
