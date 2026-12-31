//! Canonical streaming LLM providers (`OpenAiProvider` and `AnthropicProvider`),
//! incremental SSE parsing, retry/overflow classification, and model routing.

pub mod anthropic;
pub mod cactus;
pub mod catalog;
pub mod openai;
pub mod param_breaker;
pub mod retry;
pub mod router;
pub mod sse;
pub mod tool_names;

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use vikram_loop::Provider;

pub use anthropic::{AnthropicConfig, AnthropicProvider, DEFAULT_ANTHROPIC_VERSION};
pub use cactus::{CactusConfig, CactusProvider, EnsureReadyFn};
pub use openai::{OpenAiConfig, OpenAiProvider};
pub use param_breaker::{
    OPTIONAL_PARAMS, UnsupportedParamCache, detect_rejected_params, is_param_rejection_error,
};
pub use retry::{
    HttpErrorClassification, RetryPolicy, classify_http_error, classify_http_response,
    extract_error_summary, is_context_overflow_message, is_policy_refusal_message,
    is_retryable_status, parse_retry_after,
};
pub use router::{
    FallbackPolicy, FallbackProvider, ModelRouter, RoutedProvider, SwappableProvider,
};
pub use sse::{SseEvent, SseFrame, SseParser};
pub use tool_names::ToolNameCodec;

pub const DEFAULT_OPENAI_BASE_URL: &str = "https://api.openai.com/v1";
pub const DEFAULT_OPENAI_MODEL: &str = "gpt-4o";
pub const DEFAULT_ANTHROPIC_BASE_URL: &str = "https://api.anthropic.com";
pub const DEFAULT_ANTHROPIC_MODEL: &str = "claude-sonnet-4-20250514";
pub const DEFAULT_NVIDIA_BASE_URL: &str = "https://integrate.api.nvidia.com/v1";
pub const DEFAULT_NVIDIA_MODEL: &str = "nvidia/nemotron-3.5-super-vl-120b-a12b";

/// Active provider entry discovered from `$VIKRAM_HOME/config.json` + `$VIKRAM_HOME/.env`
/// (defaulting to `~/.vikram/`).
#[derive(Clone, PartialEq, Eq)]
pub struct VikramHomeProvider {
    pub provider: String,
    pub provider_id: Option<String>,
    pub base_url: String,
    pub model: String,
    pub api_key_env: String,
    pub api_key: String,
    pub extra_headers: BTreeMap<String, String>,
    pub source: String,
}

impl fmt::Debug for VikramHomeProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VikramHomeProvider")
            .field("provider", &self.provider)
            .field("provider_id", &self.provider_id)
            .field("base_url", &self.base_url)
            .field("model", &self.model)
            .field("api_key_env", &self.api_key_env)
            .field(
                "api_key",
                &if self.api_key.is_empty() {
                    ""
                } else {
                    "[REDACTED]"
                },
            )
            .field("source", &self.source)
            .finish()
    }
}

/// Environment- and `$VIKRAM_HOME`-backed provider configuration
/// (`OPENAI_*`, `ANTHROPIC_*`, `NVIDIA_API_KEY`, and `$VIKRAM_HOME/config.json` + `.env`).
#[derive(Clone, PartialEq, Eq)]
pub struct ProviderEnvConfig {
    pub openai_api_key: Option<String>,
    pub openai_base_url: String,
    pub openai_model: String,
    pub anthropic_api_key: Option<String>,
    pub anthropic_base_url: String,
    pub anthropic_model: String,
    pub nvidia_api_key: Option<String>,
    pub nvidia_base_url: String,
    pub nvidia_model: String,
    pub active_home_provider: Option<VikramHomeProvider>,
}

impl fmt::Debug for ProviderEnvConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProviderEnvConfig")
            .field(
                "openai_api_key",
                &self.openai_api_key.as_ref().map(|_| "[REDACTED]"),
            )
            .field("openai_base_url", &self.openai_base_url)
            .field("openai_model", &self.openai_model)
            .field(
                "anthropic_api_key",
                &self.anthropic_api_key.as_ref().map(|_| "[REDACTED]"),
            )
            .field("anthropic_base_url", &self.anthropic_base_url)
            .field("anthropic_model", &self.anthropic_model)
            .field(
                "nvidia_api_key",
                &self.nvidia_api_key.as_ref().map(|_| "[REDACTED]"),
            )
            .field("nvidia_base_url", &self.nvidia_base_url)
            .field("nvidia_model", &self.nvidia_model)
            .field("active_home_provider", &self.active_home_provider)
            .finish()
    }
}

impl Default for ProviderEnvConfig {
    fn default() -> Self {
        Self {
            openai_api_key: None,
            openai_base_url: DEFAULT_OPENAI_BASE_URL.to_owned(),
            openai_model: DEFAULT_OPENAI_MODEL.to_owned(),
            anthropic_api_key: None,
            anthropic_base_url: DEFAULT_ANTHROPIC_BASE_URL.to_owned(),
            anthropic_model: DEFAULT_ANTHROPIC_MODEL.to_owned(),
            nvidia_api_key: None,
            nvidia_base_url: DEFAULT_NVIDIA_BASE_URL.to_owned(),
            nvidia_model: DEFAULT_NVIDIA_MODEL.to_owned(),
            active_home_provider: None,
        }
    }
}

/// Resolves `$VIKRAM_HOME` (or `~/.vikram` when unset).
pub fn vikram_home_dir() -> Option<PathBuf> {
    if let Some(home) = std::env::var_os("VIKRAM_HOME")
        && !home.is_empty()
    {
        return Some(PathBuf::from(home));
    }
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))?;
    if home.is_empty() {
        return None;
    }
    Some(PathBuf::from(home).join(".vikram"))
}

impl ProviderEnvConfig {
    /// Reads `OPENAI_*`, `ANTHROPIC_*`, `NVIDIA_*`, and `$VIKRAM_HOME/{config.json, .env}`.
    pub fn from_env() -> Self {
        Self::from_env_with_home(vikram_home_dir().as_deref())
    }

    /// Loads provider configuration from process environment plus a specific `vikram_home` dir.
    pub fn from_env_with_home(vikram_home: Option<&Path>) -> Self {
        let dot_env = vikram_home
            .map(|dir| read_dot_env_file(&dir.join(".env")))
            .unwrap_or_default();

        let openai_api_key =
            resolve_secret("OPENAI_API_KEY", &dot_env).map(|(value, _source)| value);
        let anthropic_api_key =
            resolve_secret("ANTHROPIC_API_KEY", &dot_env).map(|(value, _source)| value);
        let nvidia_api_key =
            resolve_secret("NVIDIA_API_KEY", &dot_env).map(|(value, _source)| value);

        let mut cfg = Self {
            openai_api_key,
            openai_base_url: read_non_empty_env("OPENAI_BASE_URL")
                .unwrap_or_else(|| DEFAULT_OPENAI_BASE_URL.to_owned()),
            openai_model: read_non_empty_env("OPENAI_MODEL")
                .unwrap_or_else(|| DEFAULT_OPENAI_MODEL.to_owned()),
            anthropic_api_key,
            anthropic_base_url: read_non_empty_env("ANTHROPIC_BASE_URL")
                .unwrap_or_else(|| DEFAULT_ANTHROPIC_BASE_URL.to_owned()),
            anthropic_model: read_non_empty_env("ANTHROPIC_MODEL")
                .unwrap_or_else(|| DEFAULT_ANTHROPIC_MODEL.to_owned()),
            nvidia_api_key,
            nvidia_base_url: read_non_empty_env("NVIDIA_BASE_URL")
                .unwrap_or_else(|| DEFAULT_NVIDIA_BASE_URL.to_owned()),
            nvidia_model: read_non_empty_env("NVIDIA_MODEL")
                .unwrap_or_else(|| DEFAULT_NVIDIA_MODEL.to_owned()),
            active_home_provider: None,
        };

        if let Some(home_dir) = vikram_home {
            cfg.active_home_provider = load_home_provider_config(home_dir, &dot_env);
        }

        cfg
    }

