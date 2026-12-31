//! Canonical streaming model provider trait and deterministic `ScriptedProvider`.

use async_trait::async_trait;
use futures_util::Stream;
use futures_util::stream;
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use thiserror::Error;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
pub use vikram_kernel::ImageAttachment;
use vikram_kernel::TokenUsage;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    System,
    User,
    Assistant,
    Tool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub input_schema: serde_json::Value,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: serde_json::Value,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatMessage {
    pub role: Role,
    pub content: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ToolCall>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<ImageAttachment>,
}

impl ChatMessage {
    pub fn system(content: impl Into<String>) -> Self {
        Self {
            role: Role::System,
            content: content.into(),
            tool_call_id: None,
            tool_calls: Vec::new(),
            images: Vec::new(),
        }
    }

    pub fn user(content: impl Into<String>) -> Self {
        Self {
            role: Role::User,
            content: content.into(),
            tool_call_id: None,
            tool_calls: Vec::new(),
            images: Vec::new(),
        }
    }

    pub fn user_with_images(content: impl Into<String>, images: Vec<ImageAttachment>) -> Self {
        Self {
            role: Role::User,
            content: content.into(),
            tool_call_id: None,
            tool_calls: Vec::new(),
            images,
        }
    }

    pub fn assistant(content: impl Into<String>) -> Self {
        Self {
            role: Role::Assistant,
            content: content.into(),
            tool_call_id: None,
            tool_calls: Vec::new(),
            images: Vec::new(),
        }
    }

    pub fn assistant_tool_calls(content: impl Into<String>, tool_calls: Vec<ToolCall>) -> Self {
        Self {
            role: Role::Assistant,
            content: content.into(),
            tool_call_id: None,
            tool_calls,
            images: Vec::new(),
        }
    }

    pub fn tool_result(tool_call_id: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            role: Role::Tool,
            content: content.into(),
            tool_call_id: Some(tool_call_id.into()),
            tool_calls: Vec::new(),
            images: Vec::new(),
        }
    }

    pub fn clear_images(&mut self) {
        self.images.clear();
    }
}

/// Returns a copy of `transcript` with all image attachments removed.
///
/// Image payloads are only valid for the turn that received them; persisting them into
/// durable session state causes providers that screen historical content (e.g. NVIDIA NIM)
/// to reject every later turn in the session.
/// Remove synthetic companion startup turns and the greeting-prefix echo they cause.
///
/// The startup trigger (`[Companion startup ...]`) and the model's greeting reply are useful
/// for the single launch turn but must not persist in `companion` history: repeated launches
/// otherwise fill the transcript with identical greeting pairs, making the model prefix every
/// later answer with "Good morning, sir. ...". Also strips a collected greeting salutation
/// prefix from older assistant replies so the pattern does not leak into future turns.
fn strip_emote_prefix(text: &str) -> &str {
    let trimmed = text.trim_start();
    if let Some(rest) = trimmed.strip_prefix('[')
        && let Some(end) = rest.find(']')
    {
        return rest[end + 1..].trim_start();
    }
    trimmed
}

fn strip_greeting_salutation(text: &str) -> String {
    const SALUTATIONS: &[&str] = &[
        "good morning, sir.",
        "good morning, sir",
        "good morning.",
        "good evening, sir.",
        "good evening, sir",
        "good evening.",
        "good afternoon, sir.",
        "good afternoon.",
        "good day, sir.",
        "good day.",
        "hello, sir.",
        "hello, sir",
        "hello!",
        "hi, sir.",
        "hi!",
        "hey, sir.",
        "hey!",
        "welcome back!",
        "welcome back.",
        "greetings, sir.",
    ];
    let mut rest = strip_emote_prefix(text).trim_start();
    loop {
        let mut stripped = false;
        for prefix in SALUTATIONS {
            if rest.len() >= prefix.len() && rest[..prefix.len()].eq_ignore_ascii_case(prefix) {
                rest = rest[prefix.len()..].trim_start();
                stripped = true;
                break;
            }
        }
        if !stripped {
            break;
        }
    }
    rest.trim().to_owned()
}

fn is_pure_greeting_reply(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    const MARKERS: &[&str] = &[
        "i am online",
        "i'm online",
        "i am ready",
        "i'm ready",
        "at your service",
        "standing by",
        "shall we begin",
        "how may i be of service",
        "how may i assist",
        "how can i help",
        "how may i help",
        "ready to help",
        "here to help",
        "welcome back",
        "desktop companion. i'm here and ready",
    ];
    MARKERS.iter().any(|marker| lower.contains(marker))
}

