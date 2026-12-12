//! Anthropic Messages API provider with SSE streaming.
//!
//! Speaks the native Messages format (`/v1/messages`) instead of the OpenAI
//! `/chat/completions` shape, so a Vikram configured with `provider = "anthropic"`
//! can talk to Claude directly. Tool use and (when the model emits them) thinking
//! blocks are translated into the same `ProviderEvent`s the OpenAI provider emits.

use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::time::Duration;
use vikram_contracts::{Block, Role, ToolCall, Trust, VikramError};

use crate::config::{Config, ThinkingEffort};
use crate::error::Result;
use crate::provider::{
    CompletionRequest, Provider, ProviderEvent, ProviderStream, StopReason, ThinkingConfig,
    ThinkingSupport, Usage, UsageSlot, anthropic_thinking_support, record_when_finished,
};

pub struct AnthropicProvider {
    client: reqwest::Client,
    base_url: String,
    model: String,
    api_key: String,
    context_window: Option<u64>,
    /// Whether this endpoint may be asked to think, and how much.
    thinking: ThinkingConfig,
    /// What the last completed response reported, cache reads and writes included. Read by the
    /// runtime through [`Provider::last_usage`]; the stream fills it the moment it emits `Finished`.
    usage: UsageSlot,
}

impl std::fmt::Debug for AnthropicProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AnthropicProvider")
            .field("base_url", &self.base_url)
            .field("model", &self.model)
            .finish_non_exhaustive()
    }
}

impl AnthropicProvider {
    pub fn from_config(config: &Config) -> Result<Option<Self>> {
        if config.model.trim().is_empty() {
            return Ok(None);
        }
        let Some(api_key) = config.api_key() else {
            return Ok(None);
        };
        Ok(Some(
            Self::new(
                if config.base_url.trim().is_empty() {
                    "https://api.anthropic.com".to_string()
                } else {
                    config.base_url.clone()
                },
                config.model.clone(),
                api_key,
                config.context_window,
            )
            .with_thinking(ThinkingConfig::from_config(config)),
        ))
    }

    pub fn new(
        base_url: impl Into<String>,
        model: impl Into<String>,
        api_key: impl Into<String>,
        context_window: Option<u64>,
    ) -> Self {
        let _ = rustls::crypto::ring::default_provider().install_default();
        // `.timeout()` bounds the whole request including the body stream. The turn's silence
        // watchdog is the real hang guard, so the ceiling only needs to outlast a long answer.
        let client = match reqwest::Client::builder()
            .use_preconfigured_tls(crate::tls_config())
            .connect_timeout(Duration::from_secs(15))
            .timeout(Duration::from_secs(1800))
            .build()
        {
            Ok(client) => client,
            Err(err) => {
                eprintln!("vikram: http client failed to build ({err}); using a plain client");
                reqwest::Client::new()
            }
        };
        Self {
            client,
            base_url: base_url.into().trim_end_matches('/').to_owned(),
            model: model.into(),
            api_key: api_key.into(),
            context_window,
            thinking: ThinkingConfig::disabled(),
            usage: crate::provider::usage_slot(),
        }
    }

    /// Ask this endpoint to think, as the operator configured. Kept off `new` so the constructor
    /// every caller and test already uses stays a constructor.
    pub fn with_thinking(mut self, thinking: ThinkingConfig) -> Self {
        self.thinking = thinking;
        self
    }

    fn endpoint(&self) -> String {
        format!("{}/v1/messages", self.base_url)
    }
}

impl Provider for AnthropicProvider {
    fn name(&self) -> &str {
        "anthropic"
    }

    fn model(&self) -> &str {
        &self.model
    }

    fn context_window(&self) -> Option<u64> {
        self.context_window
    }

    fn last_usage(&self) -> Option<Usage> {
        crate::provider::read_usage(&self.usage)
    }

    fn stream(&self, request: CompletionRequest) -> ProviderStream {
        let (tx, rx) =
            tokio::sync::mpsc::channel::<std::result::Result<ProviderEvent, VikramError>>(64);
        let client = self.client.clone();
        let endpoint = self.endpoint();
        let api_key = self.api_key.clone();
        let body = build_request_body(&request, self.thinking);
        let usage = std::sync::Arc::clone(&self.usage);

        tokio::spawn(async move {
            // The same retry policy `OpenAiProvider` runs: a transient status or a broken
            // connection is put back on the wire with backoff, and only a real refusal ends
            // the turn. `Retrying` events keep the wait visible instead of a frozen clock.
            let mut attempt = 0u32;
            let response = loop {
                attempt += 1;
                match client
                    .post(&endpoint)
                    .header("x-api-key", &api_key)
                    .header("anthropic-version", "2023-06-01")
                    .json(&body)
                    .send()
                    .await
                {
                    Ok(response) => {
                        let status = response.status();
                        if status.is_success() {
                            break response;
                        }
                        let wait = crate::openai::retry_after(&response);
                        let body = response.text().await.unwrap_or_default();
                        match crate::openai::retry_decision(status, &body, wait, attempt) {
                            crate::openai::Retry::After(delay) => {
                                let _ = tx
                                    .send(Ok(ProviderEvent::Retrying {
                                        attempt,
                                        of: crate::openai::MAX_ATTEMPTS,
                                        wait_ms: delay.as_millis() as u64,
                                        status: status.as_u16(),
                                    }))
                                    .await;
                                tokio::time::sleep(delay).await;
                                continue;
                            }
                            crate::openai::Retry::Never => {
                                let mut err = rejection(status, &body, &endpoint);
                                // A server-directed wait past the cap is a refusal with a time
                                // on it; the operator deserves to know how long it asked for.
                                if let Some(wait) =
                                    wait.filter(|wait| *wait > crate::openai::MAX_RETRY_WAIT)
                                {
                                    let note = format!(
                                        " The endpoint asked for a wait of at least {}.",
                                        crate::openai::human_gap(wait)
                                    );
                                    match &mut err {
                                        VikramError::ProviderRejected(text)
                                        | VikramError::ProviderTransient(text) => {
                                            text.push_str(&note);
                                        }
                                        _ => {}
                                    }
                                }
                                let _ = tx.send(Err(err)).await;
                                return;
                            }
                        }
                    }
                    Err(err) => {
                        // A connection that failed before any bytes were sent is safe to retry:
                        // the request never reached the model, so it cannot run twice.
                        if attempt < crate::openai::MAX_ATTEMPTS
                            && crate::openai::retryable_transport(&err)
                        {
                            let delay = crate::openai::jittered(crate::openai::backoff(attempt));
                            let _ = tx
                                .send(Ok(ProviderEvent::Retrying {
                                    attempt,
                                    of: crate::openai::MAX_ATTEMPTS,
                                    wait_ms: delay.as_millis() as u64,
                                    status: 0,
                                }))
                                .await;
                            tokio::time::sleep(delay).await;
                            continue;
                        }
                        let text = crate::openai::explain_transport(&err, &endpoint, attempt);
                        let _ = tx.send(Err(VikramError::ProviderTransient(text))).await;
                        return;
                    }
                }
            };

            let mut stream = response.bytes_stream();
            let mut buffer = String::new();
            let mut utf8_tail: Vec<u8> = Vec::new();
            let mut pending = StreamState::default();
            let mut finished = false;

            use futures_util::StreamExt;
            while let Some(chunk) = stream.next().await {
                let chunk = match chunk {
                    Ok(c) => c,
                    Err(err) => {
                        let _ = tx
                            .send(Err(VikramError::ProviderTransient(format!(
                                "stream interrupted: {err}"
                            ))))
                            .await;
                        return;
                    }
                };
                utf8_tail.extend_from_slice(&chunk);
                // Decode only complete UTF-8: a multi-byte char split across chunks must not
                // become U+FFFD. Incomplete trailing bytes wait for the next chunk.
                match std::str::from_utf8(&utf8_tail) {
                    Ok(text) => {
                        buffer.push_str(text);
                        utf8_tail.clear();
                    }
                    Err(err) if err.error_len().is_none() => {
                        let valid = err.valid_up_to();
                        buffer.push_str(std::str::from_utf8(&utf8_tail[..valid]).unwrap_or(""));
                        utf8_tail.drain(..valid);
                    }
                    Err(_) => {
                        buffer.push_str(&String::from_utf8_lossy(&utf8_tail));
                        utf8_tail.clear();
                    }
                }
                if buffer.len() > crate::openai::MAX_SSE_LINE_BYTES {
                    let _ = tx
                        .send(Err(VikramError::ProviderTransient(format!(
                            "stream line exceeded {} bytes without a newline",
                            crate::openai::MAX_SSE_LINE_BYTES
                        ))))
                        .await;
                    return;
                }
                while let Some(index) = buffer.find('\n') {
                    let line = buffer[..index].trim_end_matches('\r').to_owned();
                    buffer.drain(..=index);
                    if let Some(events) = parse_sse_line(&line, &mut pending) {
                        if let Some(text) = pending.error.take() {
                            let _ = tx.send(Err(VikramError::ProviderRejected(text))).await;
                            return;
                        }
                        record_when_finished(&usage, &events, || pending.usage());
                        if !crate::openai::deliver_events(&tx, events, &mut finished).await {
                            return;
                        }
                    }
                }
            }

            // The last `data:` frame can arrive without its trailing newline; the line loop only
            // fires on '\n', so whatever remains is parsed once here before the stream is flushed.
            if !utf8_tail.is_empty() {
                buffer.push_str(&String::from_utf8_lossy(&utf8_tail));
                utf8_tail.clear();
            }
            if !buffer.trim().is_empty() {
                let line = buffer.trim_end().to_owned();
                buffer.clear();
                if let Some(events) = parse_sse_line(&line, &mut pending) {
                    if let Some(text) = pending.error.take() {
                        let _ = tx.send(Err(VikramError::ProviderRejected(text))).await;
                        return;
                    }
                    record_when_finished(&usage, &events, || pending.usage());
                    if !crate::openai::deliver_events(&tx, events, &mut finished).await {
                        return;
                    }
                }
            }

            if !finished {
                // `finish_pending` already ends with `Finished`; a second one would be a
                // duplicate terminal event for any consumer that keeps reading.
                let events = finish_pending(&mut pending);
                record_when_finished(&usage, &events, || pending.usage());
                for event in events {
                    if tx.send(Ok(event)).await.is_err() {
                        return;
                    }
                }
            }
        });

        Box::pin(futures_util::stream::unfold(rx, |mut rx| async move {
            rx.recv().await.map(|item| (item, rx))
        }))
    }
}

#[derive(Default)]
struct StreamState {
    /// Tool use blocks being streamed, keyed by content-block `index`: (id, name, accumulated
    /// input json). Blocks can interleave, so a single pending slot would let one call's deltas
    /// land in another's arguments.
    tools: BTreeMap<u64, (String, String, String)>,
    /// Non-empty `input` objects a `tool_use` start block carried upfront, keyed by the same
    /// content-block `index`. Kept apart from the delta accumulator in `tools`: a provider that
    /// sends the whole input at start and then streams `input_json_delta`s would corrupt the
    /// call if the two were concatenated, so at flush a non-empty delta candidate wins and this
    /// is only the fallback for a block that streamed no deltas at all.
    start_inputs: BTreeMap<u64, String>,
    /// Thinking blocks being streamed, keyed by content-block `index`: the signature fragments
    /// accumulated so far. The text is streamed straight through as deltas, but the signature
    /// arrives after it and belongs to the same block, so it waits here until the block stops.
    signatures: BTreeMap<u64, String>,
    /// Whether we are inside a text block.
    in_text: bool,
    error: Option<String>,
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    /// `usage.cache_read_input_tokens`: prefix tokens this request was served from the cache
    /// instead of being charged at the input price.
    cache_read_tokens: Option<u64>,
    /// `usage.cache_creation_input_tokens`: prefix tokens this request wrote into the cache.
    cache_creation_tokens: Option<u64>,
    /// `stop_reason` from `message_delta`, parsed into the typed [`StopReason`] the moment it
    /// arrives: how the model says the answer ended. The marker note is generated from this
    /// enum for the model/operator, and `Finished` carries it for the turn's verdict.
    stop_reason: Option<StopReason>,
}

impl StreamState {
    /// Everything the stream knows about this completion's cost, in the provider-neutral shape
    /// the runtime journals.
    fn usage(&self) -> Usage {
        Usage {
            input_tokens: self.input_tokens,
            output_tokens: self.output_tokens,
            cache_read_tokens: self.cache_read_tokens,
            cache_creation_tokens: self.cache_creation_tokens,
            // The Messages API has no `cached_tokens`: its reads are reported separately, above.
            cached_prompt_tokens: None,
        }
    }
}

