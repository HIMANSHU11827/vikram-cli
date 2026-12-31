//! OpenAI-compatible `/chat/completions` streaming provider.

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
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio_util::sync::CancellationToken;
use vikram_kernel::TokenUsage;
use vikram_loop::{
    ChatMessage, CompletionRequest, Provider, ProviderError, ProviderEvent, ProviderStream,
    ReasoningMode, RequestOptions, Role, StopReason, ToolCall, ToolChoice,
};

/// Configuration for [`OpenAiProvider`].
#[derive(Clone)]
pub struct OpenAiConfig {
    pub api_key: String,
    pub base_url: String,
    pub model: String,
    pub org_id: Option<String>,
    pub extra_headers: BTreeMap<String, String>,
    pub retry_policy: RetryPolicy,
}

impl fmt::Debug for OpenAiConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpenAiConfig")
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
            .field("org_id", &self.org_id)
            .field("extra_headers_len", &self.extra_headers.len())
            .field("retry_policy", &self.retry_policy)
            .finish()
    }
}

impl OpenAiConfig {
    pub fn new(
        api_key: impl Into<String>,
        base_url: impl Into<String>,
        model: impl Into<String>,
    ) -> Self {
        Self {
            api_key: api_key.into(),
            base_url: base_url.into(),
            model: model.into(),
            org_id: None,
            extra_headers: BTreeMap::new(),
            retry_policy: RetryPolicy::default(),
        }
    }
}

/// Streaming provider speaking the OpenAI `/chat/completions` SSE protocol.
#[derive(Clone)]
pub struct OpenAiProvider {
    config: OpenAiConfig,
    client: reqwest::Client,
    omit_cache_key: Arc<AtomicBool>,
    omit_stream_options: Arc<AtomicBool>,
    param_cache: UnsupportedParamCache,
}

impl fmt::Debug for OpenAiProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpenAiProvider")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

impl OpenAiProvider {
    pub fn new(config: OpenAiConfig) -> Self {
        Self {
            config,
            client: build_http_client(),
            omit_cache_key: Arc::new(AtomicBool::new(false)),
            omit_stream_options: Arc::new(AtomicBool::new(false)),
            param_cache: UnsupportedParamCache::new(),
        }
    }

    /// Attaches a shared [`UnsupportedParamCache`] to this provider.
    pub fn with_param_cache(mut self, cache: UnsupportedParamCache) -> Self {
        self.param_cache = cache;
        self
    }

    pub fn param_cache(&self) -> &UnsupportedParamCache {
        &self.param_cache
    }

    pub fn config(&self) -> &OpenAiConfig {
        &self.config
    }

    fn endpoint(&self) -> String {
        format!(
            "{}/chat/completions",
            self.config.base_url.trim_end_matches('/')
        )
    }

    /// Builds the OpenAI `/chat/completions` JSON payload while preserving
    /// `[prefix, transcript, volatile_suffix]` ordering.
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
        let messages: Vec<Value> = req
            .prefix
            .iter()
            .chain(req.transcript.iter())
            .chain(req.volatile_suffix.iter())
            .map(|msg| map_chat_message(msg, &codec))
            .collect();

        let mut payload = json!({
            "model": self.config.model,
            "messages": messages,
            "stream": true,
        });

        if !self.omit_stream_options.load(Ordering::Relaxed) {
            payload["stream_options"] = json!({ "include_usage": true });
        }

        if !req.session_id.is_empty() && !self.omit_cache_key.load(Ordering::Relaxed) {
            payload["prompt_cache_key"] = json!(req.session_id);
        }

        if req.max_output_tokens > 0 {
            if is_reasoning_model(&self.config.model) {
                payload["max_completion_tokens"] = json!(req.max_output_tokens);
            } else {
                payload["max_tokens"] = json!(req.max_output_tokens);
            }
        }

        let reasoning = req.reasoning;
        apply_reasoning(
            &mut payload,
            &self.config.base_url,
            &self.config.model,
            reasoning,
        );