/// Remove synthetic companion startup turns and greeting chatter they caused.
///
/// The startup trigger (`[Companion startup ...]`) and the model's greeting reply are useful
/// for the single launch turn but must not persist in `companion` history: repeated launches
/// otherwise fill the transcript with identical greeting pairs, making the model prefix every
/// later answer with "Good morning, sir. ...". Also strips greeting salutations/emote tags from
/// older assistant replies and drops pure greeting replies entirely.
pub fn sanitize_companion_transcript(
    session_id: &str,
    transcript: &[ChatMessage],
) -> Vec<ChatMessage> {
    if session_id != "companion" {
        return transcript.to_vec();
    }
    let mut without_startup: Vec<ChatMessage> = Vec::with_capacity(transcript.len());
    let mut skip_next_assistant = false;
    for message in transcript {
        if message.role == Role::User
            && message
                .content
                .trim_start()
                .starts_with("[Companion startup")
        {
            skip_next_assistant = true;
            continue;
        }
        if skip_next_assistant && message.role == Role::Assistant {
            skip_next_assistant = false;
            continue;
        }
        if message.role == Role::User {
            skip_next_assistant = false;
        }
        without_startup.push(message.clone());
    }
    let mut cleaned = Vec::with_capacity(without_startup.len());
    for mut message in without_startup {
        if message.role == Role::Assistant {
            let stripped = strip_greeting_salutation(&message.content);
            if stripped.is_empty() || is_pure_greeting_reply(&stripped) {
                continue;
            }
            message.content = stripped;
        }
        cleaned.push(message);
    }
    cleaned
}

/// Prefix for synthetic user messages that exist only to hand tool-emitted images
/// to the model on the following step.
pub const TOOL_IMAGE_CARRIER_PREFIX: &str = "[tool image attachment]";

/// True for the synthetic user message that carries images returned by a tool.
pub fn is_tool_image_carrier(message: &ChatMessage) -> bool {
    message.role == Role::User && message.content.starts_with(TOOL_IMAGE_CARRIER_PREFIX)
}

/// Drops all image payloads and the synthetic tool-image carrier messages once a
/// turn finishes, so later turns never see dangling "image attached" notes.
pub fn strip_images_for_rest(transcript: &mut Vec<ChatMessage>) {
    transcript.retain(|message| !is_tool_image_carrier(message));
    for message in transcript.iter_mut() {
        message.clear_images();
    }
}

pub fn transcript_without_images(transcript: &[ChatMessage]) -> Vec<ChatMessage> {
    transcript
        .iter()
        .filter(|message| !is_tool_image_carrier(message))
        .cloned()
        .map(|mut message| {
            message.clear_images();
            message
        })
        .collect()
}

/// Preserves `parent_messages` verbatim as an immutable leading prefix (for KV-cache alignment)
/// and appends a single trailing user message with `subagent_objective`.
pub fn fork_cache_aligned_prefix(
    parent_messages: &[ChatMessage],
    subagent_objective: &str,
) -> Vec<ChatMessage> {
    let mut forked = Vec::with_capacity(parent_messages.len() + 1);
    forked.extend_from_slice(parent_messages);
    forked.push(ChatMessage::user(subagent_objective));
    forked
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    EndTurn,
    ToolUse,
    MaxTokens,
    Refused,
    ContextOverflow,
}

#[derive(Debug, Clone, Error, PartialEq, Eq)]
pub enum ProviderError {
    #[error("context overflow: {0}")]
    ContextOverflow(String),

    #[error("provider refused request: {0}")]
    Refused(String),

    #[error("provider stream error: {0}")]
    Stream(String),

    #[error("no internet access: {0}")]
    Network(String),

    #[error("provider request cancelled")]
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProviderEvent {
    TextDelta(String),
    ThinkingDelta(String),
    ToolCallComplete(ToolCall),
    ToolCallRejected {
        call: ToolCall,
        content: String,
    },
    Finished {
        stop_reason: StopReason,
        usage: TokenUsage,
    },
}

pub type ProviderStream = Pin<Box<dyn Stream<Item = Result<ProviderEvent, ProviderError>> + Send>>;

pub struct ProviderStreamHandle {
    stream: Option<ProviderStream>,
    cancel: CancellationToken,
}

impl ProviderStreamHandle {
    pub fn new(stream: ProviderStream, cancel: CancellationToken) -> Self {
        Self {
            stream: Some(stream),
            cancel,
        }
    }

