//! Local on-device inference provider backed by `vikram-cactus`.

use async_trait::async_trait;
use base64::Engine as _;
use futures_util::stream;
use serde_json::Value;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use vikram_contracts::cactus_plugin::{
    self, CactusMode, CactusPluginConfig, DEFAULT_DIR_ENV, ModelKind,
};
use vikram_kernel::TokenUsage;
use vikram_loop::{
    CompletionRequest, ImageAttachment, Provider, ProviderError, ProviderEvent, ProviderStream,
    Role, StopReason, ToolCall, ToolSpec,
};

/// Callback invoked on-demand to install/download the Cactus engine or model weights.
pub type EnsureReadyFn = Arc<dyn Fn(&str) -> Result<(), String> + Send + Sync>;

/// Configuration for [`CactusProvider`].
#[derive(Clone)]
pub struct CactusConfig {
    /// Requested model slug (`"needle3"`, `"mirage"`, `"whistle"`) or path/filename to a `.cact` file.
    pub model: String,
    /// Optional `$VIKRAM_HOME` override used when loading `cactus.json`.
    pub home_dir: Option<PathBuf>,
    /// Optional thread-count override (`None` uses `CactusPluginConfig::threads`).
    pub threads: Option<usize>,
    /// Optional callback to ensure engine/weights are ready on-demand (e.g. `vikram_voice::pull_cactus`).
    pub ensure_ready: Option<EnsureReadyFn>,
}

impl fmt::Debug for CactusConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CactusConfig")
            .field("model", &self.model)
            .field("home_dir", &self.home_dir)
            .field("threads", &self.threads)
            .field("has_ensure_ready", &self.ensure_ready.is_some())
            .finish()
    }
}

impl CactusConfig {
    /// Creates a config for the given model slug using the default `$VIKRAM_HOME`.
    pub fn new(model: impl Into<String>) -> Self {
        Self {
            model: model.into(),
            home_dir: crate::vikram_home_dir(),
            threads: None,
            ensure_ready: None,
        }
    }

    /// Overrides `$VIKRAM_HOME` for loading `cactus.json`.
    pub fn with_home_dir(mut self, home_dir: Option<PathBuf>) -> Self {
        self.home_dir = home_dir;
        self
    }

    /// Overrides the engine thread count.
    pub fn with_threads(mut self, threads: Option<usize>) -> Self {
        self.threads = threads;
        self
    }

    /// Attaches an on-demand readiness callback (such as `vikram_voice::pull_cactus`).
    pub fn with_ensure_ready(mut self, ensure_ready: EnsureReadyFn) -> Self {
        self.ensure_ready = Some(ensure_ready);
        self
    }
}

/// Streaming [`Provider`] backed by in-process `vikram-cactus` (`libcactus.so`).
#[derive(Clone, Debug)]
pub struct CactusProvider {
    config: CactusConfig,
}

impl CactusProvider {
    pub fn new(config: CactusConfig) -> Self {
        Self { config }
    }

    pub fn config(&self) -> &CactusConfig {
        &self.config
    }
}