        if let Some(response_format) = &options.response_format {
            payload["response_format"] = response_format.clone();
        }

        if !req.tools.is_empty() {
            let tools: Vec<Value> = req
                .tools
                .iter()
                .map(|t| {
                    json!({
                        "type": "function",
                        "function": {
                            "name": codec.encode(&t.name),
                            "description": t.description,
                            "parameters": t.input_schema,
                        }
                    })
                })
                .collect();
            payload["tools"] = Value::Array(tools);
            payload["parallel_tool_calls"] = Value::Bool(true);
            if let Some(tc) = &options.tool_choice {
                payload["tool_choice"] = match tc {
                    ToolChoice::Auto => json!("auto"),
                    ToolChoice::Required => json!("required"),
                    ToolChoice::None => json!("none"),
                    ToolChoice::Named(name) => json!({
                        "type": "function",
                        "function": { "name": codec.encode(name) }
                    }),
                };
            }
        }

        self.param_cache
            .strip_payload("openai", &self.config.model, &mut payload);

        (payload, codec)
    }
}

fn apply_reasoning(payload: &mut Value, base_url: &str, model: &str, reasoning: ReasoningMode) {
    if reasoning == ReasoningMode::Default {
        return;
    }
    let lower = model.to_ascii_lowercase();
    let open_weight = base_url.contains("nvidia.com")
        || [
            "nemotron", "qwen", "gemma", "glm", "kimi", "minimax", "deepseek",
        ]
        .iter()
        .any(|needle| lower.contains(needle));
    let template_key = if lower.contains("deepseek") || lower.contains("kimi") {
        "thinking"
    } else {
        "enable_thinking"
    };
    match reasoning {
        ReasoningMode::Default => {}
        ReasoningMode::Off => {
            if open_weight {
                payload["chat_template_kwargs"] = json!({ template_key: false });
            } else {
                payload["reasoning_effort"] = json!("none");
            }
        }
        ReasoningMode::Low | ReasoningMode::Medium | ReasoningMode::High | ReasoningMode::Max => {
            if open_weight {
                let mut kwargs = serde_json::Map::new();
                kwargs.insert(template_key.to_owned(), json!(true));
                if lower.contains("glm") {
                    kwargs.insert("clear_thinking".to_owned(), json!(false));
                }
                payload["chat_template_kwargs"] = Value::Object(kwargs);
            } else {
                let effort = match reasoning {
                    ReasoningMode::Low => "low",
                    ReasoningMode::Medium => "medium",
                    ReasoningMode::High | ReasoningMode::Max => "high",
                    ReasoningMode::Default | ReasoningMode::Off => unreachable!(),
                };
                payload["reasoning_effort"] = json!(effort);
            }
        }
    }
}

fn is_reasoning_model(model: &str) -> bool {
    let leaf = model
        .rsplit('/')
        .next()
        .unwrap_or(model)
        .trim()
        .to_ascii_lowercase();
    ["o1", "o3", "o4", "gpt-5"]
        .iter()
        .any(|prefix| leaf.starts_with(prefix))
}

