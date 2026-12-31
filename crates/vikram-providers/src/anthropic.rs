//! Anthropic `/v1/messages` streaming provider with strict L0 prompt-cache discipline.

use crate::param_breaker::UnsupportedParamCache;
use crate::retry::{
    RetryPolicy, build_http_client, is_context_overflow_message, is_policy_refusal_message,
    send_with_retry,
};
use crate::sse::{SseEventMapper, SseFrame, spawn_sse_provider_stream};
use crate::tool_names::ToolNameCodec;
use async_trait::async_trait;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fmt;
use tokio_util::sync::CancellationToken;
use vikram_kernel::TokenUsage;
use vikram_loop::{
    ChatMessage, CompletionRequest, Provider, ProviderError, ProviderEvent, ProviderStream,
    ReasoningMode, RequestOptions, Role, StopReason, ToolCall, ToolChoice,
};

pub const DEFAULT_ANTHROPIC_VERSION: &str = "2023-06-01";

/// Configuration for [`AnthropicProvider`].
#[derive(Clone)]
pub struct AnthropicConfig {
    pub api_key: String,
    pub base_url: String,
    pub model: String,
    pub anthropic_version: String,
    pub extra_headers: BTreeMap<String, String>,
    pub retry_policy: RetryPolicy,
    /// Number of leading core tool definitions whose tail carries the prompt-cache
    /// breakpoint so deferred tools appended later do not invalidate the tool prefix cache.
    /// When `None`, the breakpoint is placed on the last tool in the request.
    pub core_tool_count: Option<usize>,
}

impl fmt::Debug for AnthropicConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AnthropicConfig")
            .field(
                "api_key",
                &if self.api_key.is_empty() {
                    ""
                } else {
                    "[REDACTED]"
                },
            )
            .field("base_url", &self.base_url)
            .field("model", &self.model)
            .field("anthropic_version", &self.anthropic_version)
            .field("extra_headers_len", &self.extra_headers.len())
            .field("retry_policy", &self.retry_policy)
            .field("core_tool_count", &self.core_tool_count)
            .finish()
    }
}

impl AnthropicConfig {
    pub fn new(
        api_key: impl Into<String>,
        base_url: impl Into<String>,
        model: impl Into<String>,
    ) -> Self {
        Self {
            api_key: api_key.into(),
            base_url: base_url.into(),
            model: model.into(),
            anthropic_version: DEFAULT_ANTHROPIC_VERSION.to_owned(),
            extra_headers: BTreeMap::new(),
            retry_policy: RetryPolicy::default(),
            core_tool_count: None,
        }
    }

    pub fn with_core_tool_count(mut self, count: usize) -> Self {
        self.core_tool_count = Some(count);
        self
    }
}

/// Streaming provider speaking the Anthropic `/v1/messages` SSE protocol.
#[derive(Clone)]
pub struct AnthropicProvider {
    config: AnthropicConfig,
    client: reqwest::Client,
    param_cache: UnsupportedParamCache,
}

impl fmt::Debug for AnthropicProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AnthropicProvider")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

impl AnthropicProvider {
    pub fn new(config: AnthropicConfig) -> Self {
        Self {
            config,
            client: build_http_client(),
            param_cache: UnsupportedParamCache::new(),
        }
    }

    pub fn with_param_cache(mut self, cache: UnsupportedParamCache) -> Self {
        self.param_cache = cache;
        self
    }

    pub fn param_cache(&self) -> &UnsupportedParamCache {
        &self.param_cache
    }

    pub fn config(&self) -> &AnthropicConfig {
        &self.config
    }

    fn endpoint(&self) -> String {
        let base = self.config.base_url.trim_end_matches('/');
        if base.ends_with("/v1") {
            format!("{base}/messages")
        } else {
            format!("{base}/v1/messages")
        }
    }