#[async_trait]
impl Provider for CactusProvider {
    async fn stream(
        &self,
        req: CompletionRequest,
        cancel: CancellationToken,
    ) -> Result<ProviderStream, ProviderError> {
        if cancel.is_cancelled() {
            return Err(ProviderError::Cancelled);
        }

        let plugin_cfg = CactusPluginConfig::load_from_home(self.config.home_dir.as_deref());
        if !plugin_cfg.is_active() {
            return Err(ProviderError::Refused(
                "Cactus plugin is disabled or mode is `off` (enable with `vikram-os cactus enable` and `vikram-os cactus mode on_demand`)"
                    .to_owned(),
            ));
        }

        let requested_model = if !self.config.model.trim().is_empty() {
            self.config.model.trim().to_owned()
        } else if !plugin_cfg.default_text_model.trim().is_empty() {
            plugin_cfg.default_text_model.trim().to_owned()
        } else {
            ModelKind::Needle3.slug().to_owned()
        };

        let known_kind = parse_known_model_kind(&requested_model);
        if let Some(kind) = known_kind
            && !plugin_cfg.is_model_enabled(kind.slug())
        {
            return Err(ProviderError::Refused(format!(
                "Cactus model `{}` is disabled; enable it with `vikram-os cactus model on {}`",
                kind.slug(),
                kind.slug()
            )));
        }

        let has_images = request_has_images(&req);
        if has_images && !plugin_cfg.is_model_enabled(ModelKind::Mirage.slug()) {
            return Err(ProviderError::Refused(
                "Cactus model `mirage` is disabled; enable it with `vikram-os cactus model on mirage`"
                    .to_owned(),
            ));
        }

        let threads = self.config.threads.unwrap_or(plugin_cfg.threads);
        let ensure_ready = self.config.ensure_ready.clone();
        let mode = plugin_cfg.mode;
        let tools_json = format_tools_json(&req.tools);
        let max_tokens = if req.max_output_tokens == 0 {
            512
        } else {
            req.max_output_tokens
        };

        let (tx, rx) = mpsc::channel(8);
        let cancel_clone = cancel.clone();

        tokio::spawn(async move {
            let result = tokio::task::spawn_blocking(move || {
                if cancel_clone.is_cancelled() {
                    return Err(ProviderError::Cancelled);
                }
                let vision_descriptions = if has_images {
                    describe_request_images(
                        &req,
                        threads,
                        mode,
                        ensure_ready.as_ref(),
                        &cancel_clone,
                    )?
                } else {
                    Vec::new()
                };

                if has_images && known_kind == Some(ModelKind::Mirage) {
                    let joined: Vec<String> = vision_descriptions.into_iter().flatten().collect();
                    return Ok(joined.join("\n"));
                }

                if cancel_clone.is_cancelled() {
                    return Err(ProviderError::Cancelled);
                }
                let (system_prompt, input_prompt) =
                    format_prompt_with_vision(&req, &vision_descriptions);
                let _weights = resolve_weights_for_request(
                    &requested_model,
                    known_kind,
                    mode,
                    ensure_ready.as_ref(),
                )?;
                if cancel_clone.is_cancelled() {
                    return Err(ProviderError::Cancelled);
                }
                let raw = cactus_plugin::complete_prompt(
                    &requested_model,
                    &system_prompt,
                    &input_prompt,
                    tools_json.as_deref(),
                    max_tokens,
                    threads,
                )
                .map_err(|err| {
                    ProviderError::Stream(format!("cactus complete failed: {err}"))
                })?;
                Ok(raw)
            })
            .await;

            match result {
                Ok(Ok(raw)) => {
                    for event in parse_completion_events(&raw) {
                        if tx.send(Ok(event)).await.is_err() {
                            return;
                        }
                    }
                }
                Ok(Err(err)) => {
                    let _ = tx.send(Err(err)).await;
                }
                Err(join_err) => {
                    let _ = tx
                        .send(Err(ProviderError::Stream(format!(
                            "cactus inference task failed: {join_err}"
                        ))))
                        .await;
                }
            }
        });

        let s = stream::unfold(rx, |mut rx| async move {
            rx.recv().await.map(|item| (item, rx))
        });
        Ok(Box::pin(s))
    }
}

fn user_home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

fn model_search_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(env_dir) = std::env::var_os(DEFAULT_DIR_ENV).filter(|v| !v.is_empty()) {
        dirs.push(PathBuf::from(env_dir));
    }
    if let Some(root) = user_home_dir().map(|h| h.join(".cache").join("cactus").join("models"))
        && !dirs.contains(&root)
    {
        dirs.push(root);
    }
    dirs
}

fn parse_known_model_kind(slug: &str) -> Option<ModelKind> {
    match slug.trim().to_ascii_lowercase().as_str() {
        "whistle" => Some(ModelKind::Whistle),
        "mirage" => Some(ModelKind::Mirage),
        "needle3" => Some(ModelKind::Needle3),
        _ => None,
    }
}