fn map_chat_message(msg: &ChatMessage, codec: &ToolNameCodec) -> Value {
    match msg.role {
        Role::System => json!({
            "role": "system",
            "content": msg.content,
        }),
        Role::User => {
            if msg.images.is_empty() {
                json!({
                    "role": "user",
                    "content": msg.content,
                })
            } else {
                let mut parts = Vec::with_capacity(msg.images.len() + 1);
                if !msg.content.is_empty() {
                    parts.push(json!({
                        "type": "text",
                        "text": msg.content,
                    }));
                }
                for img in &msg.images {
                    parts.push(json!({
                        "type": "image_url",
                        "image_url": {
                            "url": format!("data:{};base64,{}", img.media_type, img.data_base64),
                        }
                    }));
                }
                json!({
                    "role": "user",
                    "content": parts,
                })
            }
        }
        Role::Assistant => {
            if msg.tool_calls.is_empty() {
                json!({
                    "role": "assistant",
                    "content": msg.content,
                })
            } else {
                let tool_calls: Vec<Value> = msg
                    .tool_calls
                    .iter()
                    .map(|tc| {
                        json!({
                            "id": tc.id,
                            "type": "function",
                            "function": {
                                "name": codec.encode(&tc.name),
                                "arguments": tc.arguments.to_string(),
                            }
                        })
                    })
                    .collect();
                let content = if msg.content.is_empty() {
                    Value::Null
                } else {
                    Value::String(msg.content.clone())
                };
                json!({
                    "role": "assistant",
                    "content": content,
                    "tool_calls": tool_calls,
                })
            }
        }
        Role::Tool => json!({
            "role": "tool",
            "tool_call_id": msg.tool_call_id.as_deref().unwrap_or(""),
            "content": msg.content,
        }),
    }
}

#[derive(Debug, Default)]
struct PendingToolCall {
    id: String,
    name: String,
    arguments: String,
}

impl PendingToolCall {
    fn into_event(self, index: usize, tool_names: &ToolNameCodec) -> ProviderEvent {
        let id = if self.id.is_empty() {
            format!("call_{index}")
        } else {
            self.id
        };
        let name = tool_names.decode(&self.name);
        match tool_arguments_or_rejection(&name, &self.arguments) {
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

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_owned()
    } else {
        s.chars().take(max).collect::<String>() + "…"
    }
}

fn unparsable_arguments(name: &str, error: &serde_json::Error) -> String {
    format!(
        "the call to `{name}` was not executed: its arguments were not valid JSON ({error}). \
         Re-issue the call with valid JSON arguments."
    )
}

fn non_object_arguments(name: &str, value: &Value) -> String {
    let kind = match value {
        Value::Array(_) => "a JSON array",
        Value::String(_) => "a JSON string",
        Value::Number(_) => "a JSON number",
        Value::Bool(_) => "a JSON boolean",
        Value::Null => "null",
        Value::Object(_) => "a JSON object",
    };
    format!(
        "the call to `{name}` was not executed: its arguments must be a JSON object, not \
         {kind} ({}). Re-issue the call with arguments as a JSON object.",
        truncate(&value.to_string(), 240)
    )
}

pub(crate) fn tool_arguments_or_rejection(
    name: &str,
    raw: &str,
) -> std::result::Result<Value, String> {
    if raw.trim().is_empty() {
        return Ok(Value::Object(serde_json::Map::new()));
    }
    match serde_json::from_str::<Value>(raw) {
        Ok(value @ Value::Object(_)) => Ok(value),
        Ok(value) => Err(non_object_arguments(name, &value)),
        Err(error) => Err(unparsable_arguments(name, &error)),
    }
}

#[derive(Debug, Default)]
struct OpenAiStreamState {
    tool_names: ToolNameCodec,
    pending_tools: BTreeMap<usize, PendingToolCall>,
    saw_any_tool_call: bool,
    saw_any_event: bool,
    stop_reason: Option<StopReason>,
    usage: TokenUsage,
    raw_prompt_tokens: u64,
    raw_completion_tokens: u64,
    raw_cached_tokens: u64,
    raw_cache_creation_tokens: u64,
    raw_reasoning_tokens: u64,
    finished_emitted: bool,
}

impl OpenAiStreamState {
    fn with_tool_names(tool_names: ToolNameCodec) -> Self {
        Self {
            tool_names,
            ..Self::default()
        }
    }
}

impl SseEventMapper for OpenAiStreamState {
    fn stream_error_label(&self) -> &'static str {
        "OpenAI"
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
            if self.saw_any_event {
                self.flush_all_tools(out);
                self.emit_finished(out);
            } else {
                out.push(Err(ProviderError::Stream(
                    "OpenAI SSE stream ended without events".to_owned(),
                )));
            }
        }
    }
}