fn parse_sse_line(line: &str, pending: &mut StreamState) -> Option<Vec<ProviderEvent>> {
    let line = line.trim();
    if line.is_empty() {
        return None;
    }
    // Anthropic SSE: "event: <type>" then "data: <json>".
    if let Some(rest) = line.strip_prefix("event:") {
        // We don't need to track event type separately; data carries a "type" field.
        let _ = rest;
        return None;
    }
    let data = line.strip_prefix("data:")?.trim();
    if data == "[DONE]" {
        return Some(vec![]);
    }
    let value: Value = serde_json::from_str(data).ok()?;
    let kind = value
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default();

    match kind {
        "message_start" => {
            if let Some(usage) = value.get("message").and_then(|m| m.get("usage")) {
                pending.input_tokens = usage.get("input_tokens").and_then(Value::as_u64);
                // The first usage block is the one that prices the prompt, so the cache figures
                // are read here rather than only at the end: a hit is decided by this request.
                pending.cache_read_tokens =
                    usage.get("cache_read_input_tokens").and_then(Value::as_u64);
                pending.cache_creation_tokens = usage
                    .get("cache_creation_input_tokens")
                    .and_then(Value::as_u64);
            }
            Some(vec![])
        }
        "content_block_start" => {
            let block = value.get("content_block")?;
            let btype = block
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or_default();
            match btype {
                "text" => {
                    pending.in_text = true;
                    Some(vec![])
                }
                "tool_use" => {
                    let index = value
                        .get("index")
                        .and_then(Value::as_u64)
                        .unwrap_or_default();
                    let id = block
                        .get("id")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned();
                    let name = block
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned();
                    let seeded = match block.get("input") {
                        Some(input @ Value::Object(object)) if !object.is_empty() => {
                            input.to_string()
                        }
                        _ => String::new(),
                    };
                    pending.tools.insert(index, (id, name, String::new()));
                    if seeded.is_empty() {
                        pending.start_inputs.remove(&index);
                    } else {
                        pending.start_inputs.insert(index, seeded);
                    }
                    Some(vec![])
                }
                "thinking" => {
                    let index = value
                        .get("index")
                        .and_then(Value::as_u64)
                        .unwrap_or_default();
                    pending.signatures.insert(index, String::new());
                    Some(vec![])
                }
                _ => Some(vec![]),
            }
        }
        "content_block_delta" => {
            let delta = value.get("delta")?;
            let dtype = delta
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or_default();
            match dtype {
                "text_delta" => {
                    let text = delta
                        .get("text")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    if text.is_empty() {
                        Some(vec![])
                    } else {
                        Some(vec![ProviderEvent::TextDelta(text.to_owned())])
                    }
                }
                "input_json_delta" => {
                    let index = value
                        .get("index")
                        .and_then(Value::as_u64)
                        .unwrap_or_default();
                    if let Some(tool) = pending.tools.get_mut(&index)
                        && let Some(partial) = delta.get("partial_json").and_then(Value::as_str)
                    {
                        tool.2.push_str(partial);
                    }
                    Some(vec![])
                }
                "thinking_delta" => {
                    let text = delta
                        .get("thinking")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    if text.is_empty() {
                        Some(vec![])
                    } else {
                        Some(vec![ProviderEvent::ThinkingDelta(text.to_owned())])
                    }
                }
                "signature_delta" => {
                    let index = value
                        .get("index")
                        .and_then(Value::as_u64)
                        .unwrap_or_default();
                    if let Some(signature) = delta.get("signature").and_then(Value::as_str) {
                        pending
                            .signatures
                            .entry(index)
                            .or_default()
                            .push_str(signature);
                    }
                    Some(vec![])
                }
                _ => Some(vec![]),
            }
        }
        "content_block_stop" => {
            // Only the block that actually stopped flushes; another index's stop must not
            // emit half of this call's arguments.
            let index = value
                .get("index")
                .and_then(Value::as_u64)
                .unwrap_or_default();
            pending.in_text = false;
            let signature = pending
                .signatures
                .remove(&index)
                .filter(|signature| !signature.is_empty());
            if let Some((id, name, input)) = pending.tools.remove(&index) {
                let seeded = pending.start_inputs.remove(&index).unwrap_or_default();
                let name = crate::openai::from_wire_name(&name);
                let call_id = vikram_contracts::ToolCallId::new(id);
                // Truncated/invalid JSON must not become a runnable call with null arguments —
                // the kernel answers it with a failed result instead.
                let arguments = tool_arguments(&name, &input, &seeded);
                let mut events = signature
                    .map(|signature| vec![ProviderEvent::ThinkingSignature(signature)])
                    .unwrap_or_default();
                events.push(match arguments {
                    Ok(arguments) => ProviderEvent::ToolCall(ToolCall {
                        id: call_id,
                        name,
                        arguments,
                    }),
                    Err(content) => ProviderEvent::ToolCallRejected {
                        call: ToolCall {
                            id: call_id,
                            name,
                            arguments: Value::Object(serde_json::Map::new()),
                        },
                        content,
                    },
                });
                return Some(events);
            }
            Some(
                signature
                    .map(|signature| vec![ProviderEvent::ThinkingSignature(signature)])
                    .unwrap_or_default(),
            )
        }
        "message_delta" => {
            if let Some(delta) = value.get("delta")
                && let Some(reason) = delta.get("stop_reason").and_then(Value::as_str)
            {
                pending.stop_reason = Some(StopReason::from_anthropic_stop_reason(reason));
            }
            if let Some(usage) = value.get("usage") {
                // A later usage update can repeat or refine the counters. A field that is absent
                // here is not a report of zero, so a number already read is kept rather than
                // overwritten with the absence of a repeat.
                if let Some(output) = usage.get("output_tokens").and_then(Value::as_u64) {
                    pending.output_tokens = Some(output);
                }
                if let Some(read) = usage.get("cache_read_input_tokens").and_then(Value::as_u64) {
                    pending.cache_read_tokens = Some(read);
                }
                if let Some(created) = usage
                    .get("cache_creation_input_tokens")
                    .and_then(Value::as_u64)
                {
                    pending.cache_creation_tokens = Some(created);
                }
            }
            Some(vec![])
        }
        "message_stop" => {
            let mut events = Vec::new();
            if let Some(note) = stop_note(pending.stop_reason.as_ref()) {
                events.push(ProviderEvent::TextDelta(note));
            }
            events.push(ProviderEvent::Finished {
                input_tokens: pending.input_tokens,
                output_tokens: pending.output_tokens,
                stop_reason: pending.stop_reason.clone(),
            });
            Some(events)
        }
        "error" => {
            let msg = value
                .get("error")
                .and_then(|e| e.get("message"))
                .and_then(Value::as_str)
                .unwrap_or("provider error")
                .to_owned();
            pending.error = Some(msg);
            Some(vec![])
        }
        _ => Some(vec![]),
    }
}

/// A `stop_reason` that is not a clean end, in words. `MaxTokens` means the answer was cut off
/// mid-thought and `Refused` means the model declined; neither may read as an ordinary finish.
///
/// The note carries the marker the turn loop recognises ([`crate::turn::TRUNCATION_MARKER`],
/// [`crate::turn::REFUSAL_MARKER`]), generated from the typed [`StopReason`] so the sentence the
/// model reads and the branch the runtime takes are the same fact rather than two copies of it.
/// The turn's verdict comes from the enum on `Finished`; the marker is only its fallback for a
/// provider that sets no typed reason. Wording (wire value included) is unchanged.
fn stop_note(stop_reason: Option<&StopReason>) -> Option<String> {
    match stop_reason {
        Some(StopReason::MaxTokens) => Some(format!(
            "\n{} the model reached its output-token limit (`max_tokens`)]",
            crate::turn::TRUNCATION_MARKER
        )),
        Some(StopReason::Refused) => Some(format!(
            "\n{} to answer (`refusal`)]",
            crate::turn::REFUSAL_MARKER
        )),
        _ => None,
    }
}

/// A flushed tool block's arguments, or the rejection text naming the tool. The streamed deltas
/// are the candidate whenever they carry anything; the upfront `input` seeded at
/// `content_block_start` is used only when no delta content arrived, so a provider sending both
/// never has the two concatenated into corrupt JSON. With neither, the shared rule reads the
/// call as `{}`, and non-object JSON is rejected there too.
fn tool_arguments(name: &str, delta: &str, seeded: &str) -> std::result::Result<Value, String> {
    let candidate = if delta.trim().is_empty() {
        seeded
    } else {
        delta
    };
    crate::openai::tool_arguments_or_rejection(name, candidate)
}

fn finish_pending(pending: &mut StreamState) -> Vec<ProviderEvent> {
    let mut out = Vec::new();
    if let Some(note) = stop_note(pending.stop_reason.as_ref()) {
        out.push(ProviderEvent::TextDelta(note));
    }
    for (_, signature) in std::mem::take(&mut pending.signatures) {
        if !signature.is_empty() {
            out.push(ProviderEvent::ThinkingSignature(signature));
        }
    }
    let start_inputs = std::mem::take(&mut pending.start_inputs);
    for (index, (id, name, input)) in std::mem::take(&mut pending.tools) {
        let name = crate::openai::from_wire_name(&name);
        let call_id = vikram_contracts::ToolCallId::new(id);
        let seeded = start_inputs
            .get(&index)
            .map(String::as_str)
            .unwrap_or_default();
        match tool_arguments(&name, &input, seeded) {
            Ok(arguments) => out.push(ProviderEvent::ToolCall(ToolCall {
                id: call_id,
                name,
                arguments,
            })),
            Err(content) => out.push(ProviderEvent::ToolCallRejected {
                call: ToolCall {
                    id: call_id,
                    name,
                    arguments: Value::Object(serde_json::Map::new()),
                },
                content,
            }),
        }
    }
    out.push(ProviderEvent::Finished {
        input_tokens: pending.input_tokens,
        output_tokens: pending.output_tokens,
        stop_reason: pending.stop_reason.clone(),
    });
    out
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_owned()
    } else {
        s.chars().take(max).collect::<String>() + "…"
    }
}

/// Which failure a non-2xx answer is. The classification is deliberately the one `OpenAiProvider`
/// makes, so a status means the same thing to the kernel whichever provider answered: a rate limit
/// or a payment refusal ends the turn, and everything else is the provider's side and may be tried
/// again without touching the transcript.
fn rejection(status: reqwest::StatusCode, body: &str, endpoint: &str) -> VikramError {
    let text = format!("{status} from {endpoint}: {}", truncate(body, 240));
    crate::openai::classify_http_error(status, body, text)
}

/// The cache breakpoint marker: Anthropic keeps the prefix up to this block for five minutes, so
/// the next request that shares it pays a tenth of the input price for those tokens.
fn cache_control() -> Value {
    json!({"type": "ephemeral"})
}

/// The breakpoint that pays for the conversation: the newest block of the newest message.
///
/// The prefix up to a marker is what gets cached, so marking the newest block makes the next step
/// read everything appended before it instead of re-billing the transcript at the input price.
/// A thought block cannot carry `cache_control` — the API will not cache one directly — so it is
/// skipped in favour of the prose or tool block that follows it, and a message holding nothing
/// else falls back to the newest block that can carry the marker.
fn mark_transcript_breakpoint(messages: &mut [Value]) {
    for message in messages.iter_mut().rev() {
        let Some(content) = message.get_mut("content").and_then(Value::as_array_mut) else {
            continue;
        };
        for block in content.iter_mut().rev() {
            if block.get("type").and_then(Value::as_str) == Some("thinking") {
                continue;
            }
            block["cache_control"] = cache_control();
            return;
        }
    }
}

/// The `thinking` fields a request may carry, or `None` when it must carry none: the operator
/// switched thinking off, the model has no extended thinking, or `max_tokens` leaves no room for
/// a legal budget. Anthropic rejects a budget under 1024 and one that is not smaller than
/// `max_tokens`, so a budget that cannot be honoured is dropped rather than clamped into an
/// invalid range. The optional second value is `output_config`, which only adaptive thinking uses.
fn thinking_fields(
    model: &str,
    thinking: ThinkingConfig,
    max_tokens: u32,
) -> Option<(Value, Option<Value>)> {
    if !thinking.is_enabled() {
        return None;
    }
    match anthropic_thinking_support(model) {
        ThinkingSupport::None => None,
        // Adaptive thinking decides its own depth; a level only narrows how far it may go, so
        // omitting one keeps the model's default instead of inventing a level.
        ThinkingSupport::Adaptive => Some((
            json!({"type": "adaptive"}),
            thinking
                .effort()
                .map(|effort| json!({"effort": effort.as_str()})),
        )),
        // Interleaved thinking is the one mode where a budget may exceed `max_tokens`, and this
        // request does not ask for its beta header, so the ordinary rule applies.
        ThinkingSupport::Budget => {
            let room = max_tokens.saturating_sub(1);
            if room < ThinkingConfig::MIN_BUDGET_TOKENS {
                return None;
            }
            let budget = thinking
                .budget_tokens()
                .clamp(ThinkingConfig::MIN_BUDGET_TOKENS, room);
            Some((json!({"type": "enabled", "budget_tokens": budget}), None))
        }
    }
}

