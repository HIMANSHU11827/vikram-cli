use std::sync::mpsc;

use vikram_contracts::{ApprovalId, SessionId};
use vikram_link::wire::WireEvent;
use vikram_link::{Client, local::SessionBrief};
use vikram_runtime::skills::Skill;
use vikram_runtime::types::{ApprovalPrompt, BotSnapshot, StateSnapshot};

#[path = "import_sessions.rs"]
pub(crate) mod import_sessions;

/// Commands the GPUI side sends to the bridge thread, which owns the blocking
/// link client. Nothing blocking ever runs on the GPUI main thread.
#[derive(Clone, Debug)]
pub enum DesktopCommand {
    RefreshSessions,
    OpenSession(SessionId),
    CreateSession(Option<String>),
    Submit {
        session: SessionId,
        text: String,
    },
    Cancel(SessionId),
    AnswerApproval {
        id: ApprovalId,
        allow: bool,
        persist: bool,
    },
    /// Ask the runtime to re-fetch the endpoint's model list; the answer
    /// arrives as `EventKind::ModelsListed` on the wire.
    RefreshModels,
    /// Switch the session's model, then re-read the snapshot so the UI
    /// repaints from the runtime's own row.
    SetModel {
        session: SessionId,
        model: String,
    },
    /// Read the runtime's permission postures (current + allowed).
    RefreshMode,
    /// Change one session's permission posture.
    SetMode {
        session: SessionId,
        mode: String,
    },
    /// Compact one session's context now; the report returns as a notice.
    CompactNow(SessionId),
    /// Export one session's transcript to a file in the workspace root.
    ExportSession {
        session: SessionId,
        format: String,
    },
    /// Set one session aside (its tab closes, its journal stays).
    CloseSession(SessionId),
    /// Read a text file under the workspace root (host-local, contained).
    ReadWorkspaceFile(String),
    /// Retitle one session.
    RenameSession {
        session: SessionId,
        title: String,
    },
    /// Read the runtime's bots.
    RefreshBots,
    /// Declare (or clear) one session's acceptance check command.
    SetVerifyCommand {
        session: SessionId,
        command: Option<String>,
    },
    /// Point the runtime at a provider endpoint.
    SetProvider {
        base_url: String,
        api_key_env: String,
        provider: String,
    },
    /// Read the durable allow list.
    RefreshAllowList,
    /// Add one allow amendment for a session, then re-read the list.
    AllowAmendment {
        session: SessionId,
        amendment: String,
    },
    /// Remove one allow-list rule by index, then re-read the list.
    Unallow {
        index: usize,
    },
    /// Create a bot, then re-read the bot list.
    BotCreate {
        name: String,
        role: String,
        description: String,
    },
    /// Rename a bot, then re-read the bot list.
    BotRename {
        bot: vikram_contracts::BotId,
        name: String,
    },
    /// Change a bot's role, then re-read the bot list.
    BotSetRole {
        bot: vikram_contracts::BotId,
        role: String,
    },
    /// Delete a bot, then re-read the bot list.
    BotDelete(vikram_contracts::BotId),
    /// Pause/resume/stop a bot, then re-read the bot list.
    BotControl {
        bot: vikram_contracts::BotId,
        control: String,
    },
    /// Read the daemon's cron jobs (host-local store).
    RefreshCronJobs,
    /// Enable/disable one cron job by id (or unique name).
    CronSetEnabled {
        needle: String,
        enabled: bool,
    },
    /// Delete one cron job by id (or unique name).
    CronDelete(String),
    /// Create a cron job, then re-read the list.
    CronCreate {
        name: String,
        schedule: String,
        prompt: String,
    },
    /// Read the tool registry (specs + enabled flags).
    RefreshTools,
    /// Enable/disable one tool by name, then re-read the registry.
    ToolSetEnabled {
        name: String,
        enabled: bool,
    },
    /// Read MCP servers.
    RefreshMcp,
    /// Flip one MCP server's visibility; reply text returns as a notice.
    McpToggleVisibility(String),
    /// List artifact candidates (recent files) under the workspace root.
    RefreshArtifacts,
    /// List gateway platforms + credential presence (host-local, names only).
    RefreshPlatforms,
    /// Store one platform credential into the host-local .env.
    SetCredential {
        platform: String,
        field: String,
        value: String,
    },
    /// List Cactus local models + download state.
    RefreshCactusModels,
    /// Download one Cactus model by slug (blocking; bridge thread).
    DownloadCactus(String),
    /// Enable Cactus speech/vision in the host-local voice config.
    EnableCactusVoice {
        asr: bool,
    },
    /// Open the bot's own conversation and load it.
    BotOpenChat(vikram_contracts::BotId),
    /// Open a fresh conversation for the bot and load it.
    BotNewChat(vikram_contracts::BotId),
    /// Read the runtime's skills.
    RefreshSkills,
    /// Create a skill, then re-read the skill list.
    SkillCreate {
        name: String,
        description: String,
        body: String,
    },
    /// Delete a skill, then re-read the skill list.
    SkillDelete {
        name: String,
    },
    /// Enable a skill, then re-read the skill list.
    SkillEnable {
        name: String,
    },
    /// Disable a skill, then re-read the skill list.
    SkillDisable {
        name: String,
    },
    /// Scan this computer for Claude Code / Codex sessions (host-local).
    RefreshImports,
    /// Parse one external session file into preview messages (host-local).
    PreviewExternal {
        source_path: std::path::PathBuf,
        source: import_sessions::ExternalSource,
    },
    /// Start a new Vikram session whose first message is the external
    /// session's transcript. The hub has no no-turn history-append route,
    /// so this submits a turn and the agent replies to the transcript.
    ImportExternal {
        source_path: std::path::PathBuf,
        source: import_sessions::ExternalSource,
    },
}

