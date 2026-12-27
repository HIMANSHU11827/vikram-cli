mod artifacts;
mod config_api;
mod hermes;
mod cron;
mod gateway_config;
mod import_sessions;
mod inbox;
mod usage_api;
mod v3_gateway;
mod workspace_api;

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Serialize;
use serde_json::{Value, json};
use tauri::{Emitter, Manager, State};
use vikram_contracts::{
    ApprovalId, Block, BotId, HiveId, Message, PermissionMode, Role, SessionId,
};
use vikram_link::wire::EventKind;
use vikram_link::{Client, Hosted, Hub, TriggerSink};
use vikram_runtime::config::Config;
use vikram_runtime::types::{RuntimeStatus, StateSnapshot, TaskState};
use vikram_store::Store;

const APP_VERSION: &str = concat!("v", env!("CARGO_PKG_VERSION"));

/// The daemon's webhook event store, seen through the hub's trigger routes. Firing a hook writes
/// a `webhook` event into the same `daemon_events` table `vikram cron signal` writes to.
struct DaemonTriggers;

impl TriggerSink for DaemonTriggers {
    fn fire(&self, name: &str, detail: &str) -> Result<String, String> {
        vikram_daemon::cli::webhook_fire(name, detail)
    }

    fn hooks(&self) -> Result<Vec<String>, String> {
        vikram_daemon::cli::webhook_hooks()
    }
}

fn to_value<T: Serialize>(value: &T) -> Result<Value, String> {
    serde_json::to_value(value).map_err(|error| format!("cannot encode reply: {error}"))
}

fn local_store() -> Result<Store, String> {
    Store::open(&vikram_runtime::config::database_path()).map_err(|error| error.to_string())
}

struct BootHold {
    _hub: Option<Hub>,
    _runtime: Option<vikram_runtime::Runtime>,
    _tokio: Option<tokio::runtime::Runtime>,
}

pub(crate) struct Shared {
    client: Client,
    models: Mutex<Vec<String>>,
    preferred_model: Mutex<Option<String>>,
    status: Mutex<String>,
    mode: Mutex<String>,
    questions: Mutex<Vec<QuestionItem>>,
}

pub(crate) struct DesktopState {
    backend: Result<Arc<Shared>, String>,
    _hold: Mutex<Option<BootHold>>,
    pub(crate) hermes: Arc<Mutex<Option<Result<Arc<hermes::HermesBackend>, String>>>>,
}

impl DesktopState {
    pub(crate) fn shared(&self) -> Result<Arc<Shared>, String> {
        self.backend.as_ref().map(Arc::clone).map_err(Clone::clone)
    }
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct ChatRow {
    kind: String,
    text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    ok: Option<bool>,
}

impl ChatRow {
    fn new(kind: &str, text: impl Into<String>) -> Self {
        Self {
            kind: kind.to_string(),
            text: text.into(),
            title: None,
            ok: None,
        }
    }