fn build_request_body(request: &CompletionRequest, thinking: ThinkingConfig) -> Value {
    // A routed session level overrides the operator's global choice for this request only.
    let thinking = request
        .effort
        .as_deref()
        .and_then(ThinkingEffort::parse)
        .map_or(thinking, |effort| thinking.with_effort(effort));
    // System text is sent as blocks, not one string, because a cache breakpoint attaches to a
    // block and the breakpoint has to sit at the end of the stable prefix rather than at the end
    // of everything. `host_end` is the index of the last host-authored block: project
    // instructions, the voice and the work contract are stable within a workspace, while
    // retrieved memory, the dialectic supplement and code-index context change every turn.
    let mut system: Vec<Value> = Vec::new();
    let mut host_end: Option<usize> = None;
    let mut messages: Vec<Value> = Vec::new();
    let mut last_stable_block: Option<(usize, usize)> = None;

    // Merge consecutive same-role messages (Anthropic requires alternation).
    for (message_index, message) in request.messages.iter().enumerate() {
        let post_prefix_system =
            message.role == Role::System && message_index >= request.prefix_len;
        let role_str = match message.role {
            Role::System if !post_prefix_system => {
                for block in &message.blocks {
                    if let Block::Text { text, trust } = block {
                        system.push(json!({"type": "text", "text": text}));
                        if *trust == Trust::Host {
                            host_end = Some(system.len() - 1);
                        }
                    }
                }
                continue;
            }
            Role::System | Role::User | Role::Tool => "user",
            Role::Assistant => "assistant",
        };

        // Build content array for this message.
        let mut content: Vec<Value> = Vec::new();
        let mut content_stable: Vec<bool> = Vec::new();
        // A signed thought is replayed first, on the assistant turn that produced it: Anthropic
        // requires the thinking block to precede that turn's text and tool_use blocks, and refuses
        // a replayed block that does not carry the signature it minted.
        if matches!(message.role, Role::Assistant) {
            for block in &message.blocks {
                if let Block::Reasoning {
                    text,
                    signature: Some(signature),
                    ..
                } = block
                    && !text.is_empty()
                    && !signature.is_empty()
                {
                    content.push(json!({
                        "type": "thinking",
                        "thinking": text,
                        "signature": signature,
                    }));
                    content_stable.push(false);
                }
            }
        }
        for block in &message.blocks {
            match block {
                Block::Text { text, trust } => {
                    if !text.is_empty() {
                        let wire_text = if post_prefix_system {
                            format!("<system-context>\n{text}\n</system-context>")
                        } else {
                            text.clone()
                        };
                        let is_volatile = post_prefix_system && *trust == Trust::External;
                        content.push(json!({"type": "text", "text": wire_text}));
                        content_stable.push(!is_volatile);
                    }
                }
                Block::Image { source, .. } => {
                    // Anthropic accepts base64 or url image sources.
                    match source {
                        vikram_contracts::ImageSource::Url { url } => {
                            content.push(
                                json!({"type": "image", "source": {"type": "url", "url": url}}),
                            );
                        }
                        vikram_contracts::ImageSource::Data { media_type, data } => {
                            content.push(json!({"type": "image", "source": {"type": "base64", "media_type": media_type, "data": data}}));
                        }
                    }
                    content_stable.push(true);
                }
                Block::ToolCall { call } => {
                    content.push(json!({
                        "type": "tool_use",
                        "id": call.id.as_str(),
                        "name": crate::openai::wire_name(&call.name),
                        "input": call.arguments,
                    }));
                    content_stable.push(true);
                }
                Block::ToolResult {
                    call,
                    content: c,
                    ok,
                    ..
                } => {
                    let mut block = json!({
                        "type": "tool_result",
                        "tool_use_id": call.as_str(),
                        "content": c,
                    });
                    // A failure must be marked, or the model reads it as the tool's output.
                    if !*ok {
                        block["is_error"] = json!(true);
                    }
                    content.push(block);
                    content_stable.push(true);
                }
                // A thinking block is only legal on the wire with the signature Anthropic minted
                // for it — an unsigned one is an HTTP 400 — and it is already emitted above, ahead
                // of the prose and tool calls it belongs to.
                Block::Reasoning { .. } => {}
            }
        }

        // Role::Tool messages in Vikram carry tool results as a user turn.
        let role = if matches!(message.role, Role::Tool) {
            "user"
        } else {
            role_str
        };

        if content.is_empty() {
            continue;
        }

        // Merge with previous if same role.
        let (msg_idx, base_idx) = if let Some(last) = messages.last_mut()
            && last.get("role").and_then(Value::as_str) == Some(role)
            && let Some(arr) = last.get_mut("content").and_then(Value::as_array_mut)
        {
            let base = arr.len();
            arr.extend(content);
            (messages.len() - 1, base)
        } else {
            let idx = messages.len();
            messages.push(json!({"role": role, "content": content}));
            (idx, 0)
        };
        for (offset, stable) in content_stable.into_iter().enumerate() {
            if stable {
                last_stable_block = Some((msg_idx, base_idx + offset));
            }
        }
    }

    if let Some((msg_idx, block_idx)) = last_stable_block {
        if let Some(arr) = messages
            .get_mut(msg_idx)
            .and_then(|msg| msg.get_mut("content"))
            .and_then(Value::as_array_mut)
            && let Some(block) = arr.get_mut(block_idx)
        {
            block["cache_control"] = cache_control();
        }
    } else if !messages.is_empty() {
        mark_transcript_breakpoint(&mut messages);
    }

    let max_tokens = request.max_output_tokens.unwrap_or(4096);
    let mut body = json!({
        "model": request.model,
        "messages": messages,
        "max_tokens": max_tokens,
        "stream": true,
    });
    if let Some((thinking, output_config)) = thinking_fields(&request.model, thinking, max_tokens) {
        body["thinking"] = thinking;
        if let Some(output_config) = output_config {
            body["output_config"] = output_config;
        }
    }
    // Three of the four breakpoints Anthropic allows. Cache order is tools -> system -> messages,
    // each marker closes the longest prefix that stops changing at that block, and only the write
    // at a marker is charged, so they cost nothing when they miss:
    //   1. the last tool definition — stable while the tool set is;
    //   2. the last host-authored system block — closes the stable system prefix and deliberately
    //      leaves the per-step blocks after it (retrieved memory, dialectic, code index) uncached;
    //   3. the newest block of the newest message — what makes a long session affordable, because
    //      the next step extends a prefix that is already in the cache instead of paying the
    //      input price for the whole transcript again.
    // The fourth slot stays free: every message position before the last one is a strict prefix of
    // marker 3, so a marker there would reach no content the last message's window does not. It
    // would only start to pay if one step appended more than the 20-block lookback window, which
    // would put a second marker on the message before the tail.
    if !system.is_empty() {
        if let Some(index) = host_end {
            system[index]["cache_control"] = cache_control();
        }
        body["system"] = json!(system);
    }
    if !request.tools.is_empty() {
        let mut tools: Vec<Value> = request
            .tools
            .iter()
            .map(|tool| {
                json!({
                    "name": crate::openai::wire_name(&tool.name),
                    "description": tool.description,
                    "input_schema": tool.schema,
                })
            })
            .collect();
        if let Some(last) = tools.last_mut() {
            last["cache_control"] = cache_control();
        }
        body["tools"] = json!(tools);
    }
    body
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ThinkingEffort;
    use crate::provider::ToolSpec;
    use vikram_contracts::{ImageSource, Message, ToolCallId, Trust};

    const ENDPOINT: &str = "https://api.anthropic.com/v1/messages";
    const MODEL: &str = "claude-sonnet-4-5";

    fn request(messages: Vec<Message>) -> CompletionRequest {
        CompletionRequest::new(MODEL, messages, Vec::new())
    }

    /// The body of a request from a provider with thinking switched off — the default for every
    /// test that is not about thinking.
    fn plain_body(request: &CompletionRequest) -> Value {
        build_request_body(request, ThinkingConfig::disabled())
    }

    fn tool_spec(name: &str) -> ToolSpec {
        ToolSpec {
            name: name.into(),
            description: "read a file".into(),
            schema: json!({"type": "object", "properties": {"path": {"type": "string"}}}),
        }
    }

    /// Feed SSE lines through the same parser `stream()` uses, keeping whatever it left in
    /// `pending`: an error, a half-assembled tool call, the usage counters.
    fn feed(pending: &mut StreamState, lines: &[&str]) -> Vec<ProviderEvent> {
        let mut events = Vec::new();
        for line in lines {
            if let Some(mut parsed) = parse_sse_line(line, pending) {
                events.append(&mut parsed);
            }
        }
        events
    }

    // ---- request body mapping -------------------------------------------------------------

    #[test]
    fn the_system_prompt_travels_in_the_top_level_system_field() {
        let mut request = request(vec![Message::system("be brief"), Message::user("hi")]);
        request.max_output_tokens = Some(1024);

        let body = plain_body(&request);

        assert_eq!(body["model"], json!(MODEL));
        assert_eq!(
            body["system"],
            json!([{
                "type": "text",
                "text": "be brief",
                "cache_control": {"type": "ephemeral"},
            }]),
            "the system prompt travels as blocks so a cache breakpoint can sit on the last one: \
             {body}"
        );
        assert_eq!(body["max_tokens"], json!(1024));
        assert_eq!(body["stream"], json!(true));
        assert_eq!(
            body["messages"],
            json!([{"role": "user", "content": [{
                "type": "text",
                "text": "hi",
                "cache_control": {"type": "ephemeral"},
            }]}]),
            "the system prompt must not appear as a message, and the newest block carries the \
             transcript's breakpoint: {body}"
        );
    }

    #[test]
    fn an_absent_system_prompt_is_left_out_and_max_tokens_is_always_present() {
        let body = plain_body(&request(vec![Message::user("hi")]));

        assert!(
            body.get("system").is_none(),
            "there is nothing to send, so no field at all: {body}"
        );
        assert_eq!(
            body["max_tokens"],
            json!(4096),
            "the Messages API requires max_tokens, so it can never be absent"
        );
    }

    #[test]
    fn consecutive_same_role_turns_merge_so_the_alternation_the_api_requires_holds() {
        let body = plain_body(&request(vec![
            Message::user("one"),
            Message::user("two"),
            Message::text(Role::Assistant, "three", Trust::Model),
            Message::user("four"),
        ]));

        assert_eq!(
            body["messages"],
            json!([
                {"role": "user", "content": [
                    {"type": "text", "text": "one"},
                    {"type": "text", "text": "two"},
                ]},
                {"role": "assistant", "content": [{"type": "text", "text": "three"}]},
                {"role": "user", "content": [{
                    "type": "text",
                    "text": "four",
                    "cache_control": {"type": "ephemeral"},
                }]},
            ]),
            "two user turns in a row are one message, not two"
        );
    }

    #[test]
    fn a_tool_call_and_its_result_become_tool_use_and_tool_result_blocks() {
        let call = ToolCall::new("fs.read", json!({"path": "a"}));
        let body = plain_body(&request(vec![
            Message::user("read a"),
            Message {
                role: Role::Assistant,
                blocks: vec![Block::ToolCall { call: call.clone() }],
            },
            Message::tool_result(call.id.clone(), "file body", true),
            Message::user("thanks"),
        ]));

        let messages = body["messages"].as_array().expect("a message list");
        assert_eq!(
            messages.len(),
            3,
            "a tool result is a user turn and merges with the user turn after it: {messages:?}"
        );
        assert_eq!(
            messages[1]["content"],
            json!([{
                "type": "tool_use",
                "id": call.id.as_str(),
                "name": "fs-_read",
                "input": {"path": "a"},
            }]),
            "the tool call keeps the id the API issued and the name the model was given"
        );
        assert_eq!(messages[2]["role"], json!("user"));
        assert_eq!(
            messages[2]["content"],
            json!([
                {"type": "tool_result", "tool_use_id": call.id.as_str(), "content": "file body"},
                {"type": "text", "text": "thanks", "cache_control": {"type": "ephemeral"}},
            ])
        );
    }

    #[test]
    fn tool_definitions_use_input_schema_and_endpoint_legal_names() {
        let mut request = request(vec![Message::user("hi")]);
        request.tools = vec![tool_spec("fs.read"), tool_spec("shell.run")];

        let body = plain_body(&request);
        let tools = body["tools"].as_array().expect("the tool list");

        // The definition itself is untouched by caching: same name, description and schema.
        assert_eq!(
            tools[0]["name"],
            json!("fs-_read"),
            "a dot is not legal in a tool name: {tools:?}"
        );
        assert_eq!(tools[0]["description"], json!("read a file"));
        assert_eq!(
            tools[0]["input_schema"],
            json!({"type": "object", "properties": {"path": {"type": "string"}}}),
            "the Messages API puts the schema under `input_schema`, with no `function` wrapper"
        );
        assert!(tools[0].get("function").is_none(), "{body}");
        assert!(
            tools[0].get("cache_control").is_none(),
            "only the last definition carries the breakpoint: {tools:?}"
        );
        assert_eq!(
            tools[1]["cache_control"],
            json!({"type": "ephemeral"}),
            "the last definition is where the prefix ends: {tools:?}"
        );
        assert_eq!(tools[1]["name"], json!("shell-_run"));
        assert_eq!(
            tools[1]["input_schema"],
            json!({"type": "object", "properties": {"path": {"type": "string"}}}),
        );
    }

    #[test]
    fn a_request_without_tools_carries_no_tools_field() {
        let body = plain_body(&request(vec![Message::user("hi")]));

        assert!(body.get("tools").is_none(), "{body}");
    }

    /// Three breakpoints, in the three places that pay: the last tool definition, the last
    /// host-authored system block, and the newest block of the transcript. Per-turn context
    /// between the host block and the transcript is left unmarked on purpose — it changes every
    /// step, so a breakpoint there would buy a cache write and no read.
    #[test]
    fn anthropic_requests_mark_the_stable_prefix_as_cacheable() {
        let mut request = request(vec![
            Message::system("project instructions"),
            Message::text(Role::System, "the voice", Trust::Host),
            Message::text(Role::System, "the work contract", Trust::Host),
            Message::text(Role::System, "retrieved memory", Trust::External),
            Message::text(Role::System, "code index", Trust::External),
            Message::user("hi"),
        ]);
        request.tools = vec![tool_spec("fs.read"), tool_spec("shell.run")];

        let body = plain_body(&request);
        let system = body["system"].as_array().expect("system blocks");
        let tools = body["tools"].as_array().expect("tool definitions");

        let marked: Vec<usize> = system
            .iter()
            .enumerate()
            .filter(|(_, block)| block.get("cache_control").is_some())
            .map(|(index, _)| index)
            .collect();
        assert_eq!(
            marked,
            vec![2],
            "exactly one system block is marked, and it is the last host-authored one: {system:?}"
        );
        assert_eq!(
            system[2]["cache_control"],
            json!({"type": "ephemeral"}),
            "{system:?}"
        );
        assert!(
            tools[1].get("cache_control").is_some() && tools[0].get("cache_control").is_none(),
            "the last tool definition carries the breakpoint, the ones before it do not: {tools:?}"
        );

        let breakpoints = serde_json::to_string(&body)
            .expect("the body serializes")
            .matches("cache_control")
            .count();
        assert_eq!(
            breakpoints, 3,
            "three of the four allowed, never more: {breakpoints}"
        );
    }

    /// A host-trusted system message inside the transcript — a compaction summary, a worker
    /// brief — must not move the cache boundary. `prefix_len` says where the stable prefix ends;
    /// a `Trust::Host` block past it would pull the volatile suffix into the cached prefix and
    /// lose the system cache for the rest of the session.
    #[test]
    fn a_host_message_past_the_prefix_boundary_does_not_move_the_cache_breakpoint() {
        let mut request = request(vec![
            Message::system("stable prefix block"),
            Message::user("hi"),
            Message::text(Role::System, "compaction summary", Trust::Host),
            Message::text(Role::System, "retrieved memory", Trust::External),
        ]);
        request.prefix_len = 1;

        let body = plain_body(&request);
        let system = body["system"].as_array().expect("system blocks");
        let marked: Vec<usize> = system
            .iter()
            .enumerate()
            .filter(|(_, block)| block.get("cache_control").is_some())
            .map(|(index, _)| index)
            .collect();

        assert_eq!(
            marked,
            vec![0],
            "only the stable prefix block is marked; the transcript's host message is not: \
             {system:?}"
        );
    }

    /// Anthropic caches the prefix up to each breakpoint (`tools` -> `system` -> `messages`) and
    /// allows four block-level markers. Without one on the transcript every step re-bills the
    /// whole conversation at the input price instead of reading it back at a tenth, so the marker
    /// has to land on the newest block of the newest message.
    #[test]
    fn the_transcript_breakpoint_lands_on_the_newest_block_of_the_newest_message() {
        let mut request = request(vec![
            Message::system("project instructions"),
            Message::user("build the context engine"),
            Message::text(Role::Assistant, "on it", Trust::Model),
            Message::user("now fix the fold"),
        ]);
        request.tools = vec![tool_spec("fs.read")];

        let body = plain_body(&request);
        let messages = body["messages"].as_array().expect("messages");
        assert_eq!(messages.len(), 3, "{body}");

        let mut marked: Vec<(usize, usize)> = Vec::new();
        for (index, message) in messages.iter().enumerate() {
            for (position, block) in message["content"]
                .as_array()
                .expect("content blocks")
                .iter()
                .enumerate()
            {
                if block.get("cache_control").is_some() {
                    marked.push((index, position));
                }
            }
        }
        assert_eq!(
            marked,
            vec![(2, 0)],
            "exactly one breakpoint inside messages, on the last block of the last message: {body}"
        );
        assert_eq!(
            messages[2]["content"][0]["cache_control"],
            json!({"type": "ephemeral"}),
            "{body}"
        );

        let breakpoints = serde_json::to_string(&body)
            .expect("the body serializes")
            .matches("cache_control")
            .count();
        assert_eq!(
            breakpoints, 3,
            "the last tool, the last host system block and the last message: {body}"
        );
    }

    /// A step ends on a tool result more often than on prose, and there the last message is a
    /// user turn whose only block is the result.
    #[test]
    fn a_tool_result_turn_carries_the_transcript_breakpoint() {
        let call = vikram_contracts::ToolCall::new("fs.read", json!({"path": "a.rs"}));
        let id = call.id.clone();
        let body = plain_body(&request(vec![
            Message::user("read it"),
            Message {
                role: Role::Assistant,
                blocks: vec![Block::ToolCall { call }],
            },
            Message::tool_result(id, "fn main() {}", true),
        ]));

        let messages = body["messages"].as_array().expect("messages");
        let last = messages.last().expect("a last message");
        assert_eq!(last["role"], json!("user"), "a tool result is a user turn");
        let blocks = last["content"].as_array().expect("content blocks");
        assert_eq!(blocks.len(), 1, "{body}");
        assert_eq!(blocks[0]["type"], json!("tool_result"), "{body}");
        assert_eq!(
            blocks[0]["cache_control"],
            json!({"type": "ephemeral"}),
            "the newest block of the newest message is the tool result: {body}"
        );
        let breakpoints = serde_json::to_string(&body)
            .expect("the body serializes")
            .matches("cache_control")
            .count();
        assert_eq!(
            breakpoints, 1,
            "this request has neither tools nor a host system block: {body}"
        );
    }

    /// The API will not cache a thinking block directly, so the marker walks back to the newest
    /// block that can carry it rather than turning the request into a 400.
    #[test]
    fn a_thought_block_is_never_the_transcript_breakpoint() {
        let body = plain_body(&request(vec![
            Message::user("hi"),
            Message {
                role: Role::Assistant,
                blocks: vec![Block::Reasoning {
                    text: "weighing it".into(),
                    trust: Trust::Model,
                    signature: Some("sig".into()),
                }],
            },
        ]));

        let messages = body["messages"].as_array().expect("messages");
        let thought = &messages[1]["content"][0];
        assert_eq!(thought["type"], json!("thinking"), "{body}");
        assert!(
            thought.get("cache_control").is_none(),
            "a thought block cannot be a cache boundary: {body}"
        );
        assert_eq!(
            messages[0]["content"][0]["cache_control"],
            json!({"type": "ephemeral"}),
            "the fallback is the newest block that can carry the marker: {body}"
        );
    }

    #[test]
    fn a_request_with_no_transcript_puts_no_breakpoint_in_messages() {
        let body = plain_body(&request(vec![Message::system("be brief")]));

        assert_eq!(body["messages"], json!([]), "{body}");
        assert!(
            !serde_json::to_string(&body["messages"])
                .expect("the field serializes")
                .contains("cache_control"),
            "there is no block to mark: {body}"
        );
    }

    /// A request with no host-authored system block has nothing stable to cache, so it must not
    /// claim a breakpoint it cannot honour.
    #[test]
    fn a_request_with_only_external_system_text_marks_no_system_block() {
        let body = plain_body(&request(vec![
            Message::text(Role::System, "a scraped page", Trust::External),
            Message::user("hi"),
        ]));

        assert!(
            body["system"][0].get("cache_control").is_none(),
            "external context is per-turn and is not a cache boundary: {}",
            body["system"]
        );
    }

    #[test]
    fn images_use_the_anthropic_source_shapes() {
        let body = plain_body(&request(vec![Message::user_with_images(
            "describe",
            vec![
                ImageSource::url("https://x/y.png"),
                ImageSource::data("image/jpeg", "AAAA"),
            ],
        )]));

        assert_eq!(
            body["messages"][0]["content"],
            json!([
                {"type": "text", "text": "describe"},
                {"type": "image", "source": {"type": "url", "url": "https://x/y.png"}},
                {
                    "type": "image",
                    "source": {"type": "base64", "media_type": "image/jpeg", "data": "AAAA"},
                    "cache_control": {"type": "ephemeral"},
                },
            ])
        );
    }

    #[test]
    fn empty_text_and_reasoning_blocks_never_reach_the_wire() {
        let body = plain_body(&request(vec![
            Message::user("real"),
            Message::text(Role::User, "", Trust::User),
            Message {
                role: Role::Assistant,
                blocks: vec![Block::Reasoning {
                    text: "scratchpad".into(),
                    trust: Trust::Model,
                    signature: None,
                }],
            },
        ]));

        assert_eq!(
            body["messages"],
            json!([{"role": "user", "content": [{
                "type": "text",
                "text": "real",
                "cache_control": {"type": "ephemeral"},
            }]}]),
            "an empty turn carries nothing, and unsigned reasoning is not re-sent as instruction text"
        );
    }

    #[test]
    fn a_signed_thought_is_replayed_as_a_thinking_block_before_the_answer() {
        let call = ToolCall::new("fs.read", json!({"path": "a"}));
        let body = plain_body(&request(vec![Message {
            role: Role::Assistant,
            blocks: vec![
                Block::Reasoning {
                    text: "weighing the options".into(),
                    trust: Trust::Model,
                    signature: Some("sig-abc".into()),
                },
                Block::Text {
                    text: "the answer".into(),
                    trust: Trust::Model,
                },
                Block::ToolCall { call },
            ],
        }]));

        assert_eq!(
            body["messages"][0]["content"][0],
            json!({"type": "thinking", "thinking": "weighing the options", "signature": "sig-abc"}),
            "an unsigned thought is an HTTP 400, so the signature must ride along: {body}"
        );
        assert_eq!(
            body["messages"][0]["content"][1],
            json!({"type": "text", "text": "the answer"}),
            "the signed thought precedes the prose of its turn: {body}"
        );
        assert_eq!(
            body["messages"][0]["content"][2]["type"],
            json!("tool_use"),
            "and it precedes the tool calls too: {body}"
        );
    }

    #[test]
    fn a_signed_thought_in_a_foreign_role_is_still_not_replayed() {
        let body = plain_body(&request(vec![Message {
            role: Role::User,
            blocks: vec![Block::Reasoning {
                text: "a thought pasted into a user turn".into(),
                trust: Trust::External,
                signature: Some("sig-abc".into()),
            }],
        }]));

        assert_eq!(
            body["messages"],
            json!([]),
            "a thinking block is only legal on the assistant turn that produced it: {body}"
        );
    }

    #[test]
    fn the_body_carries_exactly_the_messages_api_fields_and_invents_no_sampling_knobs() {
        let mut request = request(vec![Message::system("s"), Message::user("u")]);
        request.tools = vec![tool_spec("fs.read")];

        let body = plain_body(&request);

        let mut keys: Vec<&str> = body
            .as_object()
            .expect("a json object")
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            [
                "max_tokens",
                "messages",
                "model",
                "stream",
                "system",
                "tools"
            ],
            "`CompletionRequest` carries no temperature, stop sequences or thinking config, and the \
             provider must not invent defaults for them"
        );
    }

    #[test]
    fn a_supported_model_is_asked_to_think_for_the_configured_budget() {
        let body = build_request_body(
            &request(vec![Message::user("hi")]),
            ThinkingConfig::for_budget(2_048),
        );

        assert_eq!(
            body["thinking"],
            json!({"type": "enabled", "budget_tokens": 2_048}),
            "the model is asked to think, with the budget the operator chose: {body}"
        );
    }

    #[test]
    fn thinking_is_absent_when_it_is_switched_off() {
        let body = build_request_body(
            &request(vec![Message::user("hi")]),
            ThinkingConfig::disabled(),
        );

        assert!(
            body.get("thinking").is_none(),
            "a disabled setting sends no field at all: {body}"
        );
        assert!(body.get("output_config").is_none(), "{body}");
    }

    #[test]
    fn a_model_without_thinking_is_never_asked_for_it() {
        let mut request = request(vec![Message::user("hi")]);
        request.model = "claude-3-5-sonnet-20241022".into();

        let body = build_request_body(&request, ThinkingConfig::for_budget(2_048));

        assert!(
            body.get("thinking").is_none(),
            "a model that cannot think must not be handed a budget: {body}"
        );
    }

    #[test]
    fn a_budget_is_clamped_under_max_tokens_and_dropped_when_it_cannot_fit() {
        let mut request = request(vec![Message::user("hi")]);
        request.max_output_tokens = Some(1_500);
        let body = build_request_body(&request, ThinkingConfig::for_budget(8_192));
        assert_eq!(
            body["thinking"]["budget_tokens"],
            json!(1_499),
            "Anthropic rejects a budget that is not smaller than max_tokens: {body}"
        );

        request.max_output_tokens = Some(1_000);
        let body = build_request_body(&request, ThinkingConfig::for_budget(8_192));
        assert!(
            body.get("thinking").is_none(),
            "the 1024-token floor does not fit under 1000, so nothing is sent: {body}"
        );
    }

    #[test]
    fn an_adaptive_model_takes_a_type_and_an_effort_level_instead_of_a_budget() {
        let mut request = request(vec![Message::user("hi")]);
        request.model = "claude-sonnet-4-6".into();

        let body = build_request_body(
            &request,
            ThinkingConfig::for_budget(2_048).with_effort(ThinkingEffort::High),
        );

        assert_eq!(
            body["thinking"],
            json!({"type": "adaptive"}),
            "4.6 rejects `enabled` with a budget: {body}"
        );
        assert!(body["thinking"].get("budget_tokens").is_none(), "{body}");
        assert_eq!(body["output_config"], json!({"effort": "high"}));
    }

    #[test]
    fn an_adaptive_model_without_a_chosen_effort_sends_no_output_config() {
        let mut request = request(vec![Message::user("hi")]);
        request.model = "claude-opus-4-6".into();

        let body = build_request_body(&request, ThinkingConfig::for_budget(2_048));

        assert_eq!(body["thinking"], json!({"type": "adaptive"}));
        assert!(
            body.get("output_config").is_none(),
            "the server default is high; inventing a level would silently change it: {body}"
        );
    }

    #[test]
    fn a_text_answer_streams_as_deltas_and_finishes_with_the_reported_usage() {
        let mut pending = StreamState::default();
        let events = feed(
            &mut pending,
            &[
                "event: message_start",
                r#"data: {"type":"message_start","message":{"id":"msg_1","usage":{"input_tokens":25,"output_tokens":1}}}"#,
                "",
                "event: content_block_start",
                r#"data: {"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
                "event: content_block_delta",
                r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Hel"}}"#,
                r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"lo"}}"#,
                "event: content_block_stop",
                r#"data: {"type":"content_block_stop","index":0}"#,
                "event: message_delta",
                r#"data: {"type":"message_delta","delta":{"stop_reason":"end_turn","stop_sequence":null},"usage":{"output_tokens":7}}"#,
                "event: message_stop",
                r#"data: {"type":"message_stop"}"#,
                "",
            ],
        );

        assert_eq!(
            events,
            vec![
                ProviderEvent::TextDelta("Hel".into()),
                ProviderEvent::TextDelta("lo".into()),
                ProviderEvent::Finished {
                    stop_reason: Some(StopReason::EndTurn),
                    input_tokens: Some(25),
                    output_tokens: Some(7),
                },
            ]
        );
        assert!(pending.error.is_none(), "no failure was reported");
    }

    #[test]
    fn a_streamed_tool_use_assembles_its_partial_json_into_one_call() {
        let mut pending = StreamState::default();
        let events = feed(
            &mut pending,
            &[
                r#"data: {"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"toolu_01","name":"fs-_read","input":{}}}"#,
                r#"data: {"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"pa"}}"#,
                r#"data: {"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"th\":\"a\"}"}}"#,
                r#"data: {"type":"content_block_stop","index":1}"#,
                r#"data: {"type":"message_stop"}"#,
            ],
        );

        assert_eq!(events.len(), 2, "{events:?}");
        match &events[0] {
            ProviderEvent::ToolCall(call) => {
                assert_eq!(call.id, ToolCallId::new("toolu_01"));
                assert_eq!(
                    call.name, "fs.read",
                    "the wire name is decoded before the kernel sees it"
                );
                assert_eq!(call.arguments, json!({"path": "a"}));
            }
            other => panic!("expected one assembled tool call, got {other:?}"),
        }
        assert_eq!(
            events[1],
            ProviderEvent::Finished {
                stop_reason: None,
                input_tokens: None,
                output_tokens: None
            }
        );
        assert!(pending.tools.is_empty(), "the call is not emitted twice");
    }

    #[test]
    fn interleaved_tool_use_blocks_each_keep_their_own_arguments() {
        let mut pending = StreamState::default();
        let events = feed(
            &mut pending,
            &[
                r#"data: {"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"toolu_a","name":"fs-_read","input":{}}}"#,
                r#"data: {"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"toolu_b","name":"fs-_write","input":{}}}"#,
                r#"data: {"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"path\":\"b\""}}"#,
                r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"path\":\"a\""}}"#,
                r#"data: {"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"}"}}"#,
                r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"}"}}"#,
                r#"data: {"type":"content_block_stop","index":0}"#,
                r#"data: {"type":"content_block_stop","index":1}"#,
                r#"data: {"type":"message_stop"}"#,
            ],
        );

        let calls: Vec<&ToolCall> = events
            .iter()
            .filter_map(|event| match event {
                ProviderEvent::ToolCall(call) => Some(call),
                _ => None,
            })
            .collect();
        assert_eq!(calls.len(), 2, "{events:?}");
        assert_eq!(calls[0].id, ToolCallId::new("toolu_a"));
        assert_eq!(calls[0].name, "fs.read");
        assert_eq!(calls[0].arguments, json!({"path": "a"}));
        assert_eq!(calls[1].id, ToolCallId::new("toolu_b"));
        assert_eq!(calls[1].name, "fs.write");
        assert_eq!(calls[1].arguments, json!({"path": "b"}));
        assert!(pending.tools.is_empty(), "both calls were flushed");
    }

    #[test]
    fn thinking_blocks_surface_as_thinking_deltas_and_never_as_text() {
        let mut pending = StreamState::default();
        let events = feed(
            &mut pending,
            &[
                r#"data: {"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}"#,
                r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"weighing"}}"#,
                r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":""}}"#,
                r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"abc"}}"#,
                r#"data: {"type":"content_block_stop","index":0}"#,
                r#"data: {"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}}"#,
                r#"data: {"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"done"}}"#,
            ],
        );

        assert_eq!(
            events,
            vec![
                ProviderEvent::ThinkingDelta("weighing".into()),
                ProviderEvent::ThinkingSignature("abc".into()),
                ProviderEvent::TextDelta("done".into()),
            ],
            "an empty thought is not an event; the signature belongs to the thought, not the answer"
        );
    }

    #[test]
    fn a_streamed_thought_carries_the_signature_that_was_minted_for_it() {
        let mut pending = StreamState::default();
        let events = feed(
            &mut pending,
            &[
                r#"data: {"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}"#,
                r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"first half"}}"#,
                r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"sig-part-"}}"#,
                r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"abc"}}"#,
                r#"data: {"type":"content_block_stop","index":0}"#,
            ],
        );

        assert_eq!(
            events,
            vec![
                ProviderEvent::ThinkingDelta("first half".into()),
                ProviderEvent::ThinkingSignature("sig-part-abc".into()),
            ],
            "the signature fragments are one signature, emitted once, after the text they sign"
        );
        assert!(
            pending.signatures.is_empty(),
            "the signature is not emitted twice"
        );
    }

    #[test]
    fn a_signature_that_arrives_before_the_stream_ends_is_still_flushed() {
        let mut pending = StreamState::default();
        feed(
            &mut pending,
            &[
                r#"data: {"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}"#,
                r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"cut off"}}"#,
                r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"sig-xyz"}}"#,
            ],
        );

        let flushed = finish_pending(&mut pending);

        assert_eq!(
            flushed[0],
            ProviderEvent::ThinkingSignature("sig-xyz".into()),
            "an early disconnect must not lose the signature: {flushed:?}"
        );
    }

    #[test]
    fn a_frame_split_across_two_chunks_is_not_parsed_until_it_is_whole() {
        let mut pending = StreamState::default();
        let line = r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hi"}}"#;
        let (head, tail) = line.split_at(30);

        assert_eq!(
            parse_sse_line(head, &mut pending),
            None,
            "half an event must not be read as one"
        );
        // `stream()` joins the pieces in its buffer before parsing; the whole line then parses.
        assert_eq!(
            parse_sse_line(&format!("{head}{tail}"), &mut pending),
            Some(vec![ProviderEvent::TextDelta("hi".into())])
        );
    }

    #[test]
    fn malformed_and_unknown_frames_are_skipped_without_panicking() {
        let mut pending = StreamState::default();
        for line in [
            "data: not json at all",
            r#"data: {"type":"crystal_ball","index":0}"#,
            r#"data: {"type":"content_block_delta"}"#,
            r#"data: {"type":"content_block_start"}"#,
            r#"data: {"type":"content_block_delta","delta":{"type":"unknown_delta","text":"x"}}"#,
            r#"data: {"type":"content_block_delta","delta":"not an object"}"#,
            "data: {}",
            "event: ping",
            ": keep-alive comment",
            "data:",
            "",
        ] {
            let parsed = parse_sse_line(line, &mut pending);
            assert!(
                parsed.as_ref().is_none_or(Vec::is_empty),
                "{line} produced {parsed:?}"
            );
        }
        assert!(pending.error.is_none(), "none of these is a failure");
        assert!(pending.tools.is_empty(), "none of these starts a tool call");

        let events = feed(
            &mut pending,
            &[
                r#"data: {"type":"content_block_delta","delta":{"type":"text_delta","text":"still alive"}}"#,
            ],
        );
        assert_eq!(events, vec![ProviderEvent::TextDelta("still alive".into())]);
    }

    #[test]
    fn an_error_frame_becomes_a_provider_rejection_carrying_the_provider_text() {
        let mut pending = StreamState::default();
        let parsed = parse_sse_line(
            r#"data: {"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#,
            &mut pending,
        );

        assert_eq!(parsed, Some(Vec::new()), "an error frame emits no event");
        assert_eq!(
            pending.error.as_deref(),
            Some("Overloaded"),
            "the provider's own words are what the operator needs"
        );
    }

    #[test]
    fn an_error_frame_without_a_message_still_says_something() {
        let mut pending = StreamState::default();
        parse_sse_line(r#"data: {"type":"error","error":{}}"#, &mut pending);

        assert_eq!(pending.error.as_deref(), Some("provider error"));
    }

    #[test]
    fn a_stream_that_stops_mid_tool_call_flushes_the_call_before_finishing() {
        let mut pending = StreamState::default();
        feed(
            &mut pending,
            &[
                r#"data: {"type":"message_start","message":{"usage":{"input_tokens":11}}}"#,
                r#"data: {"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"toolu_9","name":"fs-_write","input":{}}}"#,
                r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"path\":"}}"#,
                r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"\"a\"}"}}"#,
            ],
        );

        let flushed = finish_pending(&mut pending);

        match &flushed[0] {
            ProviderEvent::ToolCall(call) => {
                assert_eq!(call.name, "fs.write");
                assert_eq!(call.arguments, json!({"path": "a"}));
            }
            other => panic!("a consumer that stops at Finished must not miss the call: {other:?}"),
        }
        assert_eq!(
            flushed[1],
            ProviderEvent::Finished {
                stop_reason: None,
                input_tokens: Some(11),
                output_tokens: None
            }
        );
        assert!(pending.tools.is_empty(), "the call is flushed once");
    }

    #[test]
    fn usage_is_reported_only_when_the_provider_reports_it() {
        let mut pending = StreamState::default();
        let events = feed(
            &mut pending,
            &[
                r#"data: {"type":"message_delta","delta":{"stop_reason":"end_turn"}}"#,
                r#"data: {"type":"message_stop"}"#,
            ],
        );

        assert_eq!(
            events,
            vec![ProviderEvent::Finished {
                stop_reason: Some(StopReason::EndTurn),
                input_tokens: None,
                output_tokens: None
            }],
            "a count the provider never sent is not invented"
        );
    }

    #[test]
    fn a_max_tokens_stop_is_announced_as_truncation_not_a_clean_finish() {
        let mut pending = StreamState::default();
        let events = feed(
            &mut pending,
            &[
                r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"half an ans"}}"#,
                r#"data: {"type":"message_delta","delta":{"stop_reason":"max_tokens"},"usage":{"output_tokens":4096}}"#,
                r#"data: {"type":"message_stop"}"#,
            ],
        );

        assert_eq!(events.len(), 3, "{events:?}");
        assert_eq!(events[0], ProviderEvent::TextDelta("half an ans".into()));
        match &events[1] {
            ProviderEvent::TextDelta(note) => {
                assert!(note.contains("max_tokens"), "the cut must be named: {note}")
            }
            other => panic!("truncation must surface before Finished, got {other:?}"),
        }
        assert_eq!(
            events[2],
            ProviderEvent::Finished {
                stop_reason: Some(StopReason::MaxTokens),
                input_tokens: None,
                output_tokens: Some(4096)
            }
        );
    }

    #[test]
    fn a_refusal_stop_is_announced_as_a_declined_answer() {
        let mut pending = StreamState::default();
        let events = feed(
            &mut pending,
            &[
                r#"data: {"type":"message_delta","delta":{"stop_reason":"refusal"}}"#,
                r#"data: {"type":"message_stop"}"#,
            ],
        );

        assert_eq!(events.len(), 2, "{events:?}");
        match &events[0] {
            ProviderEvent::TextDelta(note) => assert!(note.contains("refusal"), "{note}"),
            other => panic!("a refusal must not read as silence, got {other:?}"),
        }
        assert!(matches!(
            events[1],
            ProviderEvent::Finished {
                stop_reason: Some(StopReason::Refused),
                ..
            }
        ));
    }

    #[test]
    fn every_anthropic_stop_reason_maps_to_a_typed_stop_reason() {
        let cases = [
            ("end_turn", StopReason::EndTurn),
            ("max_tokens", StopReason::MaxTokens),
            ("stop_sequence", StopReason::StopSequence),
            ("tool_use", StopReason::ToolUse),
            ("refusal", StopReason::Refused),
            ("pause_turn", StopReason::Paused),
            ("error", StopReason::Error),
            (
                "some_future_reason",
                StopReason::Other("some_future_reason".to_owned()),
            ),
        ];
        for (wire, expected) in cases {
            assert_eq!(
                StopReason::from_anthropic_stop_reason(wire),
                expected,
                "`{wire}` must map to {expected:?}"
            );
        }
    }

    #[test]
    fn an_unknown_stop_reason_finishes_as_other_not_a_clean_end() {
        let mut pending = StreamState::default();
        let events = feed(
            &mut pending,
            &[
                r#"data: {"type":"message_delta","delta":{"stop_reason":"some_future_reason"}}"#,
                r#"data: {"type":"message_stop"}"#,
            ],
        );

        assert!(
            matches!(
            events.last(),
            Some(ProviderEvent::Finished {
                stop_reason: Some(StopReason::Other(reason)),
                ..
            }) if reason == "some_future_reason"),
            "{events:?}"
        );
    }

    #[test]
    fn a_truncation_seen_before_an_early_disconnect_is_still_announced() {
        let mut pending = StreamState::default();
        feed(
            &mut pending,
            &[r#"data: {"type":"message_delta","delta":{"stop_reason":"max_tokens"}}"#],
        );

        let flushed = finish_pending(&mut pending);

        assert!(
            matches!(&flushed[0], ProviderEvent::TextDelta(note) if note.contains("max_tokens")),
            "{flushed:?}"
        );
        assert!(matches!(
            flushed[1],
            ProviderEvent::Finished {
                stop_reason: Some(StopReason::MaxTokens),
                ..
            }
        ));
    }

    #[test]
    fn only_a_failed_tool_result_carries_is_error() {
        let call = ToolCall::new("fs.read", json!({"path": "a"}));
        let body = plain_body(&request(vec![
            Message::user("read a"),
            Message {
                role: Role::Assistant,
                blocks: vec![Block::ToolCall { call: call.clone() }],
            },
            Message::tool_result(call.id.clone(), "file body", true),
            Message::tool_result(ToolCallId::new("call_failed"), "no such file", false),
        ]));

        let messages = body["messages"].as_array().expect("a message list");
        let results = messages[2]["content"].as_array().expect("one user turn");
        assert_eq!(
            results[0],
            json!({
                "type": "tool_result",
                "tool_use_id": call.id.as_str(),
                "content": "file body",
            }),
            "a successful result must not be flagged as an error"
        );
        assert_eq!(
            results[1],
            json!({
                "type": "tool_result",
                "tool_use_id": "call_failed",
                "content": "no such file",
                "is_error": true,
                "cache_control": {"type": "ephemeral"},
            }),
            "a failed result must be marked so the model can tell it from output, and the newest \
             block is the transcript's breakpoint"
        );
    }

    #[test]
    fn invalid_tool_arguments_become_a_failed_call_the_kernel_answers() {
        let mut pending = StreamState::default();
        let events = feed(
            &mut pending,
            &[
                r#"data: {"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"t1","name":"fs-_read","input":{}}}"#,
                r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{not json"}}"#,
                r#"data: {"type":"content_block_stop","index":0}"#,
            ],
        );

        match events.first() {
            Some(ProviderEvent::ToolCallRejected { call, content }) => {
                assert_eq!(call.id, ToolCallId::new("t1"), "{events:?}");
                assert_eq!(call.name, "fs.read");
                assert!(content.contains("fs.read"), "names the tool: {content}");
                assert!(
                    content.contains("Re-issue"),
                    "tells the model what to do next: {content}"
                );
            }
            other => panic!("a malformed call is never replayed as assistant speech: {other:?}"),
        }
        assert!(
            events
                .iter()
                .all(|event| !matches!(event, ProviderEvent::TextDelta(_))),
            "the assistant must not be made to say what the kernel thought: {events:?}"
        );
    }

    #[test]
    fn a_start_block_input_is_used_when_no_deltas_arrive() {
        // The compat shape: the whole input rides on `content_block_start` and no
        // `input_json_delta` ever follows. Discarding it would run the tool with `{}`.
        let mut pending = StreamState::default();
        let events = feed(
            &mut pending,
            &[
                r#"data: {"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"t-seed","name":"fs-_read","input":{"path":"seeded"}}}"#,
                r#"data: {"type":"content_block_stop","index":0}"#,
            ],
        );
        match events.first() {
            Some(ProviderEvent::ToolCall(call)) => {
                assert_eq!(call.id, ToolCallId::new("t-seed"), "{events:?}");
                assert_eq!(call.arguments, json!({"path": "seeded"}), "{events:?}");
            }
            other => panic!("the seeded input must become the call: {other:?}"),
        }
        assert!(pending.start_inputs.is_empty(), "the seed is consumed once");

        // A whitespace-only delta carries no content, so the seed still wins.
        let mut pending = StreamState::default();
        let events = feed(
            &mut pending,
            &[
                r#"data: {"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"t-seed","name":"fs-_read","input":{"path":"seeded"}}}"#,
                r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"  "}}"#,
                r#"data: {"type":"content_block_stop","index":0}"#,
            ],
        );
        match events.first() {
            Some(ProviderEvent::ToolCall(call)) => {
                assert_eq!(call.arguments, json!({"path": "seeded"}), "{events:?}")
            }
            other => panic!("a blank delta must not displace the seed: {other:?}"),
        }

        // The early-disconnect flush takes the same precedence.
        let mut pending = StreamState::default();
        feed(
            &mut pending,
            &[
                r#"data: {"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"t-seed","name":"fs-_read","input":{"path":"seeded"}}}"#,
            ],
        );
        let flushed = finish_pending(&mut pending);
        match flushed.first() {
            Some(ProviderEvent::ToolCall(call)) => {
                assert_eq!(call.arguments, json!({"path": "seeded"}), "{flushed:?}")
            }
            other => panic!("the flushed call must carry the seed: {other:?}"),
        }
        assert!(
            pending.start_inputs.is_empty(),
            "the seed is not flushed twice"
        );
    }

    #[test]
    fn streamed_deltas_win_over_a_seeded_start_input_without_concatenating() {
        // A provider sending the full input at start AND streaming it again as deltas would
        // corrupt the call if both candidates were concatenated; the deltas are the stream's
        // final word.
        let mut pending = StreamState::default();
        let events = feed(
            &mut pending,
            &[
                r#"data: {"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"t-both","name":"fs-_read","input":{"path":"seeded","extra":1}}}"#,
                r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"path\":\"delta\"}"}}"#,
                r#"data: {"type":"content_block_stop","index":0}"#,
            ],
        );
        match events.first() {
            Some(ProviderEvent::ToolCall(call)) => {
                assert_eq!(
                    call.arguments,
                    json!({"path": "delta"}),
                    "exactly the delta candidate, no seed merged in: {events:?}"
                )
            }
            other => panic!("the delta candidate must win: {other:?}"),
        }
    }

    #[test]
    fn a_tool_use_with_no_input_anywhere_is_a_no_argument_call() {
        for start in [
            r#"data: {"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"t-empty","name":"fs-_read","input":{}}}"#,
            r#"data: {"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"t-empty","name":"fs-_read"}}"#,
            // A non-object start input is never seeded; only an object can be the fallback.
            r#"data: {"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"t-empty","name":"fs-_read","input":[1,2]}}"#,
        ] {
            let mut pending = StreamState::default();
            let events = feed(
                &mut pending,
                &[start, r#"data: {"type":"content_block_stop","index":0}"#],
            );
            match events.first() {
                Some(ProviderEvent::ToolCall(call)) => {
                    assert_eq!(call.arguments, json!({}), "start {start}: {events:?}")
                }
                other => panic!("an empty tool use is a no-arg call: {other:?}"),
            }
        }
    }

    #[test]
    fn non_object_streamed_arguments_are_rejected_as_not_a_json_object() {
        let mut pending = StreamState::default();
        let events = feed(
            &mut pending,
            &[
                r#"data: {"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"t-arr","name":"fs-_read","input":{}}}"#,
                r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"[1,2]"}}"#,
                r#"data: {"type":"content_block_stop","index":0}"#,
            ],
        );
        match events.first() {
            Some(ProviderEvent::ToolCallRejected { call, content }) => {
                assert_eq!(call.name, "fs.read", "{events:?}");
                assert_eq!(call.arguments, json!({}), "{events:?}");
                assert!(
                    content.contains("arguments must be a JSON object"),
                    "the rejection must say what shape was required: {content}"
                );
                assert!(content.contains("Re-issue"), "{content}");
            }
            other => panic!("array arguments must be rejected, got {other:?}"),
        }

        // The same shared rule covers the string and number shapes on this wire too.
        for delta in ["\"text\"", "42"] {
            let err = tool_arguments("fs.read", delta, "").expect_err("non-object");
            assert!(
                err.contains("arguments must be a JSON object"),
                "delta {delta}: {err}"
            );
        }

        // A non-object delta also displaces a seeded object: deltas are the final word, so
        // the call is rejected rather than silently run on the seed.
        let mut pending = StreamState::default();
        let events = feed(
            &mut pending,
            &[
                r#"data: {"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"t-arr","name":"fs-_read","input":{"path":"seeded"}}}"#,
                r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"[1,2]"}}"#,
                r#"data: {"type":"content_block_stop","index":0}"#,
            ],
        );
        match events.first() {
            Some(ProviderEvent::ToolCallRejected { content, .. }) => assert!(
                content.contains("arguments must be a JSON object"),
                "{content}"
            ),
            other => panic!("a non-object delta must not fall back to the seed: {other:?}"),
        }
    }

    // ---- error mapping --------------------------------------------------------------------

    #[test]
    fn every_refused_status_maps_to_the_variant_the_sibling_provider_uses() {
        let classify = |status: u16| {
            rejection(
                reqwest::StatusCode::from_u16(status).unwrap(),
                "nope",
                ENDPOINT,
            )
        };
        for status in [408, 429, 500, 502, 503, 529] {
            let err = classify(status);
            assert!(
                matches!(err, VikramError::ProviderTransient(_)),
                "{status} must be transient so it can fail over, got {err:?}"
            );
        }
        for status in [400, 401, 402, 403, 404, 422] {
            let err = classify(status);
            assert!(
                matches!(err, VikramError::ProviderRejected(_)),
                "{status} must be a final refusal, got {err:?}"
            );
        }
        let billing_429 = rejection(
            reqwest::StatusCode::from_u16(429).unwrap(),
            r#"{"error":{"message":"You exceeded your current quota"}}"#,
            ENDPOINT,
        );
        assert!(
            matches!(billing_429, VikramError::ProviderRejected(_)),
            "billing 429 must be rejected, got {billing_429:?}"
        );
    }

    #[test]
    fn a_credit_refusal_is_final_whatever_status_carries_it() {
        // Anthropic reports an unpaid account as a 400 whose message names the credit balance.
        let body = r#"{"type":"error","error":{"type":"invalid_request_error","message":"Your credit balance is too low to access the Anthropic API."}}"#;
        let err = rejection(reqwest::StatusCode::from_u16(400).unwrap(), body, ENDPOINT);

        assert!(
            matches!(err, VikramError::ProviderRejected(_)),
            "an account that cannot pay must not be retried: {err:?}"
        );
    }

    #[test]
    fn the_quota_phrases_the_sibling_classifier_knows_are_final_here_too() {
        // The classifier is shared with OpenAiProvider: "exceeded your current quota" and
        // "no credit" are billing refusals, not transient faults, on either provider.
        for body in [
            r#"{"message":"You exceeded your current quota"}"#,
            r#"{"message":"no credit remaining on this account"}"#,
        ] {
            let err = rejection(reqwest::StatusCode::from_u16(400).unwrap(), body, ENDPOINT);
            assert!(
                matches!(err, VikramError::ProviderRejected(_)),
                "{body} must be a final refusal, got {err:?}"
            );
        }
    }

    #[test]
    fn a_rejection_names_the_status_and_the_endpoint_and_bounds_the_body() {
        let err = rejection(
            reqwest::StatusCode::from_u16(401).unwrap(),
            &"x".repeat(4_000),
            ENDPOINT,
        );

        let text = err.to_string();
        assert!(text.contains("401"), "{text}");
        assert!(text.contains(ENDPOINT), "{text}");
        assert!(
            text.len() < 700,
            "a provider body must not flood the interface: {} chars",
            text.len()
        );
    }

    #[test]
    fn truncation_counts_characters_and_marks_the_cut() {
        assert_eq!(truncate("short", 240), "short");
        assert_eq!(truncate("widened", 3), "wid…");
        assert_eq!(
            truncate("éééé", 2),
            "éé…",
            "the limit is in characters, so a multi-byte body cannot be cut mid-character"
        );
    }

    // ---- a real socket, on loopback only --------------------------------------------------

    /// The byte index just past the blank line that ends an HTTP request head.
    fn head_end(buffer: &[u8]) -> Option<usize> {
        buffer
            .windows(4)
            .position(|window| window == b"\r\n\r\n")
            .map(|index| index + 4)
    }

    /// The `content-length` a request head declares, in bytes.
    fn content_length(head: &[u8]) -> usize {
        String::from_utf8_lossy(head)
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.trim()
                    .eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().ok())?
            })
            .unwrap_or(0)
    }

    /// One canned reply: a status line, a content type and the body, written in `body_pieces`
    /// one at a time so a frame can straddle two network reads.
    type Canned = (&'static str, &'static str, Vec<String>);

    /// One-shot-per-connection HTTP server on a loopback port: records the first request head,
    /// then answers every connection with the canned replies in order, repeating the last one.
    /// Retried requests each get their own connection, so a 503-then-200 sequence is expressible.
    /// Nothing here leaves the machine.
    async fn loopback_server_replies(
        replies: Vec<Canned>,
    ) -> (u16, tokio::sync::oneshot::Receiver<String>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind a loopback port");
        let port = listener.local_addr().expect("loopback address").port();
        let (tx, rx) = tokio::sync::oneshot::channel();
        let replies = std::sync::Arc::new(replies);

        tokio::spawn(async move {
            let mut record = Some(tx);
            let mut index = 0usize;
            loop {
                let (mut socket, _) = match listener.accept().await {
                    Ok(pair) => pair,
                    Err(_) => return,
                };
                let (status, content_type, body_pieces) =
                    replies[index.min(replies.len() - 1)].clone();
                index += 1;
                let recorded = record.take();
                tokio::spawn(async move {
                    let mut received = Vec::new();
                    let mut chunk = [0u8; 2048];
                    let head = loop {
                        let read = socket.read(&mut chunk).await.expect("read the request");
                        if read == 0 {
                            break String::new();
                        }
                        received.extend_from_slice(&chunk[..read]);
                        if let Some(end) = head_end(&received)
                            && received.len() >= end + content_length(&received[..end])
                        {
                            break String::from_utf8_lossy(&received[..end]).into_owned();
                        }
                    };
                    if let Some(tx) = recorded {
                        let _ = tx.send(head);
                    }

                    let length: usize = body_pieces.iter().map(String::len).sum();
                    let response_head = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n"
                    );
                    socket
                        .write_all(response_head.as_bytes())
                        .await
                        .expect("write the response head");
                    for piece in body_pieces {
                        socket
                            .write_all(piece.as_bytes())
                            .await
                            .expect("write a response piece");
                        socket.flush().await.expect("flush");
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                    let _ = socket.shutdown().await;
                });
            }
        });

        (port, rx)
    }

    async fn loopback_server(
        status: &'static str,
        content_type: &'static str,
        body_pieces: Vec<String>,
    ) -> (u16, tokio::sync::oneshot::Receiver<String>) {
        loopback_server_replies(vec![(status, content_type, body_pieces)]).await
    }

    /// Drain a provider stream, so an assertion can see the whole answer.
    async fn collect(
        mut stream: ProviderStream,
    ) -> Vec<std::result::Result<ProviderEvent, VikramError>> {
        use futures_util::StreamExt;

        let mut events = Vec::new();
        while let Some(item) = stream.next().await {
            events.push(item);
        }
        events
    }

    fn sse(lines: &[&str]) -> String {
        let mut document = String::new();
        for line in lines {
            document.push_str(line);
            document.push('\n');
        }
        document
    }

    const TEXT_ANSWER: &[&str] = &[
        "event: message_start",
        r#"data: {"type":"message_start","message":{"id":"msg_1","model":"claude-sonnet-4-5","usage":{"input_tokens":12,"output_tokens":1}}}"#,
        "",
        "event: content_block_start",
        r#"data: {"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
        "",
        "event: content_block_delta",
        r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Hello"}}"#,
        "",
        "event: content_block_delta",
        r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":", world"}}"#,
        "",
        "event: content_block_stop",
        r#"data: {"type":"content_block_stop","index":0}"#,
        "",
        "event: message_delta",
        r#"data: {"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":5}}"#,
        "",
        "event: message_stop",
        r#"data: {"type":"message_stop"}"#,
        "",
    ];

    #[tokio::test]
    async fn a_stream_over_loopback_emits_the_translated_events_and_the_api_headers() {
        let document = sse(TEXT_ANSWER);
        // Split inside a text delta: the provider's buffer has to reassemble the frame itself.
        let cut = document
            .find("\"Hello\"")
            .expect("the canned answer carries a text delta")
            + 2;
        let (port, recorded) = loopback_server(
            "200 OK",
            "text/event-stream",
            vec![document[..cut].to_owned(), document[cut..].to_owned()],
        )
        .await;

        let provider = AnthropicProvider::new(
            format!("http://127.0.0.1:{port}"),
            MODEL,
            "sk-ant-test",
            Some(200_000),
        );
        assert_eq!(
            provider.endpoint(),
            format!("http://127.0.0.1:{port}/v1/messages")
        );
        let stream = provider.stream(CompletionRequest::new(
            MODEL,
            vec![Message::system("be brief"), Message::user("say hi")],
            vec![tool_spec("fs.read")],
        ));

        let events = tokio::time::timeout(Duration::from_secs(10), collect(stream))
            .await
            .expect("the loopback server answers well inside the timeout");

        assert_eq!(
            events,
            vec![
                Ok(ProviderEvent::TextDelta("Hello".into())),
                Ok(ProviderEvent::TextDelta(", world".into())),
                Ok(ProviderEvent::Finished {
                    stop_reason: Some(StopReason::EndTurn),
                    input_tokens: Some(12),
                    output_tokens: Some(5),
                }),
            ],
            "a frame split across two reads must still become one delta"
        );

        let head = tokio::time::timeout(Duration::from_secs(5), recorded)
            .await
            .expect("the server recorded the request")
            .expect("the request head was sent");
        assert!(
            head.starts_with("POST /v1/messages "),
            "the Messages API lives at its own path: {head}"
        );
        let lower = head.to_lowercase();
        assert!(lower.contains("x-api-key: sk-ant-test"), "{head}");
        assert!(
            lower.contains("anthropic-version: 2023-06-01"),
            "the API version header is mandatory: {head}"
        );
        assert!(lower.contains("content-type: application/json"), "{head}");
        assert!(
            !lower.contains("authorization:"),
            "Anthropic wants `x-api-key`, not a bearer token: {head}"
        );
    }

    #[tokio::test]
    async fn an_error_frame_inside_a_live_stream_reaches_the_consumer_as_a_rejection() {
        let (port, _recorded) = loopback_server(
            "200 OK",
            "text/event-stream",
            vec![sse(&[
                r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"partial"}}"#,
                "",
                r#"data: {"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#,
                "",
            ])],
        )
        .await;
        let provider = AnthropicProvider::new(format!("http://127.0.0.1:{port}"), MODEL, "k", None);

        let events = tokio::time::timeout(
            Duration::from_secs(10),
            collect(provider.stream(request(vec![Message::user("hi")]))),
        )
        .await
        .expect("the loopback server answers inside the timeout");

        assert_eq!(events.len(), 2, "{events:?}");
        assert_eq!(events[0], Ok(ProviderEvent::TextDelta("partial".into())));
        match &events[1] {
            Err(VikramError::ProviderRejected(text)) => {
                assert!(text.contains("Overloaded"), "{text}")
            }
            other => panic!("a mid-stream failure must not read as a finished answer: {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_rate_limited_reply_is_retried_then_becomes_a_transient_over_the_wire() {
        let (port, _recorded) = loopback_server(
            "429 Too Many Requests",
            "application/json",
            vec![
                r#"{"type":"error","error":{"type":"rate_limit_error","message":"slow down"}}"#
                    .to_owned(),
            ],
        )
        .await;
        let provider = AnthropicProvider::new(format!("http://127.0.0.1:{port}"), MODEL, "k", None);

        let events = tokio::time::timeout(
            Duration::from_secs(15),
            collect(provider.stream(request(vec![Message::user("hi")]))),
        )
        .await
        .expect("the loopback server answers inside the timeout");

        assert_eq!(events.len(), 3, "{events:?}");
        for event in &events[..2] {
            match event {
                Ok(ProviderEvent::Retrying {
                    attempt, status, ..
                }) => {
                    assert_eq!(*status, 429, "the retry names the status that caused it");
                    assert!(*attempt <= 2, "{event:?}");
                }
                other => panic!("a retried 429 must announce itself first, got {other:?}"),
            }
        }
        // Exhausted retries stay transient, not rejected: a 429 is the endpoint's word for
        // "try elsewhere", and the endpoint chain fails over only on ProviderTransient.
        match &events[2] {
            Err(VikramError::ProviderTransient(text)) => {
                assert!(text.contains("429"), "{text}");
                assert!(text.contains("slow down"), "{text}");
            }
            other => panic!("expected a transient rate-limit error, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_transient_status_is_retried_and_the_answer_still_arrives() {
        let (port, _recorded) = loopback_server_replies(vec![
            (
                "503 Service Unavailable",
                "application/json",
                vec![r#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#
                    .to_owned()],
            ),
            ("200 OK", "text/event-stream", vec![sse(TEXT_ANSWER)]),
            ("200 OK", "text/event-stream", vec![sse(TEXT_ANSWER)]),
        ])
        .await;
        let provider = AnthropicProvider::new(format!("http://127.0.0.1:{port}"), MODEL, "k", None);

        let events = tokio::time::timeout(
            Duration::from_secs(15),
            collect(provider.stream(request(vec![Message::user("hi")]))),
        )
        .await
        .expect("the loopback server answers inside the timeout");

        match &events[0] {
            Ok(ProviderEvent::Retrying {
                attempt,
                of,
                wait_ms,
                status,
            }) => {
                assert_eq!((*attempt, *of, *status), (1, 3, 503), "{events:?}");
                assert!(*wait_ms > 0 && *wait_ms <= 10_000, "{events:?}");
            }
            other => panic!("the 503 must be announced as a retry, got {other:?}"),
        }
        assert!(
            matches!(&events[1], Ok(ProviderEvent::TextDelta(text)) if text == "Hello"),
            "the retried request streams the real answer: {events:?}"
        );
        assert!(
            matches!(events.last(), Some(Ok(ProviderEvent::Finished { .. }))),
            "the stream still finishes: {events:?}"
        );
    }

    #[tokio::test]
    async fn an_unreachable_port_is_a_typed_error_rather_than_a_hang() {
        // Bind a port, then release it: nothing is listening, and the refusal stays on loopback.
        let port = {
            let listener =
                std::net::TcpListener::bind("127.0.0.1:0").expect("bind a port to release");
            listener.local_addr().expect("loopback address").port()
        };
        let provider = AnthropicProvider::new(format!("http://127.0.0.1:{port}"), MODEL, "k", None);

        let events = tokio::time::timeout(
            Duration::from_secs(20),
            collect(provider.stream(request(vec![Message::user("hi")]))),
        )
        .await
        .expect("a refused connection must not hang the turn");

        assert!(events.len() >= 2, "{events:?}");
        assert!(
            events[..events.len() - 1]
                .iter()
                .all(|event| matches!(event, Ok(ProviderEvent::Retrying { status: 0, .. }))),
            "a dead connection is retried before it is reported: {events:?}"
        );
        match events.last() {
            Some(Err(VikramError::ProviderTransient(text))) => {
                assert!(text.contains(&format!("127.0.0.1:{port}")), "{text}");
                assert!(text.contains("cannot reach"), "{text}");
            }
            other => panic!("expected a transient provider error, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_final_sse_line_without_a_newline_is_still_parsed() {
        // The stream ends on `data: {"type":"message_stop"}` with no trailing newline: the line
        // loop never sees it, so the tail drain is the only thing that can close the answer.
        let mut document = sse(&[
            r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"tail"}}"#,
            "",
            r#"data: {"type":"message_stop"}"#,
        ]);
        document.pop();
        let (port, _recorded) =
            loopback_server("200 OK", "text/event-stream", vec![document]).await;
        let provider = AnthropicProvider::new(format!("http://127.0.0.1:{port}"), MODEL, "k", None);

        let events = tokio::time::timeout(
            Duration::from_secs(10),
            collect(provider.stream(request(vec![Message::user("hi")]))),
        )
        .await
        .expect("the loopback server answers inside the timeout");

        assert_eq!(
            events,
            vec![
                Ok(ProviderEvent::TextDelta("tail".into())),
                Ok(ProviderEvent::Finished {
                    stop_reason: None,
                    input_tokens: None,
                    output_tokens: None,
                }),
            ],
            "the unterminated final frame must still deliver its content and finish"
        );
    }

    // ---- from_config ----------------------------------------------------------------------

    /// A key name no other test and no operator's `.env` can have.
    fn unique_key_env(label: &str) -> String {
        format!("VIKRAM_ANTHROPIC_TEST_{}_{label}", std::process::id()).to_uppercase()
    }

    #[test]
    fn an_empty_model_builds_no_provider() {
        let name = unique_key_env("empty-model");
        unsafe { std::env::set_var(&name, "sk-ant-test") };
        let config = Config {
            model: "   ".into(),
            api_key_env: name.clone(),
            ..Config::default()
        };

        assert!(
            AnthropicProvider::from_config(&config).unwrap().is_none(),
            "a key without a model is not a configured provider"
        );
        unsafe { std::env::remove_var(&name) };
    }

    #[test]
    fn a_missing_key_builds_no_provider() {
        let name = unique_key_env("missing-key");
        unsafe { std::env::remove_var(&name) };
        let config = Config {
            model: MODEL.into(),
            api_key_env: name,
            ..Config::default()
        };

        assert!(AnthropicProvider::from_config(&config).unwrap().is_none());
    }

    #[test]
    fn a_blank_base_url_falls_back_to_the_public_endpoint_and_keeps_the_context_window() {
        let name = unique_key_env("blank-base-url");
        unsafe { std::env::set_var(&name, "sk-ant-test") };
        let config = Config {
            base_url: "   ".into(),
            model: MODEL.into(),
            api_key_env: name.clone(),
            context_window: Some(200_000),
            ..Config::default()
        };

        let provider = AnthropicProvider::from_config(&config)
            .unwrap()
            .expect("a model and a key build a provider");

        assert_eq!(provider.name(), "anthropic");
        assert_eq!(provider.model(), MODEL);
        assert_eq!(provider.endpoint(), ENDPOINT);
        assert_eq!(
            provider.context_window(),
            Some(200_000),
            "the window comes from configuration and is passed through untouched"
        );
        assert!(
            !format!("{provider:?}").contains("sk-ant-test"),
            "the key never appears in a debug rendering"
        );
        unsafe { std::env::remove_var(&name) };
    }

    #[test]
    fn a_trailing_slash_is_trimmed_from_the_base_url() {
        let provider = AnthropicProvider::new("https://api.anthropic.com///", MODEL, "k", None);

        assert_eq!(
            provider.endpoint(),
            ENDPOINT,
            "no double slash before the path"
        );
        assert_eq!(provider.context_window(), None);
    }

    #[test]
    fn a_config_without_a_context_window_reports_none_rather_than_a_guess() {
        let provider = AnthropicProvider::new("https://api.anthropic.com", MODEL, "k", None);

        assert_eq!(
            provider.context_window(),
            None,
            "inventing a window would corrupt the context metric"
        );
    }

    // ---- cache accounting ----------------------------------------------------------------

    fn provider() -> AnthropicProvider {
        AnthropicProvider::new("https://api.anthropic.com", MODEL, "k", None)
    }

    /// The Messages API prices the prompt in the `message_start` block, so that is where a cache
    /// hit or a cache write is decided. Without these two numbers the runtime can only claim
    /// caching works, never show it.
    #[test]
    fn cache_reads_and_writes_from_the_message_start_reach_the_recorded_usage() {
        let mut pending = StreamState::default();
        let events = feed(
            &mut pending,
            &[
                "event: message_start",
                r#"data: {"type":"message_start","message":{"id":"msg_1","usage":{"input_tokens":40,"output_tokens":1,"cache_read_input_tokens":9000,"cache_creation_input_tokens":60}}}"#,
                "event: message_delta",
                r#"data: {"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":7}}"#,
                "event: message_stop",
                r#"data: {"type":"message_stop"}"#,
            ],
        );
        assert_eq!(
            events.last(),
            Some(&ProviderEvent::Finished {
                stop_reason: Some(StopReason::EndTurn),
                input_tokens: Some(40),
                output_tokens: Some(7),
            }),
            "the finished event keeps the counts it always carried: {events:?}"
        );

        let provider = provider();
        record_when_finished(&provider.usage, &events, || pending.usage());
        let usage = provider
            .last_usage()
            .expect("the endpoint reported a usage block");

        assert_eq!(usage.cache_read_tokens, Some(9_000));
        assert_eq!(usage.cache_creation_tokens, Some(60));
        assert_eq!(
            usage.cached_prompt_tokens, None,
            "the Messages API has no `cached_tokens`; its reads are reported separately"
        );
        assert_eq!(
            usage.cache_hit_rate(),
            Some(9_000.0 / 9_100.0),
            "9000 reads out of 9000 read + 40 plain + 60 written"
        );
    }

    /// Some responses refine the counters after the first block. A later block that repeats them
    /// must not be dropped, and one that omits them must not erase what was already read.
    #[test]
    fn a_later_usage_update_can_carry_the_cache_counters() {
        let mut pending = StreamState::default();
        feed(
            &mut pending,
            &[
                r#"data: {"type":"message_start","message":{"usage":{"input_tokens":10}}}"#,
                r#"data: {"type":"message_delta","delta":{},"usage":{"output_tokens":5,"cache_read_input_tokens":500}}"#,
            ],
        );

        assert_eq!(pending.cache_read_tokens, Some(500));
        assert_eq!(
            pending.output_tokens,
            Some(5),
            "the output count from the same block is still read"
        );
        assert_eq!(
            pending.cache_creation_tokens, None,
            "a field the update omitted stays unknown rather than becoming zero"
        );
    }

    #[test]
    fn a_message_without_cache_fields_records_none_and_no_hit_rate() {
        let mut pending = StreamState::default();
        let events = feed(
            &mut pending,
            &[
                r#"data: {"type":"message_start","message":{"usage":{"input_tokens":25,"output_tokens":1}}}"#,
                r#"data: {"type":"message_stop"}"#,
            ],
        );

        let provider = provider();
        record_when_finished(&provider.usage, &events, || pending.usage());
        let usage = provider.last_usage().expect("a usage block was reported");

        assert_eq!(usage.cache_read_tokens, None);
        assert_eq!(usage.cache_creation_tokens, None);
        assert_eq!(usage.cached_prompt_tokens, None);
        assert_eq!(
            usage.cache_hit_rate(),
            None,
            "an endpoint that reported no cache figure did not report a 0% hit rate"
        );
        assert_eq!(usage.input_tokens, Some(25));
    }

    /// A stream that never sends `message_stop` is finished by the flush. That path is the one a
    /// dropped connection takes, so it must record the same numbers as a clean finish.
    #[test]
    fn a_flushed_stream_records_its_cache_numbers() {
        let mut pending = StreamState::default();
        feed(
            &mut pending,
            &[
                r#"data: {"type":"message_start","message":{"usage":{"input_tokens":100,"cache_read_input_tokens":300}}}"#,
            ],
        );

        let provider = provider();
        record_when_finished(
            &provider.usage,
            &[ProviderEvent::TextDelta("half an answer".into())],
            || pending.usage(),
        );
        assert_eq!(
            provider.last_usage(),
            None,
            "text alone is not a finished completion"
        );

        let flushed = finish_pending(&mut pending);
        record_when_finished(&provider.usage, &flushed, || pending.usage());
        let usage = provider
            .last_usage()
            .expect("the flush finished the completion");

        assert_eq!(usage.cache_read_tokens, Some(300));
        assert_eq!(usage.cache_hit_rate(), Some(0.75));
    }

    #[test]
    fn volatile_suffix_does_not_alter_system_or_steal_transcript_breakpoint() {
        let mut req_a = request(vec![
            Message::text(Role::System, "static prefix", Trust::Host),
            Message::user("hello"),
            Message::text(Role::System, "Date: 2026-12-09 12:00", Trust::External),
            Message::text(Role::System, "Git churn: 1 modified", Trust::External),
        ]);
        req_a.prefix_len = 1;

        let mut req_b = request(vec![
            Message::text(Role::System, "static prefix", Trust::Host),
            Message::user("hello"),
            Message::text(Role::System, "Date: 2026-12-09 12:01", Trust::External),
            Message::text(Role::System, "Git churn: 2 modified", Trust::External),
        ]);
        req_b.prefix_len = 1;

        let body_a = plain_body(&req_a);
        let body_b = plain_body(&req_b);

        assert_eq!(
            body_a["system"], body_b["system"],
            "volatile suffix must never alter body[\"system\"]"
        );
        assert_eq!(
            body_a["system"],
            json!([{
                "type": "text",
                "text": "static prefix",
                "cache_control": {"type": "ephemeral"},
            }])
        );
        let content_a = body_a["messages"][0]["content"]
            .as_array()
            .expect("user content blocks");
        assert_eq!(content_a.len(), 3, "{content_a:?}");
        assert_eq!(
            content_a[0]["cache_control"],
            json!({"type": "ephemeral"}),
            "transcript breakpoint stays on the stable user block before volatile suffix"
        );
        assert!(content_a[1].get("cache_control").is_none());
        assert!(content_a[2].get("cache_control").is_none());
        assert!(
            content_a[1]["text"]
                .as_str()
                .unwrap_or_default()
                .contains("Date: 2026-12-09 12:00")
        );
    }
}