    pub fn close(&mut self) {
        self.cancel.cancel();
        if let Some(stream) = self.stream.take() {
            drop(stream);
        }
    }
}

impl Drop for ProviderStreamHandle {
    fn drop(&mut self) {
        self.close();
    }
}

impl Stream for ProviderStreamHandle {
    type Item = Result<ProviderEvent, ProviderError>;

    fn poll_next(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        match self.stream.as_mut() {
            Some(stream) => stream.as_mut().poll_next(cx),
            None => std::task::Poll::Ready(None),
        }
    }
}

/// Thinking / reasoning effort choice sent to the provider.
///
/// Mirrors OpenCode's per-model reasoning variants: a provider default, an explicit
/// thinking-off switch, and effort levels. Provider adapters translate this value into
/// that provider's wire fields; the loop only carries the operator's choice.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReasoningMode {
    #[default]
    Default,
    Off,
    Low,
    Medium,
    High,
    Max,
}

impl ReasoningMode {
    pub const ALL: [Self; 6] = [
        Self::Default,
        Self::Off,
        Self::Low,
        Self::Medium,
        Self::High,
        Self::Max,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Off => "off",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Max => "max",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Default => "Model default",
            Self::Off => "Off",
            Self::Low => "Low",
            Self::Medium => "Medium",
            Self::High => "High",
            Self::Max => "Max",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        let folded: String = name
            .trim()
            .to_ascii_lowercase()
            .chars()
            .map(|c| if c == '-' || c == '_' { ' ' } else { c })
            .collect();
        match folded
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .as_str()
        {
            "default" | "auto" | "model default" => Some(Self::Default),
            "off" | "none" | "disabled" | "false" => Some(Self::Off),
            "on" | "enabled" | "true" => Some(Self::Medium),
            "low" | "minimal" => Some(Self::Low),
            "medium" | "med" => Some(Self::Medium),
            "high" => Some(Self::High),
            "max" | "maximum" | "xhigh" => Some(Self::Max),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompletionRequest {
    pub session_id: String,
    pub prefix: Vec<ChatMessage>,
    pub transcript: Vec<ChatMessage>,
    pub volatile_suffix: Vec<ChatMessage>,
    pub tools: Vec<ToolSpec>,
    pub max_output_tokens: u32,
    #[serde(default)]
    pub reasoning: ReasoningMode,
}

/// Tool selection constraint passed to providers that support `tool_choice`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolChoice {
    Auto,
    Required,
    None,
    Named(String),
}

/// Optional per-request overrides passed alongside [`CompletionRequest`] without
/// breaking existing `CompletionRequest` struct-literal constructions.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequestOptions {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_choice: Option<ToolChoice>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_format: Option<serde_json::Value>,
    /// When true, a side-effecting tool has already executed in this turn/run,
    /// so fallback providers must NOT switch to another provider mid-mutation.
    #[serde(default)]
    pub failover_locked: bool,
}

#[async_trait]
pub trait Provider: Send + Sync {
    async fn stream(
        &self,
        req: CompletionRequest,
        cancel: CancellationToken,
    ) -> Result<ProviderStream, ProviderError>;

    /// Streaming entrypoint that accepts [`RequestOptions`] (such as `tool_choice`,
    /// `response_format`, and `failover_locked`). Providers that do not override this
    /// fall back to [`Provider::stream`].
    async fn stream_with_options(
        &self,
        req: CompletionRequest,
        _options: RequestOptions,
        cancel: CancellationToken,
    ) -> Result<ProviderStream, ProviderError> {
        self.stream(req, cancel).await
    }
}

/// One item in a scripted provider stream with an optional pre-emission delay.
#[derive(Debug, Clone)]
pub struct ScriptedItem {
    pub delay: Option<Duration>,
    pub event: Result<ProviderEvent, ProviderError>,
}

impl ScriptedItem {
    pub fn event(event: ProviderEvent) -> Self {
        Self {
            delay: None,
            event: Ok(event),
        }
    }