    pub fn openai_config(&self) -> Option<OpenAiConfig> {
        self.openai_api_key
            .as_ref()
            .map(|key| OpenAiConfig::new(key, &self.openai_base_url, &self.openai_model))
    }

    pub fn anthropic_config(&self) -> Option<AnthropicConfig> {
        self.anthropic_api_key
            .as_ref()
            .map(|key| AnthropicConfig::new(key, &self.anthropic_base_url, &self.anthropic_model))
    }

    pub fn nvidia_config(&self) -> Option<OpenAiConfig> {
        if let Some(active) = &self.active_home_provider
            && (active.base_url.contains("nvidia.com") || active.api_key_env == "NVIDIA_API_KEY")
        {
            let mut cfg = OpenAiConfig::new(&active.api_key, &active.base_url, &active.model);
            cfg.extra_headers = active.extra_headers.clone();
            return Some(cfg);
        }
        self.nvidia_api_key
            .as_ref()
            .map(|key| OpenAiConfig::new(key, &self.nvidia_base_url, &self.nvidia_model))
    }

    /// Builds a [`ModelRouter`] wired with `$VIKRAM_HOME` active provider, OpenAI, NVIDIA NIM,
    /// and Anthropic providers.
    pub fn build_router(&self) -> ModelRouter {
        let mut router = ModelRouter::new();
        if let Some(active) = &self.active_home_provider {
            let provider: Arc<dyn Provider> = if active.provider.eq_ignore_ascii_case("anthropic") {
                let mut cfg =
                    AnthropicConfig::new(&active.api_key, &active.base_url, &active.model);
                cfg.extra_headers = active.extra_headers.clone();
                Arc::new(AnthropicProvider::new(cfg))
            } else if active.provider.eq_ignore_ascii_case("cactus") {
                Arc::new(CactusProvider::new(CactusConfig::new(&active.model)))
            } else {
                let mut cfg = OpenAiConfig::new(&active.api_key, &active.base_url, &active.model);
                cfg.extra_headers = active.extra_headers.clone();
                Arc::new(OpenAiProvider::new(cfg))
            };
            router.register_named("active", Arc::clone(&provider));
            if let Some(pid) = &active.provider_id {
                router.register_named(pid.clone(), Arc::clone(&provider));
            }
            if active.base_url.contains("nvidia.com") || active.api_key_env == "NVIDIA_API_KEY" {
                router.register_named("nvidia", Arc::clone(&provider));
            }
            router.set_default(provider);
        }
        if let Some(cfg) = self.openai_config() {
            let provider: Arc<dyn Provider> = Arc::new(OpenAiProvider::new(cfg));
            router.register_named("openai", Arc::clone(&provider));
            for prefix in ["gpt-", "o1", "o3", "o4"] {
                router.register_prefix(prefix, Arc::clone(&provider));
            }
            if router.resolve("").is_none() {
                router.set_default(provider);
            }
        }
        if let Some(cfg) = self.nvidia_config() {
            let provider: Arc<dyn Provider> = Arc::new(OpenAiProvider::new(cfg));
            router.register_named("nvidia", Arc::clone(&provider));
            for prefix in ["nvidia/", "z-ai/", "meta/", "deepseek-ai/", "qwen/"] {
                router.register_prefix(prefix, Arc::clone(&provider));
            }
            if router.resolve("").is_none() {
                router.set_default(provider);
            }
        }
        if let Some(cfg) = self.anthropic_config() {
            let provider: Arc<dyn Provider> = Arc::new(AnthropicProvider::new(cfg));
            router.register_named("anthropic", Arc::clone(&provider));
            router.register_prefix("claude-", Arc::clone(&provider));
            if router.resolve("").is_none() {
                router.set_default(provider);
            }
        }
        router
    }
}

fn read_non_empty_env(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
}

pub(crate) fn read_dot_env_file(path: &Path) -> Vec<(String, String)> {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    let mut entries = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let Some((k, v)) = trimmed.split_once('=') else {
            continue;
        };
        let key = k.trim();
        let val = unquote_env_value(v.trim());
        if !key.is_empty() && !val.is_empty() {
            entries.push((key.to_owned(), val.to_owned()));
        }
    }
    entries
}

fn unquote_env_value(raw: &str) -> &str {
    if raw.len() >= 2
        && ((raw.starts_with('"') && raw.ends_with('"'))
            || (raw.starts_with('\'') && raw.ends_with('\'')))
    {
        &raw[1..raw.len() - 1]
    } else {
        raw
    }
}

pub(crate) fn resolve_secret(
    key_name: &str,
    dot_env: &[(String, String)],
) -> Option<(String, String)> {
    if let Some(val) = read_non_empty_env(key_name) {
        return Some((val, "env".to_owned()));
    }
    dot_env
        .iter()
        .find(|(k, _)| k == key_name)
        .map(|(_, v)| (v.clone(), "$VIKRAM_HOME/.env".to_owned()))
}