/// Events the bridge thread sends to the GPUI side.
#[derive(Debug)]
pub enum BridgeEvent {
    Sessions(Vec<SessionBrief>),
    Opened {
        session: SessionId,
        snapshot: Box<StateSnapshot>,
    },
    Wire(Box<WireEvent>),
    FilePreview {
        path: String,
        text: String,
    },
    Bots(Vec<BotSnapshot>),
    CronJobs(Vec<crate::cron::CronJobRow>),
    Tools(Vec<(vikram_runtime::provider::ToolSpec, bool)>),
    McpServers(Vec<(String, String, usize)>),
    Artifacts(Vec<ArtifactRow>),
    Platforms(Vec<crate::gateway_config::PlatformInfo>),
    CactusModels(Vec<crate::cactus_models::LocalModelInfo>),
    Skills(Vec<Skill>),
    Imports {
        sessions: Vec<import_sessions::ExternalSession>,
        skipped_huge: usize,
    },
    ExternalPreview {
        source_path: std::path::PathBuf,
        messages: Vec<import_sessions::PreviewMessage>,
    },
    Imported {
        session: SessionId,
        snapshot: Box<StateSnapshot>,
    },
    BotOpened {
        session: SessionId,
        snapshot: Box<StateSnapshot>,
    },
    AllowList(Vec<vikram_policy::Rule>),
    Mode {
        current: String,
        allowed: Vec<String>,
    },
    Notice(String),
    Failed(String),
}

pub struct BridgeHandle {
    pub commands: mpsc::Sender<DesktopCommand>,
    pub events: async_channel::Receiver<BridgeEvent>,
}

/// Merge-enable Cactus in the host-local voice.json (same file the CLI voice
/// config writes): `cactus_enabled=true` always; `asr_engine="cactus"` when
/// `asr` (Whistle speech). Vision (Mirage) keys off `cactus_enabled` alone.
fn enable_cactus_voice(asr: bool) -> Result<(), String> {
    let path = vikram_runtime::config::vikram_home().join("voice.json");
    let mut value: serde_json::Value = match std::fs::read_to_string(&path) {
        Ok(text) => serde_json::from_str(&text).map_err(|error| error.to_string())?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            serde_json::Value::Object(serde_json::Map::new())
        }
        Err(error) => return Err(error.to_string()),
    };
    let object = value
        .as_object_mut()
        .ok_or_else(|| "voice.json is not an object".to_owned())?;
    object.insert("cactus_enabled".to_owned(), serde_json::Value::Bool(true));
    if asr {
        object.insert(
            "asr_engine".to_owned(),
            serde_json::Value::String("cactus".to_owned()),
        );
    }
    let text = serde_json::to_string_pretty(&value).map_err(|error| error.to_string())?;
    std::fs::write(&path, text).map_err(|error| format!("cannot write {}: {error}", path.display()))
}