    /// Builds the Anthropic `/v1/messages` payload:
    /// - `req.prefix` system messages go into top-level `system` with
    ///   `cache_control: {"type": "ephemeral"}` pinned on the last L0 block.
    /// - If `req.tools` is non-empty, `cache_control: {"type": "ephemeral"}` is
    ///   placed on the core tool breakpoint (`core_tool_count - 1` when configured,
    ///   otherwise the last tool) so deferred tools appended at the tail do not
    ///   mutate core tool breakpoints.
    /// - `cache_control: {"type": "ephemeral"}` is placed on the last non-volatile
    ///   `transcript` message block before `req.volatile_suffix`.
    /// - `req.volatile_suffix` is never placed in `system` and remains uncached.
    pub fn build_payload(&self, req: &CompletionRequest) -> Value {
        self.build_payload_with_options(req, &RequestOptions::default())
            .0
    }

    fn build_payload_with_options(
        &self,
        req: &CompletionRequest,
        options: &RequestOptions,
    ) -> (Value, ToolNameCodec) {
        let codec = ToolNameCodec::from_request(req);
        let mut system_texts = Vec::new();
        let mut prefix_non_system = Vec::new();

        for msg in &req.prefix {
            if msg.role == Role::System {
                system_texts.push(&msg.content);
            } else {
                prefix_non_system.push(msg);
            }
        }

        let sys_len = system_texts.len();
        let system_blocks: Vec<Value> = system_texts
            .into_iter()
            .enumerate()
            .map(|(idx, text)| {
                if idx + 1 == sys_len {
                    json!({
                        "type": "text",
                        "text": text,
                        "cache_control": { "type": "ephemeral" },
                    })
                } else {
                    json!({
                        "type": "text",
                        "text": text,
                    })
                }
            })
            .collect();

        let mut messages: Vec<(String, Vec<Value>)> = Vec::new();
        for msg in prefix_non_system.into_iter().chain(req.transcript.iter()) {
            push_anthropic_message(&mut messages, msg, &codec);
        }

        if let Some((_, last_blocks)) = messages.last_mut()
            && let Some(last_block) = last_blocks.last_mut()
            && let Some(obj) = last_block.as_object_mut()
        {
            obj.insert("cache_control".to_owned(), json!({ "type": "ephemeral" }));
        }

        for msg in &req.volatile_suffix {
            push_anthropic_message(&mut messages, msg, &codec);
        }

        let json_messages: Vec<Value> = messages
            .into_iter()
            .map(|(role, content)| {
                json!({
                    "role": role,
                    "content": content,
                })
            })
            .collect();

        let mut payload = json!({
            "model": self.config.model,
            "max_tokens": req.max_output_tokens.max(1),
            "stream": true,
            "messages": json_messages,
        });
        apply_reasoning(&mut payload, req.reasoning);

        if !system_blocks.is_empty() {
            payload["system"] = Value::Array(system_blocks);
        }

        if !req.tools.is_empty() {
            let tools_len = req.tools.len();
            let breakpoint_idx = match self.config.core_tool_count {
                Some(0) => None,
                Some(count) => Some((count - 1).min(tools_len - 1)),
                None => Some(tools_len - 1),
            };
            let tools: Vec<Value> = req
                .tools
                .iter()
                .enumerate()
                .map(|(idx, t)| {
                    let wire_name = codec.encode(&t.name);
                    if Some(idx) == breakpoint_idx {
                        json!({
                            "name": wire_name,
                            "description": t.description,
                            "input_schema": t.input_schema,
                            "cache_control": { "type": "ephemeral" },
                        })
                    } else {
                        json!({
                            "name": wire_name,
                            "description": t.description,
                            "input_schema": t.input_schema,
                        })
                    }
                })
                .collect();
            payload["tools"] = Value::Array(tools);
            if let Some(tc) = &options.tool_choice {
                payload["tool_choice"] = match tc {
                    ToolChoice::Auto => json!({ "type": "auto" }),
                    ToolChoice::Required => json!({ "type": "any" }),
                    ToolChoice::None => json!({ "type": "none" }),
                    ToolChoice::Named(name) => json!({
                        "type": "tool",
                        "name": codec.encode(name),
                    }),
                };
            }
        }

        self.param_cache
            .strip_payload("anthropic", &self.config.model, &mut payload);

        (payload, codec)
    }
}