fn resolve_weights_for_request(
    requested_model: &str,
    known_kind: Option<ModelKind>,
    mode: CactusMode,
    ensure_ready: Option<&EnsureReadyFn>,
) -> Result<PathBuf, ProviderError> {
    let mut engine_ready = cactus_plugin::plugin_status()
        .ok()
        .and_then(|st| st.get("engine")?.get("ready")?.as_bool())
        .unwrap_or(false);
    let mut weights_ready = resolve_model_path(requested_model, known_kind);

    if (!engine_ready || weights_ready.is_err())
        && mode != CactusMode::Off
        && let Some(ensure_fn) = ensure_ready
    {
        let slug = known_kind
            .map(|k| k.slug())
            .unwrap_or_else(|| ModelKind::Needle3.slug());
        ensure_fn(slug)
            .map_err(|err| ProviderError::Stream(format!("cactus on-demand pull failed: {err}")))?;
        engine_ready = cactus_plugin::plugin_status()
            .ok()
            .and_then(|st| st.get("engine")?.get("ready")?.as_bool())
            .unwrap_or(false);
        weights_ready = resolve_model_path(requested_model, known_kind);
    }

    if !engine_ready {
        return Err(ProviderError::Stream(
            "cactus engine not ready in external plugin (~/.vikram/plugins/cactus/vikram-cactus-plugin)"
                .to_owned(),
        ));
    }

    weights_ready
}

fn resolve_model_path(
    requested_model: &str,
    known_kind: Option<ModelKind>,
) -> Result<PathBuf, ProviderError> {
    let dirs = model_search_dirs();
    if let Some(kind) = known_kind {
        let override_file = std::env::var_os(kind.weights_env()).map(PathBuf::from);
        if let Some(ov) = override_file {
            if ov.is_file() {
                return Ok(ov);
            }
            return Err(ProviderError::Stream(format!("{} not found", ov.display())));
        }
        let fname = format!("{}.cact", kind.slug());
        for dir in &dirs {
            let p = dir.join(&fname);
            if p.is_file() {
                return Ok(p);
            }
        }
        return Err(ProviderError::Stream(format!("{fname} is not downloaded")));
    }

    let direct = Path::new(requested_model);
    if direct.is_file() {
        return Ok(direct.to_path_buf());
    }
    for dir in &dirs {
        let candidate = dir.join(requested_model);
        if candidate.is_file() {
            return Ok(candidate);
        }
        if !requested_model.ends_with(".cact") {
            let with_ext = dir.join(format!("{requested_model}.cact"));
            if with_ext.is_file() {
                return Ok(with_ext);
            }
        }
    }

    Err(ProviderError::Stream(format!(
        "cactus model `{requested_model}` not found (checked direct path and CACTUS_MODELS_DIR / ~/.cache/cactus/models)"
    )))
}

/// Returns `true` if any message in the request carries image attachments.
pub fn request_has_images(req: &CompletionRequest) -> bool {
    req.prefix
        .iter()
        .chain(req.transcript.iter())
        .chain(req.volatile_suffix.iter())
        .any(|msg| !msg.images.is_empty())
}

/// Decodes a base64-encoded [`ImageAttachment`] into tightly-packed RGB bytes `(rgb, width, height)`.
pub fn decode_image_rgb(att: &ImageAttachment) -> Result<(Vec<u8>, u32, u32), ProviderError> {
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(att.data_base64.trim())
        .map_err(|err| ProviderError::Stream(format!("invalid base64 image data: {err}")))?;
    let img = image::load_from_memory(&bytes)
        .map_err(|err| ProviderError::Stream(format!("failed to decode image: {err}")))?;
    let rgb = img.to_rgb8();
    let (width, height) = rgb.dimensions();
    Ok((rgb.into_raw(), width, height))
}