    fn tool(title: Option<String>, text: impl Into<String>, ok: Option<bool>) -> Self {
        Self {
            kind: "tool".to_string(),
            text: text.into(),
            title,
            ok,
        }
    }
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct SessionInfo {
    id: String,
    title: String,
    age: String,
    group: String,
    status: String,
    updated_ms: u64,
    messages: usize,
    model: Option<String>,
    open: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Bootstrap {
    app_version: String,
    app_update: String,
    backend: String,
    workspace: String,
    profile_initial: String,
    model: String,
    reasoning: String,
    models: Vec<String>,
    reasoning_options: Vec<String>,
    mode: String,
    allowed_modes: Vec<String>,
    sessions: Vec<SessionInfo>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct OpenSessionReply {
    session_id: String,
    title: String,
    model: Option<String>,
    rows: Vec<ChatRow>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SendAck {
    session_id: String,
    title: String,
    model: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SkillItem {
    name: String,
    description: String,
    enabled: bool,
    scope: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ToolItem {
    name: String,
    description: String,
    enabled: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct McpItem {
    name: String,
    transport: String,
    tools: usize,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct BotItem {
    id: String,
    name: String,
    role: String,
    description: String,
    soul: String,
    state: String,
    state_label: String,
    session: Option<String>,
    task: Option<String>,
    unread: usize,
    created_ms: u64,
    progress: Option<f32>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PluginItem {
    id: String,
    name: String,
    state: String,
    enabled: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct MemoryItem {
    scope: String,
    key: String,
    value: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ArchivedSession {
    id: String,
    title: String,
    model: Option<String>,
    created_ms: u64,
    updated_ms: u64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Capabilities {
    skills: Vec<SkillItem>,
    tools: Vec<ToolItem>,
    mcp: Vec<McpItem>,
    errors: Vec<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CronJobItem {
    id: String,
    name: String,
    schedule: String,
    prompt_preview: String,
    enabled: bool,
    last_run_ms: Option<i64>,
    next_run_ms: Option<i64>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PlatformItem {
    platform: String,
    name: String,
    enabled: bool,
    configured: bool,
    detail: Option<String>,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct QuestionItem {
    request_id: String,
    session: String,
    question: String,
    choices: Vec<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ApprovalItem {
    approval: String,
    session: String,
    verb: String,
    resource: String,
    reason: String,
    amendment: Option<String>,
    preview: Option<Value>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ArtifactItem {
    path: String,
    name: String,
    size_bytes: u64,
    modified_ms: u64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ImportOption {
    id: String,
    source: String,
    title: String,
    path: String,
    messages: usize,
    modified_ms: u64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ImportScan {
    claude: Vec<ImportOption>,
    codex: Vec<ImportOption>,
    skipped_huge: usize,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PreviewItem {
    role: String,
    text: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ImportResult {
    session_id: String,
    title: String,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or_default()
}

fn backend_label(status: &RuntimeStatus) -> String {
    match status {
        RuntimeStatus::Active | RuntimeStatus::Idle => "Backend ready".to_string(),
        RuntimeStatus::Initializing => "Backend starting".to_string(),
        RuntimeStatus::Stopping => "Backend stopping".to_string(),
        RuntimeStatus::Error(error) => format!("Backend error: {error}"),
    }
}

fn age_and_group(updated_ms: u64) -> (String, String) {
    let delta = now_ms().saturating_sub(updated_ms);
    let age = if updated_ms == 0 || delta < 60_000 {
        "now".to_string()
    } else if delta < 3_600_000 {
        format!("{}m", delta / 60_000)
    } else if delta < 86_400_000 {
        format!("{}h", delta / 3_600_000)
    } else {
        format!("{}d", delta / 86_400_000)
    };
    let group = if delta < 86_400_000 {
        "today"
    } else if delta < 7 * 86_400_000 {
        "thisWeek"
    } else if delta < 31 * 86_400_000 {
        "thisMonth"
    } else {
        "older"
    };
    (age, group.to_string())
}

fn truncate_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        text.to_string()
    } else {
        text.chars().take(max).collect()
    }
}

fn draft_title(text: &str) -> String {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        "New session".to_string()
    } else {
        truncate_chars(trimmed, 48)
    }
}

fn profile_initial() -> String {
    std::env::var("USER")
        .or_else(|_| std::env::var("USERNAME"))
        .ok()
        .and_then(|user| user.trim().chars().next())
        .map(|ch| ch.to_uppercase().collect())
        .unwrap_or_else(|| "V".to_string())
}

fn workspace_name(root: &Path) -> String {
    root.file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.trim().is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| root.display().to_string())
}

fn config_value() -> Value {
    let path = vikram_runtime::config::config_path();
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_else(|| Value::Object(serde_json::Map::new()))
}

fn reasoning_label(value: &Value) -> String {
    let thinking = value
        .get("thinking")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if !thinking {
        return "Off".to_string();
    }
    match value.get("thinking_effort").and_then(Value::as_str) {
        Some("low") => "Low".to_string(),
        Some("medium") => "Med".to_string(),
        Some("high") => "High".to_string(),
        _ => "On".to_string(),
    }
}

fn boot_client() -> Result<(Client, BootHold, String), String> {
    if let Some(client) = Client::discover() {
        let status = client
            .status()
            .map(|status| backend_label(&status))
            .unwrap_or_else(|_| "Backend ready".to_string());
        return Ok((
            client,
            BootHold {
                _hub: None,
                _runtime: None,
                _tokio: None,
            },
            status,
        ));
    }
    let config = Config::load().map_err(|error| error.to_string())?;
    let tokio = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|error| format!("cannot start the async runtime: {error}"))?;
    let runtime = tokio
        .block_on(vikram_runtime::Runtime::start(config))
        .map_err(|error| error.to_string())?;
    let (client, hub, status) = match Hub::start_with_triggers(
        runtime.handle(),
        tokio.handle().clone(),
        "desktop",
        Some(Arc::new(DaemonTriggers)),
    ) {
        Ok(Hosted::Started(hub)) => {
            let client = hub.client();
            let status = client
                .status()
                .map(|status| backend_label(&status))
                .unwrap_or_else(|_| "Backend ready".to_string());
            (client, Some(hub), status)
        }
        Ok(Hosted::AlreadyLive(file)) => {
            let client = Client::from_file(file);
            let status = client
                .status()
                .map(|status| backend_label(&status))
                .unwrap_or_else(|_| "Backend ready".to_string());
            (client, None, status)
        }
        Err(error) => return Err(error),
    };
    Ok((
        client,
        BootHold {
            _hub: hub,
            _runtime: Some(runtime),
            _tokio: Some(tokio),
        },
        status,
    ))
}

fn rows_for_message(message: &Message, out: &mut Vec<ChatRow>) {
    match message.role {
        Role::System => {}
        Role::Tool => {
            for block in &message.blocks {
                if let Block::ToolResult { content, ok, .. } = block {
                    out.push(ChatRow::tool(
                        None,
                        truncate_chars(content, 65_536),
                        Some(*ok),
                    ));
                }
            }
        }
        Role::User => {
            let mut text = String::new();
            for block in &message.blocks {
                if let Block::Text { text: part, .. } = block {
                    if !text.is_empty() {
                        text.push('\n');
                    }
                    text.push_str(part);
                }
            }
            if !text.trim().is_empty() {
                out.push(ChatRow::new("user", text));
            }
        }
        Role::Assistant => {
            let mut pending = String::new();
            for block in &message.blocks {
                match block {
                    Block::Text { text, .. } => {
                        if !pending.is_empty() {
                            pending.push('\n');
                        }
                        pending.push_str(text);
                    }
                    Block::Reasoning { text, .. } => {
                        if !pending.trim().is_empty() {
                            out.push(ChatRow::new("assistant", pending.clone()));
                            pending.clear();
                        }
                        if !text.trim().is_empty() {
                            out.push(ChatRow::new("reasoning", text.clone()));
                        }
                    }
                    Block::ToolCall { call } => {
                        if !pending.trim().is_empty() {
                            out.push(ChatRow::new("assistant", pending.clone()));
                            pending.clear();
                        }
                        let arguments = serde_json::to_string(&call.arguments)
                            .unwrap_or_else(|_| String::new());
                        out.push(ChatRow::tool(
                            Some(call.name.clone()),
                            truncate_chars(&arguments, 200),
                            None,
                        ));
                    }
                    Block::ToolResult { content, ok, .. } => {
                        if !pending.trim().is_empty() {
                            out.push(ChatRow::new("assistant", pending.clone()));
                            pending.clear();
                        }
                        out.push(ChatRow::tool(
                            None,
                            truncate_chars(content, 65_536),
                            Some(*ok),
                        ));
                    }
                    Block::Image { .. } => {}
                }
            }
            if !pending.trim().is_empty() {
                out.push(ChatRow::new("assistant", pending));
            }
        }
    }
}

fn rows_for_messages(messages: &[Message]) -> Vec<ChatRow> {
    let mut rows = Vec::new();
    for message in messages {
        rows_for_message(message, &mut rows);
    }
    rows
}

fn session_infos(
    client: &Client,
    snapshot: Option<&StateSnapshot>,
) -> Result<Vec<SessionInfo>, String> {
    let catalogue = client.session_catalogue()?;
    let mut out = Vec::with_capacity(catalogue.len());
    for row in catalogue {
        let (age, group) = age_and_group(row.updated_ms);
        let status = snapshot
            .and_then(|snap| snap.sessions.iter().find(|s| s.id == row.id))
            .map(|s| {
                if s.status.trim().is_empty() {
                    format!("{:?}", s.turn).to_lowercase()
                } else {
                    s.status.clone()
                }
            })
            .unwrap_or_else(|| "idle".to_string());
        out.push(SessionInfo {
            id: row.id.to_string(),
            title: row.title,
            age,
            group,
            status,
            updated_ms: row.updated_ms,
            messages: row.messages,
            model: row.model,
            open: row.open,
        });
    }
    out.sort_by_key(|a| std::cmp::Reverse(a.updated_ms));
    Ok(out)
}

fn current_model(shared: &Shared, snapshot: Option<&StateSnapshot>) -> String {
    if let Some(preferred) = shared.preferred_model.lock().unwrap().clone()
        && !preferred.trim().is_empty()
    {
        return preferred;
    }
    snapshot
        .and_then(|snap| snap.metrics.model.clone())
        .filter(|model| !model.trim().is_empty())
        .or_else(|| {
            Config::load()
                .ok()
                .map(|config| config.model)
                .filter(|model| !model.trim().is_empty())
        })
        .unwrap_or_default()
}

fn spawn_event_thread(handle: tauri::AppHandle, shared: Arc<Shared>) {
    let _ = std::thread::Builder::new()
        .name("vikram-desktop-events".to_string())
        .spawn(move || match shared.client.events() {
            Ok(events) => {
                while let Ok(wire) = events.recv() {
                    match &wire.event {
                        EventKind::ModelsListed { models, error } => {
                            if error.is_none() {
                                *shared.models.lock().unwrap() = models.clone();
                            }
                        }
                        EventKind::Status { status } => {
                            *shared.status.lock().unwrap() = backend_label(status);
                        }
                        EventKind::UserQuestion {
                            session,
                            question,
                            choices,
                            request_id,
                        } => {
                            let mut questions = shared.questions.lock().unwrap();
                            if !questions.iter().any(|row| row.request_id == *request_id) {
                                questions.push(QuestionItem {
                                    request_id: request_id.clone(),
                                    session: session.to_string(),
                                    question: question.clone(),
                                    choices: choices.clone(),
                                });
                            }
                        }
                        EventKind::UserAnswerResolved { request_id, .. } => {
                            shared
                                .questions
                                .lock()
                                .unwrap()
                                .retain(|row| row.request_id != *request_id);
                        }
                        _ => {}
                    }
                    let payload: Value = serde_json::to_value(&wire).unwrap_or(Value::Null);
                    let _ = handle.emit("vikram-event", payload);
                }
                let _ = handle.emit("vikram-event", json!({ "type": "stream_closed" }));
            }
            Err(error) => {
                let _ = handle.emit(
                    "vikram-event",
                    json!({ "type": "error", "text": format!("event stream: {error}") }),
                );
            }
        });
}

#[tauri::command]
async fn bootstrap(state: State<'_, DesktopState>) -> Result<Bootstrap, String> {
    let shared = state.shared()?;
    let client = shared.client.clone();
    let snapshot = client.snapshot()?;
    let status = backend_label(&snapshot.status);
    *shared.status.lock().unwrap() = status.clone();
    let model = current_model(&shared, Some(&snapshot));
    let mut models = shared.models.lock().unwrap().clone();
    if models.is_empty() && !model.is_empty() {
        models.push(model.clone());
    } else if !model.is_empty() && !models.iter().any(|m| m == &model) {
        models.insert(0, model.clone());
    }
    let reasoning = reasoning_label(&config_value());
    let mode = snapshot.mode.as_str().to_string();
    *shared.mode.lock().unwrap() = mode.clone();
    let sessions = session_infos(&client, Some(&snapshot))?;
    Ok(Bootstrap {
        app_version: APP_VERSION.to_string(),
        app_update: String::new(),
        backend: status,
        workspace: workspace_name(&snapshot.workspace_root),
        profile_initial: profile_initial(),
        model,
        reasoning,
        models,
        reasoning_options: ["Off", "On", "Low", "Med", "High"]
            .iter()
            .map(|option| (*option).to_string())
            .collect(),
        mode,
        allowed_modes: PermissionMode::all()
            .iter()
            .map(|mode| mode.as_str().to_string())
            .collect(),
        sessions,
    })
}

#[tauri::command]
async fn refresh_sessions(state: State<'_, DesktopState>) -> Result<Vec<SessionInfo>, String> {
    let shared = state.shared()?;
    let client = shared.client.clone();
    let snapshot = client.snapshot()?;
    session_infos(&client, Some(&snapshot))
}

#[tauri::command]
async fn open_session(
    state: State<'_, DesktopState>,
    session_id: String,
) -> Result<OpenSessionReply, String> {
    let shared = state.shared()?;
    let client = shared.client.clone();
    if session_id.trim().is_empty() {
        return Err("session id is empty".to_string());
    }
    let opened = client.open_session(&SessionId::new(&session_id))?;
    let snapshot = client.snapshot()?;
    let requested = SessionId::new(&session_id);
    let found = snapshot
        .sessions
        .iter()
        .find(|session| session.id == opened)
        .or_else(|| {
            snapshot
                .sessions
                .iter()
                .find(|session| session.id == requested)
        });
    let Some(found) = found else {
        return Err(format!(
            "session {session_id} was not found in the snapshot"
        ));
    };
    if found.model.is_some() && !found.model.as_deref().unwrap_or("").trim().is_empty() {
        *shared.preferred_model.lock().unwrap() = found.model.clone();
    }
    Ok(OpenSessionReply {
        session_id: found.id.to_string(),
        title: found.title.clone(),
        model: found.model.clone(),
        rows: rows_for_messages(&found.messages),
    })
}

#[tauri::command]
async fn send_message(
    state: State<'_, DesktopState>,
    session_id: String,
    text: String,
    model: Option<String>,
) -> Result<SendAck, String> {
    let shared = state.shared()?;
    let client = shared.client.clone();
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err("message is empty".to_string());
    }
    let is_new = session_id.trim().is_empty();
    let title = draft_title(trimmed);
    let id = if is_new {
        client.create_session(Some(&title))?
    } else {
        SessionId::new(session_id)
    };
    let chosen = model
        .filter(|value| !value.trim().is_empty())
        .or_else(|| shared.preferred_model.lock().unwrap().clone());
    if let Some(chosen_model) = chosen.clone() {
        client.set_model(&id, &chosen_model)?;
        *shared.preferred_model.lock().unwrap() = Some(chosen_model);
    }
    client.submit(&id, trimmed)?;
    Ok(SendAck {
        session_id: id.to_string(),
        title: if is_new { title } else { String::new() },
        model: chosen,
    })
}

#[tauri::command]
async fn cancel_turn(state: State<'_, DesktopState>, session_id: String) -> Result<(), String> {
    let shared = state.shared()?;
    shared.client.cancel(&SessionId::new(session_id))
}

#[tauri::command]
async fn set_model(
    state: State<'_, DesktopState>,
    session_id: String,
    model: String,
) -> Result<String, String> {
    let shared = state.shared()?;
    let model = model.trim().to_string();
    if model.is_empty() {
        return Err("model is empty".to_string());
    }
    if !session_id.trim().is_empty() {
        shared
            .client
            .set_model(&SessionId::new(session_id), &model)?;
    }
    *shared.preferred_model.lock().unwrap() = Some(model.clone());
    Ok(model)
}

#[tauri::command]
async fn refresh_models(state: State<'_, DesktopState>) -> Result<(), String> {
    let shared = state.shared()?;
    shared.client.refresh_models()
}

#[tauri::command]
async fn set_reasoning(
    state: State<'_, DesktopState>,
    reasoning: String,
) -> Result<String, String> {
    let shared = state.shared()?;
    let patch = match reasoning.trim() {
        "Off" => json!({ "thinking": false, "thinking_effort": null }),
        "On" => json!({ "thinking": true, "thinking_effort": null }),
        "Low" => json!({ "thinking": true, "thinking_effort": "low" }),
        "Med" => json!({ "thinking": true, "thinking_effort": "medium" }),
        "High" => json!({ "thinking": true, "thinking_effort": "high" }),
        other => return Err(format!("unknown reasoning level `{other}`")),
    };
    let updated = config_api::update_config(&patch)?;
    shared.client.reload_config()?;
    Ok(reasoning_label(&updated))
}

#[tauri::command]
async fn rename_session(
    state: State<'_, DesktopState>,
    session_id: String,
    title: String,
) -> Result<bool, String> {
    let shared = state.shared()?;
    let title = title.trim().to_string();
    if session_id.trim().is_empty() || title.is_empty() {
        return Ok(false);
    }
    match shared
        .client
        .rename_session(&SessionId::new(session_id), &title)
    {
        Ok(()) => Ok(true),
        Err(error) => Err(error),
    }
}

#[tauri::command]
async fn set_mode(
    state: State<'_, DesktopState>,
    session_id: String,
    mode: String,
) -> Result<String, String> {
    let shared = state.shared()?;
    if session_id.trim().is_empty() {
        return Err("open a session before changing permission mode".to_string());
    }
    let parsed =
        PermissionMode::parse(&mode).ok_or_else(|| format!("unknown permission mode `{mode}`"))?;
    shared
        .client
        .set_mode(&SessionId::new(session_id), parsed.as_str())?;
    let label = parsed.as_str().to_string();
    *shared.mode.lock().unwrap() = label.clone();
    Ok(label)
}

#[tauri::command]
async fn capabilities(state: State<'_, DesktopState>) -> Result<Capabilities, String> {
    let shared = state.shared()?;
    let client = shared.client.clone();
    let mut errors = Vec::new();
    let skills = match client.skill_list() {
        Ok(list) => list
            .into_iter()
            .map(|skill| SkillItem {
                name: skill.name,
                description: skill.description,
                enabled: skill.enabled,
                scope: skill.scope,
            })
            .collect(),
        Err(error) => {
            errors.push(format!("skills: {error}"));
            Vec::new()
        }
    };
    let tools = match client.tool_specs() {
        Ok(list) => list
            .into_iter()
            .map(|(spec, enabled)| ToolItem {
                name: spec.name,
                description: spec.description,
                enabled,
            })
            .collect(),
        Err(error) => {
            errors.push(format!("tools: {error}"));
            Vec::new()
        }
    };
    let mcp = match client.mcp_servers() {
        Ok(list) => list
            .into_iter()
            .map(|(name, transport, tools)| McpItem {
                name,
                transport,
                tools,
            })
            .collect(),
        Err(error) => {
            errors.push(format!("mcp: {error}"));
            Vec::new()
        }
    };
    Ok(Capabilities {
        skills,
        tools,
        mcp,
        errors,
    })
}

#[tauri::command]
async fn list_bots(state: State<'_, DesktopState>) -> Result<Vec<BotItem>, String> {
    let shared = state.shared()?;
    let bots = shared.client.bots()?;
    Ok(bots
        .into_iter()
        .map(|bot| BotItem {
            id: bot.profile.id.to_string(),
            name: bot.profile.name,
            role: bot.profile.role,
            description: bot.profile.description,
            soul: bot.profile.soul,
            state: format!("{:?}", bot.state).to_lowercase(),
            state_label: bot.state.label().to_string(),
            session: bot.session.map(|session| session.to_string()),
            task: bot.current_task,
            unread: bot.unread,
            created_ms: bot.profile.created_ms,
            progress: bot.progress,
        })
        .collect())
}

// ---- sessions: archive, delete, compact, export, pending queue, feedback, approvals ----

#[tauri::command]
async fn archive_session(state: State<'_, DesktopState>, session_id: String) -> Result<(), String> {
    let shared = state.shared()?;
    let id = SessionId::new(session_id);
    let _ = shared.client.close_session(&id);
    local_store()?
        .set_session_status(&id, "archived", now_ms())
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn unarchive_session(
    state: State<'_, DesktopState>,
    session_id: String,
) -> Result<(), String> {
    let _ = state.shared()?;
    local_store()?
        .set_session_status(&SessionId::new(session_id), "active", now_ms())
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn list_archived_sessions() -> Result<Vec<ArchivedSession>, String> {
    let rows = local_store()?
        .list_all_sessions()
        .map_err(|error| error.to_string())?;
    Ok(rows
        .into_iter()
        .filter(|row| row.status == "archived")
        .map(|row| ArchivedSession {
            id: row.id.to_string(),
            title: row.title,
            model: row.model,
            created_ms: row.created_ms,
            updated_ms: row.updated_ms,
        })
        .collect())
}

#[tauri::command]
async fn delete_session(state: State<'_, DesktopState>, session_id: String) -> Result<(), String> {
    let shared = state.shared()?;
    let id = SessionId::new(session_id);
    let _ = shared.client.close_session(&id);
    local_store()?
        .delete_session(&id)
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn compact_session(
    state: State<'_, DesktopState>,
    session_id: String,
) -> Result<Value, String> {
    let shared = state.shared()?;
    let report = shared.client.compact_now(&SessionId::new(session_id))?;
    to_value(&report)
}

#[tauri::command]
async fn export_session(
    state: State<'_, DesktopState>,
    session_id: String,
    format: String,
) -> Result<String, String> {
    let shared = state.shared()?;
    let format = if format.trim().is_empty() {
        "markdown".to_string()
    } else {
        format.trim().to_string()
    };
    shared
        .client
        .export_session(&SessionId::new(session_id), &format)
}

#[tauri::command]
async fn close_session(state: State<'_, DesktopState>, session_id: String) -> Result<(), String> {
    let shared = state.shared()?;
    shared.client.close_session(&SessionId::new(session_id))
}

#[tauri::command]
async fn steer_session(
    state: State<'_, DesktopState>,
    session_id: String,
    text: String,
) -> Result<(), String> {
    let shared = state.shared()?;
    let text = text.trim();
    if text.is_empty() {
        return Err("steer text is empty".to_string());
    }
    shared.client.steer(&SessionId::new(session_id), text)
}

#[tauri::command]
async fn answer_question(
    state: State<'_, DesktopState>,
    request_id: String,
    answer: String,
) -> Result<(), String> {
    let shared = state.shared()?;
    shared.client.answer_question(&request_id, &answer)?;
    shared
        .questions
        .lock()
        .unwrap()
        .retain(|row| row.request_id != request_id);
    Ok(())
}

#[tauri::command]
async fn dismiss_question(
    state: State<'_, DesktopState>,
    request_id: String,
) -> Result<(), String> {
    let shared = state.shared()?;
    shared.client.dismiss_question(&request_id)?;
    shared
        .questions
        .lock()
        .unwrap()
        .retain(|row| row.request_id != request_id);
    Ok(())
}

#[tauri::command]
async fn list_questions(state: State<'_, DesktopState>) -> Result<Vec<QuestionItem>, String> {
    let shared = state.shared()?;
    let rows = shared.questions.lock().unwrap().clone();
    Ok(rows)
}

#[tauri::command]
async fn pending_update(
    state: State<'_, DesktopState>,
    session_id: String,
    target: String,
    text: String,
) -> Result<(), String> {
    let shared = state.shared()?;
    shared
        .client
        .pending_update(&SessionId::new(session_id), &target, &text)
}

#[tauri::command]
async fn pending_remove(
    state: State<'_, DesktopState>,
    session_id: String,
    target: String,
) -> Result<(), String> {
    let shared = state.shared()?;
    shared
        .client
        .pending_remove(&SessionId::new(session_id), &target)
}

#[tauri::command]
async fn pending_move(
    state: State<'_, DesktopState>,
    session_id: String,
    target: String,
    delta: isize,
) -> Result<(), String> {
    let shared = state.shared()?;
    shared
        .client
        .pending_move(&SessionId::new(session_id), &target, delta)
}

#[tauri::command]
async fn pending_flip(
    state: State<'_, DesktopState>,
    session_id: String,
    target: String,
) -> Result<(), String> {
    let shared = state.shared()?;
    shared
        .client
        .pending_flip(&SessionId::new(session_id), &target)
}

#[tauri::command]
async fn run_user_command(
    state: State<'_, DesktopState>,
    session_id: String,
    command: String,
) -> Result<(), String> {
    let shared = state.shared()?;
    let command = command.trim();
    if command.is_empty() {
        return Err("command is empty".to_string());
    }
    shared
        .client
        .run_user_command(&SessionId::new(session_id), command)
}

#[tauri::command]
async fn allow_list(state: State<'_, DesktopState>) -> Result<Value, String> {
    let shared = state.shared()?;
    let rules = shared.client.allow_list()?;
    to_value(&rules)
}

#[tauri::command]
async fn allow_rule(
    state: State<'_, DesktopState>,
    session_id: String,
    amendment: String,
) -> Result<Value, String> {
    let shared = state.shared()?;
    shared
        .client
        .allow(&SessionId::new(session_id), amendment.trim())?;
    let rules = shared.client.allow_list()?;
    to_value(&rules)
}

#[tauri::command]
async fn unallow_rule(state: State<'_, DesktopState>, index: usize) -> Result<Value, String> {
    let shared = state.shared()?;
    let removed = shared.client.unallow(index)?;
    to_value(&removed)
}

#[tauri::command]
async fn record_feedback(
    state: State<'_, DesktopState>,
    session_id: String,
    text: String,
) -> Result<String, String> {
    let shared = state.shared()?;
    let text = text.trim();
    if text.is_empty() {
        return Err("feedback text is empty".to_string());
    }
    shared
        .client
        .record_feedback(&SessionId::new(session_id), text)
}

#[tauri::command]
async fn set_verify_command(
    state: State<'_, DesktopState>,
    session_id: String,
    command: Option<String>,
) -> Result<(), String> {
    let shared = state.shared()?;
    let command = command
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty());
    shared
        .client
        .set_verify_command(&SessionId::new(session_id), command)
}

#[tauri::command]
async fn list_approvals(state: State<'_, DesktopState>) -> Result<Vec<ApprovalItem>, String> {
    let shared = state.shared()?;
    let rows = shared.client.approvals()?;
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let preview = match row.preview {
            Some(preview) => Some(
                serde_json::to_value(preview)
                    .map_err(|error| format!("cannot encode approval preview: {error}"))?,
            ),
            None => None,
        };
        out.push(ApprovalItem {
            approval: row.approval.to_string(),
            session: row.session.to_string(),
            verb: row.verb,
            resource: row.resource,
            reason: row.reason,
            amendment: row.amendment,
            preview,
        });
    }
    Ok(out)
}

#[tauri::command]
async fn answer_approval(
    state: State<'_, DesktopState>,
    approval: String,
    allow: bool,
    persist: bool,
) -> Result<(), String> {
    let shared = state.shared()?;
    shared
        .client
        .answer_approval(&ApprovalId::new(approval), allow, persist)
}

#[tauri::command]
async fn snapshot(state: State<'_, DesktopState>) -> Result<Value, String> {
    let shared = state.shared()?;
    let snap = shared.client.snapshot()?;
    to_value(&snap)
}

#[tauri::command]
async fn runtime_metrics(state: State<'_, DesktopState>) -> Result<Value, String> {
    let shared = state.shared()?;
    let metrics = shared.client.metrics()?;
    to_value(&metrics)
}

#[tauri::command]
async fn runtime_status(state: State<'_, DesktopState>) -> Result<Value, String> {
    let shared = state.shared()?;
    let status = shared.client.status()?;
    to_value(&status)
}

// ---- cron (host-local daemon jobs) ----

#[tauri::command]
async fn list_cron_jobs() -> Result<Vec<CronJobItem>, String> {
    let rows = cron::list_jobs()?;
    Ok(rows
        .into_iter()
        .map(|row| CronJobItem {
            id: row.id,
            name: row.name,
            schedule: row.schedule,
            prompt_preview: row.prompt_preview,
            enabled: row.enabled,
            last_run_ms: row.last_run_ms,
            next_run_ms: row.next_run_ms,
        })
        .collect())
}

#[tauri::command]
async fn cron_list() -> Result<Vec<cron::CronJobRow>, String> {
    cron::list_jobs()
}

#[tauri::command]
async fn cron_get(needle: String) -> Result<cron::CronJobRow, String> {
    cron::get_job(&needle)
}

#[tauri::command]
async fn cron_create(name: String, schedule: String, prompt: String) -> Result<(), String> {
    cron::create_job(&name, &schedule, &prompt).map(|_| ())
}

#[tauri::command]
async fn cron_update(
    needle: String,
    patch: cron::CronJobPatch,
) -> Result<cron::CronJobRow, String> {
    cron::update_job(&needle, patch)
}

#[tauri::command]
async fn cron_set_enabled(id: String, enabled: bool) -> Result<(), String> {
    cron::set_job_enabled(&id, enabled).map(|_| ())
}

#[tauri::command]
async fn cron_delete(id: String) -> Result<(), String> {
    cron::delete_job(&id)
}

#[tauri::command]
async fn cron_run_now(needle: String) -> Result<cron::CronJobRow, String> {
    cron::run_job_now(&needle)
}

#[tauri::command]
async fn cron_history(
    needle: String,
    limit: Option<usize>,
) -> Result<Vec<cron::CronRunRow>, String> {
    cron::job_history(&needle, limit.unwrap_or(50).clamp(1, 500))
}

// ---- gateway platforms ----

#[tauri::command]
async fn list_platforms() -> Result<Vec<PlatformItem>, String> {
    let rows = gateway_config::list_platforms()?;
    Ok(rows
        .into_iter()
        .map(|row| PlatformItem {
            platform: row.name.clone(),
            name: platform_display_name(&row.name),
            enabled: row.enabled,
            configured: row.configured,
            detail: if row.fields.is_empty() {
                None
            } else {
                Some(row.fields.join(", "))
            },
        })
        .collect())
}

fn platform_display_name(platform: &str) -> String {
    let mut chars = platform.replace('_', " ").chars().collect::<Vec<_>>();
    if let Some(first) = chars.first_mut() {
        *first = first.to_uppercase().next().unwrap_or(*first);
    }
    chars.into_iter().collect()
}

#[tauri::command]
async fn set_platform_enabled(platform: String, enabled: bool) -> Result<(), String> {
    gateway_config::set_enabled(&platform, enabled)
}

#[tauri::command]
async fn set_platform_credential(
    platform: String,
    field: String,
    value: String,
) -> Result<(), String> {
    gateway_config::set_credential(&platform, &field, &value)
}

#[tauri::command]
async fn gateway_platforms() -> Result<Vec<gateway_config::PlatformInfo>, String> {
    gateway_config::list_platforms()
}

#[tauri::command]
async fn gateway_set_credential(
    platform: String,
    field: String,
    value: String,
) -> Result<(), String> {
    gateway_config::set_credential(&platform, &field, &value)
}

#[tauri::command]
async fn gateway_set_enabled(platform: String, enabled: bool) -> Result<(), String> {
    gateway_config::set_enabled(&platform, enabled)
}

// ---- external session import ----

fn parse_import_source(source: &str) -> Result<import_sessions::ExternalSource, String> {
    match source.trim().to_lowercase().replace('_', "-").as_str() {
        "claude" | "claude-code" | "claudecode" => Ok(import_sessions::ExternalSource::ClaudeCode),
        "codex" => Ok(import_sessions::ExternalSource::Codex),
        other => Err(format!(
            "unknown import source '{other}' (expected 'claude' or 'codex')"
        )),
    }
}

fn source_label(source: import_sessions::ExternalSource) -> &'static str {
    match source {
        import_sessions::ExternalSource::ClaudeCode => "claude",
        import_sessions::ExternalSource::Codex => "codex",
    }
}

#[tauri::command]
async fn list_imports() -> Result<ImportScan, String> {
    let discovery = import_sessions::discover_home();
    let mut claude = Vec::new();
    let mut codex = Vec::new();
    for session in discovery.sessions {
        let item = ImportOption {
            id: session.path.display().to_string(),
            source: source_label(session.source).to_string(),
            title: session.title,
            path: session.path.display().to_string(),
            messages: session.message_count,
            modified_ms: session.updated_ms,
        };
        match session.source {
            import_sessions::ExternalSource::ClaudeCode => claude.push(item),
            import_sessions::ExternalSource::Codex => codex.push(item),
        }
    }
    Ok(ImportScan {
        claude,
        codex,
        skipped_huge: discovery.skipped_huge,
    })
}

#[tauri::command]
async fn preview_import(source: String, path: String) -> Result<Vec<PreviewItem>, String> {
    let source = parse_import_source(&source)?;
    let parsed = import_sessions::parse_session_full(Path::new(&path), source)?;
    Ok(parsed
        .messages
        .into_iter()
        .map(|message| PreviewItem {
            role: message.role.label().to_string(),
            text: message.text,
        })
        .collect())
}

#[tauri::command]
async fn import_session(
    state: State<'_, DesktopState>,
    source: String,
    path: String,
) -> Result<ImportResult, String> {
    let shared = state.shared()?;
    let source = parse_import_source(&source)?;
    let parsed = import_sessions::parse_session_full(Path::new(&path), source)?;
    if parsed.messages.is_empty() {
        return Err(format!("no readable messages in {path}"));
    }
    let title = parsed
        .title
        .as_deref()
        .map(|value| import_sessions::flatten(value, 60))
        .filter(|value| !value.is_empty())
        .or_else(|| {
            parsed
                .messages
                .iter()
                .find(|message| message.role == import_sessions::ExternalRole::User)
                .map(|message| import_sessions::flatten(&message.text, 60))
        })
        .unwrap_or_else(|| "Imported session".to_string());
    let session = shared.client.create_session(Some(&title))?;
    let transcript = import_sessions::transcript_for_import(
        source,
        Path::new(&path),
        &title,
        &parsed.messages,
        parsed.total_count,
    );
    shared.client.post_message(&session, &transcript)?;
    Ok(ImportResult {
        session_id: session.to_string(),
        title,
    })
}

#[tauri::command]
async fn import_discover() -> Result<import_sessions::Discovery, String> {
    Ok(import_sessions::discover_home())
}

#[tauri::command]
async fn import_preview(
    path: String,
    source: import_sessions::ExternalSource,
) -> Result<import_sessions::ParsedSession, String> {
    import_sessions::parse_session_full(Path::new(&path), source)
}

// ---- workspace artifacts ----

#[tauri::command]
async fn list_artifacts(state: State<'_, DesktopState>) -> Result<Vec<ArtifactItem>, String> {
    let shared = state.shared()?;
    let root = shared.client.workspace_root()?;
    let rows = artifacts::walk_artifacts(&root);
    Ok(rows
        .into_iter()
        .map(|row| {
            let name = Path::new(&row.path)
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| row.path.clone());
            ArtifactItem {
                path: row.path,
                name,
                size_bytes: row.size_bytes,
                modified_ms: row.modified_ms,
            }
        })
        .collect())
}

#[tauri::command]
async fn artifacts_list(
    state: State<'_, DesktopState>,
) -> Result<Vec<artifacts::ArtifactRow>, String> {
    let shared = state.shared()?;
    let root = shared.client.workspace_root()?;
    Ok(artifacts::walk_artifacts(&root))
}

#[tauri::command]
async fn artifact_read(
    state: State<'_, DesktopState>,
    path: String,
) -> Result<artifacts::FilePreview, String> {
    let shared = state.shared()?;
    let root = shared.client.workspace_root()?;
    artifacts::read_workspace_file(&root, &path)
}

// ---- inbox (daemon notices) ----

#[tauri::command]
async fn inbox_list() -> Result<Vec<inbox::NoticeRow>, String> {
    inbox::list_notices()
}

#[tauri::command]
async fn inbox_clear() -> Result<bool, String> {
    inbox::clear_notices()
}

// ---- skills ----

#[tauri::command]
async fn skill_list(state: State<'_, DesktopState>) -> Result<Value, String> {
    let shared = state.shared()?;
    let skills = shared.client.skill_list()?;
    to_value(&skills)
}

#[tauri::command]
async fn skill_get(state: State<'_, DesktopState>, name: String) -> Result<Option<Value>, String> {
    let shared = state.shared()?;
    match shared.client.skill_get(&name)? {
        Some(skill) => Ok(Some(to_value(&skill)?)),
        None => Ok(None),
    }
}

#[tauri::command]
async fn skill_create(
    state: State<'_, DesktopState>,
    name: String,
    description: String,
    body: String,
) -> Result<(), String> {
    let shared = state.shared()?;
    shared
        .client
        .skill_create(name.trim(), description.trim(), &body)
}

#[tauri::command]
async fn skill_rename(
    state: State<'_, DesktopState>,
    name: String,
    new_name: String,
) -> Result<(), String> {
    let shared = state.shared()?;
    shared.client.skill_rename(name.trim(), new_name.trim())
}

#[tauri::command]
async fn skill_delete(state: State<'_, DesktopState>, name: String) -> Result<(), String> {
    let shared = state.shared()?;
    shared.client.skill_delete(name.trim())
}

#[tauri::command]
async fn skill_import(state: State<'_, DesktopState>, path: String) -> Result<(), String> {
    let shared = state.shared()?;
    shared.client.skill_import(path.trim())
}

#[tauri::command]
async fn skill_enable(state: State<'_, DesktopState>, name: String) -> Result<(), String> {
    let shared = state.shared()?;
    shared.client.skill_enable(name.trim())
}

#[tauri::command]
async fn skill_disable(state: State<'_, DesktopState>, name: String) -> Result<(), String> {
    let shared = state.shared()?;
    shared.client.skill_disable(name.trim())
}

// ---- tools ----

#[tauri::command]
async fn tools_list(state: State<'_, DesktopState>) -> Result<Vec<ToolItem>, String> {
    let shared = state.shared()?;
    let list = shared.client.tool_specs()?;
    Ok(list
        .into_iter()
        .map(|(spec, enabled)| ToolItem {
            name: spec.name,
            description: spec.description,
            enabled,
        })
        .collect())
}

#[tauri::command]
async fn tool_enable(state: State<'_, DesktopState>, name: String) -> Result<(), String> {
    let shared = state.shared()?;
    shared.client.tool_enable(name.trim())
}

#[tauri::command]
async fn tool_disable(state: State<'_, DesktopState>, name: String) -> Result<(), String> {
    let shared = state.shared()?;
    shared.client.tool_disable(name.trim())
}

// ---- MCP: config file and runtime visibility ----

#[tauri::command]
async fn mcp_config_list() -> Result<Vec<config_api::McpServerItem>, String> {
    config_api::mcp_list()
}

#[tauri::command]
async fn mcp_config_save(
    input: config_api::McpServerInput,
) -> Result<config_api::McpServerItem, String> {
    config_api::mcp_save(&input)
}

#[tauri::command]
async fn mcp_config_set_enabled(
    name: String,
    enabled: bool,
) -> Result<config_api::McpServerItem, String> {
    config_api::mcp_set_enabled(&name, enabled)
}

#[tauri::command]
async fn mcp_config_remove(name: String) -> Result<(), String> {
    config_api::mcp_remove(&name)
}

#[tauri::command]
async fn mcp_runtime_list(state: State<'_, DesktopState>) -> Result<Vec<McpItem>, String> {
    let shared = state.shared()?;
    let list = shared.client.mcp_servers()?;
    Ok(list
        .into_iter()
        .map(|(name, transport, tools)| McpItem {
            name,
            transport,
            tools,
        })
        .collect())
}

#[tauri::command]
async fn mcp_toggle_visibility(
    state: State<'_, DesktopState>,
    server: String,
) -> Result<String, String> {
    let shared = state.shared()?;
    shared.client.toggle_mcp_visibility(server.trim())
}

// ---- plugins ----

#[tauri::command]
async fn plugins_list(state: State<'_, DesktopState>) -> Result<Vec<PluginItem>, String> {
    let shared = state.shared()?;
    let rows = shared.client.plugin_states()?;
    Ok(rows
        .into_iter()
        .map(|(id, name, state)| PluginItem {
            id,
            name,
            enabled: state == "loaded",
            state,
        })
        .collect())
}

#[tauri::command]
async fn plugin_install(state: State<'_, DesktopState>, path: String) -> Result<String, String> {
    let shared = state.shared()?;
    shared.client.plugin_install(Path::new(path.trim()))
}

#[tauri::command]
async fn plugin_uninstall(state: State<'_, DesktopState>, id: String) -> Result<(), String> {
    let shared = state.shared()?;
    shared.client.plugin_uninstall(id.trim())
}

#[tauri::command]
async fn plugin_set_enabled(
    state: State<'_, DesktopState>,
    id: String,
    enabled: bool,
) -> Result<(), String> {
    let shared = state.shared()?;
    shared.client.plugin_set_enabled(id.trim(), enabled)
}

// ---- bots / profiles ----

#[tauri::command]
async fn bot_create(
    state: State<'_, DesktopState>,
    name: String,
    role: String,
    description: String,
) -> Result<String, String> {
    let shared = state.shared()?;
    let id = shared
        .client
        .bot_create(name.trim(), role.trim(), description.trim())?;
    Ok(id.to_string())
}

#[tauri::command]
async fn bot_rename(
    state: State<'_, DesktopState>,
    bot_id: String,
    name: String,
) -> Result<(), String> {
    let shared = state.shared()?;
    shared.client.bot_rename(&BotId::new(bot_id), name.trim())
}

#[tauri::command]
async fn bot_set_role(
    state: State<'_, DesktopState>,
    bot_id: String,
    role: String,
) -> Result<(), String> {
    let shared = state.shared()?;
    shared.client.bot_set_role(&BotId::new(bot_id), role.trim())
}

#[tauri::command]
async fn bot_set_soul(
    state: State<'_, DesktopState>,
    bot_id: String,
    soul: String,
) -> Result<(), String> {
    let shared = state.shared()?;
    shared.client.bot_set_soul(&BotId::new(bot_id), &soul)
}

#[tauri::command]
async fn bot_delete(state: State<'_, DesktopState>, bot_id: String) -> Result<(), String> {
    let shared = state.shared()?;
    shared.client.bot_delete(&BotId::new(bot_id))
}

#[tauri::command]
async fn bot_chat(state: State<'_, DesktopState>, bot_id: String) -> Result<String, String> {
    let shared = state.shared()?;
    let id = shared.client.bot_chat(&BotId::new(bot_id))?;
    Ok(id.to_string())
}

#[tauri::command]
async fn bot_new_chat(state: State<'_, DesktopState>, bot_id: String) -> Result<String, String> {
    let shared = state.shared()?;
    let id = shared.client.bot_new_chat(&BotId::new(bot_id))?;
    Ok(id.to_string())
}

#[tauri::command]
async fn bot_control(
    state: State<'_, DesktopState>,
    bot_id: String,
    control: String,
) -> Result<(), String> {
    let shared = state.shared()?;
    shared
        .client
        .control_bot(&BotId::new(bot_id), control.trim())
}

// ---- hives (rosters + local hive sessions) ----

#[tauri::command]
async fn hive_rosters(state: State<'_, DesktopState>) -> Result<Value, String> {
    let shared = state.shared()?;
    let rosters = shared.client.hive_roster_list()?;
    let snapshot = shared.client.snapshot().ok();
    let rows: Vec<Value> = rosters
        .into_iter()
        .map(|roster| {
            let live = snapshot.as_ref().and_then(|snap| {
                snap.rosters
                    .iter()
                    .find(|row| row.id == roster.id || row.name == roster.name)
            });
            json!({
                "id": roster.id.to_string(),
                "name": roster.name,
                "members": roster.members.iter().map(ToString::to_string).collect::<Vec<_>>(),
                "createdMs": roster.created_ms,
                "task": roster.task,
                "session": live.and_then(|row| row.session.as_ref().map(ToString::to_string)),
                "paused": live.map(|row| row.paused).unwrap_or(false),
                "working": live.map(|row| row.working).unwrap_or(false),
            })
        })
        .collect();
    Ok(Value::Array(rows))
}

#[tauri::command]
async fn hive_roster_create(state: State<'_, DesktopState>, name: String) -> Result<(), String> {
    let shared = state.shared()?;
    shared.client.hive_roster_create(name.trim())
}

#[tauri::command]
async fn hive_roster_get(
    state: State<'_, DesktopState>,
    name: String,
) -> Result<Option<Value>, String> {
    let shared = state.shared()?;
    match shared.client.hive_roster_get(&name)? {
        Some(roster) => Ok(Some(to_value(&roster)?)),
        None => Ok(None),
    }
}

#[tauri::command]
async fn hive_roster_remove_member(
    state: State<'_, DesktopState>,
    roster: String,
    bot_id: String,
) -> Result<(), String> {
    let shared = state.shared()?;
    shared
        .client
        .hive_roster_remove_member(roster.trim(), &BotId::new(bot_id))
}

#[tauri::command]
async fn hive_roster_delete(state: State<'_, DesktopState>, name: String) -> Result<(), String> {
    let shared = state.shared()?;
    shared.client.hive_roster_delete(name.trim())
}

#[tauri::command]
async fn hive_list_local() -> Result<Vec<Value>, String> {
    let rows = local_store()?
        .list_hives()
        .map_err(|error| error.to_string())?;
    Ok(rows
        .into_iter()
        .map(|row| {
            json!({
                "id": row.id.to_string(),
                "name": row.name,
                "objective": row.objective,
                "state": row.state,
                "policy": row.policy,
                "sessionId": row.session_id.map(|id| id.to_string()),
                "createdMs": row.created_ms,
                "updatedMs": row.updated_ms,
            })
        })
        .collect())
}

#[tauri::command]
async fn hive_run(
    state: State<'_, DesktopState>,
    hive_id: String,
    message: String,
    parallel: bool,
) -> Result<Value, String> {
    let shared = state.shared()?;
    let message = message.trim();
    if message.is_empty() {
        return Err("message is empty".to_string());
    }
    let started = shared
        .client
        .hive_run(&HiveId::new(hive_id), message, parallel)?;
    to_value(&started)
}

#[tauri::command]
async fn hive_run_get(state: State<'_, DesktopState>, run: String) -> Result<Value, String> {
    let shared = state.shared()?;
    let outcome = shared.client.hive_run_get(&run)?;
    to_value(&outcome)
}

// ---- background tasks ----

#[tauri::command]
async fn tasks_list(state: State<'_, DesktopState>) -> Result<Value, String> {
    let shared = state.shared()?;
    let tasks = shared.client.tasks()?;
    to_value(&tasks)
}

#[tauri::command]
async fn task_complete(
    state: State<'_, DesktopState>,
    id: String,
    task_state: TaskState,
) -> Result<(), String> {
    let shared = state.shared()?;
    shared.client.complete_task(&id, &task_state)
}

// ---- memory ----

#[tauri::command]
async fn memory_list(state: State<'_, DesktopState>) -> Result<Vec<MemoryItem>, String> {
    let shared = state.shared()?;
    let entries = shared.client.memory_list_all()?;
    Ok(entries
        .into_iter()
        .map(|(scope, key, value)| MemoryItem { scope, key, value })
        .collect())
}

#[tauri::command]
async fn memory_save(
    state: State<'_, DesktopState>,
    key: String,
    value: String,
    scope: String,
) -> Result<(), String> {
    let shared = state.shared()?;
    let scope = if scope.trim().is_empty() {
        "global"
    } else {
        scope.trim()
    };
    shared.client.memory_save(key.trim(), &value, scope)
}

#[tauri::command]
async fn memory_delete(
    state: State<'_, DesktopState>,
    key: String,
    scope: String,
) -> Result<bool, String> {
    let shared = state.shared()?;
    let scope = if scope.trim().is_empty() {
        "global"
    } else {
        scope.trim()
    };
    shared.client.memory_delete(key.trim(), scope)
}

// ---- config, env and provider ----

#[tauri::command]
async fn config_get() -> Result<Value, String> {
    config_api::get_config()
}

#[tauri::command]
async fn config_effective() -> Result<Value, String> {
    config_api::effective_config()
}

#[tauri::command]
async fn config_update(state: State<'_, DesktopState>, patch: Value) -> Result<Value, String> {
    let shared = state.shared()?;
    let updated = config_api::update_config(&patch)?;
    shared.client.reload_config()?;
    Ok(updated)
}

#[tauri::command]
async fn config_reload(state: State<'_, DesktopState>) -> Result<(), String> {
    let shared = state.shared()?;
    shared.client.reload_config()
}

#[tauri::command]
async fn env_list() -> Result<Vec<config_api::EnvItem>, String> {
    config_api::list_env()
}

#[tauri::command]
async fn env_set(name: String, value: String) -> Result<(), String> {
    config_api::write_env(&name, &value).map(|_| ())
}

#[tauri::command]
async fn set_provider(
    state: State<'_, DesktopState>,
    base_url: String,
    api_key_env: String,
    provider: String,
) -> Result<(), String> {
    let shared = state.shared()?;
    shared
        .client
        .set_provider(base_url.trim(), api_key_env.trim(), provider.trim())
}

// ---- system info, usage and triggers ----

#[tauri::command]
async fn system_info(state: State<'_, DesktopState>) -> Result<Value, String> {
    let shared = state.shared()?;
    let home = vikram_runtime::config::vikram_home();
    let snapshot = shared.client.snapshot()?;
    let metrics = shared.client.metrics().ok();
    let (daemon_status, daemon_status_error) = match vikram_daemon::cli::status() {
        Ok(text) => (Some(text), None),
        Err(error) => (None, Some(error)),
    };
    let (daemon_health, daemon_health_error) = match vikram_daemon::cli::health() {
        Ok(text) => (Some(text), None),
        Err(error) => (None, Some(error)),
    };
    let owner = match vikram_daemon::daemon::owner(&home) {
        Ok(Some(owner)) => json!({
            "pid": owner.pid,
            "startedMs": owner.started_ms,
            "alive": owner.alive,
        }),
        Ok(None) => Value::Null,
        Err(error) => json!({ "error": error.to_string() }),
    };
    Ok(json!({
        "appVersion": APP_VERSION,
        "platform": vikram_daemon::service::platform().as_str(),
        "home": home,
        "configPath": vikram_runtime::config::config_path(),
        "databasePath": vikram_runtime::config::database_path(),
        "mcpConfigPath": vikram_runtime::config::mcp_config_path(),
        "pluginsDir": vikram_runtime::config::plugins_dir(),
        "workspace": snapshot.workspace_root,
        "backend": backend_label(&snapshot.status),
        "mode": snapshot.mode.as_str(),
        "metrics": metrics.as_ref().map(to_value).transpose()?,
        "daemon": {
            "status": daemon_status,
            "statusError": daemon_status_error,
            "health": daemon_health,
            "healthError": daemon_health_error,
            "owner": owner,
        },
    }))
}

#[tauri::command]
async fn usage_overview() -> Result<usage_api::UsageOverview, String> {
    usage_api::overview()
}

#[tauri::command]
async fn usage_session(
    session_id: String,
    limit: Option<usize>,
) -> Result<usage_api::UsageSessionDetail, String> {
    usage_api::session(&session_id, limit.unwrap_or(100).clamp(1, 1000))
}

#[tauri::command]
async fn triggers_list(state: State<'_, DesktopState>) -> Result<Vec<String>, String> {
    let shared = state.shared()?;
    shared.client.list_triggers()
}

#[tauri::command]
async fn trigger_fire(
    state: State<'_, DesktopState>,
    name: String,
    detail: Option<Value>,
) -> Result<Value, String> {
    let shared = state.shared()?;
    shared.client.fire_trigger(name.trim(), detail.as_ref())
}

fn main() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    tauri::Builder::default()
        .setup(|app| {
            let (backend, hold) = match boot_client() {
                Ok((client, hold, status)) => {
                    let shared = Arc::new(Shared {
                        client,
                        models: Mutex::new(Vec::new()),
                        preferred_model: Mutex::new(None),
                        status: Mutex::new(status),
                        mode: Mutex::new("ask".to_string()),
                        questions: Mutex::new(Vec::new()),
                    });
                    spawn_event_thread(app.handle().clone(), Arc::clone(&shared));
                    (Ok(shared), Some(hold))
                }
                Err(error) => (Err(error), None),
            };
            let hermes_slot = Arc::new(Mutex::new(None));
            {
                let slot = Arc::clone(&hermes_slot);
                let app_handle = app.handle().clone();
                let workspace = backend
                    .as_ref()
                    .ok()
                    .and_then(|s| s.client.workspace_root().ok())
                    .unwrap_or_else(|| {
                        std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."))
                    });
                std::thread::Builder::new()
                    .name("hermes-backend".into())
                    .spawn(move || {
                        let started = hermes::start(workspace);
                        let ui_port = started
                            .as_ref()
                            .ok()
                            .and_then(|b| b.info.get("uiPort").and_then(Value::as_u64));
                        *slot.lock().unwrap() = Some(started);
                        if let Some(port) = ui_port {
                            if let Some(window) = app_handle.get_webview_window("main") {
                                if let Ok(url) = format!("http://127.0.0.1:{port}/").parse::<tauri::Url>() {
                                    if let Err(err) = window.navigate(url) {
                                        eprintln!("[hermes-ui] navigate failed: {err}");
                                    }
                                }
                            }
                        }
                    })
                    .expect("spawn hermes backend");
            }
            app.manage(DesktopState {
                backend,
                _hold: Mutex::new(hold),
                hermes: hermes_slot,
            });
            v3_gateway::spawn_v3_sse_bridge(app.handle().clone());
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            bootstrap,
            refresh_sessions,
            open_session,
            send_message,
            cancel_turn,
            set_model,
            refresh_models,
            set_reasoning,
            rename_session,
            set_mode,
            capabilities,
            list_bots,
            archive_session,
            unarchive_session,
            list_archived_sessions,
            delete_session,
            compact_session,
            export_session,
            close_session,
            steer_session,
            answer_question,
            dismiss_question,
            list_questions,
            pending_update,
            pending_remove,
            pending_move,
            pending_flip,
            run_user_command,
            allow_list,
            allow_rule,
            unallow_rule,
            record_feedback,
            set_verify_command,
            list_approvals,
            answer_approval,
            snapshot,
            runtime_metrics,
            runtime_status,
            list_cron_jobs,
            cron_list,
            cron_get,
            cron_create,
            cron_update,
            cron_set_enabled,
            cron_delete,
            cron_run_now,
            cron_history,
            list_platforms,
            set_platform_enabled,
            set_platform_credential,
            gateway_platforms,
            gateway_set_credential,
            gateway_set_enabled,
            list_imports,
            preview_import,
            import_discover,
            import_preview,
            import_session,
            list_artifacts,
            artifacts_list,
            artifact_read,
            inbox_list,
            inbox_clear,
            skill_list,
            skill_get,
            skill_create,
            skill_rename,
            skill_delete,
            skill_import,
            skill_enable,
            skill_disable,
            tools_list,
            tool_enable,
            tool_disable,
            mcp_config_list,
            mcp_config_save,
            mcp_config_set_enabled,
            mcp_config_remove,
            mcp_runtime_list,
            mcp_toggle_visibility,
            plugins_list,
            plugin_install,
            plugin_uninstall,
            plugin_set_enabled,
            bot_create,
            bot_rename,
            bot_set_role,
            bot_set_soul,
            bot_delete,
            bot_chat,
            bot_new_chat,
            bot_control,
            hive_rosters,
            hive_roster_create,
            hive_roster_get,
            hive_roster_remove_member,
            hive_roster_delete,
            hive_list_local,
            hive_run,
            hive_run_get,
            tasks_list,
            task_complete,
            memory_list,
            memory_save,
            memory_delete,
            config_get,
            config_effective,
            config_update,
            config_reload,
            env_list,
            env_set,
            set_provider,
            system_info,
            usage_overview,
            usage_session,
            triggers_list,
            trigger_fire,
            v3_gateway::v3_snapshot,
            v3_gateway::v3_status,
            v3_gateway::v3_memory,
            v3_gateway::v3_tasks,
            v3_gateway::v3_cron,
            v3_gateway::v3_approvals,
            v3_gateway::v3_submit_message,
            v3_gateway::v3_resolve_approval,
            workspace_api::workspace_files,
            workspace_api::workspace_git_review,
            workspace_api::workspace_read_file,
            workspace_api::workspace_run_shell,
            workspace_api::set_workspace,
            hermes::hermes_bootstrap,
            hermes::hermes_api,
            hermes::hermes_ui_prefs,
            hermes::hermes_trash_path,
            hermes::hermes_read_file,
            hermes::hermes_dir_list,
            hermes::hermes_write_file,
            hermes::hermes_window,
            hermes::hermes_info
        ])
        .run(tauri::generate_context!())
        .expect("failed to run Vikram desktop");
}