impl OpenAiStreamState {
    fn handle_frame(
        &mut self,
        frame: SseFrame,
        out: &mut Vec<Result<ProviderEvent, ProviderError>>,
    ) -> bool {
        match frame {
            SseFrame::Done => {
                self.flush_all_tools(out);
                self.emit_finished(out);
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
                            "malformed OpenAI SSE JSON: {err}"
                        ))));
                        return true;
                    }
                };

                if let Some(err_obj) = val.get("error") {
                    let msg = err_obj
                        .get("message")
                        .and_then(Value::as_str)
                        .or_else(|| err_obj.as_str())
                        .unwrap_or("unknown stream error");
                    let code = err_obj
                        .get("code")
                        .and_then(Value::as_str)
                        .or_else(|| err_obj.get("type").and_then(Value::as_str))
                        .unwrap_or("");
                    let detail = if code.is_empty() {
                        format!("OpenAI stream error: {msg}")
                    } else {
                        format!("OpenAI stream error ({code}): {msg}")
                    };
                    let inspect = err_obj.to_string();
                    let err = if is_context_overflow_message(&inspect) {
                        ProviderError::ContextOverflow(detail)
                    } else if is_policy_refusal_message(&inspect) {
                        ProviderError::Refused(detail)
                    } else {
                        ProviderError::Stream(detail)
                    };
                    out.push(Err(err));
                    return true;
                }

                self.saw_any_event = true;

                if let Some(usage_val) = val.get("usage").filter(|u| !u.is_null()) {
                    self.update_usage(usage_val);
                }

                if let Some(choice) = val
                    .get("choices")
                    .and_then(Value::as_array)
                    .and_then(|arr| arr.first())
                {
                    if let Some(delta) = choice.get("delta") {
                        self.process_delta(delta, out);
                    }
                    if let Some(fr) = choice.get("finish_reason").and_then(Value::as_str) {
                        self.flush_all_tools(out);
                        self.stop_reason = Some(map_openai_stop_reason(fr));
                    }
                }

                false
            }
        }
    }

    fn process_delta(
        &mut self,
        delta: &Value,
        out: &mut Vec<Result<ProviderEvent, ProviderError>>,
    ) {
        if let Some(reasoning) = delta
            .get("reasoning_content")
            .or_else(|| delta.get("reasoning"))
            .and_then(Value::as_str)
            && !reasoning.is_empty()
        {
            out.push(Ok(ProviderEvent::ThinkingDelta(reasoning.to_owned())));
        }

        if let Some(content) = delta.get("content").and_then(Value::as_str)
            && !content.is_empty()
        {
            out.push(Ok(ProviderEvent::TextDelta(content.to_owned())));
        }

        if let Some(tool_calls) = delta.get("tool_calls").and_then(Value::as_array) {
            for tc in tool_calls {
                let index = tc.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                self.saw_any_tool_call = true;

                let entry = self.pending_tools.entry(index).or_default();
                if let Some(id) = tc.get("id").and_then(Value::as_str)
                    && !id.is_empty()
                {
                    entry.id = id.to_owned();
                }
                if let Some(func) = tc.get("function") {
                    if let Some(name) = func.get("name").and_then(Value::as_str)
                        && !name.is_empty()
                        && entry.name.is_empty()
                    {
                        entry.name = name.to_owned();
                    }
                    if let Some(args) = func.get("arguments").and_then(Value::as_str) {
                        entry.arguments.push_str(args);
                    }
                }

                // Mid-stream parallel flush: as soon as tool call `index` starts/updates,
                // emit any earlier tool call (`idx < index`) whose name is present and whose
                // arguments are already valid JSON (or empty, treated as `{}`).
                let ready_indices: Vec<usize> = self
                    .pending_tools
                    .range(..index)
                    .filter(|(_, pending)| {
                        !pending.name.trim().is_empty() && {
                            let trimmed = pending.arguments.trim();
                            trimmed.is_empty() || serde_json::from_str::<Value>(trimmed).is_ok()
                        }
                    })
                    .map(|(&idx, _)| idx)
                    .collect();
                for ready_idx in ready_indices {
                    if let Some(pending) = self.pending_tools.remove(&ready_idx) {
                        self.emit_tool_call(ready_idx, pending, out);
                    }
                }
            }
        }
    }

    fn update_usage(&mut self, usage_val: &Value) {
        // OpenAI reports inclusive prompt/completion totals: prompt tokens already
        // include cache reads/writes, and completion tokens include reasoning.
        // Normalize into fresh input, visible output, reasoning, and cache slices.
        if let Some(prompt) = usage_val.get("prompt_tokens").and_then(Value::as_u64) {
            self.raw_prompt_tokens = prompt;
        }
        if let Some(completion) = usage_val.get("completion_tokens").and_then(Value::as_u64) {
            self.raw_completion_tokens = completion;
        }
        if let Some(details) = usage_val.get("prompt_tokens_details") {
            if let Some(cached) = details.get("cached_tokens").and_then(Value::as_u64) {
                self.raw_cached_tokens = cached;
            }
            if let Some(created) = details.get("cache_creation_tokens").and_then(Value::as_u64) {
                self.raw_cache_creation_tokens = created;
            }
        }
        if let Some(reasoning) = usage_val
            .pointer("/completion_tokens_details/reasoning_tokens")
            .and_then(Value::as_u64)
        {
            self.raw_reasoning_tokens = reasoning;
        }
        let reasoning = self.raw_reasoning_tokens.min(self.raw_completion_tokens);
        self.usage = TokenUsage {
            input_tokens: self
                .raw_prompt_tokens
                .saturating_sub(self.raw_cached_tokens)
                .saturating_sub(self.raw_cache_creation_tokens),
            output_tokens: self.raw_completion_tokens.saturating_sub(reasoning),
            reasoning_tokens: reasoning,
            cache_read_tokens: self.raw_cached_tokens,
            cache_write_tokens: self.raw_cache_creation_tokens,
        };
    }

    fn flush_all_tools(&mut self, out: &mut Vec<Result<ProviderEvent, ProviderError>>) {
        while let Some((idx, pending)) = self.pending_tools.pop_first() {
            self.emit_tool_call(idx, pending, out);
        }
    }

    fn emit_tool_call(
        &self,
        index: usize,
        pending: PendingToolCall,
        out: &mut Vec<Result<ProviderEvent, ProviderError>>,
    ) {
        out.push(Ok(pending.into_event(index, &self.tool_names)));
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

fn map_openai_stop_reason(reason: &str) -> StopReason {
    match reason {
        "tool_calls" | "function_call" => StopReason::ToolUse,
        "length" => StopReason::MaxTokens,
        "content_filter" => StopReason::Refused,
        _ => StopReason::EndTurn,
    }
}

#[async_trait]
impl Provider for OpenAiProvider {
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
        let org_id = self.config.org_id.as_deref();

        // Up to 6 attempts so strict/older OpenAI-compatible proxies that reject optional
        // parameters (`prompt_cache_key`, `stream_options`, `reasoning_effort`,
        // `response_format`, `tool_choice`, `max_tokens`, etc.) with HTTP 400/422 are
        // transparently downgraded and cached per (provider, model).
        const MAX_PARAM_ATTEMPTS: usize = 6;
        for attempt in 0..MAX_PARAM_ATTEMPTS {
            let (payload, codec) = self.build_payload_with_options(&req, &options);
            match send_with_retry(&self.config.retry_policy, &cancel, || {
                let mut builder = self.client.post(&url).json(&payload);
                if !api_key.trim().is_empty() {
                    builder = builder.bearer_auth(api_key.trim());
                }
                if let Some(org) = org_id
                    && !org.is_empty()
                {
                    builder = builder.header("OpenAI-Organization", org);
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
                        OpenAiStreamState::with_tool_names(codec),
                        cancel,
                    ));
                }
                Err(ProviderError::Stream(msg)) if attempt + 1 < MAX_PARAM_ATTEMPTS => {
                    let newly_rejected = self.param_cache.record_from_error(
                        "openai",
                        &self.config.model,
                        &msg,
                        Some(&payload),
                    );
                    if !newly_rejected.is_empty() {
                        for param in &newly_rejected {
                            if param == "prompt_cache_key" {
                                self.omit_cache_key.store(true, Ordering::Relaxed);
                            } else if param == "stream_options" {
                                self.omit_stream_options.store(true, Ordering::Relaxed);
                            }
                        }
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
    use crate::sse::SseEvent;
    use vikram_loop::ToolSpec;

    fn sample_req_with_tools(tools: Vec<ToolSpec>) -> CompletionRequest {
        CompletionRequest {
            session_id: "ses-openai-test".into(),
            prefix: vec![ChatMessage::system("system")],
            transcript: vec![ChatMessage::user("hello")],
            volatile_suffix: vec![],
            tools,
            max_output_tokens: 512,
            reasoning: ReasoningMode::default(),
        }
    }

    #[test]
    fn openai_mapper_rejects_malformed_tool_json_and_keeps_sibling_calls() {
        let mut state = OpenAiStreamState::default();
        let mut out = Vec::new();

        let bad_call = SseFrame::Event(SseEvent {
            event: None,
            id: None,
            data: json!({
                "choices": [{
                    "index": 0,
                    "delta": {
                        "tool_calls": [{
                            "index": 0,
                            "id": "call_bad",
                            "type": "function",
                            "function": { "name": "bash", "arguments": "{\"cmd\": \"echo\"" }
                        }]
                    }
                }]
            })
            .to_string(),
        });
        assert!(!state.process_frame(bad_call, &mut out));

        let sibling = SseFrame::Event(SseEvent {
            event: None,
            id: None,
            data: json!({
                "choices": [{
                    "index": 0,
                    "delta": {
                        "tool_calls": [{
                            "index": 1,
                            "id": "call_ok",
                            "type": "function",
                            "function": { "name": "bash", "arguments": "{\"cmd\":\"true\"}" }
                        }]
                    }
                }]
            })
            .to_string(),
        });
        assert!(!state.process_frame(sibling, &mut out));

        let finish = SseFrame::Event(SseEvent {
            event: None,
            id: None,
            data: json!({
                "choices": [{
                    "index": 0,
                    "delta": {},
                    "finish_reason": "tool_calls"
                }]
            })
            .to_string(),
        });
        assert!(!state.process_frame(finish, &mut out));
        assert!(state.process_frame(SseFrame::Done, &mut out));

        assert!(
            out.iter().all(|item| item.is_ok()),
            "a malformed tool call must not become a fatal provider error: {out:?}"
        );
        let events: Vec<ProviderEvent> = out.into_iter().map(|item| item.unwrap()).collect();
        assert_eq!(events.len(), 3, "events: {events:?}");
        match &events[0] {
            ProviderEvent::ToolCallRejected { call, content } => {
                assert_eq!(call.id, "call_bad");
                assert_eq!(call.name, "bash");
                assert_eq!(call.arguments, json!({}));
                assert!(content.contains("bash"), "content: {content}");
                assert!(content.contains("Re-issue"), "content: {content}");
            }
            other => panic!("expected ToolCallRejected, got {other:?}"),
        }
        assert_eq!(
            events[1],
            ProviderEvent::ToolCallComplete(ToolCall {
                id: "call_ok".into(),
                name: "bash".into(),
                arguments: json!({ "cmd": "true" }),
            })
        );
        assert!(matches!(
            events[2],
            ProviderEvent::Finished {
                stop_reason: StopReason::ToolUse,
                ..
            }
        ));
    }

    #[test]
    fn openai_build_payload_sets_parallel_tool_calls_only_when_tools_present() {
        let provider = OpenAiProvider::new(OpenAiConfig::new(
            "sk-test",
            "https://api.openai.com/v1",
            "gpt-4o",
        ));

        let with_tools = sample_req_with_tools(vec![ToolSpec {
            name: "fs.read".into(),
            description: "Read a file".into(),
            input_schema: json!({ "type": "object", "properties": { "path": { "type": "string" } } }),
        }]);
        let payload_with = provider.build_payload(&with_tools);
        assert_eq!(payload_with["parallel_tool_calls"], Value::Bool(true));

        let without_tools = sample_req_with_tools(vec![]);
        let payload_without = provider.build_payload(&without_tools);
        assert!(payload_without.get("parallel_tool_calls").is_none());
    }

    #[test]
    fn openai_stream_flushes_earlier_valid_tool_call_mid_stream_when_next_index_starts() {
        let req = sample_req_with_tools(vec![
            ToolSpec {
                name: "fs.read".into(),
                description: "Read a file".into(),
                input_schema: json!({ "type": "object" }),
            },
            ToolSpec {
                name: "fs.list".into(),
                description: "List dir".into(),
                input_schema: json!({ "type": "object" }),
            },
        ]);
        let codec = ToolNameCodec::from_request(&req);
        let enc_read = codec.encode("fs.read");
        let enc_list = codec.encode("fs.list");

        let mut state = OpenAiStreamState::with_tool_names(codec);
        let mut out = Vec::new();

        // Chunk 1: Tool #0 arrives with complete valid JSON arguments; stays buffered until next index or finish.
        let frame_0 = SseFrame::Event(SseEvent {
            event: None,
            id: None,
            data: json!({
                "choices": [{
                    "index": 0,
                    "delta": {
                        "tool_calls": [{
                            "index": 0,
                            "id": "call_0",
                            "type": "function",
                            "function": { "name": enc_read, "arguments": "{\"path\":\"a.rs\"}" }
                        }]
                    }
                }]
            })
            .to_string(),
        });
        assert!(!state.process_frame(frame_0, &mut out));
        assert!(
            out.is_empty(),
            "tool #0 should wait before tool #1 or finish"
        );

        // Chunk 2: Tool #1 starts with partial/incomplete JSON; Tool #0 must flush immediately mid-stream!
        let frame_1 = SseFrame::Event(SseEvent {
            event: None,
            id: None,
            data: json!({
                "choices": [{
                    "index": 0,
                    "delta": {
                        "tool_calls": [{
                            "index": 1,
                            "id": "call_1",
                            "type": "function",
                            "function": { "name": enc_list, "arguments": "{\"dir\":" }
                        }]
                    }
                }]
            })
            .to_string(),
        });
        assert!(!state.process_frame(frame_1, &mut out));
        assert_eq!(out.len(), 1);
        assert_eq!(
            out.remove(0).unwrap(),
            ProviderEvent::ToolCallComplete(ToolCall {
                id: "call_0".into(),
                name: "fs.read".into(),
                arguments: json!({ "path": "a.rs" }),
            })
        );

        // Chunk 3: Tool #2 starts while Tool #1 is still partial JSON -> Tool #1 must NOT flush yet.
        let frame_2 = SseFrame::Event(SseEvent {
            event: None,
            id: None,
            data: json!({
                "choices": [{
                    "index": 0,
                    "delta": {
                        "tool_calls": [{
                            "index": 2,
                            "id": "call_2",
                            "type": "function",
                            "function": { "name": enc_list, "arguments": "" }
                        }]
                    }
                }]
            })
            .to_string(),
        });
        assert!(!state.process_frame(frame_2, &mut out));
        assert!(out.is_empty(), "partial JSON tool #1 must not flush early");

        // Chunk 4: Tool #1 finishes its JSON; then Tool #3 starts -> both #1 (now valid JSON) and #2 (empty args -> {}) flush!
        let frame_3 = SseFrame::Event(SseEvent {
            event: None,
            id: None,
            data: json!({
                "choices": [{
                    "index": 0,
                    "delta": {
                        "tool_calls": [{
                            "index": 1,
                            "function": { "arguments": "\"src\"}" }
                        }]
                    }
                }]
            })
            .to_string(),
        });
        assert!(!state.process_frame(frame_3, &mut out));
        assert!(out.is_empty());

        let frame_4 = SseFrame::Event(SseEvent {
            event: None,
            id: None,
            data: json!({
                "choices": [{
                    "index": 0,
                    "delta": {
                        "tool_calls": [{
                            "index": 3,
                            "id": "call_3",
                            "type": "function",
                            "function": { "name": enc_list, "arguments": "{\"dir\":\"tests\"}" }
                        }]
                    }
                }]
            })
            .to_string(),
        });
        assert!(!state.process_frame(frame_4, &mut out));
        assert_eq!(out.len(), 2);
        assert_eq!(
            out.remove(0).unwrap(),
            ProviderEvent::ToolCallComplete(ToolCall {
                id: "call_1".into(),
                name: "fs.list".into(),
                arguments: json!({ "dir": "src" }),
            })
        );
        assert_eq!(
            out.remove(0).unwrap(),
            ProviderEvent::ToolCallComplete(ToolCall {
                id: "call_2".into(),
                name: "fs.list".into(),
                arguments: json!({}),
            })
        );

        // Finish frame flushes remaining Tool #3 and emits Finished.
        let frame_done = SseFrame::Event(SseEvent {
            event: None,
            id: None,
            data: json!({
                "choices": [{
                    "index": 0,
                    "delta": {},
                    "finish_reason": "tool_calls"
                }]
            })
            .to_string(),
        });
        assert!(!state.process_frame(frame_done, &mut out));
        assert!(state.process_frame(SseFrame::Done, &mut out));
        assert_eq!(out.len(), 2);
        assert_eq!(
            out.remove(0).unwrap(),
            ProviderEvent::ToolCallComplete(ToolCall {
                id: "call_3".into(),
                name: "fs.list".into(),
                arguments: json!({ "dir": "tests" }),
            })
        );
        assert!(matches!(
            out.remove(0).unwrap(),
            ProviderEvent::Finished {
                stop_reason: StopReason::ToolUse,
                ..
            }
        ));
    }

    #[test]
    fn reasoning_mode_maps_to_openai_and_nvidia_fields() {
        let mut req = sample_req_with_tools(Vec::new());
        let provider = OpenAiProvider::new(OpenAiConfig::new(
            "sk-test",
            "https://api.openai.com/v1",
            "gpt-5",
        ));

        req.reasoning = ReasoningMode::Default;
        let default_payload = provider.build_payload(&req);
        assert!(default_payload.get("reasoning_effort").is_none());
        assert!(default_payload.get("chat_template_kwargs").is_none());

        req.reasoning = ReasoningMode::High;
        let high_payload = provider.build_payload(&req);
        assert_eq!(high_payload["reasoning_effort"], json!("high"));

        req.reasoning = ReasoningMode::Off;
        let off_payload = provider.build_payload(&req);
        assert_eq!(off_payload["reasoning_effort"], json!("none"));

        let nvidia = OpenAiProvider::new(OpenAiConfig::new(
            "nv-test",
            "https://integrate.api.nvidia.com/v1",
            "nvidia/nemotron-3.5-super-vl-120b-a12b",
        ));
        req.reasoning = ReasoningMode::High;
        let on_payload = nvidia.build_payload(&req);
        assert_eq!(
            on_payload["chat_template_kwargs"]["enable_thinking"],
            json!(true)
        );
        req.reasoning = ReasoningMode::Off;
        let off_payload = nvidia.build_payload(&req);
        assert_eq!(
            off_payload["chat_template_kwargs"]["enable_thinking"],
            json!(false)
        );
    }
}