/// Runs Mirage `Cactus::describe` on every image attachment in `req`, returning per-message descriptions.
fn describe_request_images(
    req: &CompletionRequest,
    threads: usize,
    mode: CactusMode,
    ensure_ready: Option<&EnsureReadyFn>,
    cancel: &CancellationToken,
) -> Result<Vec<Vec<String>>, ProviderError> {
    let mut decoded_per_message = Vec::new();
    for msg in req
        .prefix
        .iter()
        .chain(req.transcript.iter())
        .chain(req.volatile_suffix.iter())
    {
        let mut imgs = Vec::with_capacity(msg.images.len());
        for att in &msg.images {
            if cancel.is_cancelled() {
                return Err(ProviderError::Cancelled);
            }
            imgs.push(decode_image_rgb(att)?);
        }
        decoded_per_message.push(imgs);
    }

    let _mirage_weights = resolve_weights_for_request(
        ModelKind::Mirage.slug(),
        Some(ModelKind::Mirage),
        mode,
        ensure_ready,
    )?;
    if cancel.is_cancelled() {
        return Err(ProviderError::Cancelled);
    }

    let mut descriptions = Vec::with_capacity(decoded_per_message.len());
    for imgs in decoded_per_message {
        let mut msg_descs = Vec::with_capacity(imgs.len());
        for (rgb, width, height) in imgs {
            if cancel.is_cancelled() {
                return Err(ProviderError::Cancelled);
            }
            let desc = cactus_plugin::describe_rgb(&rgb, width, height, threads).map_err(|err| {
                ProviderError::Stream(format!("cactus mirage describe failed: {err}"))
            })?;
            msg_descs.push(desc.trim().to_owned());
        }
        descriptions.push(msg_descs);
    }
    Ok(descriptions)
}

/// Formats `[prefix, transcript, volatile_suffix]` into `(system_prompt, input_prompt)`.
pub fn format_prompt(req: &CompletionRequest) -> (String, String) {
    format_prompt_with_vision(req, &[])
}

/// Formats `[prefix, transcript, volatile_suffix]` into `(system_prompt, input_prompt)`,
/// injecting `[vision: <description>]` annotations for any described image attachments.
pub fn format_prompt_with_vision(
    req: &CompletionRequest,
    vision_descriptions: &[Vec<String>],
) -> (String, String) {
    let mut system_parts = Vec::new();
    let mut turn_parts = Vec::new();

    for (idx, msg) in req
        .prefix
        .iter()
        .chain(req.transcript.iter())
        .chain(req.volatile_suffix.iter())
        .enumerate()
    {
        let vision_block = vision_descriptions
            .get(idx)
            .filter(|descs| !descs.is_empty())
            .map(|descs| {
                descs
                    .iter()
                    .map(|d| format!("[vision: {d}]"))
                    .collect::<Vec<_>>()
                    .join("\n")
            });
        let content_with_vision = match vision_block {
            Some(block) if msg.content.trim().is_empty() => block,
            Some(block) => format!("{}\n{block}", msg.content),
            None => msg.content.clone(),
        };

        match msg.role {
            Role::System => {
                let text = content_with_vision.trim();
                if !text.is_empty() {
                    system_parts.push(text.to_owned());
                }
            }
            Role::User => {
                turn_parts.push(format!("User: {content_with_vision}"));
            }
            Role::Assistant => {
                if msg.tool_calls.is_empty() {
                    turn_parts.push(format!("Assistant: {content_with_vision}"));
                } else {
                    let calls = msg
                        .tool_calls
                        .iter()
                        .map(|c| format!("{}({})", c.name, c.arguments))
                        .collect::<Vec<_>>()
                        .join(", ");
                    if content_with_vision.trim().is_empty() {
                        turn_parts.push(format!("Assistant [tool_calls]: {calls}"));
                    } else {
                        turn_parts.push(format!(
                            "Assistant: {content_with_vision}\n[tool_calls]: {calls}"
                        ));
                    }
                }
            }
            Role::Tool => {
                let call_id = msg.tool_call_id.as_deref().unwrap_or("tool");
                turn_parts.push(format!("Tool ({call_id}): {content_with_vision}"));
            }
        }
    }

    (system_parts.join("\n\n"), turn_parts.join("\n\n"))
}

