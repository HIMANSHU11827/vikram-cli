//! The model seam.
//!
//! Requests carry [`vikram_contracts::Message`]s with their trust intact, so a provider cannot
//! silently strip provenance. A provider only translates; the kernel still decides whether a tool
//! call may run.

use futures_util::Stream;
use serde_json::Value;
use std::collections::VecDeque;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use vikram_contracts::{Message, ToolCall, VikramError};

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub schema: Value,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompletionRequest {
    pub model: String,
    pub messages: Vec<Message>,
    pub tools: Vec<ToolSpec>,
    pub max_output_tokens: Option<u32>,
}

impl CompletionRequest {
    pub fn new(model: impl Into<String>, messages: Vec<Message>, tools: Vec<ToolSpec>) -> Self {
        Self {
            model: model.into(),
            messages,
            tools,
            max_output_tokens: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProviderEvent {
    TextDelta(String),
    /// A thinking/reasoning delta exposed by the provider (only when permitted by the model).
    ThinkingDelta(String),
    /// A complete tool call, emitted by the provider once its arguments are fully streamed.
    ToolCall(ToolCall),
    /// A tool call the provider assembled but could not parse. The call is still the model's own
    /// request — it belongs in the transcript — but its arguments are unreadable, so the kernel
    /// answers it with a failed result instead of running a tool on a guess or quoting the failure
    /// back as assistant speech. `content` is what the model reads as the result.
    ToolCallRejected {
        call: ToolCall,
        content: String,
    },
    /// The endpoint refused the request and it is being sent again. `status` is the HTTP code that
    /// caused it, or `0` when the connection never got that far. Reported so an interface can say
    /// why the clock is moving: without it, a backoff is indistinguishable from a hung turn.
    Retrying {
        attempt: u32,
        of: u32,
        wait_ms: u64,
        status: u16,
    },
    Finished {
        input_tokens: Option<u64>,
        output_tokens: Option<u64>,
    },
}

pub type ProviderStream =
    Pin<Box<dyn Stream<Item = std::result::Result<ProviderEvent, VikramError>> + Send>>;

pub trait Provider: Send + Sync {
    fn name(&self) -> &str;
    fn model(&self) -> &str;
    /// Only from configuration. A provider that does not know must return `None`; inventing a
    /// window would corrupt the context metric.
    fn context_window(&self) -> Option<u64>;
    fn stream(&self, request: CompletionRequest) -> ProviderStream;
    /// Downcasting hook for wrappers ([`EndpointChainProvider`] and tests). Providers that do
    /// not need it keep the default `None`.
    fn as_any(&self) -> Option<&dyn std::any::Any> {
        None
    }
}

/// Build the provider `config.provider` names. An unknown kind is an error, not a silent
/// default: a typo in `provider` must fail at startup rather than bill the wrong endpoint.
/// When `config.fallback_model` is set, the result wraps the primary in a [`FallbackProvider`]
/// that retries the same request against that model before any output has been produced.
/// `config.fallback_endpoints` then wraps everything built so far in an
/// [`EndpointChainProvider`]: each configured endpoint is tried, in order, only when the one
/// before it fails *transiently* before producing any output — a refusal (`ProviderRejected`)
/// or a half-written answer ends the turn instead of being replayed elsewhere.
pub fn for_config(config: &crate::config::Config) -> crate::Result<Option<Arc<dyn Provider>>> {
    let Some(primary) = build(config)? else {
        return Ok(None);
    };
    let mut providers = vec![with_model_fallback(primary, config)?];
    for endpoint in &config.fallback_endpoints {
        if let Some(provider) = build(&endpoint_config(config, endpoint))? {
            providers.push(provider);
        }
    }
    if providers.len() == 1 {
        return Ok(providers.pop());
    }
    Ok(Some(Arc::new(EndpointChainProvider::new(providers))))
}

/// The primary plus its same-endpoint `fallback_model`, when one is configured.
fn with_model_fallback(
    primary: Arc<dyn Provider>,
    config: &crate::config::Config,
) -> crate::Result<Arc<dyn Provider>> {
    let fallback_model = config.fallback_model.trim();
    if fallback_model.is_empty() {
        return Ok(primary);
    }
    let mut fallback_config = config.clone();
    fallback_config.model = fallback_model.to_owned();
    match build(&fallback_config)? {
        Some(fallback) => Ok(Arc::new(FallbackProvider::new(primary, fallback))),
        // Same endpoint, key and kind as the primary, so a non-empty fallback model builds;
        // if it somehow did not, the primary still answers rather than failing the boot.
        None => Ok(primary),
    }
}

/// A [`Config`] view of one `fallback_endpoints` entry: empty fields inherit the primary's,
/// so "same gateway, different key" is a one-field entry.
fn endpoint_config(
    config: &crate::config::Config,
    endpoint: &crate::config::FallbackEndpoint,
) -> crate::config::Config {
    let mut merged = config.clone();
    if !endpoint.provider.trim().is_empty() {
        merged.provider = endpoint.provider.clone();
    }
    if !endpoint.base_url.trim().is_empty() {
        merged.base_url = endpoint.base_url.clone();
    }
    merged.model = endpoint.model.clone();
    if !endpoint.api_key_env.trim().is_empty() {
        merged.api_key_env = endpoint.api_key_env.clone();
    }
    if endpoint.context_window.is_some() {
        merged.context_window = endpoint.context_window;
    }
    merged
}

fn build(config: &crate::config::Config) -> crate::Result<Option<Arc<dyn Provider>>> {
    match config.provider.trim() {
        "openai" | "" => Ok(crate::openai::OpenAiProvider::from_config(config)?
            .map(|provider| Arc::new(provider) as Arc<dyn Provider>)),
        "anthropic" => Ok(crate::anthropic::AnthropicProvider::from_config(config)?
            .map(|provider| Arc::new(provider) as Arc<dyn Provider>)),
        other => Err(crate::RuntimeError::Config {
            path: crate::config::config_path(),
            reason: format!("unknown provider `{other}`; expected `openai` or `anthropic`"),
        }),
    }
}

/// Two providers on the same endpoint: the fallback is tried only when the primary's stream
/// fails *before yielding any event*. Once output has started, an error propagates — replaying
/// a half-written answer under a different model would corrupt the transcript.
pub struct FallbackProvider {
    primary: Arc<dyn Provider>,
    fallback: Arc<dyn Provider>,
}

impl FallbackProvider {
    pub fn new(primary: Arc<dyn Provider>, fallback: Arc<dyn Provider>) -> Self {
        Self { primary, fallback }
    }
}

impl Provider for FallbackProvider {
    fn name(&self) -> &str {
        self.primary.name()
    }

    fn model(&self) -> &str {
        self.primary.model()
    }

    fn context_window(&self) -> Option<u64> {
        self.primary.context_window()
    }

    fn stream(&self, request: CompletionRequest) -> ProviderStream {
        let mut fallback_request = request.clone();
        fallback_request.model = self.fallback.model().to_owned();
        Box::pin(FallbackStream {
            current: self.primary.stream(request),
            pending: Some((self.fallback.clone(), fallback_request)),
            started: false,
        })
    }
}

struct FallbackStream {
    current: ProviderStream,
    /// Held until needed: `Provider::stream` spawns the request eagerly, so building the
    /// fallback up front would send it twice.
    pending: Option<(Arc<dyn Provider>, CompletionRequest)>,
    started: bool,
}

impl Stream for FallbackStream {
    type Item = std::result::Result<ProviderEvent, VikramError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        loop {
            match self.current.as_mut().poll_next(cx) {
                Poll::Ready(Some(Ok(event))) => {
                    // A `Retrying` notice is the endpoint asking for time, not output: the
                    // request is still replayable, so it must not close the fallback window.
                    if !matches!(event, ProviderEvent::Retrying { .. }) {
                        self.started = true;
                    }
                    return Poll::Ready(Some(Ok(event)));
                }
                Poll::Ready(Some(Err(err))) => {
                    if self.started {
                        return Poll::Ready(Some(Err(err)));
                    }
                    let Some((provider, request)) = self.pending.take() else {
                        return Poll::Ready(Some(Err(err)));
                    };
                    self.current = provider.stream(request);
                }
                other => return other,
            }
        }
    }
}

/// Ordered failover across *endpoints*: the providers `config.fallback_endpoints` names,
/// behind the primary. Stricter than [`FallbackProvider`] in what may trigger the move —
/// only a [`VikramError::ProviderTransient`] before any output does. A `ProviderRejected`
/// (bad request, refused credentials, spent quota) is the endpoint's final word and is not
/// replayed against a different account; nor is an error once output has started, for the
/// same reason the model fallback refuses: a half-written answer cannot be continued under
/// another endpoint without corrupting the transcript.
pub struct EndpointChainProvider {
    providers: Vec<Arc<dyn Provider>>,
}

impl EndpointChainProvider {
    pub fn new(providers: Vec<Arc<dyn Provider>>) -> Self {
        debug_assert!(!providers.is_empty());
        Self { providers }
    }

    /// How many endpoints the chain can try, primary first.
    pub fn len(&self) -> usize {
        self.providers.len()
    }

    pub fn is_empty(&self) -> bool {
        self.providers.is_empty()
    }
}

impl Provider for EndpointChainProvider {
    fn name(&self) -> &str {
        self.providers[0].name()
    }

    fn model(&self) -> &str {
        self.providers[0].model()
    }

    fn context_window(&self) -> Option<u64> {
        self.providers[0].context_window()
    }

    fn stream(&self, request: CompletionRequest) -> ProviderStream {
        let mut pending = VecDeque::new();
        for provider in self.providers.iter().skip(1) {
            // Each endpoint answers with the model it was configured for — the request's own
            // model name belongs to the primary.
            let mut endpoint_request = request.clone();
            endpoint_request.model = provider.model().to_owned();
            pending.push_back((Arc::clone(provider), endpoint_request));
        }
        Box::pin(EndpointChainStream {
            current: self.providers[0].stream(request),
            pending,
            started: false,
        })
    }

    fn as_any(&self) -> Option<&dyn std::any::Any> {
        Some(self)
    }
}

struct EndpointChainStream {
    current: ProviderStream,
    /// Held until needed: `Provider::stream` spawns the request eagerly, so building the
    /// fallbacks up front would send every endpoint the same prompt.
    pending: VecDeque<(Arc<dyn Provider>, CompletionRequest)>,
    started: bool,
}

impl Stream for EndpointChainStream {
    type Item = std::result::Result<ProviderEvent, VikramError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        loop {
            match self.current.as_mut().poll_next(cx) {
                Poll::Ready(Some(Ok(event))) => {
                    if !matches!(event, ProviderEvent::Retrying { .. }) {
                        self.started = true;
                    }
                    return Poll::Ready(Some(Ok(event)));
                }
                Poll::Ready(Some(Err(err))) => {
                    let transient = matches!(err, VikramError::ProviderTransient(_));
                    let Some((provider, request)) = (!self.started && transient)
                        .then(|| self.pending.pop_front())
                        .flatten()
                    else {
                        return Poll::Ready(Some(Err(err)));
                    };
                    self.current = provider.stream(request);
                }
                other => return other,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::StreamExt;

    struct MockProvider {
        model: String,
        events: Vec<std::result::Result<ProviderEvent, VikramError>>,
        seen_model: std::sync::Mutex<Vec<String>>,
    }

    impl MockProvider {
        fn new(model: &str, events: Vec<std::result::Result<ProviderEvent, VikramError>>) -> Self {
            Self {
                model: model.to_owned(),
                events,
                seen_model: std::sync::Mutex::new(Vec::new()),
            }
        }
    }

    impl Provider for MockProvider {
        fn name(&self) -> &str {
            "mock"
        }
        fn model(&self) -> &str {
            &self.model
        }
        fn context_window(&self) -> Option<u64> {
            None
        }
        fn stream(&self, request: CompletionRequest) -> ProviderStream {
            if let Ok(mut seen) = self.seen_model.lock() {
                seen.push(request.model.clone());
            }
            let events = self.events.clone();
            Box::pin(futures_util::stream::iter(events))
        }
    }

    fn request() -> CompletionRequest {
        CompletionRequest::new("primary-model", vec![], vec![])
    }

    fn boom() -> VikramError {
        VikramError::ProviderRejected("endpoint said no".into())
    }

    fn transient() -> VikramError {
        VikramError::ProviderTransient("endpoint is down".into())
    }

    #[tokio::test]
    async fn fallback_takes_over_when_the_primary_fails_before_output() {
        let primary = Arc::new(MockProvider::new("primary-model", vec![Err(boom())]));
        let fallback = Arc::new(MockProvider::new(
            "fallback-model",
            vec![
                Ok(ProviderEvent::TextDelta("hi".into())),
                Ok(ProviderEvent::Finished {
                    input_tokens: Some(1),
                    output_tokens: Some(1),
                }),
            ],
        ));
        let provider = FallbackProvider::new(primary.clone(), fallback.clone());
        let events: Vec<ProviderEvent> = provider
            .stream(request())
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .collect::<std::result::Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(provider.model(), "primary-model");
        assert_eq!(
            fallback.seen_model.lock().unwrap().as_slice(),
            &["fallback-model".to_owned()],
            "the fallback request must name the fallback model, not the primary's"
        );
    }

    #[tokio::test]
    async fn fallback_does_not_replay_once_output_started() {
        let primary = Arc::new(MockProvider::new(
            "primary-model",
            vec![Ok(ProviderEvent::TextDelta("partial".into())), Err(boom())],
        ));
        let fallback = Arc::new(MockProvider::new("fallback-model", vec![]));
        let provider = FallbackProvider::new(primary, fallback.clone());
        let mut stream = provider.stream(request());
        assert!(matches!(
            stream.next().await,
            Some(Ok(ProviderEvent::TextDelta(_)))
        ));
        assert!(matches!(stream.next().await, Some(Err(_))));
        assert!(
            fallback.seen_model.lock().unwrap().is_empty(),
            "a half-written answer must not be replayed under another model"
        );
    }

    #[tokio::test]
    async fn endpoint_chain_falls_back_in_order_on_transient_failures() {
        let first = Arc::new(MockProvider::new("first-model", vec![Err(transient())]));
        let second = Arc::new(MockProvider::new("second-model", vec![Err(transient())]));
        let third = Arc::new(MockProvider::new(
            "third-model",
            vec![
                Ok(ProviderEvent::TextDelta("hi".into())),
                Ok(ProviderEvent::Finished {
                    input_tokens: None,
                    output_tokens: None,
                }),
            ],
        ));
        let chain = EndpointChainProvider::new(vec![first.clone(), second.clone(), third.clone()]);
        let events: Vec<ProviderEvent> = chain
            .stream(request())
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .collect::<std::result::Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(chain.model(), "first-model");
        assert_eq!(
            third.seen_model.lock().unwrap().as_slice(),
            &["third-model".to_owned()],
            "the last endpoint answers with its own configured model"
        );
        assert_eq!(second.seen_model.lock().unwrap().len(), 1);
        assert_eq!(first.seen_model.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn endpoint_chain_does_not_fall_back_on_a_rejection() {
        let first = Arc::new(MockProvider::new("first-model", vec![Err(boom())]));
        let second = Arc::new(MockProvider::new(
            "second-model",
            vec![Ok(ProviderEvent::Finished {
                input_tokens: None,
                output_tokens: None,
            })],
        ));
        let chain = EndpointChainProvider::new(vec![first, second.clone()]);
        let mut stream = chain.stream(request());
        assert!(matches!(stream.next().await, Some(Err(_))));
        assert!(
            second.seen_model.lock().unwrap().is_empty(),
            "a refusal is the endpoint's final word; it is not replayed elsewhere"
        );
    }

    #[tokio::test]
    async fn endpoint_chain_does_not_fall_back_once_output_started() {
        let first = Arc::new(MockProvider::new(
            "first-model",
            vec![
                Ok(ProviderEvent::TextDelta("partial".into())),
                Err(transient()),
            ],
        ));
        let second = Arc::new(MockProvider::new("second-model", vec![]));
        let chain = EndpointChainProvider::new(vec![first, second.clone()]);
        let mut stream = chain.stream(request());
        assert!(matches!(
            stream.next().await,
            Some(Ok(ProviderEvent::TextDelta(_)))
        ));
        assert!(matches!(stream.next().await, Some(Err(_))));
        assert!(second.seen_model.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_retrying_notice_does_not_close_the_fallback_window() {
        let first = Arc::new(MockProvider::new(
            "first-model",
            vec![
                Ok(ProviderEvent::Retrying {
                    attempt: 1,
                    of: 3,
                    wait_ms: 500,
                    status: 503,
                }),
                Err(transient()),
            ],
        ));
        let second = Arc::new(MockProvider::new(
            "second-model",
            vec![Ok(ProviderEvent::Finished {
                input_tokens: None,
                output_tokens: None,
            })],
        ));
        let chain = EndpointChainProvider::new(vec![first, second.clone()]);
        let mut stream = chain.stream(request());
        assert!(matches!(
            stream.next().await,
            Some(Ok(ProviderEvent::Retrying { .. }))
        ));
        assert!(matches!(
            stream.next().await,
            Some(Ok(ProviderEvent::Finished { .. }))
        ));
        assert_eq!(second.seen_model.lock().unwrap().len(), 1);
    }

    #[test]
    fn endpoint_config_inherits_the_primary_and_overrides_what_is_set() {
        let config = crate::config::Config {
            provider: "anthropic".into(),
            base_url: "https://primary.example.com".into(),
            model: "primary-model".into(),
            api_key_env: "PRIMARY_KEY".into(),
            context_window: Some(100_000),
            ..Default::default()
        };
        let endpoint = crate::config::FallbackEndpoint {
            model: "backup-model".into(),
            api_key_env: "BACKUP_KEY".into(),
            ..Default::default()
        };
        let merged = endpoint_config(&config, &endpoint);
        assert_eq!(merged.provider, "anthropic");
        assert_eq!(merged.base_url, "https://primary.example.com");
        assert_eq!(merged.model, "backup-model");
        assert_eq!(merged.api_key_env, "BACKUP_KEY");
        assert_eq!(merged.context_window, Some(100_000));

        let explicit = crate::config::FallbackEndpoint {
            provider: "openai".into(),
            base_url: "https://relay.example.com".into(),
            model: "relay-model".into(),
            context_window: Some(32_000),
            ..Default::default()
        };
        let merged = endpoint_config(&config, &explicit);
        assert_eq!(merged.provider, "openai");
        assert_eq!(merged.base_url, "https://relay.example.com");
        assert_eq!(merged.model, "relay-model");
        assert_eq!(merged.api_key_env, "PRIMARY_KEY");
        assert_eq!(merged.context_window, Some(32_000));
    }

    #[test]
    fn for_config_skips_fallback_endpoints_without_a_model_or_key() {
        unsafe { std::env::set_var("VIKRAM_PROVIDER_TEST_KEY", "test-key") };
        let config = crate::config::Config {
            model: "primary-model".into(),
            api_key_env: "VIKRAM_PROVIDER_TEST_KEY".into(),
            base_url: "http://127.0.0.1:9".into(),
            fallback_endpoints: vec![
                // No model: skipped rather than guessed at.
                crate::config::FallbackEndpoint::default(),
                // Inherits the primary's key variable, which resolves: this entry is usable
                // and makes the result a two-endpoint chain.
                crate::config::FallbackEndpoint {
                    model: "backup-model".into(),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let provider = for_config(&config)
            .unwrap()
            .expect("a configured model builds");
        assert_eq!(provider.model(), "primary-model");
        let chain = provider
            .as_any()
            .and_then(|any| any.downcast_ref::<EndpointChainProvider>())
            .expect("a usable fallback endpoint makes the result a chain");
        assert_eq!(chain.len(), 2);
        unsafe { std::env::remove_var("VIKRAM_PROVIDER_TEST_KEY") };
    }

    #[test]
    fn for_config_rejects_an_unknown_provider_kind() {
        let config = crate::config::Config {
            provider: "not-a-provider".into(),
            ..Default::default()
        };
        let err = for_config(&config)
            .err()
            .expect("an unknown kind must fail loudly");
        assert!(err.to_string().contains("not-a-provider"));
    }

    #[test]
    fn for_config_returns_none_until_a_model_and_key_exist() {
        let config = crate::config::Config::default();
        assert!(for_config(&config).unwrap().is_none());
    }

    #[test]
    fn for_config_wraps_the_fallback_model_when_one_is_configured() {
        unsafe { std::env::set_var("VIKRAM_PROVIDER_TEST_KEY", "test-key") };
        let config = crate::config::Config {
            model: "primary-model".into(),
            api_key_env: "VIKRAM_PROVIDER_TEST_KEY".into(),
            fallback_model: "fallback-model".into(),
            base_url: "http://127.0.0.1:9".into(),
            ..Default::default()
        };
        let provider = for_config(&config)
            .unwrap()
            .expect("a configured model builds");
        assert_eq!(provider.model(), "primary-model");
        unsafe { std::env::remove_var("VIKRAM_PROVIDER_TEST_KEY") };
    }
}