    pub fn delayed(delay: Duration, event: ProviderEvent) -> Self {
        Self {
            delay: Some(delay),
            event: Ok(event),
        }
    }

    pub fn err(err: ProviderError) -> Self {
        Self {
            delay: None,
            event: Err(err),
        }
    }
}

/// A scripted response returned by [`ScriptedProvider::stream`].
#[derive(Debug, Clone)]
pub enum ScriptedResponse {
    Stream(Vec<ScriptedItem>),
    ImmediateError(ProviderError),
}

impl ScriptedResponse {
    pub fn events(events: Vec<ProviderEvent>) -> Self {
        Self::Stream(events.into_iter().map(ScriptedItem::event).collect())
    }

    pub fn items(items: Vec<ScriptedItem>) -> Self {
        Self::Stream(items)
    }

    pub fn error(err: ProviderError) -> Self {
        Self::ImmediateError(err)
    }
}

/// Deterministic scripted provider for tests and offline verification.
#[derive(Debug, Default, Clone)]
pub struct ScriptedProvider {
    inner: Arc<Mutex<ScriptedState>>,
}

#[derive(Debug, Default)]
struct ScriptedState {
    responses: VecDeque<ScriptedResponse>,
    requests: Vec<CompletionRequest>,
    request_options: Vec<RequestOptions>,
}

impl ScriptedProvider {
    pub fn new(responses: Vec<ScriptedResponse>) -> Self {
        Self {
            inner: Arc::new(Mutex::new(ScriptedState {
                responses: responses.into(),
                requests: Vec::new(),
                request_options: Vec::new(),
            })),
        }
    }

    pub fn push_response(&self, resp: ScriptedResponse) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.responses.push_back(resp);
    }

    pub fn recorded_requests(&self) -> Vec<CompletionRequest> {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.requests.clone()
    }

    pub fn recorded_options(&self) -> Vec<RequestOptions> {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.request_options.clone()
    }
}

#[async_trait]
impl Provider for ScriptedProvider {
    async fn stream_with_options(
        &self,
        req: CompletionRequest,
        options: RequestOptions,
        cancel: CancellationToken,
    ) -> Result<ProviderStream, ProviderError> {
        {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.request_options.push(options);
        }
        self.stream(req, cancel).await
    }

    async fn stream(
        &self,
        req: CompletionRequest,
        cancel: CancellationToken,
    ) -> Result<ProviderStream, ProviderError> {
        if cancel.is_cancelled() {
            return Err(ProviderError::Cancelled);
        }

        let next = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.requests.push(req);
            guard.responses.pop_front()
        };

        let response = next
            .ok_or_else(|| ProviderError::Stream("ScriptedProvider queue exhausted".to_owned()))?;