/// Serializes tool specs preserving `type`, `function -> { name, description, parameters }` key order.
pub fn format_tools_json(tools: &[ToolSpec]) -> Option<String> {
    if tools.is_empty() {
        return None;
    }
    let mut items = Vec::with_capacity(tools.len());
    for tool in tools {
        let name = serde_json::to_string(&tool.name).unwrap_or_else(|_| "\"\"".to_owned());
        let desc = serde_json::to_string(&tool.description).unwrap_or_else(|_| "\"\"".to_owned());
        let params = serde_json::to_string(&tool.input_schema).unwrap_or_else(|_| "{}".to_owned());
        items.push(format!(
            "{{\"type\":\"function\",\"function\":{{\"name\":{name},\"description\":{desc},\"parameters\":{params}}}}}"
        ));
    }
    Some(format!("[{}]", items.join(",")))
}

/// Converts raw Cactus completion output into [`ProviderEvent`]s, extracting tool calls when present.
pub fn parse_completion_events(raw: &str) -> Vec<ProviderEvent> {
    let trimmed = raw.trim();
    let usage = TokenUsage::default();

    if let Ok(val) = serde_json::from_str::<Value>(trimmed)
        && let Some(calls) = val.get("function_calls").and_then(Value::as_array)
        && !calls.is_empty()
    {
        let mut events: Vec<ProviderEvent> = calls
            .iter()
            .enumerate()
            .filter_map(|(idx, call)| {
                let name = call.get("name").and_then(Value::as_str)?.to_owned();
                let arguments = call.get("arguments").cloned().unwrap_or(Value::Null);
                Some(ProviderEvent::ToolCallComplete(ToolCall {
                    id: format!("cactus_call_{idx}"),
                    name,
                    arguments,
                }))
            })
            .collect();
        if !events.is_empty() {
            events.push(ProviderEvent::Finished {
                stop_reason: StopReason::ToolUse,
                usage,
            });
            return events;
        }
    }

    if let Ok(val) = serde_json::from_str::<Value>(trimmed) {
        if let Some(calls) = val.get("tool_calls").and_then(Value::as_array)
            && !calls.is_empty()
        {
            let mut events = Vec::new();
            for (idx, call) in calls.iter().enumerate() {
                if let Some(name) = call.get("name").and_then(Value::as_str) {
                    let arguments = call.get("arguments").cloned().unwrap_or(Value::Null);
                    events.push(ProviderEvent::ToolCallComplete(ToolCall {
                        id: call
                            .get("id")
                            .and_then(Value::as_str)
                            .unwrap_or(&format!("cactus_call_{idx}"))
                            .to_owned(),
                        name: name.to_owned(),
                        arguments,
                    }));
                }
            }
            if !events.is_empty() {
                events.push(ProviderEvent::Finished {
                    stop_reason: StopReason::ToolUse,
                    usage,
                });
                return events;
            }
        }
        if let Some(name) = val.get("name").and_then(Value::as_str)
            && val.get("arguments").is_some()
        {
            return vec![
                ProviderEvent::ToolCallComplete(ToolCall {
                    id: "cactus_call_0".to_owned(),
                    name: name.to_owned(),
                    arguments: val.get("arguments").cloned().unwrap_or(Value::Null),
                }),
                ProviderEvent::Finished {
                    stop_reason: StopReason::ToolUse,
                    usage,
                },
            ];
        }
        if let Some(text) = val
            .get("response")
            .or_else(|| val.get("text"))
            .and_then(Value::as_str)
        {
            return vec![
                ProviderEvent::TextDelta(text.to_owned()),
                ProviderEvent::Finished {
                    stop_reason: StopReason::EndTurn,
                    usage,
                },
            ];
        }
    }

    vec![
        ProviderEvent::TextDelta(raw.to_owned()),
        ProviderEvent::Finished {
            stop_reason: StopReason::EndTurn,
            usage,
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::find_provider;
    use serde_json::json;
    use vikram_loop::{ChatMessage, ReasoningMode};

    fn sample_req() -> CompletionRequest {
        CompletionRequest {
            session_id: "ses-cactus-1".to_owned(),
            prefix: vec![ChatMessage::system("You are a helpful assistant.")],
            transcript: vec![ChatMessage::user("List files in src/")],
            volatile_suffix: vec![],
            tools: vec![ToolSpec {
                name: "list_dir".to_owned(),
                description: "List directory entries".to_owned(),
                input_schema: json!({
                    "type": "object",
                    "properties": { "path": { "type": "string" } },
                    "required": ["path"]
                }),
            }],
            max_output_tokens: 256,
            reasoning: ReasoningMode::Default,
        }
    }

    #[test]
    fn cactus_preset_exists_and_is_keyless_local() {
        let entry = find_provider(None, "cactus")
            .expect("catalog lookup")
            .expect("cactus preset");
        assert_eq!(entry.id, "cactus");
        assert_eq!(entry.kind, "cactus");
        assert_eq!(entry.base_url, "local://cactus");
        assert_eq!(entry.model, "needle3");
        assert!(!entry.requires_key());
        assert!(entry.is_local());
    }

    #[tokio::test]
    async fn disabled_plugin_returns_clear_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cfg = CactusPluginConfig {
            enabled: false,
            ..Default::default()
        };
        cfg.save_to_home(Some(dir.path())).expect("save");

        let provider = CactusProvider::new(
            CactusConfig::new("needle3").with_home_dir(Some(dir.path().to_path_buf())),
        );
        let err = match provider
            .stream(sample_req(), CancellationToken::new())
            .await
        {
            Ok(_) => panic!("expected error when plugin is disabled"),
            Err(err) => err,
        };
        assert!(matches!(err, ProviderError::Refused(_)));
        assert!(err.to_string().contains("disabled"), "{err}");
    }

    #[tokio::test]
    async fn disabled_model_returns_enable_instruction() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut cfg = CactusPluginConfig::default();
        cfg.set_model_enabled("needle3", false);
        cfg.save_to_home(Some(dir.path())).expect("save");

        let provider = CactusProvider::new(
            CactusConfig::new("needle3").with_home_dir(Some(dir.path().to_path_buf())),
        );
        let err = match provider
            .stream(sample_req(), CancellationToken::new())
            .await
        {
            Ok(_) => panic!("expected error when model is disabled"),
            Err(err) => err,
        };
        assert!(matches!(err, ProviderError::Refused(_)));
        assert!(
            err.to_string()
                .contains("vikram-os cactus model on needle3"),
            "{err}"
        );
    }

    #[test]
    fn message_and_tool_formatting_preserves_order_and_key_layout() {
        let req = sample_req();
        let (system, input) = format_prompt(&req);
        assert_eq!(system, "You are a helpful assistant.");
        assert_eq!(input, "User: List files in src/");

        let tools = format_tools_json(&req.tools).expect("tools json");
        assert!(
            tools
                .starts_with(r#"[{"type":"function","function":{"name":"list_dir","description":"#),
            "unexpected tool json layout: {tools}"
        );
        let parsed: Value = serde_json::from_str(&tools).expect("valid json");
        assert_eq!(parsed[0]["function"]["name"], "list_dir");
    }

    #[test]
    fn parse_completion_events_handles_tool_calls_and_plain_text() {
        let route_json = r#"{"type":"call","success":true,"function_calls":[{"name":"list_dir","arguments":{"path":"src"}}],"confidence":0.95}"#;
        let events = parse_completion_events(route_json);
        assert_eq!(events.len(), 2);
        assert!(matches!(
            &events[0],
            ProviderEvent::ToolCallComplete(call) if call.name == "list_dir"
        ));
        assert!(matches!(
            &events[1],
            ProviderEvent::Finished {
                stop_reason: StopReason::ToolUse,
                ..
            }
        ));

        let plain = parse_completion_events("Hello from Cactus");
        assert_eq!(
            plain,
            vec![
                ProviderEvent::TextDelta("Hello from Cactus".to_owned()),
                ProviderEvent::Finished {
                    stop_reason: StopReason::EndTurn,
                    usage: TokenUsage::default(),
                },
            ]
        );
    }

    fn tiny_png_attachment() -> ImageAttachment {
        let img = image::RgbImage::from_fn(2, 2, |x, y| {
            image::Rgb([(x * 100) as u8, (y * 100) as u8, 42])
        });
        let mut png_bytes = Vec::new();
        image::DynamicImage::ImageRgb8(img)
            .write_to(
                &mut std::io::Cursor::new(&mut png_bytes),
                image::ImageFormat::Png,
            )
            .expect("encode png");
        ImageAttachment {
            media_type: "image/png".to_owned(),
            data_base64: base64::engine::general_purpose::STANDARD.encode(&png_bytes),
            label: Some("tiny".to_owned()),
        }
    }

    fn sample_multimodal_req() -> CompletionRequest {
        CompletionRequest {
            session_id: "ses-cactus-vision".to_owned(),
            prefix: vec![ChatMessage::system("You are a helpful assistant.")],
            transcript: vec![ChatMessage::user_with_images(
                "What is in this image?",
                vec![tiny_png_attachment()],
            )],
            volatile_suffix: vec![],
            tools: vec![],
            max_output_tokens: 256,
            reasoning: ReasoningMode::Default,
        }
    }

    #[tokio::test]
    async fn disabled_mirage_with_images_returns_enable_instruction() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut cfg = CactusPluginConfig::default();
        cfg.set_model_enabled("mirage", false);
        cfg.save_to_home(Some(dir.path())).expect("save");

        let provider = CactusProvider::new(
            CactusConfig::new("needle3").with_home_dir(Some(dir.path().to_path_buf())),
        );
        let err = match provider
            .stream(sample_multimodal_req(), CancellationToken::new())
            .await
        {
            Ok(_) => panic!("expected error when mirage is disabled for multimodal request"),
            Err(err) => err,
        };
        assert!(matches!(err, ProviderError::Refused(_)));
        assert!(
            err.to_string().contains("vikram-os cactus model on mirage"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn explicit_mirage_disabled_returns_enable_instruction() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut cfg = CactusPluginConfig::default();
        cfg.set_model_enabled("mirage", false);
        cfg.save_to_home(Some(dir.path())).expect("save");

        let provider = CactusProvider::new(
            CactusConfig::new("mirage").with_home_dir(Some(dir.path().to_path_buf())),
        );
        let err = match provider
            .stream(sample_req(), CancellationToken::new())
            .await
        {
            Ok(_) => panic!("expected error when mirage is disabled"),
            Err(err) => err,
        };
        assert!(matches!(err, ProviderError::Refused(_)));
        assert!(
            err.to_string().contains("vikram-os cactus model on mirage"),
            "{err}"
        );
    }

    #[test]
    fn decode_image_rgb_decodes_png_and_rejects_invalid_base64() {
        let att = tiny_png_attachment();
        let (rgb, w, h) = decode_image_rgb(&att).expect("decode tiny png");
        assert_eq!((w, h), (2, 2));
        assert_eq!(rgb.len(), 2 * 2 * 3);
        assert_eq!(&rgb[0..3], &[0, 0, 42]);

        let bad = ImageAttachment {
            media_type: "image/png".to_owned(),
            data_base64: "not valid base64!!!".to_owned(),
            label: None,
        };
        assert!(decode_image_rgb(&bad).is_err());
    }

    #[test]
    fn format_prompt_with_vision_injects_vision_context() {
        let req = sample_multimodal_req();
        assert!(request_has_images(&req));
        assert!(!request_has_images(&sample_req()));

        let descriptions = vec![vec![], vec!["A 2x2 blue-tinted test square.".to_owned()]];
        let (system, input) = format_prompt_with_vision(&req, &descriptions);
        assert_eq!(system, "You are a helpful assistant.");
        assert_eq!(
            input,
            "User: What is in this image?\n[vision: A 2x2 blue-tinted test square.]"
        );
    }
}