fn apply_reasoning(payload: &mut Value, reasoning: ReasoningMode) {
    match reasoning {
        ReasoningMode::Default => {}
        ReasoningMode::Off => {
            payload["thinking"] = json!({ "type": "disabled" });
        }
        ReasoningMode::Low | ReasoningMode::Medium | ReasoningMode::High | ReasoningMode::Max => {
            let max_tokens = payload
                .get("max_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(4096)
                .max(1);
            if max_tokens > 1024 {
                let percent = match reasoning {
                    ReasoningMode::Low => 25,
                    ReasoningMode::Medium => 50,
                    ReasoningMode::High => 75,
                    ReasoningMode::Max => 95,
                    ReasoningMode::Default | ReasoningMode::Off => unreachable!(),
                };
                let budget = ((max_tokens * percent / 100) as u64).clamp(1024, max_tokens - 1);
                payload["thinking"] = json!({
                    "type": "enabled",
                    "budget_tokens": budget,
                });
            }
        }
    }
}

fn push_anthropic_message(
    messages: &mut Vec<(String, Vec<Value>)>,
    msg: &ChatMessage,
    codec: &ToolNameCodec,
) {
    let (role, blocks) = map_anthropic_message(msg, codec);
    if blocks.is_empty() {
        return;
    }
    if let Some((last_role, last_blocks)) = messages.last_mut()
        && *last_role == role
    {
        last_blocks.extend(blocks);
    } else {
        messages.push((role.to_owned(), blocks));
    }
}

fn map_anthropic_message(msg: &ChatMessage, codec: &ToolNameCodec) -> (&'static str, Vec<Value>) {
    match msg.role {
        // System messages inside transcript/volatile_suffix (e.g. LCM summaries or
        // volatile reminders) must stay out of top-level `system` to preserve L0 cache.
        Role::User | Role::System => {
            let mut blocks = Vec::new();
            if !msg.content.is_empty() || msg.images.is_empty() {
                blocks.push(json!({
                    "type": "text",
                    "text": msg.content,
                }));
            }
            if msg.role == Role::User {
                for img in &msg.images {
                    blocks.push(json!({
                        "type": "image",
                        "source": {
                            "type": "base64",
                            "media_type": img.media_type,
                            "data": img.data_base64,
                        }
                    }));
                }
            }
            ("user", blocks)
        }
        Role::Assistant => {
            let mut blocks = Vec::new();
            if !msg.content.is_empty() {
                blocks.push(json!({
                    "type": "text",
                    "text": msg.content,
                }));
            }
            for tc in &msg.tool_calls {
                blocks.push(json!({
                    "type": "tool_use",
                    "id": tc.id,
                    "name": codec.encode(&tc.name),
                    "input": tc.arguments,
                }));
            }
            if blocks.is_empty() {
                blocks.push(json!({
                    "type": "text",
                    "text": "",
                }));
            }
            ("assistant", blocks)
        }
        Role::Tool => (
            "user",
            vec![json!({
                "type": "tool_result",
                "tool_use_id": msg.tool_call_id.as_deref().unwrap_or(""),
                "content": msg.content,
            })],
        ),
    }
}

#[derive(Debug)]
struct ActiveToolBlock {
    id: String,
    name: String,
    input_json: String,
    initial_input: Option<Value>,
}

impl ActiveToolBlock {
    fn into_event(self, index: usize, tool_names: &ToolNameCodec) -> ProviderEvent {
        let id = if self.id.is_empty() {
            format!("toolu_{index}")
        } else {
            self.id
        };
        let name = tool_names.decode(&self.name);
        let arguments = if !self.input_json.trim().is_empty() {
            crate::openai::tool_arguments_or_rejection(&name, &self.input_json)
        } else if let Some(init) = self.initial_input
            && !init.is_null()
        {
            crate::openai::tool_arguments_or_rejection(&name, &init.to_string())
        } else {
            Ok(Value::Object(serde_json::Map::new()))
        };

        match arguments {
            Ok(arguments) => ProviderEvent::ToolCallComplete(ToolCall {
                id,
                name,
                arguments,
            }),
            Err(content) => ProviderEvent::ToolCallRejected {
                call: ToolCall {
                    id,
                    name,
                    arguments: Value::Object(serde_json::Map::new()),
                },
                content,
            },
        }
    }
}

#[derive(Debug, Default)]
struct AnthropicStreamState {
    tool_names: ToolNameCodec,
    active_tools: BTreeMap<usize, ActiveToolBlock>,
    saw_any_tool_call: bool,
    stop_reason: Option<StopReason>,
    usage: TokenUsage,
    raw_output_tokens: u64,
    raw_reasoning_tokens: u64,
    finished_emitted: bool,
}

impl AnthropicStreamState {
    fn with_tool_names(tool_names: ToolNameCodec) -> Self {
        Self {
            tool_names,
            ..Self::default()
        }
    }
}

impl SseEventMapper for AnthropicStreamState {
    fn stream_error_label(&self) -> &'static str {
        "Anthropic"
    }

    fn process_frame(
        &mut self,
        frame: SseFrame,
        out: &mut Vec<Result<ProviderEvent, ProviderError>>,
    ) -> bool {
        self.handle_frame(frame, out)
    }

    fn finish_eof(&mut self, out: &mut Vec<Result<ProviderEvent, ProviderError>>) {
        if !self.finished_emitted {
            if self.stop_reason.is_some() {
                self.flush_remaining_tools(out);
                self.emit_finished(out);
            } else {
                out.push(Err(ProviderError::Stream(
                    "Anthropic SSE stream ended before message_stop".to_owned(),
                )));
            }
        }
    }
}