fn refresh_bots(client: &Client) -> Result<Option<BridgeEvent>, String> {
    client.bots().map(|bots| Some(BridgeEvent::Bots(bots)))
}

fn refresh_skills(client: &Client) -> Result<Option<BridgeEvent>, String> {
    client
        .skill_list()
        .map(|skills| Some(BridgeEvent::Skills(skills)))
}

fn open_bot_session(
    client: &Client,
    opened: Result<SessionId, String>,
) -> Result<Option<BridgeEvent>, String> {
    let session = opened?;
    let snapshot = client.snapshot()?;
    Ok(Some(BridgeEvent::BotOpened {
        session,
        snapshot: Box::new(snapshot),
    }))
}

/// Read a text file contained in the workspace root. Runs on the command
/// thread: canonical containment, 512 KiB cap, binary refusal.
fn read_workspace_file(client: &Client, requested: &str) -> Result<Option<BridgeEvent>, String> {
    use std::path::Path;
    let root = client.workspace_root()?;
    let root = root
        .canonicalize()
        .map_err(|error| format!("workspace root: {error}"))?;
    let candidate = if Path::new(requested).is_absolute() {
        Path::new(requested).to_path_buf()
    } else {
        root.join(requested)
    };
    let candidate = candidate
        .canonicalize()
        .map_err(|error| format!("cannot read {requested}: {error}"))?;
    if !candidate.starts_with(&root) {
        return Err(format!("{requested} is outside the workspace"));
    }
    let metadata = std::fs::metadata(&candidate)
        .map_err(|error| format!("cannot stat {requested}: {error}"))?;
    if !metadata.is_file() {
        return Err(format!("{requested} is not a file"));
    }
    const MAX_BYTES: u64 = 512 * 1024;
    if metadata.len() > MAX_BYTES {
        return Err(format!(
            "{requested} is {} KiB (max 512 KiB)",
            metadata.len() / 1024
        ));
    }
    let bytes =
        std::fs::read(&candidate).map_err(|error| format!("cannot read {requested}: {error}"))?;
    if bytes.contains(&0) {
        return Err(format!("{requested} looks binary"));
    }
    Ok(Some(BridgeEvent::FilePreview {
        path: requested.to_owned(),
        text: String::from_utf8_lossy(&bytes).into_owned(),
    }))
}

/// Start a new session from an external transcript.
///
/// Feasibility (verified 2026-12-12): the runtime has a genuine no-turn
/// append — `RuntimeHandle::post_message` (`vikram-runtime` `runtime.rs`)
/// journals a message and emits `MessageCommitted` without starting a turn —
/// but it is in-process only: `vikram-link` exposes no route and no `Client`
/// method for it, and this thread holds only a `Client`. The honest
/// hub-reachable path is therefore `create_session` + `submit` of a headed
/// transcript, which starts a turn the agent replies to. The UI labels the
/// button accordingly ("Start new session from transcript").
fn import_external(
    client: &Client,
    source: import_sessions::ExternalSource,
    path: &std::path::Path,
) -> Result<Option<BridgeEvent>, String> {
    let parsed = import_sessions::parse_session_full(path, source)?;
    if parsed.messages.is_empty() {
        return Err(format!("no readable messages in {}", path.display()));
    }
    let title = parsed
        .title
        .as_deref()
        .map(|title| import_sessions::flatten(title, 60))
        .filter(|title| !title.is_empty())
        .or_else(|| {
            parsed
                .messages
                .iter()
                .find(|message| message.role == import_sessions::ExternalRole::User)
                .map(|message| import_sessions::flatten(&message.text, 60))
        })
        .unwrap_or_else(|| "imported session".to_owned());
    let session = client.create_session(Some(&format!("{}: {title}", source.label())))?;
    let transcript = import_sessions::transcript_for_import(
        source,
        path,
        &title,
        &parsed.messages,
        parsed.total_count,
    );
    client.post_message(&session, &transcript)?;
    let snapshot = client.snapshot()?;
    Ok(Some(BridgeEvent::Imported {
        session,
        snapshot: Box::new(snapshot),
    }))
}