fn load_home_provider_config(
    home_dir: &Path,
    dot_env: &[(String, String)],
) -> Option<VikramHomeProvider> {
    let raw = std::fs::read_to_string(home_dir.join("config.json")).ok()?;
    let val: serde_json::Value = serde_json::from_str(&raw).ok()?;
    let provider = val
        .get("provider")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("openai")
        .to_owned();
    let provider_id = val
        .get("provider_id")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let base_url = val
        .get("base_url")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())?
        .to_owned();
    let model = val
        .get("model")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())?
        .to_owned();
    let raw_key_env = val
        .get("api_key_env")
        .and_then(|v| v.as_str())
        .map(str::trim);
    let is_local_endpoint = base_url.starts_with("http://")
        || base_url.starts_with("local://")
        || provider.eq_ignore_ascii_case("cactus");
    let api_key_env = match raw_key_env {
        Some("") if is_local_endpoint => String::new(),
        Some(non_empty) if !non_empty.is_empty() => non_empty.to_owned(),
        _ => "OPENAI_API_KEY".to_owned(),
    };
    let (api_key, source) = if api_key_env.is_empty() {
        (String::new(), "local".to_owned())
    } else {
        resolve_secret(&api_key_env, dot_env)?
    };
    let mut extra_headers = BTreeMap::new();
    if let Some(obj) = val.get("headers").and_then(|v| v.as_object()) {
        for (k, v) in obj {
            if let Some(s) = v.as_str() {
                extra_headers.insert(k.clone(), s.to_owned());
            }
        }
    }
    Some(VikramHomeProvider {
        provider,
        provider_id,
        base_url,
        model,
        api_key_env,
        api_key,
        extra_headers,
        source,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use futures_util::StreamExt;
    use reqwest::StatusCode;
    use serde_json::{Value, json};
    use std::collections::HashMap;
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};
    use tokio::sync::{Mutex, Notify};
    use tokio_util::sync::CancellationToken;
    use vikram_kernel::TokenUsage;
    use vikram_loop::{
        ChatMessage, CompletionRequest, ProviderError, ProviderEvent, ScriptedProvider,
        ScriptedResponse, StopReason, ToolCall, ToolSpec,
    };

    #[derive(Debug, Clone)]
    struct RecordedHttpRequest {
        request_line: String,
        headers: HashMap<String, String>,
        body: Value,
    }

    async fn read_http_request(stream: &mut TcpStream) -> RecordedHttpRequest {
        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];

        let header_end = loop {
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos;
            }
            let n = stream.read(&mut tmp).await.expect("read request headers");
            assert!(n > 0, "unexpected EOF while reading request headers");
            buf.extend_from_slice(&tmp[..n]);
        };

        let header_text = String::from_utf8_lossy(&buf[..header_end]).into_owned();
        let mut lines = header_text.split("\r\n");
        let request_line = lines.next().unwrap_or_default().to_owned();
        let mut headers = HashMap::new();
        let mut content_length = 0usize;
        for line in lines {
            if let Some((k, v)) = line.split_once(':') {
                let key = k.trim().to_ascii_lowercase();
                let val = v.trim().to_owned();
                if key == "content-length" {
                    content_length = val.parse().unwrap_or(0);
                }
                headers.insert(key, val);
            }
        }

        let body_start = header_end + 4;
        while buf.len() < body_start + content_length {
            let n = stream.read(&mut tmp).await.expect("read request body");
            assert!(n > 0, "unexpected EOF while reading request body");
            buf.extend_from_slice(&tmp[..n]);
        }

        let body_slice = &buf[body_start..body_start + content_length];
        let body = if body_slice.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(body_slice).expect("valid JSON request body")
        };

        RecordedHttpRequest {
            request_line,
            headers,
            body,
        }
    }

    fn sample_request() -> CompletionRequest {
        CompletionRequest {
            session_id: "ses-cache-42".to_owned(),
            prefix: vec![
                ChatMessage::system("L0 core instructions"),
                ChatMessage::system("L0 tool contract"),
            ],
            transcript: vec![ChatMessage::user("Read foo.rs")],
            volatile_suffix: vec![ChatMessage::user("[Volatile Reminder] check tests")],
            tools: vec![
                ToolSpec {
                    name: "read_file".to_owned(),
                    description: "Read a file".to_owned(),
                    input_schema: json!({
                        "type": "object",
                        "properties": { "path": { "type": "string" } },
                        "required": ["path"]
                    }),
                },
                ToolSpec {
                    name: "run_cmd".to_owned(),
                    description: "Run a command".to_owned(),
                    input_schema: json!({
                        "type": "object",
                        "properties": { "cmd": { "type": "string" } }
                    }),
                },
            ],
            max_output_tokens: 1024,
            reasoning: vikram_loop::ReasoningMode::default(),
        }
    }

    #[tokio::test]
    async fn openai_streams_text_thinking_tool_call_and_cached_usage() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let recorded_srv = Arc::clone(&recorded);

        let srv = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let req = read_http_request(&mut sock).await;
            recorded_srv.lock().await.push(req);

            let sse = concat!(
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"reasoning_content\":\"Let me check \"}}]}\n\n",
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"reasoning\":\"foo.rs.\"}}]}\n\n",
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Opening \"}}]}\n\n",
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"file.\"}}]}\n\n",
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"read_file\",\"arguments\":\"{\\\"path\\\":\"}}]}}]}\n\n",
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"\\\"foo.rs\\\"}\"}}]}}]}\n\n",
                "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
                "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":120,\"completion_tokens\":35,\"prompt_tokens_details\":{\"cached_tokens\":96,\"cache_creation_tokens\":4},\"completion_tokens_details\":{\"reasoning_tokens\":12}}}\n\n",
                "data: [DONE]\n\n"
            );

            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                sse.len(),
                sse
            );
            sock.write_all(response.as_bytes()).await.unwrap();
            sock.flush().await.unwrap();
        });

        let mut cfg = OpenAiConfig::new("sk-test-key", format!("http://{addr}/v1"), "gpt-4o");
        cfg.org_id = Some("org-vikram".to_owned());
        let provider = OpenAiProvider::new(cfg);

        let mut stream = provider
            .stream(sample_request(), CancellationToken::new())
            .await
            .expect("stream opens");

        let mut events = Vec::new();
        while let Some(item) = stream.next().await {
            events.push(item.expect("valid stream event"));
        }

        srv.await.unwrap();

        assert_eq!(
            events,
            vec![
                ProviderEvent::ThinkingDelta("Let me check ".to_owned()),
                ProviderEvent::ThinkingDelta("foo.rs.".to_owned()),
                ProviderEvent::TextDelta("Opening ".to_owned()),
                ProviderEvent::TextDelta("file.".to_owned()),
                ProviderEvent::ToolCallComplete(ToolCall {
                    id: "call_1".to_owned(),
                    name: "read_file".to_owned(),
                    arguments: json!({ "path": "foo.rs" }),
                }),
                ProviderEvent::Finished {
                    stop_reason: StopReason::ToolUse,
                    usage: TokenUsage {
                        input_tokens: 20,
                        output_tokens: 23,
                        reasoning_tokens: 12,
                        cache_read_tokens: 96,
                        cache_write_tokens: 4,
                    },
                },
            ]
        );

        let reqs = recorded.lock().await;
        assert_eq!(reqs.len(), 1);
        assert!(
            reqs[0]
                .request_line
                .starts_with("POST /v1/chat/completions ")
        );
        assert_eq!(
            reqs[0].headers.get("authorization").map(String::as_str),
            Some("Bearer sk-test-key")
        );
        assert_eq!(
            reqs[0]
                .headers
                .get("openai-organization")
                .map(String::as_str),
            Some("org-vikram")
        );
        let body = &reqs[0].body;
        assert_eq!(body["stream"], json!(true));
        assert_eq!(body["stream_options"]["include_usage"], json!(true));
        assert_eq!(body["prompt_cache_key"], json!("ses-cache-42"));
        assert_eq!(body["max_tokens"], json!(1024));
        let msgs = body["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 4);
        assert_eq!(msgs[0]["content"], json!("L0 core instructions"));
        assert_eq!(msgs[1]["content"], json!("L0 tool contract"));
        assert_eq!(msgs[2]["content"], json!("Read foo.rs"));
        assert_eq!(msgs[3]["content"], json!("[Volatile Reminder] check tests"));
    }

    #[tokio::test]
    async fn openai_retries_429_and_classifies_context_overflow() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let attempts = Arc::new(Mutex::new(0u32));
        let attempts_srv = Arc::clone(&attempts);

        let srv = tokio::spawn(async move {
            // Request 1 -> 429 with numeric Retry-After: 0
            // Request 2 -> 200 SSE stream
            // Request 3 -> 400 context_length_exceeded
            for idx in 0..3 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let _req = read_http_request(&mut sock).await;
                *attempts_srv.lock().await += 1;

                let raw = match idx {
                    0 => {
                        let body = r#"{"error":{"message":"rate limit hit"}}"#;
                        format!(
                            "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 0\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        )
                    }
                    1 => {
                        let sse = concat!(
                            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":2}}\n\n",
                            "data: [DONE]\n\n"
                        );
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            sse.len(),
                            sse
                        )
                    }
                    _ => {
                        let body = r#"{"error":{"code":"context_length_exceeded","message":"This model's maximum context length is 128000 tokens."}}"#;
                        format!(
                            "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        )
                    }
                };
                sock.write_all(raw.as_bytes()).await.unwrap();
                sock.flush().await.unwrap();
            }
        });

        let mut cfg = OpenAiConfig::new("sk-test", format!("http://{addr}/v1"), "gpt-4o");
        cfg.retry_policy = RetryPolicy {
            max_retries: 2,
            base_delay: Duration::from_millis(5),
            max_delay: Duration::from_millis(50),
            jitter: false,
        };
        let provider = OpenAiProvider::new(cfg);

        // Call 1: hits 429 then succeeds on retry.
        let mut stream = provider
            .stream(sample_request(), CancellationToken::new())
            .await
            .expect("429 should retry and succeed");
        let mut collected = Vec::new();
        while let Some(evt) = stream.next().await {
            collected.push(evt.unwrap());
        }
        assert_eq!(collected.len(), 2);
        assert_eq!(collected[0], ProviderEvent::TextDelta("ok".to_owned()));

        // Call 2: hits 400 context_length_exceeded -> ProviderError::ContextOverflow without retry.
        let err = match provider
            .stream(sample_request(), CancellationToken::new())
            .await
        {
            Ok(_) => panic!("context overflow must return Err"),
            Err(err) => err,
        };
        assert!(
            matches!(err, ProviderError::ContextOverflow(_)),
            "expected ContextOverflow, got {err:?}"
        );

        srv.await.unwrap();
        assert_eq!(*attempts.lock().await, 3);

        // Direct classification checks for 401, 413 prompt too long, 5xx, and 429.
        assert!(matches!(
            classify_http_error(StatusCode::UNAUTHORIZED, "bad key", None),
            ProviderError::Refused(_)
        ));
        assert!(matches!(
            classify_http_error(StatusCode::PAYLOAD_TOO_LARGE, "prompt is too long", None),
            ProviderError::ContextOverflow(_)
        ));
        assert!(matches!(
            classify_http_error(StatusCode::BAD_REQUEST, "too many tokens in prompt", None),
            ProviderError::ContextOverflow(_)
        ));
        let r429 = classify_http_response(StatusCode::TOO_MANY_REQUESTS, "slow down", Some("3"));
        assert!(r429.retryable);
        assert_eq!(r429.retry_after, Some(Duration::from_secs(3)));
        let r503 = classify_http_response(StatusCode::SERVICE_UNAVAILABLE, "overloaded", None);
        assert!(r503.retryable);
    }

    #[tokio::test]
    async fn anthropic_places_cache_control_only_on_l0_and_emits_tool_call_mid_stream() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let recorded_srv = Arc::clone(&recorded);
        let gate = Arc::new(Notify::new());
        let gate_srv = Arc::clone(&gate);

        let srv = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let req = read_http_request(&mut sock).await;
            recorded_srv.lock().await.push(req);

            let first_half = concat!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
                "event: message_start\n",
                "data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":50,\"cache_read_input_tokens\":400,\"cache_creation_input_tokens\":10,\"output_tokens\":1}}}\n\n",
                "event: content_block_start\n",
                "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\"}}\n\n",
                "event: content_block_delta\n",
                "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"Inspecting file...\"}}\n\n",
                "event: content_block_stop\n",
                "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
                "event: content_block_start\n",
                "data: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_01\",\"name\":\"read_file\",\"input\":{}}}\n\n",
                "event: content_block_delta\n",
                "data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"path\\\":\\\"src/lib.rs\\\"}\"}}\n\n",
                "event: content_block_stop\n",
                "data: {\"type\":\"content_block_stop\",\"index\":1}\n\n"
            );
            sock.write_all(first_half.as_bytes()).await.unwrap();
            sock.flush().await.unwrap();

            // Hold before sending message_delta/message_stop to prove ToolCallComplete arrives mid-stream.
            gate_srv.notified().await;

            let second_half = concat!(
                "event: content_block_start\n",
                "data: {\"type\":\"content_block_start\",\"index\":2,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
                "event: content_block_delta\n",
                "data: {\"type\":\"content_block_delta\",\"index\":2,\"delta\":{\"type\":\"text_delta\",\"text\":\"Done.\"}}\n\n",
                "event: content_block_stop\n",
                "data: {\"type\":\"content_block_stop\",\"index\":2}\n\n",
                "event: message_delta\n",
                "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":29,\"output_tokens_details\":{\"thinking_tokens\":9}}}\n\n",
                "event: message_stop\n",
                "data: {\"type\":\"message_stop\"}\n\n"
            );
            sock.write_all(second_half.as_bytes()).await.unwrap();
            sock.flush().await.unwrap();
        });

        let provider = AnthropicProvider::new(AnthropicConfig::new(
            "sk-ant-test",
            format!("http://{addr}"),
            "claude-sonnet-4-20250514",
        ));

        let mut stream = provider
            .stream(sample_request(), CancellationToken::new())
            .await
            .expect("anthropic stream opens");

        // Receive ThinkingDelta and ToolCallComplete BEFORE notifying the gate!
        let ev1 = stream.next().await.unwrap().unwrap();
        assert_eq!(
            ev1,
            ProviderEvent::ThinkingDelta("Inspecting file...".to_owned())
        );

        let ev2 = tokio::time::timeout(Duration::from_secs(2), stream.next())
            .await
            .expect("ToolCallComplete must arrive mid-stream without waiting for message_stop")
            .unwrap()
            .unwrap();
        assert_eq!(
            ev2,
            ProviderEvent::ToolCallComplete(ToolCall {
                id: "toolu_01".to_owned(),
                name: "read_file".to_owned(),
                arguments: json!({ "path": "src/lib.rs" }),
            })
        );

        // Now release message_delta and message_stop.
        gate.notify_one();

        let ev3 = stream.next().await.unwrap().unwrap();
        assert_eq!(ev3, ProviderEvent::TextDelta("Done.".to_owned()));

        let ev4 = stream.next().await.unwrap().unwrap();
        assert_eq!(
            ev4,
            ProviderEvent::Finished {
                stop_reason: StopReason::ToolUse,
                usage: TokenUsage {
                    input_tokens: 50,
                    output_tokens: 20,
                    reasoning_tokens: 9,
                    cache_read_tokens: 400,
                    cache_write_tokens: 10,
                },
            }
        );
        assert!(stream.next().await.is_none());

        srv.await.unwrap();

        let reqs = recorded.lock().await;
        assert!(reqs[0].request_line.starts_with("POST /v1/messages "));
        assert_eq!(
            reqs[0].headers.get("x-api-key").map(String::as_str),
            Some("sk-ant-test")
        );
        assert_eq!(
            reqs[0].headers.get("anthropic-version").map(String::as_str),
            Some(DEFAULT_ANTHROPIC_VERSION)
        );

        let body = &reqs[0].body;
        let system = body["system"].as_array().unwrap();
        assert_eq!(system.len(), 2);
        assert!(system[0].get("cache_control").is_none());
        assert_eq!(system[1]["cache_control"], json!({ "type": "ephemeral" }));
        assert_eq!(system[1]["text"], json!("L0 tool contract"));

        // Volatile suffix must NOT appear in system; transcript tail gets cache_control while volatile_suffix stays uncached.
        let messages = body["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 1); // Two consecutive user messages merged cleanly
        let content_blocks = messages[0]["content"].as_array().unwrap();
        assert_eq!(content_blocks[0]["text"], json!("Read foo.rs"));
        assert_eq!(
            content_blocks[0]["cache_control"],
            json!({ "type": "ephemeral" })
        );
        assert_eq!(
            content_blocks[1]["text"],
            json!("[Volatile Reminder] check tests")
        );
        assert!(content_blocks[1].get("cache_control").is_none());

        let tools = body["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 2);
        assert!(tools[0].get("cache_control").is_none());
        assert_eq!(tools[1]["cache_control"], json!({ "type": "ephemeral" }));
    }

    #[test]
    fn sse_parser_handles_split_chunks_crlf_and_done() {
        let mut parser = SseParser::new();

        // Split across CRLF boundary (\r | \n), multi-line data, comment, and [DONE].
        let chunks = [
            Bytes::from_static(b": keepalive comment\r"),
            Bytes::from_static(b"\nevent: content_block_delta\r\n"),
            Bytes::from_static(b"id: 7\r\n"),
            Bytes::from_static(b"data: line one\r\n"),
            Bytes::from_static(b"data: line "),
            Bytes::from_static(b"two\r\n\r"),
            Bytes::from_static(b"\ndata: {\"ok\":true}\n\ndata: [DO"),
            Bytes::from_static(b"NE]\n\n"),
        ];

        let mut frames = Vec::new();
        for chunk in chunks {
            frames.extend(parser.feed(chunk));
        }
        frames.extend(parser.finish());

        assert_eq!(
            frames,
            vec![
                SseFrame::Event(SseEvent {
                    event: Some("content_block_delta".to_owned()),
                    data: "line one\nline two".to_owned(),
                    id: Some("7".to_owned()),
                }),
                SseFrame::Event(SseEvent {
                    event: None,
                    data: "{\"ok\":true}".to_owned(),
                    id: Some("7".to_owned()),
                }),
                SseFrame::Done,
            ]
        );
    }

    #[tokio::test]
    async fn model_router_dispatches_and_falls_back() {
        let openai_script = Arc::new(ScriptedProvider::new(vec![ScriptedResponse::events(vec![
            ProviderEvent::TextDelta("from-openai".to_owned()),
            ProviderEvent::Finished {
                stop_reason: StopReason::EndTurn,
                usage: TokenUsage::default(),
            },
        ])]));
        let anthropic_script =
            Arc::new(ScriptedProvider::new(vec![ScriptedResponse::events(vec![
                ProviderEvent::TextDelta("from-anthropic".to_owned()),
                ProviderEvent::Finished {
                    stop_reason: StopReason::EndTurn,
                    usage: TokenUsage::default(),
                },
            ])]));
        let fallback_default =
            Arc::new(ScriptedProvider::new(vec![ScriptedResponse::events(vec![
                ProviderEvent::TextDelta("from-default".to_owned()),
                ProviderEvent::Finished {
                    stop_reason: StopReason::EndTurn,
                    usage: TokenUsage::default(),
                },
            ])]));

        let mut router = ModelRouter::new().with_default(fallback_default);
        router.register_named("primary-anthropic", anthropic_script.clone());
        router.register_prefix("gpt-", openai_script.clone());
        router.register_prefix("claude-", anthropic_script.clone());

        let mut s1 = router
            .stream_for("gpt-4o-mini", sample_request(), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(
            s1.next().await.unwrap().unwrap(),
            ProviderEvent::TextDelta("from-openai".to_owned())
        );

        let mut s2 = router
            .stream_for(
                "primary-anthropic",
                sample_request(),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(
            s2.next().await.unwrap().unwrap(),
            ProviderEvent::TextDelta("from-anthropic".to_owned())
        );

        let mut s3 = router
            .stream(sample_request(), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(
            s3.next().await.unwrap().unwrap(),
            ProviderEvent::TextDelta("from-default".to_owned())
        );

        // FallbackProvider: primary returns 429/Stream error, secondary succeeds.
        let primary_fail = Arc::new(ScriptedProvider::new(vec![ScriptedResponse::error(
            ProviderError::Stream("HTTP 429 rate limited".to_owned()),
        )]));
        let secondary_ok = Arc::new(ScriptedProvider::new(vec![ScriptedResponse::events(vec![
            ProviderEvent::TextDelta("recovered".to_owned()),
            ProviderEvent::Finished {
                stop_reason: StopReason::EndTurn,
                usage: TokenUsage::default(),
            },
        ])]));
        let fallback = FallbackProvider::new(vec![primary_fail, secondary_ok]);

        let mut sf = fallback
            .stream(sample_request(), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(
            sf.next().await.unwrap().unwrap(),
            ProviderEvent::TextDelta("recovered".to_owned())
        );

        // FallbackProvider must NOT fall back on Refused unless policy enables it.
        let refused = Arc::new(ScriptedProvider::new(vec![ScriptedResponse::error(
            ProviderError::Refused("HTTP 401 unauthorized".to_owned()),
        )]));
        let backup = Arc::new(ScriptedProvider::new(vec![ScriptedResponse::events(vec![
            ProviderEvent::TextDelta("should-not-run".to_owned()),
        ])]));
        let strict_fallback = FallbackProvider::new(vec![refused.clone(), backup.clone()]);
        let err = match strict_fallback
            .stream(sample_request(), CancellationToken::new())
            .await
        {
            Ok(_) => panic!("Refused should not fall back under default policy"),
            Err(err) => err,
        };
        assert!(matches!(err, ProviderError::Refused(_)));
        assert_eq!(backup.recorded_requests().len(), 0);

        // With `on_refused = true`, FallbackProvider recovers cleanly.
        let permissive_fallback = FallbackProvider::new(vec![refused, backup.clone()])
            .with_policy(FallbackPolicy::default().with_refused(true));
        let mut sp = permissive_fallback
            .stream(sample_request(), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(
            sp.next().await.unwrap().unwrap(),
            ProviderEvent::TextDelta("should-not-run".to_owned())
        );
    }

    #[tokio::test]
    async fn openai_cancels_cleanly_while_mid_stream() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let gate = Arc::new(Notify::new());
        let gate_srv = Arc::clone(&gate);

        let srv = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let _req = read_http_request(&mut sock).await;

            // Emit an initial delta and partial tool delta, then stall before finish_reason.
            let chunk1 = concat!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Working\"}}]}\n\n",
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c0\",\"function\":{\"name\":\"read_file\",\"arguments\":\"{\\\"path\\\":\"}}]}}]}\n\n"
            );
            sock.write_all(chunk1.as_bytes()).await.unwrap();
            sock.flush().await.unwrap();

            // Wait indefinitely until dropped/cancelled.
            gate_srv.notified().await;
        });

        let provider = OpenAiProvider::new(OpenAiConfig::new(
            "sk-test",
            format!("http://{addr}/v1"),
            "gpt-4o",
        ));

        let cancel = CancellationToken::new();
        let mut stream = provider
            .stream(sample_request(), cancel.clone())
            .await
            .unwrap();

        let first = tokio::time::timeout(Duration::from_secs(2), stream.next())
            .await
            .expect("initial text delta arrives immediately")
            .unwrap()
            .unwrap();
        assert_eq!(first, ProviderEvent::TextDelta("Working".to_owned()));

        // Cancel immediately without waiting for the stalled server.
        cancel.cancel();
        let cancelled = tokio::time::timeout(Duration::from_millis(250), stream.next())
            .await
            .expect("cancellation must wake stream immediately")
            .unwrap();
        assert!(matches!(cancelled, Err(ProviderError::Cancelled)));

        gate.notify_one();
        srv.await.unwrap();
    }

    #[test]
    fn extract_error_summary_truncates_multibyte_utf8_across_byte_512() {
        // 4-byte emoji spanning bytes 510..514, 2-byte char spanning 511..513,
        // and 3-byte char spanning 510..513.
        for prefix_len in [509usize, 510, 511] {
            for ch in ['🦀', 'é', '€'] {
                let body = format!("{}{}tail", "a".repeat(prefix_len), ch);
                assert!(body.len() > 512);
                let summary = extract_error_summary(&body);
                assert!(summary.ends_with("..."));
                let prefix = summary.strip_suffix("...").unwrap();
                assert!(prefix.len() <= 512);
            }
        }
    }

    #[test]
    fn openai_reasoning_models_use_max_completion_tokens() {
        let req = sample_request();

        for model in [
            "o1",
            "o1-preview",
            "O3-mini",
            "o4-mini",
            "gpt-5",
            "gpt-5-mini",
            "openai/o3-mini",
            "openrouter/openai/GPT-5",
        ] {
            let provider =
                OpenAiProvider::new(OpenAiConfig::new("sk-test", DEFAULT_OPENAI_BASE_URL, model));
            let payload = provider.build_payload(&req);
            assert_eq!(
                payload["max_completion_tokens"],
                json!(1024),
                "expected max_completion_tokens for model {model}"
            );
            assert!(
                payload.get("max_tokens").is_none(),
                "did not expect max_tokens for model {model}"
            );
        }

        for model in ["gpt-4o", "openai/gpt-4o-mini"] {
            let provider =
                OpenAiProvider::new(OpenAiConfig::new("sk-test", DEFAULT_OPENAI_BASE_URL, model));
            let payload = provider.build_payload(&req);
            assert_eq!(
                payload["max_tokens"],
                json!(1024),
                "expected max_tokens for model {model}"
            );
            assert!(
                payload.get("max_completion_tokens").is_none(),
                "did not expect max_completion_tokens for model {model}"
            );
        }
    }

    #[tokio::test]
    async fn openai_in_stream_json_error_classifies_overflow_and_refusal() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let srv = tokio::spawn(async move {
            let responses = [
                "data: {\"error\":{\"code\":\"context_length_exceeded\",\"message\":\"Too many tokens in request\"}}\n\n",
                "data: {\"error\":{\"code\":\"content_policy_violation\",\"message\":\"Blocked by safety filter\"}}\n\n",
                "data: {\"error\":{\"message\":\"Internal backend failure\"}}\n\n",
            ];
            for sse in responses {
                let (mut sock, _) = listener.accept().await.unwrap();
                let _req = read_http_request(&mut sock).await;
                let raw = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    sse.len(),
                    sse
                );
                sock.write_all(raw.as_bytes()).await.unwrap();
                sock.flush().await.unwrap();
            }
        });

        let provider = OpenAiProvider::new(OpenAiConfig::new(
            "sk-test",
            format!("http://{addr}/v1"),
            "gpt-4o",
        ));

        let mut s1 = provider
            .stream(sample_request(), CancellationToken::new())
            .await
            .unwrap();
        let err1 = s1.next().await.unwrap().unwrap_err();
        assert!(
            matches!(err1, ProviderError::ContextOverflow(_)),
            "expected ContextOverflow, got {err1:?}"
        );

        let mut s2 = provider
            .stream(sample_request(), CancellationToken::new())
            .await
            .unwrap();
        let err2 = s2.next().await.unwrap().unwrap_err();
        assert!(
            matches!(err2, ProviderError::Refused(_)),
            "expected Refused, got {err2:?}"
        );

        let mut s3 = provider
            .stream(sample_request(), CancellationToken::new())
            .await
            .unwrap();
        let err3 = s3.next().await.unwrap().unwrap_err();
        assert!(
            matches!(err3, ProviderError::Stream(_)),
            "expected Stream, got {err3:?}"
        );

        srv.await.unwrap();
    }

    #[tokio::test]
    async fn openai_interleaved_tool_deltas_emit_both_complete_calls_in_index_order() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let srv = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let _req = read_http_request(&mut sock).await;

            // Interleave deltas: index 0 part 1 -> index 1 part 1 -> index 0 part 2 -> index 1 part 2
            let sse = concat!(
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_0\",\"type\":\"function\",\"function\":{\"name\":\"read_file\",\"arguments\":\"{\\\"path\\\":\"}}]}}]}\n\n",
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":1,\"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"run_cmd\",\"arguments\":\"{\\\"cmd\\\":\"}}]}}]}\n\n",
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"\\\"a.rs\\\"}\"}}]}}]}\n\n",
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":1,\"function\":{\"arguments\":\"\\\"cargo test\\\"}\"}}]}}]}\n\n",
                "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
                "data: [DONE]\n\n"
            );
            let raw = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                sse.len(),
                sse
            );
            sock.write_all(raw.as_bytes()).await.unwrap();
            sock.flush().await.unwrap();
        });

        let provider = OpenAiProvider::new(OpenAiConfig::new(
            "sk-test",
            format!("http://{addr}/v1"),
            "gpt-4o",
        ));

        let mut stream = provider
            .stream(sample_request(), CancellationToken::new())
            .await
            .unwrap();
        let mut events = Vec::new();
        while let Some(item) = stream.next().await {
            events.push(item.expect("valid stream event"));
        }

        srv.await.unwrap();

        assert_eq!(
            events,
            vec![
                ProviderEvent::ToolCallComplete(ToolCall {
                    id: "call_0".to_owned(),
                    name: "read_file".to_owned(),
                    arguments: json!({ "path": "a.rs" }),
                }),
                ProviderEvent::ToolCallComplete(ToolCall {
                    id: "call_1".to_owned(),
                    name: "run_cmd".to_owned(),
                    arguments: json!({ "cmd": "cargo test" }),
                }),
                ProviderEvent::Finished {
                    stop_reason: StopReason::ToolUse,
                    usage: TokenUsage::default(),
                },
            ]
        );
    }

    #[test]
    fn anthropic_caches_l0_core_tools_and_transcript_tail_keeping_volatile_and_deferred_uncached() {
        let mut req = sample_request();
        req.transcript = vec![
            ChatMessage::user("Turn 1 user"),
            ChatMessage::assistant("Turn 1 assistant"),
            ChatMessage::user("Turn 2 user"),
        ];
        req.volatile_suffix = vec![ChatMessage::user("[Volatile Reminder] keep minimal")];
        req.tools.push(ToolSpec {
            name: "deferred_search".to_owned(),
            description: "Deferred tool".to_owned(),
            input_schema: json!({ "type": "object" }),
        });

        // Core tools = 2; tool index 2 is deferred and appended at the tail.
        let cfg = AnthropicConfig::new(
            "sk-ant-test",
            DEFAULT_ANTHROPIC_BASE_URL,
            DEFAULT_ANTHROPIC_MODEL,
        )
        .with_core_tool_count(2);
        let provider = AnthropicProvider::new(cfg);

        let payload = provider.build_payload(&req);

        // L0 system prefix: cache_control pinned on last system block only.
        let system = payload["system"].as_array().unwrap();
        assert_eq!(system.len(), 2);
        assert!(system[0].get("cache_control").is_none());
        assert_eq!(system[1]["cache_control"], json!({ "type": "ephemeral" }));

        // Core tools: breakpoint pinned at core_tool_count - 1 (index 1); deferred tool at index 2 uncached.
        let tools = payload["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 3);
        assert!(tools[0].get("cache_control").is_none());
        assert_eq!(tools[1]["cache_control"], json!({ "type": "ephemeral" }));
        assert!(tools[2].get("cache_control").is_none());

        // Messages: Turn 2 user (last non-volatile transcript block) has cache_control;
        // earlier transcript blocks and volatile_suffix block remain uncached.
        let messages = payload["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 3);
        assert!(messages[0]["content"][0].get("cache_control").is_none());
        assert!(messages[1]["content"][0].get("cache_control").is_none());
        let last_user_blocks = messages[2]["content"].as_array().unwrap();
        assert_eq!(last_user_blocks.len(), 2);
        assert_eq!(last_user_blocks[0]["text"], json!("Turn 2 user"));
        assert_eq!(
            last_user_blocks[0]["cache_control"],
            json!({ "type": "ephemeral" })
        );
        assert_eq!(
            last_user_blocks[1]["text"],
            json!("[Volatile Reminder] keep minimal")
        );
        assert!(last_user_blocks[1].get("cache_control").is_none());
    }

    #[tokio::test]
    async fn openai_strict_proxy_400_retries_without_prompt_cache_key_or_stream_options() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let bodies = Arc::new(Mutex::new(Vec::<Value>::new()));
        let bodies_clone = Arc::clone(&bodies);

        let srv = tokio::spawn(async move {
            for attempt in 1..=3 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let req = read_http_request(&mut sock).await;
                bodies_clone.lock().await.push(req.body);
                let (status, content_type, body) = match attempt {
                    1 => (
                        "400 Bad Request",
                        "application/json",
                        r#"{"error":{"message":"Extra inputs are not permitted: prompt_cache_key"}}"#,
                    ),
                    2 => (
                        "400 Bad Request",
                        "application/json",
                        r#"{"error":{"message":"Unrecognized request argument supplied: stream_options"}}"#,
                    ),
                    _ => (
                        "200 OK",
                        "text/event-stream",
                        "data: {\"choices\":[{\"delta\":{\"content\":\"NIM_OK\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
                    ),
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                sock.write_all(resp.as_bytes()).await.unwrap();
                sock.flush().await.unwrap();
            }
        });

        let provider = OpenAiProvider::new(OpenAiConfig::new(
            "nvapi-test-key",
            format!("http://{addr}/v1"),
            DEFAULT_NVIDIA_MODEL,
        ));
        let mut stream = provider
            .stream(sample_request(), CancellationToken::new())
            .await
            .expect("strict proxy downgrade succeeds");
        let mut text = String::new();
        while let Some(item) = stream.next().await {
            if let ProviderEvent::TextDelta(delta) = item.expect("valid event") {
                text.push_str(&delta);
            }
        }
        srv.await.unwrap();
        assert_eq!(text, "NIM_OK");

        let recorded = bodies.lock().await;
        assert_eq!(recorded.len(), 3);
        assert!(recorded[0].get("prompt_cache_key").is_some());
        assert!(recorded[0].get("stream_options").is_some());
        assert!(recorded[1].get("prompt_cache_key").is_none());
        assert!(recorded[1].get("stream_options").is_some());
        assert!(recorded[2].get("prompt_cache_key").is_none());
        assert!(recorded[2].get("stream_options").is_none());
    }

    #[test]
    fn provider_env_config_loads_vikram_home_nvidia_nim_and_redacts_debug() {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir =
            std::env::temp_dir().join(format!("vikram-nim-test-{}-{unique}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("config.json"),
            serde_json::json!({
                "provider": "openai",
                "base_url": DEFAULT_NVIDIA_BASE_URL,
                "model": DEFAULT_NVIDIA_MODEL,
                "api_key_env": "NVIDIA_API_KEY"
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            dir.join(".env"),
            "# secrets\nNVIDIA_API_KEY=\"nvapi-super-secret-value\"\n",
        )
        .unwrap();

        let cfg = ProviderEnvConfig::from_env_with_home(Some(&dir));
        let active = cfg.active_home_provider.as_ref().expect("active provider");
        assert_eq!(active.base_url, DEFAULT_NVIDIA_BASE_URL);
        assert_eq!(active.model, DEFAULT_NVIDIA_MODEL);
        assert_eq!(active.api_key_env, "NVIDIA_API_KEY");
        assert_eq!(active.api_key, "nvapi-super-secret-value");

        let debug_str = format!("{cfg:?}");
        assert!(!debug_str.contains("nvapi-super-secret-value"));
        assert!(debug_str.contains("[REDACTED]"));

        let router = cfg.build_router();
        assert!(router.resolve("nvidia").is_some());
        assert!(router.resolve("").is_some());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tool_name_codec_sanitizes_dotted_names_handles_collisions_and_long_names() {
        let mut codec = ToolNameCodec::default();
        assert_eq!(codec.register("tools.search"), "tools__search");
        assert_eq!(codec.register("read_file"), "read_file");

        // Collision between `fs.read` and literal `fs__read`
        let wire_dotted = codec.register("fs.read");
        let wire_underscore = codec.register("fs__read");
        assert_eq!(wire_dotted, "fs__read");
        assert_ne!(wire_dotted, wire_underscore);
        assert!(ToolNameCodec::is_valid_wire_name(&wire_dotted));
        assert!(ToolNameCodec::is_valid_wire_name(&wire_underscore));
        assert_eq!(codec.decode(&wire_dotted), "fs.read");
        assert_eq!(codec.decode(&wire_underscore), "fs__read");

        // Names > 64 chars truncate deterministically to <= 64 valid wire chars
        let long_name = "mcp.namespace.very_long_server_name.with_many_segments.and_even_more_characters_to_exceed_limit";
        let wire_long = codec.register(long_name);
        assert!(wire_long.len() <= 64);
        assert!(ToolNameCodec::is_valid_wire_name(&wire_long));
        assert_eq!(codec.decode(&wire_long), long_name);
        assert_eq!(codec.encode(long_name), wire_long);
    }

    #[tokio::test]
    async fn openai_sanitizes_dotted_tool_names_and_decodes_streamed_calls() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let recorded_srv = Arc::clone(&recorded);

        let srv = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let req = read_http_request(&mut sock).await;
            recorded_srv.lock().await.push(req);

            let sse = concat!(
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_search\",\"type\":\"function\",\"function\":{\"name\":\"tools__search\",\"arguments\":\"{\\\"query\\\":\\\"read\\\"}\"}}]}}]}\n\n",
                "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
                "data: [DONE]\n\n"
            );
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                sse.len(),
                sse
            );
            sock.write_all(response.as_bytes()).await.unwrap();
            sock.flush().await.unwrap();
        });

        let provider = OpenAiProvider::new(OpenAiConfig::new(
            "sk-test-key",
            format!("http://{addr}/v1"),
            DEFAULT_NVIDIA_MODEL,
        ));

        let req = CompletionRequest {
            session_id: "ses-dotted".to_owned(),
            prefix: vec![ChatMessage::system("system")],
            transcript: vec![
                ChatMessage::user("Find read tool"),
                ChatMessage::assistant_tool_calls(
                    "",
                    vec![ToolCall {
                        id: "call_hist".to_owned(),
                        name: "fs.read".to_owned(),
                        arguments: json!({ "path": "a.rs" }),
                    }],
                ),
                ChatMessage::tool_result("call_hist", "ok"),
            ],
            volatile_suffix: Vec::new(),
            tools: vec![
                ToolSpec {
                    name: "tools.search".to_owned(),
                    description: "Search deferred tools".to_owned(),
                    input_schema: json!({ "type": "object" }),
                },
                ToolSpec {
                    name: "fs.read".to_owned(),
                    description: "Read a file".to_owned(),
                    input_schema: json!({ "type": "object" }),
                },
            ],
            max_output_tokens: 512,
            reasoning: vikram_loop::ReasoningMode::default(),
        };

        let mut stream = provider
            .stream(req, CancellationToken::new())
            .await
            .expect("stream opens");
        let mut events = Vec::new();
        while let Some(item) = stream.next().await {
            events.push(item.expect("valid stream event"));
        }
        srv.await.unwrap();

        assert_eq!(
            events,
            vec![
                ProviderEvent::ToolCallComplete(ToolCall {
                    id: "call_search".to_owned(),
                    name: "tools.search".to_owned(),
                    arguments: json!({ "query": "read" }),
                }),
                ProviderEvent::Finished {
                    stop_reason: StopReason::ToolUse,
                    usage: TokenUsage::default(),
                },
            ]
        );

        let reqs = recorded.lock().await;
        let body = &reqs[0].body;
        let tools = body["tools"].as_array().unwrap();
        assert_eq!(tools[0]["function"]["name"], json!("tools__search"));
        assert_eq!(tools[1]["function"]["name"], json!("fs__read"));
        for tool in tools {
            let wire_name = tool["function"]["name"].as_str().unwrap();
            assert!(ToolNameCodec::is_valid_wire_name(wire_name));
        }
        let msgs = body["messages"].as_array().unwrap();
        assert_eq!(
            msgs[2]["tool_calls"][0]["function"]["name"],
            json!("fs__read")
        );
    }

    #[tokio::test]
    async fn anthropic_sanitizes_dotted_tool_names_and_decodes_streamed_calls() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let recorded_srv = Arc::clone(&recorded);

        let srv = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let req = read_http_request(&mut sock).await;
            recorded_srv.lock().await.push(req);

            let sse = concat!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
                "event: message_start\n",
                "data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":10,\"output_tokens\":1}}}\n\n",
                "event: content_block_start\n",
                "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_search\",\"name\":\"tools__search\",\"input\":{}}}\n\n",
                "event: content_block_delta\n",
                "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"query\\\":\\\"read\\\"}\"}}\n\n",
                "event: content_block_stop\n",
                "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
                "event: message_delta\n",
                "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":12}}\n\n",
                "event: message_stop\n",
                "data: {\"type\":\"message_stop\"}\n\n"
            );
            sock.write_all(sse.as_bytes()).await.unwrap();
            sock.flush().await.unwrap();
        });

        let provider = AnthropicProvider::new(AnthropicConfig::new(
            "sk-ant-test",
            format!("http://{addr}"),
            DEFAULT_ANTHROPIC_MODEL,
        ));

        let req = CompletionRequest {
            session_id: "ses-dotted-ant".to_owned(),
            prefix: vec![ChatMessage::system("system")],
            transcript: vec![
                ChatMessage::user("Find read tool"),
                ChatMessage::assistant_tool_calls(
                    "",
                    vec![ToolCall {
                        id: "toolu_hist".to_owned(),
                        name: "fs.read".to_owned(),
                        arguments: json!({ "path": "a.rs" }),
                    }],
                ),
                ChatMessage::tool_result("toolu_hist", "ok"),
            ],
            volatile_suffix: Vec::new(),
            tools: vec![
                ToolSpec {
                    name: "tools.search".to_owned(),
                    description: "Search deferred tools".to_owned(),
                    input_schema: json!({ "type": "object" }),
                },
                ToolSpec {
                    name: "fs.read".to_owned(),
                    description: "Read a file".to_owned(),
                    input_schema: json!({ "type": "object" }),
                },
            ],
            max_output_tokens: 512,
            reasoning: vikram_loop::ReasoningMode::default(),
        };

        let mut stream = provider
            .stream(req, CancellationToken::new())
            .await
            .expect("anthropic stream opens");
        let mut events = Vec::new();
        while let Some(item) = stream.next().await {
            events.push(item.expect("valid stream event"));
        }
        srv.await.unwrap();

        assert_eq!(
            events,
            vec![
                ProviderEvent::ToolCallComplete(ToolCall {
                    id: "toolu_search".to_owned(),
                    name: "tools.search".to_owned(),
                    arguments: json!({ "query": "read" }),
                }),
                ProviderEvent::Finished {
                    stop_reason: StopReason::ToolUse,
                    usage: TokenUsage {
                        input_tokens: 10,
                        output_tokens: 12,
                        reasoning_tokens: 0,
                        cache_read_tokens: 0,
                        cache_write_tokens: 0,
                    },
                },
            ]
        );

        let reqs = recorded.lock().await;
        let body = &reqs[0].body;
        let tools = body["tools"].as_array().unwrap();
        assert_eq!(tools[0]["name"], json!("tools__search"));
        assert_eq!(tools[1]["name"], json!("fs__read"));
        for tool in tools {
            let wire_name = tool["name"].as_str().unwrap();
            assert!(ToolNameCodec::is_valid_wire_name(wire_name));
        }
        let msgs = body["messages"].as_array().unwrap();
        assert_eq!(msgs[1]["content"][0]["name"], json!("fs__read"));
    }

    #[test]
    fn openai_and_anthropic_serialize_multimodal_user_images() {
        let images = vec![
            vikram_loop::ImageAttachment {
                media_type: "image/png".to_owned(),
                data_base64: "iVBORw0KGgo=".to_owned(),
                label: Some("ui.png".to_owned()),
            },
            vikram_loop::ImageAttachment {
                media_type: "image/jpeg".to_owned(),
                data_base64: "/9j/4AAQ".to_owned(),
                label: None,
            },
        ];

        let req = CompletionRequest {
            session_id: "ses-mm".to_owned(),
            prefix: vec![ChatMessage::system("system prompt")],
            transcript: vec![ChatMessage::user_with_images("inspect these", images)],
            volatile_suffix: Vec::new(),
            tools: Vec::new(),
            max_output_tokens: 256,
            reasoning: vikram_loop::ReasoningMode::default(),
        };

        let openai = OpenAiProvider::new(OpenAiConfig::new(
            "sk-test",
            DEFAULT_OPENAI_BASE_URL,
            DEFAULT_OPENAI_MODEL,
        ));
        let openai_payload = openai.build_payload(&req);
        let openai_user = &openai_payload["messages"][1];
        assert_eq!(openai_user["role"], json!("user"));
        assert_eq!(
            openai_user["content"],
            json!([
                { "type": "text", "text": "inspect these" },
                { "type": "image_url", "image_url": { "url": "data:image/png;base64,iVBORw0KGgo=" } },
                { "type": "image_url", "image_url": { "url": "data:image/jpeg;base64,/9j/4AAQ" } },
            ])
        );

        let anthropic = AnthropicProvider::new(AnthropicConfig::new(
            "sk-ant-test",
            DEFAULT_ANTHROPIC_BASE_URL,
            DEFAULT_ANTHROPIC_MODEL,
        ));
        let ant_payload = anthropic.build_payload(&req);
        let ant_user = &ant_payload["messages"][0];
        assert_eq!(ant_user["role"], json!("user"));
        let blocks = ant_user["content"].as_array().unwrap();
        assert_eq!(blocks.len(), 3);
        assert_eq!(
            blocks[0],
            json!({ "type": "text", "text": "inspect these" })
        );
        assert_eq!(
            blocks[1],
            json!({
                "type": "image",
                "source": {
                    "type": "base64",
                    "media_type": "image/png",
                    "data": "iVBORw0KGgo=",
                }
            })
        );
        assert_eq!(
            blocks[2]["source"],
            json!({
                "type": "base64",
                "media_type": "image/jpeg",
                "data": "/9j/4AAQ",
            })
        );
    }

    #[tokio::test]
    async fn openai_422_param_breaker_caches_and_strips_per_model() {
        use vikram_loop::{RequestOptions, ToolChoice};

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let recorded_srv = Arc::clone(&recorded);

        let srv = tokio::spawn(async move {
            // Attempt 1: 422 rejecting tool_choice & response_format
            // Attempt 2 (retry): 200 OK
            // Call 2 (subsequent request on same model): 200 OK (already stripped!)
            for idx in 0..3 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let req = read_http_request(&mut sock).await;
                recorded_srv.lock().await.push(req);

                let raw = if idx == 0 {
                    let body = r#"{"error":{"message":"Unprocessable Entity: unsupported parameters tool_choice and response_format"}}"#;
                    format!(
                        "HTTP/1.1 422 Unprocessable Entity\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    )
                } else {
                    let sse = concat!(
                        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":5,\"completion_tokens\":1}}\n\n",
                        "data: [DONE]\n\n"
                    );
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        sse.len(),
                        sse
                    )
                };
                sock.write_all(raw.as_bytes()).await.unwrap();
                sock.flush().await.unwrap();
            }
        });

        let mut cfg = OpenAiConfig::new("sk-test", format!("http://{addr}/v1"), "custom-model-v1");
        cfg.retry_policy = RetryPolicy::no_retries();
        let provider = OpenAiProvider::new(cfg);

        let opts = RequestOptions {
            tool_choice: Some(ToolChoice::Required),
            response_format: Some(json!({ "type": "json_object" })),
            failover_locked: false,
        };

        let mut stream1 = provider
            .stream_with_options(sample_request(), opts.clone(), CancellationToken::new())
            .await
            .expect("422 should strip rejected params and succeed on retry");
        while stream1.next().await.is_some() {}

        let mut stream2 = provider
            .stream_with_options(sample_request(), opts, CancellationToken::new())
            .await
            .expect("second call should succeed immediately with stripped params");
        while stream2.next().await.is_some() {}

        srv.await.unwrap();
        let reqs = recorded.lock().await;
        assert_eq!(reqs.len(), 3);
        assert!(reqs[0].body.get("tool_choice").is_some());
        assert!(reqs[0].body.get("response_format").is_some());
        // Retry and subsequent request both stripped them
        assert!(reqs[1].body.get("tool_choice").is_none());
        assert!(reqs[1].body.get("response_format").is_none());
        assert!(reqs[2].body.get("tool_choice").is_none());
        assert!(reqs[2].body.get("response_format").is_none());
    }

    #[tokio::test]
    async fn fallback_provider_locks_failover_once_acted_is_true() {
        use vikram_loop::RequestOptions;

        let primary = Arc::new(ScriptedProvider::new(vec![
            ScriptedResponse::events(vec![
                ProviderEvent::TextDelta("step1".to_owned()),
                ProviderEvent::Finished {
                    stop_reason: StopReason::ToolUse,
                    usage: TokenUsage::default(),
                },
            ]),
            ScriptedResponse::error(ProviderError::Stream("primary transient 503".to_owned())),
        ]));
        let backup = Arc::new(ScriptedProvider::new(vec![ScriptedResponse::events(vec![
            ProviderEvent::TextDelta("backup".to_owned()),
            ProviderEvent::Finished {
                stop_reason: StopReason::EndTurn,
                usage: TokenUsage::default(),
            },
        ])]));

        let fallback = FallbackProvider::new(vec![
            Arc::clone(&primary) as Arc<dyn Provider>,
            Arc::clone(&backup) as Arc<dyn Provider>,
        ]);

        // Step 1 succeeds on primary (index 0 is pinned).
        let mut s1 = fallback
            .stream_with_options(
                sample_request(),
                RequestOptions::default(),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        while s1.next().await.is_some() {}
        assert_eq!(fallback.active_provider_index(), Some(0));

        // Step 2: acted == true (failover_locked), primary errors -> MUST NOT fall back to backup.
        let err = fallback
            .stream_with_options(
                sample_request(),
                RequestOptions {
                    failover_locked: true,
                    ..Default::default()
                },
                CancellationToken::new(),
            )
            .await
            .err()
            .expect("acted failover lock must surface primary error without switching providers");
        assert!(matches!(err, ProviderError::Stream(_)));
        assert!(fallback.is_acted());
        assert_eq!(backup.recorded_requests().len(), 0);
    }
}