impl AnthropicStreamState {
    fn handle_frame(
        &mut self,
        frame: SseFrame,
        out: &mut Vec<Result<ProviderEvent, ProviderError>>,
    ) -> bool {
        match frame {
            SseFrame::Done => {
                if !self.finished_emitted {
                    if self.stop_reason.is_some() {
                        self.flush_remaining_tools(out);
                        self.emit_finished(out);
                    } else {
                        out.push(Err(ProviderError::Stream(
                            "Anthropic SSE stream ended before message_stop".to_owned(),
                        )));
                    }
                }
                true
            }
            SseFrame::Event(ev) => {
                if ev.data.trim().is_empty() {
                    return false;
                }
                let val: Value = match serde_json::from_str(&ev.data) {
                    Ok(v) => v,
                    Err(err) => {
                        out.push(Err(ProviderError::Stream(format!(
                            "malformed Anthropic SSE JSON: {err}"
                        ))));
                        return true;
                    }
                };

                let event_name = ev
                    .event
                    .as_deref()
                    .or_else(|| val.get("type").and_then(Value::as_str))
                    .unwrap_or("");

                match event_name {
                    "message_start" => {
                        if let Some(usage_val) = val.pointer("/message/usage") {
                            self.apply_usage(usage_val);
                        }
                    }
                    "content_block_start" => {
                        let index = val.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                        if let Some(block) = val.get("content_block")
                            && block.get("type").and_then(Value::as_str) == Some("tool_use")
                        {
                            let id = block
                                .get("id")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_owned();
                            let name = block
                                .get("name")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_owned();
                            let initial_input = block.get("input").cloned();
                            self.saw_any_tool_call = true;
                            self.active_tools.insert(
                                index,
                                ActiveToolBlock {
                                    id,
                                    name,
                                    input_json: String::new(),
                                    initial_input,
                                },
                            );
                        }
                    }
                    "content_block_delta" => {
                        let index = val.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                        if let Some(delta) = val.get("delta") {
                            match delta.get("type").and_then(Value::as_str) {
                                Some("text_delta") => {
                                    if let Some(text) = delta.get("text").and_then(Value::as_str)
                                        && !text.is_empty()
                                    {
                                        out.push(Ok(ProviderEvent::TextDelta(text.to_owned())));
                                    }
                                }
                                Some("thinking_delta") => {
                                    if let Some(thinking) =
                                        delta.get("thinking").and_then(Value::as_str)
                                        && !thinking.is_empty()
                                    {
                                        out.push(Ok(ProviderEvent::ThinkingDelta(
                                            thinking.to_owned(),
                                        )));
                                    }
                                }
                                Some("input_json_delta") => {
                                    if let Some(partial) =
                                        delta.get("partial_json").and_then(Value::as_str)
                                        && let Some(tool) = self.active_tools.get_mut(&index)
                                    {
                                        tool.input_json.push_str(partial);
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                    "content_block_stop" => {
                        let index = val.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                        if let Some(tool) = self.active_tools.remove(&index) {
                            out.push(Ok(tool.into_event(index, &self.tool_names)));
                        }
                    }
                    "message_delta" => {
                        if let Some(sr) = val.pointer("/delta/stop_reason").and_then(Value::as_str)
                        {
                            self.stop_reason = Some(map_anthropic_stop_reason(sr));
                        }
                        if let Some(usage_val) = val.get("usage") {
                            self.apply_usage(usage_val);
                        }
                    }
                    "message_stop" => {
                        self.flush_remaining_tools(out);
                        self.emit_finished(out);
                        return true;
                    }
                    "error" => {
                        let err_type = val
                            .pointer("/error/type")
                            .and_then(Value::as_str)
                            .unwrap_or("stream_error");
                        let err_msg = val
                            .pointer("/error/message")
                            .and_then(Value::as_str)
                            .unwrap_or("unknown Anthropic stream error");
                        let combined = format!("{err_type}: {err_msg}");
                        let err = if is_context_overflow_message(&combined) {
                            ProviderError::ContextOverflow(combined)
                        } else if is_policy_refusal_message(&combined) {
                            ProviderError::Refused(combined)
                        } else {
                            ProviderError::Stream(combined)
                        };
                        out.push(Err(err));
                        return true;
                    }
                    _ => {}
                }

                false
            }
        }
    }

    fn apply_usage(&mut self, usage_val: &Value) {
        // Anthropic reports fresh input natively (cache fields are separate), while
        // output_tokens includes extended thinking. Newer responses expose the
        // thinking subset as `output_tokens_details.thinking_tokens`; older ones
        // leave it absent and report zero reasoning.
        if let Some(v) = usage_val.get("input_tokens").and_then(Value::as_u64) {
            self.usage.input_tokens = v;
        }
        if let Some(v) = usage_val.get("output_tokens").and_then(Value::as_u64) {
            self.raw_output_tokens = v;
        }
        if let Some(v) = usage_val
            .get("cache_read_input_tokens")
            .and_then(Value::as_u64)
        {
            self.usage.cache_read_tokens = v;
        }
        if let Some(v) = usage_val
            .get("cache_creation_input_tokens")
            .and_then(Value::as_u64)
        {
            self.usage.cache_write_tokens = v;
        }
        if let Some(v) = usage_val
            .pointer("/output_tokens_details/thinking_tokens")
            .and_then(Value::as_u64)
        {
            self.raw_reasoning_tokens = v;
        }
        let reasoning = self.raw_reasoning_tokens.min(self.raw_output_tokens);
        self.usage.reasoning_tokens = reasoning;
        self.usage.output_tokens = self.raw_output_tokens.saturating_sub(reasoning);
    }

    fn flush_remaining_tools(&mut self, out: &mut Vec<Result<ProviderEvent, ProviderError>>) {
        while let Some((idx, tool)) = self.active_tools.pop_first() {
            out.push(Ok(tool.into_event(idx, &self.tool_names)));
        }
    }

    fn emit_finished(&mut self, out: &mut Vec<Result<ProviderEvent, ProviderError>>) {
        if self.finished_emitted {
            return;
        }
        self.finished_emitted = true;
        let default_stop = if self.saw_any_tool_call {
            StopReason::ToolUse
        } else {
            StopReason::EndTurn
        };
        out.push(Ok(ProviderEvent::Finished {
            stop_reason: self.stop_reason.unwrap_or(default_stop),
            usage: self.usage,
        }));
    }
}

fn map_anthropic_stop_reason(reason: &str) -> StopReason {
    match reason {
        "tool_use" => StopReason::ToolUse,
        "max_tokens" => StopReason::MaxTokens,
        "refusal" => StopReason::Refused,
        "model_context_window_exceeded" => StopReason::ContextOverflow,
        _ => StopReason::EndTurn,
    }
}

#[async_trait]
impl Provider for AnthropicProvider {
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

        let url = self.endpoint();
        let api_key = &self.config.api_key;
        let version = &self.config.anthropic_version;

        const MAX_PARAM_ATTEMPTS: usize = 6;
        for attempt in 0..MAX_PARAM_ATTEMPTS {
            let (payload, codec) = self.build_payload_with_options(&req, &options);
            match send_with_retry(&self.config.retry_policy, &cancel, || {
                let mut builder = self
                    .client
                    .post(&url)
                    .header("anthropic-version", version)
                    .json(&payload);
                if !api_key.trim().is_empty() {
                    builder = builder.header("x-api-key", api_key.trim());
                }
                for (k, v) in &self.config.extra_headers {
                    builder = builder.header(k.as_str(), v.as_str());
                }
                builder
            })
            .await
            {
                Ok(response) => {
                    return Ok(spawn_sse_provider_stream(
                        response,
                        AnthropicStreamState::with_tool_names(codec),
                        cancel,
                    ));
                }
                Err(ProviderError::Stream(msg)) if attempt + 1 < MAX_PARAM_ATTEMPTS => {
                    let newly_rejected = self.param_cache.record_from_error(
                        "anthropic",
                        &self.config.model,
                        &msg,
                        Some(&payload),
                    );
                    if !newly_rejected.is_empty() {
                        continue;
                    }
                    return Err(ProviderError::Stream(msg));
                }
                Err(err) => return Err(err),
            }
        }

        unreachable!("loop returns on Ok or non-downgradable Err")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sse::{SseEvent, SseFrame};
    use serde_json::json;

    fn frame(event: &str, data: Value) -> SseFrame {
        SseFrame::Event(SseEvent {
            event: Some(event.to_owned()),
            id: None,
            data: data.to_string(),
        })
    }

    #[test]
    fn anthropic_mapper_rejects_malformed_tool_json_and_keeps_sibling_calls() {
        let mut state = AnthropicStreamState::default();
        let mut out = Vec::new();

        for f in [
            frame(
                "content_block_start",
                json!({
                    "type": "content_block_start",
                    "index": 0,
                    "content_block": {
                        "type": "tool_use",
                        "id": "toolu_bad",
                        "name": "bash",
                        "input": {}
                    }
                }),
            ),
            frame(
                "content_block_delta",
                json!({
                    "type": "content_block_delta",
                    "index": 0,
                    "delta": {
                        "type": "input_json_delta",
                        "partial_json": "{\"cmd\": \"echo\""
                    }
                }),
            ),
            frame(
                "content_block_stop",
                json!({"type": "content_block_stop", "index": 0}),
            ),
        ] {
            assert!(!state.process_frame(f, &mut out));
        }

        for f in [
            frame(
                "content_block_start",
                json!({
                    "type": "content_block_start",
                    "index": 1,
                    "content_block": {
                        "type": "tool_use",
                        "id": "toolu_ok",
                        "name": "bash",
                        "input": {}
                    }
                }),
            ),
            frame(
                "content_block_delta",
                json!({
                    "type": "content_block_delta",
                    "index": 1,
                    "delta": {
                        "type": "input_json_delta",
                        "partial_json": "{\"cmd\":\"true\"}"
                    }
                }),
            ),
            frame(
                "content_block_stop",
                json!({"type": "content_block_stop", "index": 1}),
            ),
            frame(
                "message_delta",
                json!({
                    "type": "message_delta",
                    "delta": {"stop_reason": "tool_use"},
                    "usage": {"output_tokens": 5}
                }),
            ),
        ] {
            assert!(!state.process_frame(f, &mut out));
        }
        assert!(state.process_frame(
            frame("message_stop", json!({"type": "message_stop"})),
            &mut out
        ));

        assert!(
            out.iter().all(|item| item.is_ok()),
            "a malformed tool block must not become a fatal provider error: {out:?}"
        );
        let events: Vec<ProviderEvent> = out.into_iter().map(|item| item.unwrap()).collect();
        assert_eq!(events.len(), 3, "events: {events:?}");
        match &events[0] {
            ProviderEvent::ToolCallRejected { call, content } => {
                assert_eq!(call.id, "toolu_bad");
                assert_eq!(call.name, "bash");
                assert_eq!(call.arguments, json!({}));
                assert!(content.contains("bash"), "content: {content}");
                assert!(content.contains("Re-issue"), "content: {content}");
            }
            other => panic!("expected ToolCallRejected, got {other:?}"),
        }
        assert_eq!(
            events[1],
            ProviderEvent::ToolCallComplete(VikramToolCallPlaceholder::call())
        );
        assert!(matches!(
            events[2],
            ProviderEvent::Finished {
                stop_reason: StopReason::ToolUse,
                ..
            }
        ));
    }

    struct VikramToolCallPlaceholder;

    impl VikramToolCallPlaceholder {
        fn call() -> ToolCall {
            ToolCall {
                id: "toolu_ok".into(),
                name: "bash".into(),
                arguments: json!({ "cmd": "true" }),
            }
        }
    }

    #[test]
    fn reasoning_mode_maps_to_anthropic_thinking() {
        let mut req = CompletionRequest {
            session_id: "ses-reasoning".into(),
            prefix: vec![ChatMessage::system("system")],
            transcript: vec![ChatMessage::user("hello")],
            volatile_suffix: vec![],
            tools: vec![],
            max_output_tokens: 4096,
            reasoning: ReasoningMode::Default,
        };
        let provider = AnthropicProvider::new(AnthropicConfig::new(
            "sk-ant-test",
            "https://api.anthropic.com",
            "claude-sonnet-4-20250514",
        ));

        req.reasoning = ReasoningMode::Default;
        let default_payload = provider.build_payload(&req);
        assert!(default_payload.get("thinking").is_none());

        req.reasoning = ReasoningMode::High;
        let high_payload = provider.build_payload(&req);
        assert_eq!(high_payload["thinking"]["type"], json!("enabled"));
        assert_eq!(high_payload["thinking"]["budget_tokens"], json!(3072));

        req.reasoning = ReasoningMode::Off;
        let off_payload = provider.build_payload(&req);
        assert_eq!(off_payload["thinking"]["type"], json!("disabled"));
    }

    #[test]
    fn sse_done_without_message_stop_emits_stream_error() {
        let mut state = AnthropicStreamState::default();
        let mut out = Vec::new();
        let stop = state.process_frame(SseFrame::Done, &mut out);
        assert!(stop);
        assert_eq!(out.len(), 1);
        assert!(matches!(out[0], Err(ProviderError::Stream(_))));
    }
}