pub fn spawn_bridge(client: Client) -> BridgeHandle {
    let (command_tx, command_rx) = mpsc::channel::<DesktopCommand>();
    let (event_tx, event_rx) = async_channel::bounded::<BridgeEvent>(512);

    let forward_client = client.clone();
    let forward_tx = event_tx.clone();
    let event_thread = std::thread::Builder::new()
        .name("vikram-desktop-events".to_owned())
        .spawn(move || match forward_client.events() {
            Ok(wire_events) => {
                while let Ok(wire) = wire_events.recv() {
                    let event = BridgeEvent::Wire(Box::new(wire));
                    if futures::executor::block_on(forward_tx.send(event)).is_err() {
                        break;
                    }
                }
            }
            Err(error) => {
                let _ = futures::executor::block_on(
                    forward_tx.send(BridgeEvent::Failed(format!("event stream: {error}"))),
                );
            }
        });

    let command_client = client.clone();
    let command_tx_events = event_tx.clone();
    let command_thread = std::thread::Builder::new()
        .name("vikram-desktop-commands".to_owned())
        .spawn(move || {
            while let Ok(command) = command_rx.recv() {
                let result: Result<Option<BridgeEvent>, String> = match &command {
                    DesktopCommand::RefreshSessions => match command_client.sessions() {
                        Ok(sessions) => Ok(Some(BridgeEvent::Sessions(sessions))),
                        Err(error) => Err(error),
                    },
                    DesktopCommand::OpenSession(session) => match command_client.snapshot() {
                        Ok(snapshot) => Ok(Some(BridgeEvent::Opened {
                            session: session.clone(),
                            snapshot: Box::new(snapshot),
                        })),
                        Err(error) => Err(error),
                    },
                    DesktopCommand::CreateSession(title) => {
                        match command_client.create_session(title.as_deref()) {
                            Ok(_) => match command_client.sessions() {
                                Ok(sessions) => Ok(Some(BridgeEvent::Sessions(sessions))),
                                Err(error) => Err(error),
                            },
                            Err(error) => Err(error),
                        }
                    }
                    DesktopCommand::Submit { session, text } => {
                        command_client.submit(session, text).map(|_| None)
                    }
                    DesktopCommand::Cancel(session) => command_client.cancel(session).map(|_| None),
                    DesktopCommand::AnswerApproval { id, allow, persist } => command_client
                        .answer_approval(id, *allow, *persist)
                        .map(|_| None),
                    DesktopCommand::RefreshModels => command_client.refresh_models().map(|_| None),
                    DesktopCommand::SetModel { session, model } => {
                        match command_client.set_model(session, model) {
                            Ok(()) => match command_client.snapshot() {
                                Ok(snapshot) => Ok(Some(BridgeEvent::Opened {
                                    session: session.clone(),
                                    snapshot: Box::new(snapshot),
                                })),
                                Err(error) => Err(error),
                            },
                            Err(error) => Err(error),
                        }
                    }
                    DesktopCommand::RefreshMode => match command_client.mode() {
                        Ok((current, allowed)) => Ok(Some(BridgeEvent::Mode { current, allowed })),
                        Err(error) => Err(error),
                    },
                    DesktopCommand::SetMode { session, mode } => {
                        match command_client.set_mode(session, mode) {
                            Ok(()) => match command_client.mode() {
                                Ok((current, allowed)) => {
                                    Ok(Some(BridgeEvent::Mode { current, allowed }))
                                }
                                Err(error) => Err(error),
                            },
                            Err(error) => Err(error),
                        }
                    }
                    DesktopCommand::CompactNow(session) => {
                        match command_client.compact_now(session) {
                            Ok(report) => {
                                Ok(Some(BridgeEvent::Notice(format!("compact: {report:?}"))))
                            }
                            Err(error) => Err(error),
                        }
                    }
                    DesktopCommand::ExportSession { session, format } => {
                        match command_client.export_session(session, format) {
                            Ok(text) => {
                                let ext = if format == "json" { "json" } else { "md" };
                                match command_client.workspace_root() {
                                    Ok(root) => {
                                        let name = format!("vikram-export-{session}.{ext}");
                                        let path = root.join(&name);
                                        match std::fs::write(&path, text) {
                                            Ok(()) => Ok(Some(BridgeEvent::Notice(format!(
                                                "exported transcript to {}",
                                                path.display()
                                            )))),
                                            Err(error) => Err(format!(
                                                "cannot write {}: {error}",
                                                path.display()
                                            )),
                                        }
                                    }
                                    Err(error) => Err(error),
                                }
                            }
                            Err(error) => Err(error),
                        }
                    }
                    DesktopCommand::ReadWorkspaceFile(requested) => {
                        read_workspace_file(&command_client, requested)
                    }
                    DesktopCommand::RenameSession { session, title } => {
                        match command_client.rename_session(session, title) {
                            Ok(()) => match command_client.sessions() {
                                Ok(sessions) => Ok(Some(BridgeEvent::Sessions(sessions))),
                                Err(error) => Err(error),
                            },
                            Err(error) => Err(error),
                        }
                    }
                    DesktopCommand::RefreshBots => match command_client.bots() {
                        Ok(bots) => Ok(Some(BridgeEvent::Bots(bots))),
                        Err(error) => Err(error),
                    },
                    DesktopCommand::BotCreate {
                        name,
                        role,
                        description,
                    } => match command_client.bot_create(name, role, description) {
                        Ok(_) => refresh_bots(&command_client),
                        Err(error) => Err(error),
                    },
                    DesktopCommand::BotRename { bot, name } => {
                        match command_client.bot_rename(bot, name) {
                            Ok(()) => refresh_bots(&command_client),
                            Err(error) => Err(error),
                        }
                    }
                    DesktopCommand::BotSetRole { bot, role } => {
                        match command_client.bot_set_role(bot, role) {
                            Ok(()) => refresh_bots(&command_client),
                            Err(error) => Err(error),
                        }
                    }
                    DesktopCommand::BotDelete(bot) => match command_client.bot_delete(bot) {
                        Ok(()) => refresh_bots(&command_client),
                        Err(error) => Err(error),
                    },
                    DesktopCommand::BotControl { bot, control } => {
                        match command_client.control_bot(bot, control) {
                            Ok(()) => refresh_bots(&command_client),
                            Err(error) => Err(error),
                        }
                    }
                    DesktopCommand::RefreshCronJobs => match crate::cron::list_jobs() {
                        Ok(jobs) => Ok(Some(BridgeEvent::CronJobs(jobs))),
                        Err(error) => Err(error),
                    },
                    DesktopCommand::CronSetEnabled { needle, enabled } => {
                        match crate::cron::set_job_enabled(needle, *enabled) {
                            Ok(()) => match crate::cron::list_jobs() {
                                Ok(jobs) => Ok(Some(BridgeEvent::CronJobs(jobs))),
                                Err(error) => Err(error),
                            },
                            Err(error) => Err(error),
                        }
                    }
                    DesktopCommand::CronDelete(needle) => match crate::cron::delete_job(needle) {
                        Ok(()) => match crate::cron::list_jobs() {
                            Ok(jobs) => Ok(Some(BridgeEvent::CronJobs(jobs))),
                            Err(error) => Err(error),
                        },
                        Err(error) => Err(error),
                    },
                    DesktopCommand::CronCreate {
                        name,
                        schedule,
                        prompt,
                    } => match crate::cron::create_job(name, schedule, prompt) {
                        Ok(()) => match crate::cron::list_jobs() {
                            Ok(jobs) => Ok(Some(BridgeEvent::CronJobs(jobs))),
                            Err(error) => Err(error),
                        },
                        Err(error) => Err(error),
                    },
                    DesktopCommand::RefreshTools => match command_client.tool_specs() {
                        Ok(tools) => Ok(Some(BridgeEvent::Tools(tools))),
                        Err(error) => Err(error),
                    },
                    DesktopCommand::ToolSetEnabled { name, enabled } => {
                        let result = if *enabled {
                            command_client.tool_enable(name)
                        } else {
                            command_client.tool_disable(name)
                        };
                        match result {
                            Ok(()) => match command_client.tool_specs() {
                                Ok(tools) => Ok(Some(BridgeEvent::Tools(tools))),
                                Err(error) => Err(error),
                            },
                            Err(error) => Err(error),
                        }
                    }
                    DesktopCommand::RefreshMcp => match command_client.mcp_servers() {
                        Ok(servers) => Ok(Some(BridgeEvent::McpServers(servers))),
                        Err(error) => Err(error),
                    },
                    DesktopCommand::McpToggleVisibility(server) => {
                        match command_client.toggle_mcp_visibility(server) {
                            Ok(_message) => match command_client.mcp_servers() {
                                Ok(servers) => Ok(Some(BridgeEvent::McpServers(servers))),
                                Err(error) => Err(error),
                            },
                            Err(error) => Err(error),
                        }
                    }
                    DesktopCommand::RefreshArtifacts => walk_artifacts(&command_client),
                    DesktopCommand::RefreshPlatforms => {
                        match crate::gateway_config::list_platforms() {
                            Ok(platforms) => Ok(Some(BridgeEvent::Platforms(platforms))),
                            Err(error) => Err(error),
                        }
                    }
                    DesktopCommand::SetCredential {
                        platform,
                        field,
                        value,
                    } => match crate::gateway_config::set_credential(platform, field, value) {
                        Ok(()) => match crate::gateway_config::list_platforms() {
                            Ok(platforms) => Ok(Some(BridgeEvent::Platforms(platforms))),
                            Err(error) => Err(error),
                        },
                        Err(error) => Err(error),
                    },
                    DesktopCommand::RefreshCactusModels => Ok(Some(BridgeEvent::CactusModels(
                        crate::cactus_models::list_models(),
                    ))),
                    DesktopCommand::DownloadCactus(id) => {
                        match crate::cactus_models::download_model(id) {
                            Ok(_path) => Ok(Some(BridgeEvent::CactusModels(
                                crate::cactus_models::list_models(),
                            ))),
                            Err(error) => Err(error),
                        }
                    }
                    DesktopCommand::EnableCactusVoice { asr } => match enable_cactus_voice(*asr) {
                        Ok(()) => Ok(Some(BridgeEvent::Notice(
                            "Cactus voice/vision enabled in voice.json".to_owned(),
                        ))),
                        Err(error) => Err(error),
                    },
                    DesktopCommand::BotOpenChat(bot) => {
                        open_bot_session(&command_client, command_client.bot_chat(bot))
                    }
                    DesktopCommand::BotNewChat(bot) => {
                        open_bot_session(&command_client, command_client.bot_new_chat(bot))
                    }
                    DesktopCommand::RefreshSkills => refresh_skills(&command_client),
                    DesktopCommand::SkillCreate {
                        name,
                        description,
                        body,
                    } => match command_client.skill_create(name, description, body) {
                        Ok(()) => refresh_skills(&command_client),
                        Err(error) => Err(error),
                    },
                    DesktopCommand::SkillDelete { name } => {
                        match command_client.skill_delete(name) {
                            Ok(()) => refresh_skills(&command_client),
                            Err(error) => Err(error),
                        }
                    }
                    DesktopCommand::SkillEnable { name } => {
                        match command_client.skill_enable(name) {
                            Ok(()) => refresh_skills(&command_client),
                            Err(error) => Err(error),
                        }
                    }
                    DesktopCommand::SkillDisable { name } => {
                        match command_client.skill_disable(name) {
                            Ok(()) => refresh_skills(&command_client),
                            Err(error) => Err(error),
                        }
                    }
                    DesktopCommand::RefreshImports => {
                        let discovery = import_sessions::discover_home();
                        Ok(Some(BridgeEvent::Imports {
                            sessions: discovery.sessions,
                            skipped_huge: discovery.skipped_huge,
                        }))
                    }
                    DesktopCommand::PreviewExternal {
                        source_path,
                        source,
                    } => match import_sessions::parse_session(source_path, *source) {
                        Ok(messages) => Ok(Some(BridgeEvent::ExternalPreview {
                            source_path: source_path.clone(),
                            messages,
                        })),
                        Err(error) => Err(error),
                    },
                    DesktopCommand::ImportExternal {
                        source_path,
                        source,
                    } => import_external(&command_client, *source, source_path),
                    DesktopCommand::SetVerifyCommand { session, command } => {
                        match command_client.set_verify_command(session, command.as_deref()) {
                            Ok(()) => Ok(Some(BridgeEvent::Notice(if command.is_some() {
                                "acceptance check set".to_owned()
                            } else {
                                "acceptance check cleared".to_owned()
                            }))),
                            Err(error) => Err(error),
                        }
                    }
                    DesktopCommand::SetProvider {
                        base_url,
                        api_key_env,
                        provider,
                    } => match command_client.set_provider(base_url, api_key_env, provider) {
                        Ok(()) => Ok(Some(BridgeEvent::Notice(
                            "provider endpoint saved".to_owned(),
                        ))),
                        Err(error) => Err(error),
                    },
                    DesktopCommand::RefreshAllowList => match command_client.allow_list() {
                        Ok(rules) => Ok(Some(BridgeEvent::AllowList(rules))),
                        Err(error) => Err(error),
                    },
                    DesktopCommand::AllowAmendment { session, amendment } => {
                        match command_client.allow(session, amendment) {
                            Ok(()) => match command_client.allow_list() {
                                Ok(rules) => Ok(Some(BridgeEvent::AllowList(rules))),
                                Err(error) => Err(error),
                            },
                            Err(error) => Err(error),
                        }
                    }
                    DesktopCommand::Unallow { index } => match command_client.unallow(*index) {
                        Ok(_) => match command_client.allow_list() {
                            Ok(rules) => Ok(Some(BridgeEvent::AllowList(rules))),
                            Err(error) => Err(error),
                        },
                        Err(error) => Err(error),
                    },
                    DesktopCommand::CloseSession(session) => {
                        match command_client.close_session(session) {
                            Ok(()) => match command_client.sessions() {
                                Ok(sessions) => Ok(Some(BridgeEvent::Sessions(sessions))),
                                Err(error) => Err(error),
                            },
                            Err(error) => Err(error),
                        }
                    }
                };
                let event = match result {
                    Ok(Some(event)) => Some(event),
                    Ok(None) => None,
                    Err(error) => Some(BridgeEvent::Failed(format!("{command:?}: {error}"))),
                };
                if let Some(event) = event
                    && futures::executor::block_on(command_tx_events.send(event)).is_err()
                {
                    break;
                }
            }
        });

    if let Err(error) = event_thread {
        eprintln!("vikram-desktop: cannot start event thread: {error}");
    }
    if let Err(error) = command_thread {
        eprintln!("vikram-desktop: cannot start command thread: {error}");
    }

    BridgeHandle {
        commands: command_tx,
        events: event_rx,
    }
}