        match response {
            ScriptedResponse::ImmediateError(err) => Err(err),
            ScriptedResponse::Stream(items) => {
                let (tx, rx) = mpsc::channel(items.len().max(1) + 1);
                tokio::spawn(async move {
                    for item in items {
                        if let Some(delay) = item.delay {
                            tokio::select! {
                                _ = cancel.cancelled() => {
                                    let _ = tx.send(Err(ProviderError::Cancelled)).await;
                                    return;
                                }
                                _ = tokio::time::sleep(delay) => {}
                            }
                        } else if cancel.is_cancelled() {
                            let _ = tx.send(Err(ProviderError::Cancelled)).await;
                            return;
                        }

                        if tx.send(item.event).await.is_err() {
                            return;
                        }
                    }
                });

                let s = stream::unfold(rx, |mut rx| async move {
                    rx.recv().await.map(|item| (item, rx))
                });
                Ok(Box::pin(s))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{ProviderError, ProviderEvent, ProviderStreamHandle};
    use futures_util::{Stream, StreamExt};
    use std::pin::Pin;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::task::{Context, Poll};
    use tokio_util::sync::CancellationToken;

    struct TrackedStream {
        events: Vec<Result<ProviderEvent, ProviderError>>,
        drops: Arc<AtomicUsize>,
    }

    impl Stream for TrackedStream {
        type Item = Result<ProviderEvent, ProviderError>;

        fn poll_next(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            if self.events.is_empty() {
                Poll::Ready(None)
            } else {
                Poll::Ready(Some(self.events.remove(0)))
            }
        }
    }

    impl Drop for TrackedStream {
        fn drop(&mut self) {
            self.drops.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[tokio::test]
    async fn closing_provider_stream_handle_closes_source_once_and_ignores_late_events() {
        let drops = Arc::new(AtomicUsize::new(0));
        let source = TrackedStream {
            events: vec![Ok(ProviderEvent::TextDelta("late".to_owned()))],
            drops: Arc::clone(&drops),
        };
        let cancel = CancellationToken::new();
        let mut handle = ProviderStreamHandle::new(Box::pin(source), cancel.clone());

        handle.close();
        handle.close();

        assert!(cancel.is_cancelled());
        assert_eq!(drops.load(Ordering::SeqCst), 1);
        assert!(handle.next().await.is_none());
        drop(handle);
        assert_eq!(drops.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn fork_cache_aligned_prefix_preserves_parent_verbatim_and_appends_objective() {
        let parent = vec![
            super::ChatMessage::system("system prompt"),
            super::ChatMessage::user("parent task"),
            super::ChatMessage::assistant("working on it"),
        ];
        let forked = super::fork_cache_aligned_prefix(&parent, "inspect module X");
        assert_eq!(forked.len(), parent.len() + 1);
        assert_eq!(&forked[..parent.len()], parent.as_slice());
        assert_eq!(
            forked.last(),
            Some(&super::ChatMessage::user("inspect module X"))
        );
    }
}

#[cfg(test)]
mod startup_cleanup_tests {
    use super::*;

    #[test]
    fn startup_turns_and_greeting_prefixes_are_removed_from_companion_history() {
        let transcript = vec![
            ChatMessage::user(
                "[Companion startup — app trigger, not user input. Greet the user now]",
            ),
            ChatMessage::assistant("Good morning, sir. I am ready. Shall we begin?"),
            ChatMessage::user("Yes, Jarvis started the process."),
            ChatMessage::assistant("Good morning, sir. I am ready. Shall we begin?"),
            ChatMessage::user("Today's time."),
            ChatMessage::assistant("Good morning, sir. It is eleven o'clock."),
            ChatMessage::user("What is contemporary?"),
            ChatMessage::assistant("Contemporary means belonging to the present."),
        ];
        let cleaned = sanitize_companion_transcript("companion", &transcript);
        let contents: Vec<&str> = cleaned.iter().map(|m| m.content.as_str()).collect();
        assert_eq!(
            contents,
            vec![
                "Yes, Jarvis started the process.",
                "Today's time.",
                "It is eleven o'clock.",
                "What is contemporary?",
                "Contemporary means belonging to the present.",
            ]
        );
        assert_eq!(
            sanitize_companion_transcript("other-session", &transcript),
            transcript
        );
    }
}

#[cfg(test)]
mod tool_image_carrier_tests {
    use super::*;

    fn sample_image() -> ImageAttachment {
        ImageAttachment {
            media_type: "image/png".to_owned(),
            data_base64: "iVBORw0KGgo=".to_owned(),
            label: Some("photo.png".to_owned()),
        }
    }

    fn carrier() -> ChatMessage {
        ChatMessage::user_with_images(
            format!("{TOOL_IMAGE_CARRIER_PREFIX} image(s) returned by a tool: photo.png."),
            vec![sample_image()],
        )
    }

    #[test]
    fn persisted_copy_drops_carrier_and_strips_images() {
        let transcript = vec![
            ChatMessage::tool_result("call-1", "attached"),
            carrier(),
            ChatMessage::user_with_images("real prompt", vec![sample_image()]),
        ];
        let stripped = transcript_without_images(&transcript);
        assert_eq!(stripped.len(), 2);
        assert!(stripped.iter().all(|m| m.images.is_empty()));
        assert!(
            stripped
                .iter()
                .all(|m| !m.content.contains(TOOL_IMAGE_CARRIER_PREFIX))
        );
        assert_eq!(stripped[1].content, "real prompt");
    }

    #[test]
    fn strip_images_for_rest_removes_carriers_from_live_transcript() {
        let mut transcript = vec![
            ChatMessage::tool_result("call-1", "attached"),
            carrier(),
            ChatMessage::user_with_images("real prompt", vec![sample_image()]),
        ];
        strip_images_for_rest(&mut transcript);
        assert_eq!(transcript.len(), 2);
        assert!(transcript.iter().all(|m| m.images.is_empty()));
        assert_eq!(transcript[1].content, "real prompt");
    }
}