/// One artifact candidate: a recent file under the workspace root.
#[derive(Clone, Debug)]
pub struct ArtifactRow {
    pub path: String,
    pub is_image: bool,
    pub size_bytes: u64,
    pub modified_ms: u64,
}

/// Bounded workspace walk for artifacts (host-local read on the command
/// thread): depth ≤ 3, skips build/VCS dirs, newest first, capped.
fn walk_artifacts(client: &Client) -> Result<Option<BridgeEvent>, String> {
    let root = client.workspace_root()?;
    let mut found: Vec<ArtifactRow> = Vec::new();
    fn walk(
        root: &std::path::Path,
        dir: &std::path::Path,
        depth: usize,
        found: &mut Vec<ArtifactRow>,
    ) {
        if depth > 3 || found.len() >= 400 {
            return;
        }
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            if path.is_dir() {
                if !matches!(name.as_str(), "target" | ".git" | "node_modules" | ".svn") {
                    walk(root, &path, depth + 1, found);
                }
                continue;
            }
            let Ok(metadata) = entry.metadata() else {
                continue;
            };
            let ext = path
                .extension()
                .map(|ext| ext.to_string_lossy().to_lowercase())
                .unwrap_or_default();
            let is_image = matches!(
                ext.as_str(),
                "png" | "jpg" | "jpeg" | "gif" | "webp" | "svg" | "bmp"
            );
            let modified_ms = metadata
                .modified()
                .ok()
                .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|duration| duration.as_millis() as u64)
                .unwrap_or(0);
            found.push(ArtifactRow {
                path: path
                    .strip_prefix(root)
                    .unwrap_or(&path)
                    .display()
                    .to_string(),
                is_image,
                size_bytes: metadata.len(),
                modified_ms,
            });
        }
    }
    walk(&root, &root, 0, &mut found);
    found.sort_by_key(|row| std::cmp::Reverse(row.modified_ms));
    found.truncate(200);
    Ok(Some(BridgeEvent::Artifacts(found)))
}

/// One transcript row, flattened from a committed `Message` for rendering.
#[derive(Clone, Debug)]
pub enum Row {
    User(String),
    Assistant(String),
    Tool {
        name: String,
        summary: String,
        /// Full tool output (capped), kept whole for the output box.
        content: String,
        ok: Option<bool>,
    },
    Reasoning(String),
}

pub fn row_for_message(message: &vikram_contracts::Message) -> Option<Row> {
    use vikram_contracts::{Block, Role};
    let mut text = String::new();
    let mut tool_name: Option<String> = None;
    for block in &message.blocks {
        match block {
            Block::Text { text: t, .. } => {
                if !text.is_empty() {
                    text.push('\n');
                }
                text.push_str(t);
            }
            Block::Reasoning { text: t, .. } => {
                return Some(Row::Reasoning(t.clone()));
            }
            Block::ToolCall { call } => {
                tool_name = Some(call.name.clone());
            }
            Block::ToolResult { content, ok, .. } => {
                return Some(Row::Tool {
                    name: tool_name.unwrap_or_else(|| "tool".to_owned()),
                    summary: truncate(content, 200),
                    content: cap_output(content),
                    ok: Some(*ok),
                });
            }
            Block::Image { .. } => {}
        }
    }
    if let Some(name) = tool_name {
        return Some(Row::Tool {
            name,
            summary: truncate(&text, 200),
            content: String::new(),
            ok: None,
        });
    }
    if text.is_empty() {
        return None;
    }
    Some(match message.role {
        Role::User => Row::User(text),
        _ => Row::Assistant(text),
    })
}

/// Cap kept tool output so one huge result cannot bloat the transcript state.
pub fn cap_output(text: &str) -> String {
    const MAX_CHARS: usize = 65_536;
    if text.chars().count() <= MAX_CHARS {
        text.to_owned()
    } else {
        let kept: String = text.chars().take(MAX_CHARS).collect();
        format!("{kept}\n… (output truncated)")
    }
}

pub fn truncate(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        text.to_owned()
    } else {
        let kept: String = text.chars().take(max).collect();
        format!("{kept}…")
    }
}

pub fn approval_for(approvals: &[ApprovalPrompt], session: &SessionId) -> Option<ApprovalPrompt> {
    approvals
        .iter()
        .find(|prompt| &prompt.session == session)
        .cloned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use vikram_contracts::{Message, Role, Trust};

    #[test]
    fn user_text_row() {
        let message = Message::text(Role::User, "hello", Trust::User);
        assert!(matches!(row_for_message(&message), Some(Row::User(t)) if t == "hello"));
    }

    #[test]
    fn truncate_keeps_short() {
        assert_eq!(truncate("abc", 10), "abc");
        assert!(truncate("abcdefghij", 4).ends_with('…'));
    }
}
