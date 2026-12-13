use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use gpui::{
    App, ClickEvent, Context, Entity, FocusHandle, Focusable, KeyDownEvent, Render, ScrollHandle,
    Window, div, hsla, prelude::*, px,
};

use vikram_contracts::SessionId;
use vikram_link::local::SessionBrief;
use vikram_link::wire::EventKind;
use vikram_runtime::config::{CompanionForm, CompanionMode};
use vikram_runtime::skills::Skill;
use vikram_runtime::types::{
    ActivityEvent, ApprovalPreview, ApprovalPrompt, BackgroundTask, BotSnapshot, PlanStepView,
    PlanView, WorkerSnapshot,
};

use crate::bridge::import_sessions::{
    ExternalRole, ExternalSession, ExternalSource, PreviewMessage,
};
use crate::bridge::{BridgeEvent, DesktopCommand, Row, cap_output, row_for_message};
use crate::companion_proc::{self, SavedCompanion, VoiceReadiness};
use crate::icons::{Icon, icon};
use crate::input::Composer;
use crate::terminal_output::terminal_output;
use crate::text_input::ImeInput;

gpui::actions!(desktop_app, [SubmitComposer, NewlineComposer]);
use crate::theme::{ColorMode, Theme};

/// The session the composer submits into, shared with its submit callback
/// (which runs without a GPUI context). `DesktopApp` keeps it current.
pub type ActiveSession = Arc<Mutex<Option<SessionId>>>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Route {
    Chat,
    Settings,
    Capabilities,
    Placeholder(PlaceholderKind),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CapTab {
    #[default]
    Skills,
    Tools,
    Mcp,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ArtifactTab {
    #[default]
    All,
    Images,
    Files,
    Links,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ImportTab {
    #[default]
    All,
    ClaudeCode,
    Codex,
}

impl ImportTab {
    fn matches(self, source: ExternalSource) -> bool {
        match self {
            Self::All => true,
            Self::ClaudeCode => source == ExternalSource::ClaudeCode,
            Self::Codex => source == ExternalSource::Codex,
        }
    }
}

/// Hermes sidebar destinations with no Vikram backend yet. These render an
/// honest explanation instead of dead controls (see docs/hermes-desktop-phase3.md).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlaceholderKind {
    Messaging,
    Artifacts,
    Scheduled,
    ImportSession,
}

impl PlaceholderKind {
    pub fn title(self) -> &'static str {
        match self {
            Self::Messaging => "Messaging",
            Self::Artifacts => "Artifacts",
            Self::Scheduled => "Scheduled jobs",
            Self::ImportSession => "Import session",
        }
    }

    pub fn icon(self) -> Icon {
        match self {
            Self::Messaging => Icon::MessageSquare,
            Self::Artifacts => Icon::Layers,
            Self::Scheduled => Icon::CalendarClock,
            Self::ImportSession => Icon::Download,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RailTab {
    #[default]
    Inspector,
    Preview,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SidebarTab {
    #[default]
    Sessions,
    Bots,
}

/// Compact relative age for a session row (`now`, `5m`, `3h`, `10d`, `2mo`).
pub fn session_age(updated_ms: u64, now_ms: u64) -> String {
    let delta = now_ms.saturating_sub(updated_ms) / 1000;
    if delta < 60 {
        "now".to_owned()
    } else if delta < 3_600 {
        format!("{}m", delta / 60)
    } else if delta < 86_400 {
        format!("{}h", delta / 3_600)
    } else if delta < 86_400 * 30 {
        format!("{}d", delta / 86_400)
    } else {
        format!("{}mo", delta / (86_400 * 30))
    }
}

fn themed_input(cx: &mut Context<DesktopApp>, placeholder: &str) -> Entity<Composer> {
    let input = cx.new(Composer::new);
    let placeholder = placeholder.to_owned();
    input.update(cx, |composer, _cx| {
        composer.set_theme(Theme::new("midnight", ColorMode::Dark, true));
        composer.set_placeholder(placeholder);
    });
    input
}

pub fn format_rule(rule: &vikram_policy::Rule) -> String {
    rule.describe()
}

fn pins_path() -> std::path::PathBuf {
    vikram_runtime::config::vikram_home().join("desktop-pins.json")
}

fn load_pins() -> HashSet<SessionId> {
    let Ok(text) = std::fs::read_to_string(pins_path()) else {
        return HashSet::new();
    };
    let Ok(values) = serde_json::from_str::<Vec<String>>(&text) else {
        return HashSet::new();
    };
    values.into_iter().map(SessionId::new).collect()
}

fn save_pins(pinned: &HashSet<SessionId>) {
    let values: Vec<String> = pinned.iter().map(|id| id.to_string()).collect();
    if let Ok(text) = serde_json::to_string(&values) {
        let _ = std::fs::write(pins_path(), text);
    }
}

/// Relative time for a cron run instant (`in 2h`, `5m ago`, `—` when none).
pub fn cron_when(ms: Option<i64>) -> String {
    let Some(ms) = ms else {
        return "—".to_owned();
    };
    let now = now_ms() as i64;
    let delta_secs = (ms - now) / 1000;
    let magnitude = session_age((ms.unsigned_abs()).min(now_ms()), now_ms().max(ms as u64));
    if delta_secs >= 0 {
        format!("in {magnitude}")
    } else {
        format!("{magnitude} ago")
    }
}

#[derive(Clone, Debug)]
pub struct HubInfo {
    pub addr: String,
    pub surface: String,
    pub pid: u64,
}

pub fn fmt_size(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{} KiB", bytes / 1024)
    } else {
        format!("{:.1} MiB", bytes as f64 / (1024.0 * 1024.0))
    }
}

pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or(0)
}

/// How many activity events the inspector retains for the active session.
pub const MAX_ACTIVITIES: usize = 50;

/// Status glyph for a plan step: done, in progress, or anything else.
pub fn plan_step_glyph(status: &str) -> &'static str {
    match status {
        "done" => "✓",
        "in_progress" => "▸",
        _ => "·",
    }
}

pub fn plan_step_line(step: &PlanStepView) -> String {
    format!("{} {}", plan_step_glyph(&step.status), step.title)
}

/// `done/total` for a plan header.
pub fn plan_progress(plan: &PlanView) -> String {
    format!("{}/{}", plan.done(), plan.steps.len())
}

/// Keep a plan only when it belongs to the active session.
fn retain_plan_for_active(
    active: Option<&SessionId>,
    session: &SessionId,
    plan: PlanView,
) -> Option<PlanView> {
    (active == Some(session)).then_some(plan)
}

/// Append an activity only when it belongs to the active session, dropping the
/// oldest entries beyond [`MAX_ACTIVITIES`].
fn push_activity_for_active(
    activities: &mut Vec<ActivityEvent>,
    active: Option<&SessionId>,
    activity: ActivityEvent,
) {
    if active == Some(&activity.session) {
        activities.push(activity);
        let overflow = activities.len().saturating_sub(MAX_ACTIVITIES);
        if overflow > 0 {
            activities.drain(..overflow);
        }
    }
}

/// One-line inspector row for an activity: its kind label plus a truncated,
/// single-spaced summary (falling back to the resource when there is none).
pub fn activity_line(activity: &ActivityEvent) -> String {
    let raw = if activity.summary.trim().is_empty() {
        activity.resource.as_deref().unwrap_or("")
    } else {
        activity.summary.as_str()
    };
    let summary: String = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if summary.is_empty() {
        activity.kind.label().to_owned()
    } else {
        format!(
            "{} · {}",
            activity.kind.label(),
            crate::bridge::truncate(&summary, 64)
        )
    }
}

pub struct DesktopApp {
    commands: std::sync::mpsc::Sender<DesktopCommand>,
    active_shared: ActiveSession,
    sessions: Vec<SessionBrief>,
    active: Option<SessionId>,
    rows: Vec<Row>,
    streaming: String,
    streaming_active: bool,
    approvals: Vec<ApprovalPrompt>,
    route: Route,
    theme_name: String,
    color_mode: ColorMode,
    notice: Option<String>,
    status_line: String,
    composer: Entity<ImeInput>,
    models: Vec<String>,
    models_error: Option<String>,
    models_loading: bool,
    current_model: Option<String>,
    picker_open: bool,
    model_filter: Entity<Composer>,
    expanded_tools: HashSet<usize>,
    show_inspector: bool,
    workers: Vec<WorkerSnapshot>,
    tasks: Vec<BackgroundTask>,
    plan: Option<PlanView>,
    activities: Vec<ActivityEvent>,
    context_used: u64,
    context_window: Option<u64>,
    context_usable: u64,
    thinking: bool,
    provider: Option<String>,
    background_tasks: usize,
    bots_active: usize,
    mcp_connected: usize,
    mcp_configured: usize,
    plugins_loaded: usize,
    workspace_root: Option<std::path::PathBuf>,
    bots: Vec<BotSnapshot>,
    allow_rules: Vec<vikram_policy::Rule>,
    verify_input: Entity<Composer>,
    provider_url_input: Entity<Composer>,
    provider_keyenv_input: Entity<Composer>,
    provider_name_input: Entity<Composer>,
    allow_input: Entity<Composer>,
    bot_name_input: Entity<Composer>,
    bot_role_input: Entity<Composer>,
    bot_desc_input: Entity<Composer>,
    skills: Vec<Skill>,
    skill_detail: Option<Skill>,
    skill_detail_name: Option<String>,
    tools: Vec<(vikram_runtime::provider::ToolSpec, bool)>,
    mcp_servers: Vec<(String, String, usize)>,
    artifacts: Vec<crate::bridge::ArtifactRow>,
    cap_tab: CapTab,
    artifact_tab: ArtifactTab,
    cron_name_input: Entity<Composer>,
    cron_schedule_input: Entity<Composer>,
    cron_prompt_input: Entity<Composer>,
    cron_jobs: Vec<crate::cron::CronJobRow>,
    platforms: Vec<crate::gateway_config::PlatformInfo>,
    selected_platform: Option<String>,
    cred_inputs: Vec<(String, Entity<Composer>)>,
    cactus_models: Vec<crate::cactus_models::LocalModelInfo>,
    cactus_downloading: Option<String>,
    imports: Vec<ExternalSession>,
    imports_skipped_huge: usize,
    imports_loaded: bool,
    import_tab: ImportTab,
    import_selected: Option<std::path::PathBuf>,
    import_preview_path: Option<std::path::PathBuf>,
    import_preview: Vec<PreviewMessage>,
    import_preview_loading: bool,
    importing: bool,
    hub_info: Option<HubInfo>,
    skill_name_input: Entity<Composer>,
    skill_desc_input: Entity<Composer>,
    pinned: HashSet<SessionId>,
    derived_titles: std::collections::HashMap<SessionId, String>,
    transcript_scroll: ScrollHandle,
    focus_handle: FocusHandle,
    rail_tab: RailTab,
    sidebar_open: bool,
    sidebar_tab: SidebarTab,
    session_search: Entity<Composer>,
    expanded_reasoning: HashSet<usize>,
    preview_input: Entity<Composer>,
    preview_text: Option<(String, String)>,
    palette_open: bool,
    palette_rename: bool,
    palette_query: String,
    palette_selection: usize,
    allowed_modes: Vec<String>,
    current_mode: String,
    companion: SavedCompanion,
    companion_running: bool,
    companion_pid: Option<u32>,
    companion_note: Option<String>,
    companion_voice: VoiceReadiness,
}

#[derive(Clone, Debug)]
pub enum PaletteAction {
    OpenSession(SessionId),
    GoChat,
    GoSettings,
    GoScheduled,
    GoMessaging,
    GoArtifacts,
    GoCapabilities,
    CompactNow,
    ExportMarkdown,
    CloseActiveSession,
    RenamePrompt,
    SetTheme(String),
    SetColorMode(ColorMode),
    SetMode(String),
    ToggleInspector,
    OpenModelPicker,
}

#[derive(Clone, Debug)]
pub struct PaletteRow {
    pub label: String,
    pub hint: String,
    pub action: PaletteAction,
}

impl DesktopApp {
    pub fn new(
        commands: std::sync::mpsc::Sender<DesktopCommand>,
        active_shared: ActiveSession,
        cx: &mut Context<Self>,
    ) -> Self {
        let composer = cx.new(ImeInput::new);
        composer.update(cx, |composer, cx| {
            composer.set_placeholder(cx, "What's on your mind?");
        });
        let model_filter = cx.new(Composer::new);
        model_filter.update(cx, |filter, _cx| {
            filter.set_theme(Theme::new("midnight", ColorMode::Dark, true));
            filter.set_placeholder("Search models…");
        });
        let session_search = cx.new(Composer::new);
        session_search.update(cx, |search, _cx| {
            search.set_theme(Theme::new("midnight", ColorMode::Dark, true));
            search.set_placeholder("Search sessions…");
        });
        let preview_input = cx.new(Composer::new);
        let preview_sender = commands.clone();
        preview_input.update(cx, |input, _cx| {
            input.set_theme(Theme::new("midnight", ColorMode::Dark, true));
            input.set_placeholder("path/to/file.txt");
            input.set_on_submit(Arc::new(move |path: String| {
                let _ = preview_sender.send(DesktopCommand::ReadWorkspaceFile(path));
            }));
        });
        let app = Self {
            commands,
            active_shared,
            sessions: Vec::new(),
            active: None,
            rows: Vec::new(),
            streaming: String::new(),
            streaming_active: false,
            approvals: Vec::new(),
            route: Route::Chat,
            theme_name: "midnight".to_owned(),
            color_mode: ColorMode::Dark,
            notice: None,
            status_line: "connecting…".to_owned(),
            composer,
            models: Vec::new(),
            models_error: None,
            models_loading: false,
            current_model: None,
            picker_open: false,
            model_filter,
            expanded_tools: HashSet::new(),
            show_inspector: false,
            workers: Vec::new(),
            tasks: Vec::new(),
            plan: None,
            activities: Vec::new(),
            context_used: 0,
            context_window: None,
            context_usable: 0,
            thinking: false,
            provider: None,
            background_tasks: 0,
            bots_active: 0,
            mcp_connected: 0,
            mcp_configured: 0,
            plugins_loaded: 0,
            workspace_root: None,
            bots: Vec::new(),
            allow_rules: Vec::new(),
            pinned: load_pins(),
            derived_titles: std::collections::HashMap::new(),
            transcript_scroll: ScrollHandle::new(),
            verify_input: themed_input(cx, "e.g. cargo test"),
            provider_url_input: themed_input(cx, "https://api.example.com/v1"),
            provider_keyenv_input: themed_input(cx, "OPENAI_API_KEY"),
            provider_name_input: themed_input(cx, "openai"),
            allow_input: themed_input(cx, "allow rule text"),
            bot_name_input: themed_input(cx, "bot name"),
            bot_role_input: themed_input(cx, "role"),
            bot_desc_input: themed_input(cx, "description"),
            skills: Vec::new(),
            skill_detail: None,
            skill_detail_name: None,
            tools: Vec::new(),
            mcp_servers: Vec::new(),
            artifacts: Vec::new(),
            cap_tab: CapTab::Skills,
            artifact_tab: ArtifactTab::All,
            cron_name_input: themed_input(cx, "job name"),
            cron_schedule_input: themed_input(cx, "cron expression, e.g. 0 8 * * *"),
            cron_prompt_input: themed_input(cx, "prompt for the job to run"),
            cron_jobs: Vec::new(),
            platforms: Vec::new(),
            selected_platform: None,
            cred_inputs: Vec::new(),
            cactus_models: Vec::new(),
            cactus_downloading: None,
            imports: Vec::new(),
            imports_skipped_huge: 0,
            imports_loaded: false,
            import_tab: ImportTab::All,
            import_selected: None,
            import_preview_path: None,
            import_preview: Vec::new(),
            import_preview_loading: false,
            importing: false,
            hub_info: None,
            skill_name_input: themed_input(cx, "skill name"),
            skill_desc_input: themed_input(cx, "skill description"),
            focus_handle: cx.focus_handle(),
            rail_tab: RailTab::Inspector,
            sidebar_open: true,
            sidebar_tab: SidebarTab::Sessions,
            session_search,
            expanded_reasoning: HashSet::new(),
            preview_input,
            preview_text: None,
            palette_open: false,
            palette_rename: false,
            palette_query: String::new(),
            palette_selection: 0,
            allowed_modes: Vec::new(),
            current_mode: String::new(),
            companion: SavedCompanion::default(),
            companion_running: false,
            companion_pid: None,
            companion_note: None,
            companion_voice: companion_proc::voice_readiness(),
        };
        app.send(DesktopCommand::RefreshSessions);
        app.send(DesktopCommand::RefreshCompanion);
        app
    }

    fn goto_settings(&mut self, cx: &mut Context<Self>) {
        self.route = Route::Settings;
        self.refresh_hub_info();
        self.send(DesktopCommand::RefreshMode);
        self.send(DesktopCommand::RefreshBots);
        self.send(DesktopCommand::RefreshSkills);
        self.send(DesktopCommand::RefreshAllowList);
        self.send(DesktopCommand::RefreshCactusModels);
        self.companion_voice = companion_proc::voice_readiness();
        self.send(DesktopCommand::RefreshCompanion);
        cx.notify();
    }

    fn refresh_hub_info(&mut self) {
        let path = vikram_runtime::config::vikram_home().join("hub.json");
        let Ok(text) = std::fs::read_to_string(path) else {
            self.hub_info = None;
            return;
        };
        let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else {
            self.hub_info = None;
            return;
        };
        self.hub_info = Some(HubInfo {
            addr: value
                .get("addr")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            surface: value
                .get("surface")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            pid: value
                .get("pid")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0),
        });
    }

    fn theme(&self) -> Theme {
        Theme::new(&self.theme_name, self.color_mode, true)
    }

    fn sync_composer_themes(&self, cx: &mut Context<Self>) {
        let resolved = self.theme();
        self.model_filter.update(cx, |filter, _cx| {
            filter.set_theme(resolved.clone());
        });
        self.preview_input.update(cx, |input, _cx| {
            input.set_theme(resolved.clone());
        });
        self.session_search.update(cx, |search, _cx| {
            search.set_theme(resolved.clone());
        });
        for input in [
            &self.verify_input,
            &self.provider_url_input,
            &self.provider_keyenv_input,
            &self.provider_name_input,
            &self.allow_input,
            &self.bot_name_input,
            &self.bot_role_input,
            &self.bot_desc_input,
            &self.skill_name_input,
            &self.skill_desc_input,
            &self.cron_name_input,
            &self.cron_schedule_input,
            &self.cron_prompt_input,
        ] {
            let theme = resolved.clone();
            input.update(cx, |composer, _cx| composer.set_theme(theme));
        }
    }

    pub fn composer_entity(&self) -> Entity<ImeInput> {
        self.composer.clone()
    }

    fn send(&self, command: DesktopCommand) {
        let _ = self.commands.send(command);
    }

    fn select_import(&mut self, path: std::path::PathBuf, source: ExternalSource) {
        self.import_selected = Some(path.clone());
        self.import_preview_path = None;
        self.import_preview.clear();
        self.import_preview_loading = true;
        self.send(DesktopCommand::PreviewExternal {
            source_path: path,
            source,
        });
    }

    fn set_active(&mut self, id: Option<SessionId>) {
        self.active = id.clone();
        if let Ok(mut slot) = self.active_shared.lock() {
            *slot = id;
        }
    }

    fn display_title(&self, brief: &SessionBrief) -> String {
        if let Some(derived) = self.derived_titles.get(&brief.id) {
            return derived.clone();
        }
        if brief.title.is_empty() {
            "Untitled".to_owned()
        } else {
            brief.title.clone()
        }
    }

    pub fn handle_event(&mut self, event: BridgeEvent, cx: &mut Context<Self>) {
        let rows_before = self.rows.len();
        match event {
            BridgeEvent::Sessions(sessions) => {
                self.sessions = sessions;
                if self.active.is_none()
                    && let Some(first) = self.sessions.first()
                {
                    let id = first.id.clone();
                    self.set_active(Some(id.clone()));
                    self.send(DesktopCommand::OpenSession(id));
                }
            }
            BridgeEvent::Opened { session, snapshot } => {
                if self.active.as_ref() == Some(&session) {
                    self.apply_snapshot(&session, &snapshot);
                    self.transcript_scroll.scroll_to_bottom();
                }
            }
            BridgeEvent::BotOpened { session, snapshot } => {
                if self.active.as_ref() != Some(&session) {
                    self.plan = None;
                    self.activities.clear();
                }
                self.set_active(Some(session.clone()));
                self.streaming.clear();
                self.streaming_active = false;
                self.apply_snapshot(&session, &snapshot);
                self.transcript_scroll.scroll_to_bottom();
            }
            BridgeEvent::FilePreview { path, text } => {
                self.preview_text = Some((path, text));
            }
            BridgeEvent::Bots(bots) => {
                self.bots = bots;
            }
            BridgeEvent::CompanionStatus {
                running,
                pid,
                mode,
                form,
                small,
                note,
            } => {
                self.companion = SavedCompanion {
                    mode: CompanionMode::parse(&mode).unwrap_or(CompanionMode::Off),
                    form: CompanionForm::parse(&form).unwrap_or(CompanionForm::Sphere),
                    small,
                };
                self.companion_running = running;
                self.companion_pid = pid;
                self.companion_note = note.clone();
                self.companion_voice = companion_proc::voice_readiness();
                if let Some(note) = note {
                    self.notice = Some(note);
                }
            }
            BridgeEvent::CronJobs(jobs) => {
                self.cron_jobs = jobs;
            }
            BridgeEvent::Platforms(platforms) => {
                self.platforms = platforms;
            }
            BridgeEvent::CactusModels(models) => {
                self.cactus_models = models;
                self.cactus_downloading = None;
            }
            BridgeEvent::Skills(skills) => {
                self.skills = skills;
            }
            BridgeEvent::SkillDetail(detail) => match detail {
                Some(skill) => {
                    self.skill_detail_name = Some(skill.name.clone());
                    self.skill_detail = Some(skill);
                }
                None => {
                    self.skill_detail = None;
                    let name = self
                        .skill_detail_name
                        .take()
                        .unwrap_or_else(|| "unknown".to_owned());
                    self.notice = Some(format!("skill not found: {name}"));
                }
            },
            BridgeEvent::Tools(tools) => {
                self.tools = tools;
            }
            BridgeEvent::McpServers(servers) => {
                self.mcp_servers = servers;
            }
            BridgeEvent::Artifacts(artifacts) => {
                self.artifacts = artifacts;
            }
            BridgeEvent::Imports {
                sessions,
                skipped_huge,
            } => {
                let selected_gone = self
                    .import_selected
                    .as_ref()
                    .is_some_and(|path| !sessions.iter().any(|s| &s.path == path));
                self.imports = sessions;
                self.imports_skipped_huge = skipped_huge;
                self.imports_loaded = true;
                if selected_gone {
                    self.import_selected = None;
                    self.import_preview_path = None;
                    self.import_preview.clear();
                    self.import_preview_loading = false;
                }
                if self.import_selected.is_none() {
                    let candidate = self
                        .imports
                        .iter()
                        .find(|s| self.import_tab.matches(s.source))
                        .map(|s| (s.path.clone(), s.source));
                    if let Some((path, source)) = candidate {
                        self.select_import(path, source);
                    }
                }
            }
            BridgeEvent::ExternalPreview {
                source_path,
                messages,
            } => {
                if self.import_selected.as_ref() == Some(&source_path) {
                    self.import_preview_path = Some(source_path);
                    self.import_preview = messages;
                    self.import_preview_loading = false;
                }
            }
            BridgeEvent::Imported { session, snapshot } => {
                self.importing = false;
                self.set_active(Some(session.clone()));
                self.streaming.clear();
                self.streaming_active = false;
                self.route = Route::Chat;
                self.apply_snapshot(&session, &snapshot);
                self.notice = Some(
                    "Imported the transcript as a host message — no turn was started.".to_owned(),
                );
                self.send(DesktopCommand::RefreshSessions);
                self.send(DesktopCommand::OpenSession(session));
            }
            BridgeEvent::AllowList(rules) => {
                self.allow_rules = rules;
            }
            BridgeEvent::Wire(wire) => self.handle_wire(wire.event),
            BridgeEvent::Mode { current, allowed } => {
                self.current_mode = current;
                self.allowed_modes = allowed;
            }
            BridgeEvent::Notice(text) => self.notice = Some(text),
            BridgeEvent::Failed(text) => {
                self.notice = Some(text.clone());
                self.status_line = format!("error: {text}");
                self.importing = false;
                self.import_preview_loading = false;
            }
        }
        if self.rows.len() != rows_before || self.streaming_active {
            let offset = self.transcript_scroll.offset();
            let max = self.transcript_scroll.max_offset();
            if (max.y - offset.y).abs() < px(24.0) {
                self.transcript_scroll.scroll_to_bottom();
            }
        }
        cx.notify();
    }

    fn apply_snapshot(
        &mut self,
        session: &SessionId,
        snapshot: &vikram_runtime::types::StateSnapshot,
    ) {
        if let Some(found) = snapshot.sessions.iter().find(|row| &row.id == session) {
            self.rows = found.messages.iter().filter_map(row_for_message).collect();
            if found.model.is_some() {
                self.current_model = found.model.clone();
            }
            if found.title.is_empty() || found.title == "New Session" {
                use vikram_contracts::{Block, Role};
                let derived = found.messages.iter().find_map(|message| {
                    if message.role != Role::User {
                        return None;
                    }
                    message.blocks.iter().find_map(|block| match block {
                        Block::Text { text, .. } if !text.trim().is_empty() => {
                            Some(crate::bridge::truncate(text.trim(), 48))
                        }
                        _ => None,
                    })
                });
                if let Some(derived) = derived {
                    self.derived_titles.insert(session.clone(), derived);
                }
            }
        }
        self.approvals = snapshot.approvals.clone();
        self.workers = snapshot.workers.clone();
        self.tasks = snapshot.tasks.clone();
        self.workspace_root = Some(snapshot.workspace_root.clone());
        self.status_line = format!("{:?}", snapshot.status);
    }

    fn handle_wire(&mut self, event: EventKind) {
        match event {
            EventKind::StreamStarted { session, .. } => {
                if self.active.as_ref() == Some(&session) {
                    self.streaming.clear();
                    self.streaming_active = true;
                }
            }
            EventKind::StreamDelta { session, text, .. } => {
                if self.active.as_ref() == Some(&session) {
                    self.streaming.push_str(&text);
                }
            }
            EventKind::StreamReset { session, .. } => {
                if self.active.as_ref() == Some(&session) {
                    self.streaming.clear();
                }
            }
            EventKind::MessageCommitted { session, message } => {
                if self.active.as_ref() == Some(&session)
                    && let Some(row) = row_for_message(&message)
                {
                    // A commit event can race the snapshot reload at turn
                    // end; never show the same text twice in a row.
                    let duplicate = match (&row, self.rows.last()) {
                        (Row::User(text), Some(Row::User(previous)))
                        | (Row::Assistant(text), Some(Row::Assistant(previous))) => {
                            text == previous
                        }
                        _ => false,
                    };
                    if !duplicate {
                        self.rows.push(row);
                    }
                    self.streaming.clear();
                }
            }
            EventKind::ToolStarted {
                session,
                name,
                summary,
                ..
            } => {
                if self.active.as_ref() == Some(&session) {
                    self.rows.push(Row::Tool {
                        name,
                        summary,
                        content: String::new(),
                        ok: None,
                    });
                }
            }
            EventKind::ToolFinished {
                session,
                name,
                ok,
                summary,
                content,
                ..
            } => {
                if self.active.as_ref() == Some(&session) {
                    self.rows.push(Row::Tool {
                        name,
                        summary,
                        content: cap_output(&content),
                        ok: Some(ok),
                    });
                }
            }
            EventKind::TurnFinished { session, .. } => {
                if self.active.as_ref() == Some(&session) {
                    self.streaming_active = false;
                    self.streaming.clear();
                    self.send(DesktopCommand::OpenSession(session));
                }
            }
            EventKind::SessionCreated(_) | EventKind::SessionUpdated(_) => {
                self.send(DesktopCommand::RefreshSessions);
            }
            EventKind::Status { status } => {
                self.status_line = format!("{status:?}");
            }
            EventKind::Metrics { metrics } => {
                self.status_line = format!("context {} tokens", metrics.context_used);
                if metrics.model.is_some() {
                    self.current_model = metrics.model.clone();
                }
                self.context_used = metrics.context_used;
                self.context_window = metrics.context_window;
                self.context_usable = metrics.context_usable;
                self.thinking = metrics.thinking;
                self.provider = metrics.provider.clone();
                self.background_tasks = metrics.background_tasks;
                self.bots_active = metrics.bots_active;
                self.mcp_connected = metrics.mcp_connected;
                self.mcp_configured = metrics.mcp_configured;
                self.plugins_loaded = metrics.plugins_loaded;
            }
            EventKind::ModelsListed { models, error } => {
                self.models_loading = false;
                if let Some(error) = error {
                    self.models_error = Some(error);
                } else {
                    self.models_error = None;
                    self.models = models;
                }
            }
            EventKind::PlanUpdated { session, plan } => {
                if let Some(plan) = retain_plan_for_active(self.active.as_ref(), &session, plan) {
                    self.plan = Some(plan);
                }
            }
            EventKind::Activity { activity } => {
                push_activity_for_active(&mut self.activities, self.active.as_ref(), activity);
            }
            _ => {}
        }
    }

    fn submit_composer(&mut self, cx: &mut Context<Self>) {
        let text = self.composer.read(cx).text().trim().to_owned();
        if text.is_empty() {
            return;
        }
        self.composer.update(cx, |composer, cx| composer.clear(cx));
        if let Some(session) = self.active.clone() {
            self.send(DesktopCommand::Submit { session, text });
        }
        cx.notify();
    }

    fn on_submit_composer(
        &mut self,
        _: &SubmitComposer,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.submit_composer(cx);
    }

    fn on_newline_composer(
        &mut self,
        _: &NewlineComposer,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.composer
            .update(cx, |composer, cx| composer.insert_newline(window, cx));
    }

    fn open_session(&mut self, id: SessionId, cx: &mut Context<Self>) {
        self.set_active(Some(id.clone()));
        self.rows.clear();
        self.plan = None;
        self.activities.clear();
        self.streaming.clear();
        self.streaming_active = false;
        self.send(DesktopCommand::OpenSession(id));
        cx.notify();
    }

    fn palette_rows(&self) -> Vec<PaletteRow> {
        let mut rows: Vec<PaletteRow> = Vec::new();
        for session in &self.sessions {
            let label = self.display_title(session);
            rows.push(PaletteRow {
                label,
                hint: "session".to_owned(),
                action: PaletteAction::OpenSession(session.id.clone()),
            });
        }
        rows.push(PaletteRow {
            label: "Go to Chat".to_owned(),
            hint: "view".to_owned(),
            action: PaletteAction::GoChat,
        });
        rows.push(PaletteRow {
            label: "Go to Settings".to_owned(),
            hint: "view".to_owned(),
            action: PaletteAction::GoSettings,
        });
        rows.push(PaletteRow {
            label: "Go to Scheduled jobs".to_owned(),
            hint: "view".to_owned(),
            action: PaletteAction::GoScheduled,
        });
        rows.push(PaletteRow {
            label: "Go to Messaging".to_owned(),
            hint: "view".to_owned(),
            action: PaletteAction::GoMessaging,
        });
        rows.push(PaletteRow {
            label: "Go to Artifacts".to_owned(),
            hint: "view".to_owned(),
            action: PaletteAction::GoArtifacts,
        });
        rows.push(PaletteRow {
            label: "Go to Capabilities".to_owned(),
            hint: "view".to_owned(),
            action: PaletteAction::GoCapabilities,
        });
        if self.active.is_some() {
            rows.push(PaletteRow {
                label: "Compact context now".to_owned(),
                hint: "session".to_owned(),
                action: PaletteAction::CompactNow,
            });
            rows.push(PaletteRow {
                label: "Export transcript (markdown)".to_owned(),
                hint: "session".to_owned(),
                action: PaletteAction::ExportMarkdown,
            });
            rows.push(PaletteRow {
                label: "Close session".to_owned(),
                hint: "session".to_owned(),
                action: PaletteAction::CloseActiveSession,
            });
            rows.push(PaletteRow {
                label: "Rename session…".to_owned(),
                hint: "session".to_owned(),
                action: PaletteAction::RenamePrompt,
            });
            for mode in &self.allowed_modes {
                let mark = if mode == &self.current_mode {
                    " ✓"
                } else {
                    ""
                };
                rows.push(PaletteRow {
                    label: format!("Permission mode: {mode}{mark}"),
                    hint: "mode".to_owned(),
                    action: PaletteAction::SetMode(mode.clone()),
                });
            }
            rows.push(PaletteRow {
                label: "Model picker…".to_owned(),
                hint: "model".to_owned(),
                action: PaletteAction::OpenModelPicker,
            });
        }
        rows.push(PaletteRow {
            label: "Toggle inspector".to_owned(),
            hint: "view".to_owned(),
            action: PaletteAction::ToggleInspector,
        });
        for name in Theme::names() {
            let mark = if name == self.theme_name { " ✓" } else { "" };
            rows.push(PaletteRow {
                label: format!("Theme: {name}{mark}"),
                hint: "appearance".to_owned(),
                action: PaletteAction::SetTheme(name.to_owned()),
            });
        }
        for (label, mode) in [
            ("Light", ColorMode::Light),
            ("Dark", ColorMode::Dark),
            ("System", ColorMode::System),
        ] {
            let mark = if mode == self.color_mode { " ✓" } else { "" };
            rows.push(PaletteRow {
                label: format!("Color mode: {label}{mark}"),
                hint: "appearance".to_owned(),
                action: PaletteAction::SetColorMode(mode),
            });
        }

        let query = self.palette_query.trim();
        if query.is_empty() {
            return rows;
        }
        let mut scored: Vec<(i64, usize, PaletteRow)> = rows
            .into_iter()
            .enumerate()
            .filter_map(|(index, row)| {
                crate::palette::score(query, &row.label).map(|value| (value, index, row))
            })
            .collect();
        scored.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
        scored.into_iter().map(|(_, _, row)| row).collect()
    }

    fn close_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.palette_open = false;
        self.palette_rename = false;
        self.palette_query.clear();
        self.palette_selection = 0;
        let handle = self.composer.read(cx).focus_handle(cx);
        window.focus(&handle, cx);
    }

    fn activate_palette(
        &mut self,
        action: PaletteAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if matches!(action, PaletteAction::RenamePrompt) {
            self.palette_rename = true;
            if let Some(id) = &self.active {
                self.palette_query = self
                    .sessions
                    .iter()
                    .find(|brief| &brief.id == id)
                    .map(|brief| self.display_title(brief))
                    .unwrap_or_default();
            }
            self.palette_selection = 0;
            cx.notify();
            return;
        }
        match action {
            PaletteAction::OpenSession(id) => self.open_session(id, cx),
            PaletteAction::RenamePrompt => {}
            PaletteAction::GoChat => self.route = Route::Chat,
            PaletteAction::GoSettings => {
                self.goto_settings(cx);
            }
            PaletteAction::GoScheduled => {
                self.route = Route::Placeholder(PlaceholderKind::Scheduled);
                self.send(DesktopCommand::RefreshCronJobs);
            }
            PaletteAction::GoMessaging => {
                self.route = Route::Placeholder(PlaceholderKind::Messaging);
                self.send(DesktopCommand::RefreshPlatforms);
            }
            PaletteAction::GoArtifacts => {
                self.route = Route::Placeholder(PlaceholderKind::Artifacts);
                self.send(DesktopCommand::RefreshArtifacts);
            }
            PaletteAction::GoCapabilities => {
                self.route = Route::Capabilities;
                self.send(DesktopCommand::RefreshSkills);
                self.send(DesktopCommand::RefreshTools);
                self.send(DesktopCommand::RefreshMcp);
            }
            PaletteAction::CompactNow => {
                if let Some(session) = self.active.clone() {
                    self.send(DesktopCommand::CompactNow(session));
                }
            }
            PaletteAction::ExportMarkdown => {
                if let Some(session) = self.active.clone() {
                    self.send(DesktopCommand::ExportSession {
                        session,
                        format: "markdown".to_owned(),
                    });
                }
            }
            PaletteAction::CloseActiveSession => {
                if let Some(session) = self.active.take() {
                    if let Ok(mut slot) = self.active_shared.lock() {
                        *slot = None;
                    }
                    self.rows.clear();
                    self.plan = None;
                    self.activities.clear();
                    self.send(DesktopCommand::CloseSession(session));
                }
            }
            PaletteAction::SetTheme(name) => {
                self.theme_name = name;
                self.sync_composer_themes(cx);
            }
            PaletteAction::SetColorMode(mode) => {
                self.color_mode = mode;
                self.sync_composer_themes(cx);
            }
            PaletteAction::SetMode(mode) => {
                if let Some(session) = self.active.clone() {
                    self.send(DesktopCommand::SetMode { session, mode });
                }
            }
            PaletteAction::ToggleInspector => {
                self.show_inspector = !self.show_inspector;
            }
            PaletteAction::OpenModelPicker => {
                self.route = Route::Chat;
                self.picker_open = true;
                self.models_loading = true;
                self.send(DesktopCommand::RefreshModels);
            }
        }
        self.close_palette(window, cx);
        cx.notify();
    }

    fn on_root_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let keystroke = &event.keystroke;
        if !self.palette_open {
            if matches!(
                keystroke.key.as_str(),
                "page_down" | "pagedown" | "pageup" | "page_up"
            ) && self.route == Route::Chat
            {
                let offset = self.transcript_scroll.offset();
                let max_y = self.transcript_scroll.max_offset().y;
                let step = px(320.0);
                let new_y = if keystroke.key.contains("down") {
                    (offset.y - step).max(max_y)
                } else {
                    (offset.y + step).min(px(0.0))
                };
                self.transcript_scroll
                    .set_offset(gpui::point(offset.x, new_y));
                cx.notify();
                return;
            }
            if keystroke.key == "enter"
                && !keystroke.modifiers.shift
                && !keystroke.modifiers.control
                && !keystroke.modifiers.platform
                && !self.picker_open
                && self.route == Route::Chat
            {
                let text = self.composer.read(cx).text().trim().to_owned();
                if !text.is_empty() {
                    self.composer.update(cx, |composer, cx| composer.clear(cx));
                    if let Some(session) = self.active.clone() {
                        self.send(DesktopCommand::Submit { session, text });
                    }
                }
                cx.notify();
                return;
            }
            if (keystroke.modifiers.control || keystroke.modifiers.platform) && keystroke.key == "n"
            {
                self.send(DesktopCommand::CreateSession(None));
                cx.notify();
                return;
            }
            if (keystroke.modifiers.control || keystroke.modifiers.platform) && keystroke.key == "k"
            {
                self.palette_open = true;
                self.palette_query.clear();
                self.palette_selection = 0;
                self.send(DesktopCommand::RefreshMode);
                window.focus(&self.focus_handle, cx);
                cx.notify();
            }
            return;
        }
        match keystroke.key.as_str() {
            "escape" => self.close_palette(window, cx),
            "up" => {
                self.palette_selection = self.palette_selection.saturating_sub(1);
            }
            "down" => {
                self.palette_selection += 1;
            }
            "enter" => {
                if self.palette_rename {
                    let title = self.palette_query.trim().to_owned();
                    if !title.is_empty()
                        && let Some(session) = self.active.clone()
                    {
                        self.send(DesktopCommand::RenameSession { session, title });
                    }
                    self.close_palette(window, cx);
                    return;
                }
                let rows = self.palette_rows();
                if let Some(row) =
                    rows.get(self.palette_selection.min(rows.len().saturating_sub(1)))
                {
                    let action = row.action.clone();
                    self.activate_palette(action, window, cx);
                    return;
                }
            }
            "backspace" => {
                self.palette_query.pop();
                self.palette_selection = 0;
            }
            _ => {
                if !(keystroke.modifiers.control
                    || keystroke.modifiers.platform
                    || keystroke.modifiers.alt)
                    && let Some(text) = &keystroke.key_char
                    && !text.is_empty()
                    && text.chars().all(|ch| !ch.is_control())
                {
                    self.palette_query.push_str(text);
                    self.palette_selection = 0;
                }
            }
        }
        cx.notify();
    }

    fn render_session_row(
        &self,
        session: &SessionBrief,
        key: &'static str,
        index: usize,
        now: u64,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let selected = self.active.as_ref() == Some(&session.id);
        let title = self.display_title(session);
        let id = session.id.clone();
        let mut row = div()
            .id((key, index))
            .w_full()
            .px_2()
            .py_2()
            .rounded_md()
            .flex()
            .items_center()
            .gap_2()
            .text_size(px(13.0))
            .on_click(cx.listener(move |this, event, _, cx| {
                let shift = matches!(event, ClickEvent::Mouse(click) if click.up.modifiers.shift);
                if shift {
                    if this.pinned.contains(&id) {
                        this.pinned.remove(&id);
                    } else {
                        this.pinned.insert(id.clone());
                    }
                    save_pins(&this.pinned);
                    cx.notify();
                } else {
                    this.open_session(id.clone(), cx);
                }
            }));
        row = if selected {
            row.bg(theme.secondary()).text_color(theme.foreground())
        } else {
            row.text_color(theme.muted_foreground())
                .hover(|style| style.bg(theme.accent()))
        };
        row.child(match session.status.as_str() {
            "running" => div().size(px(8.0)).rounded_full().bg(theme.primary()),
            _ => div().size(px(8.0)).rounded_full().bg(theme.border()),
        })
        .child(div().flex_1().child(title))
        .child(
            div()
                .text_size(px(11.0))
                .text_color(theme.muted_foreground())
                .child(session_age(session.updated_ms, now)),
        )
    }

    fn section_header(&self, label: &str, kind: Option<Icon>, theme: &Theme) -> impl IntoElement {
        let mut head = div()
            .flex()
            .items_center()
            .gap_2()
            .px_3()
            .pt_3()
            .pb_1()
            .text_size(px(11.0))
            .text_color(theme.primary())
            .child(label.to_owned());
        if let Some(kind) = kind {
            head = head.child(icon(kind, 12.0, theme.primary()));
        }
        head
    }

    fn render_sidebar(&self, theme: &Theme, cx: &mut Context<Self>) -> impl IntoElement {
        let query = self.session_search.read(cx).text().trim().to_lowercase();
        let now = now_ms();
        let mut list = div().flex().flex_col().gap_1().px_2();
        match self.sidebar_tab {
            SidebarTab::Sessions => {
                list = list.child(self.section_header("PINNED", Some(Icon::Pin), theme));
                let mut pinned_shown = 0usize;
                for session in self.sessions.iter().filter(|s| self.pinned.contains(&s.id)) {
                    list = list.child(self.render_session_row(
                        session,
                        "pinned-row",
                        pinned_shown,
                        now,
                        theme,
                        cx,
                    ));
                    pinned_shown += 1;
                }
                if pinned_shown == 0 {
                    list = list.child(
                        div()
                            .px_3()
                            .pb_1()
                            .text_size(px(12.0))
                            .text_color(theme.muted_foreground())
                            .child("Shift-click a chat to pin"),
                    );
                }
                list = list.child(self.section_header("SESSIONS", None, theme));
                let mut shown = 0usize;
                for (index, session) in self.sessions.iter().enumerate() {
                    if self.pinned.contains(&session.id) {
                        continue;
                    }
                    let title = if session.title.is_empty() {
                        "Untitled".to_owned()
                    } else {
                        session.title.clone()
                    };
                    if !query.is_empty() && !title.to_lowercase().contains(&query) {
                        continue;
                    }
                    list = list.child(self.render_session_row(
                        session,
                        "session-row",
                        index,
                        now,
                        theme,
                        cx,
                    ));
                    shown += 1;
                }
                if shown == 0 {
                    list = list.child(
                        div()
                            .px_2()
                            .py_2()
                            .text_size(px(12.0))
                            .text_color(theme.muted_foreground())
                            .child(if query.is_empty() {
                                "No sessions yet."
                            } else {
                                "No sessions match."
                            }),
                    );
                }
            }
            SidebarTab::Bots => {
                list = list.child(self.section_header("BOTS", Some(Icon::Bot), theme));
                for (index, bot) in self.bots.iter().enumerate() {
                    let bot_id = bot.profile.id.clone();
                    let row = div()
                        .id(("bot-row", index))
                        .w_full()
                        .px_2()
                        .py_2()
                        .rounded_md()
                        .flex()
                        .items_center()
                        .gap_2()
                        .text_size(px(13.0))
                        .text_color(theme.muted_foreground())
                        .hover(|style| style.bg(theme.accent()))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.route = Route::Chat;
                            this.send(DesktopCommand::BotOpenChat(bot_id.clone()));
                            cx.notify();
                        }));
                    list = list.child(
                        row.child(div().flex_1().child(bot.profile.name.clone()))
                            .child(
                                div()
                                    .text_size(px(11.0))
                                    .text_color(theme.muted_foreground())
                                    .child(format!("{:?}", bot.state)),
                            ),
                    );
                }
                if self.bots.is_empty() {
                    list = list.child(
                        div()
                            .px_2()
                            .py_2()
                            .text_size(px(12.0))
                            .text_color(theme.muted_foreground())
                            .child("No bots."),
                    );
                }
            }
        }

        let settings_selected = self.route == Route::Settings;
        let mut settings_row = div()
            .flex()
            .items_center()
            .gap_2()
            .id("nav-settings")
            .w_full()
            .px_2()
            .py_2()
            .rounded_md()
            .text_size(px(13.0))
            .on_click(cx.listener(|this, _, _, cx| {
                this.goto_settings(cx);
            }));
        settings_row = if settings_selected {
            settings_row
                .bg(theme.secondary())
                .text_color(theme.foreground())
        } else {
            settings_row
                .text_color(theme.muted_foreground())
                .hover(|style| style.bg(theme.accent()))
        };

        let search_row: gpui::AnyElement = if self.sidebar_tab == SidebarTab::Sessions {
            div()
                .px_2()
                .pb_2()
                .child(self.session_search.clone())
                .into_any_element()
        } else {
            div().into_any_element()
        };
        let nav_items: gpui::AnyElement = if self.sidebar_tab == SidebarTab::Sessions {
            let mut nav = div().flex().flex_col().px_2().pb_2().gap_1();
            nav = nav.child(
                div()
                    .id("nav-capabilities")
                    .flex()
                    .items_center()
                    .gap_2()
                    .px_2()
                    .py_1()
                    .rounded_md()
                    .text_size(px(13.0))
                    .text_color(theme.muted_foreground())
                    .hover(|style| style.bg(theme.accent()))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.route = Route::Capabilities;
                        this.send(DesktopCommand::RefreshSkills);
                        this.send(DesktopCommand::RefreshTools);
                        this.send(DesktopCommand::RefreshMcp);
                        cx.notify();
                    }))
                    .child(icon(Icon::LayoutGrid, 15.0, theme.muted_foreground()))
                    .child("Capabilities"),
            );
            for kind in [
                PlaceholderKind::Messaging,
                PlaceholderKind::Artifacts,
                PlaceholderKind::Scheduled,
                PlaceholderKind::ImportSession,
            ] {
                nav = nav.child(
                    div()
                        .id(format!("nav-{}", kind.title()))
                        .flex()
                        .items_center()
                        .gap_2()
                        .px_2()
                        .py_1()
                        .rounded_md()
                        .text_size(px(13.0))
                        .text_color(theme.muted_foreground())
                        .hover(|style| style.bg(theme.accent()))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.route = Route::Placeholder(kind);
                            match kind {
                                PlaceholderKind::Messaging => {
                                    this.send(DesktopCommand::RefreshPlatforms);
                                }
                                PlaceholderKind::Scheduled => {
                                    this.send(DesktopCommand::RefreshCronJobs);
                                }
                                PlaceholderKind::Artifacts => {
                                    this.send(DesktopCommand::RefreshArtifacts);
                                }
                                PlaceholderKind::ImportSession => {
                                    this.imports_loaded = false;
                                    this.send(DesktopCommand::RefreshImports);
                                }
                            }
                            cx.notify();
                        }))
                        .child(icon(kind.icon(), 15.0, theme.muted_foreground()))
                        .child(kind.title()),
                );
            }
            nav.into_any_element()
        } else {
            div().into_any_element()
        };

        div()
            .id("sidebar")
            .w(px(300.0))
            .h_full()
            .flex()
            .flex_col()
            .bg(theme.sidebar_background())
            .border_r_1()
            .border_color(theme.sidebar_border())
            .child(
                div()
                    .flex()
                    .px_3()
                    .pt_2()
                    .gap_4()
                    .child(
                        div()
                            .id("sidebar-tab-sessions")
                            .pb_1()
                            .text_size(px(12.0))
                            .border_b_2()
                            .border_color(if self.sidebar_tab == SidebarTab::Sessions {
                                theme.primary()
                            } else {
                                theme.sidebar_border()
                            })
                            .text_color(if self.sidebar_tab == SidebarTab::Sessions {
                                theme.foreground()
                            } else {
                                theme.muted_foreground()
                            })
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.sidebar_tab = SidebarTab::Sessions;
                                cx.notify();
                            }))
                            .child("SESSIONS"),
                    )
                    .child(
                        div()
                            .id("sidebar-tab-bots")
                            .pb_1()
                            .text_size(px(12.0))
                            .border_b_2()
                            .border_color(if self.sidebar_tab == SidebarTab::Bots {
                                theme.primary()
                            } else {
                                theme.sidebar_border()
                            })
                            .text_color(if self.sidebar_tab == SidebarTab::Bots {
                                theme.foreground()
                            } else {
                                theme.muted_foreground()
                            })
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.sidebar_tab = SidebarTab::Bots;
                                this.send(DesktopCommand::RefreshBots);
                                cx.notify();
                            }))
                            .child("BOTS"),
                    ),
            )
            .child(
                div().px_2().pb_2().child(
                    div()
                        .id("new-chat")
                        .w_full()
                        .px_2()
                        .py_2()
                        .rounded_md()
                        .border_1()
                        .border_color(theme.border())
                        .text_color(theme.foreground())
                        .text_size(px(13.0))
                        .hover(|style| style.bg(theme.accent()))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.send(DesktopCommand::CreateSession(None));
                            cx.notify();
                        }))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap_2()
                                        .child(icon(Icon::Plus, 14.0, theme.foreground()))
                                        .child("New session"),
                                )
                                .child(
                                    div()
                                        .text_size(px(11.0))
                                        .text_color(theme.muted_foreground())
                                        .child("Ctrl N"),
                                ),
                        ),
                ),
            )
            .child(nav_items)
            .child(search_row)
            .child(
                div()
                    .id("sessions-scroll")
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .child(list),
            )
            .child(
                div().px_2().py_2().child(
                    settings_row
                        .child(icon(Icon::Settings, 14.0, theme.muted_foreground()))
                        .child("Settings"),
                ),
            )
            .child(
                div()
                    .px_3()
                    .pt_2()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .id("footer-home")
                            .p_1()
                            .rounded_md()
                            .hover(|style| style.bg(theme.accent()))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.route = Route::Chat;
                                cx.notify();
                            }))
                            .child(icon(Icon::Home, 15.0, theme.muted_foreground())),
                    )
                    .child(
                        div()
                            .id("footer-new")
                            .p_1()
                            .rounded_md()
                            .hover(|style| style.bg(theme.accent()))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.send(DesktopCommand::CreateSession(None));
                                cx.notify();
                            }))
                            .child(icon(Icon::Plus, 15.0, theme.muted_foreground())),
                    ),
            )
            .child(
                div()
                    .px_3()
                    .py_2()
                    .border_t_1()
                    .border_color(theme.sidebar_border())
                    .flex()
                    .items_center()
                    .justify_between()
                    .text_size(px(11.0))
                    .text_color(theme.muted_foreground())
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(div().size(px(8.0)).rounded_full().bg(theme.primary()))
                            .child(self.status_line.clone()),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1()
                            .child(icon(Icon::Folder, 12.0, theme.muted_foreground()))
                            .child(
                                self.workspace_root
                                    .as_ref()
                                    .and_then(|root| root.file_name())
                                    .map(|name| name.to_string_lossy().into_owned())
                                    .unwrap_or_default(),
                            ),
                    ),
            )
    }

    fn render_row(
        &self,
        row: &Row,
        theme: &Theme,
        index: usize,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        match row {
            Row::User(text) => div()
                .id(("row-user", index))
                .w_full()
                .px_4()
                .py_3()
                .rounded_md()
                .border_1()
                .border_color(theme.user_bubble_border())
                .bg(theme.user_bubble())
                .text_color(theme.foreground())
                .text_size(px(14.0))
                .line_height(px(20.0))
                .child(crate::markdown::markdown_text(text, theme))
                .into_any_element(),
            Row::Assistant(text) => {
                let is_summary = text.starts_with("[VIKRAM context summary]");
                div()
                    .id(("row-assistant", index))
                    .w_full()
                    .px_3()
                    .py_2()
                    .text_color(if is_summary {
                        theme.muted_foreground()
                    } else {
                        theme.foreground()
                    })
                    .text_size(px(if is_summary { 12.0 } else { 14.0 }))
                    .line_height(px(20.0))
                    .child(if is_summary {
                        div().child(text.clone()).into_any_element()
                    } else {
                        crate::markdown::markdown_text(text, theme).into_any_element()
                    })
                    .into_any_element()
            }
            Row::Reasoning(text) => {
                let expanded = self.expanded_reasoning.contains(&index);
                let mut thought = div()
                    .id(("row-reasoning", index))
                    .w_full()
                    .px_3()
                    .py_1()
                    .flex()
                    .flex_col()
                    .text_color(theme.muted_foreground())
                    .text_size(px(12.0))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if this.expanded_reasoning.contains(&index) {
                            this.expanded_reasoning.remove(&index);
                        } else {
                            this.expanded_reasoning.insert(index);
                        }
                        cx.notify();
                    }))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child("Thought")
                            .child(icon(
                                if expanded {
                                    Icon::ChevronDown
                                } else {
                                    Icon::ChevronRight
                                },
                                12.0,
                                theme.muted_foreground(),
                            )),
                    );
                if expanded {
                    thought = thought.child(
                        div()
                            .pt_1()
                            .text_size(px(12.0))
                            .child(crate::bridge::truncate(text, 400)),
                    );
                }
                thought.into_any_element()
            }
            Row::Tool {
                name,
                summary,
                content,
                ok,
            } => {
                let marker = match ok {
                    Some(true) => "✓",
                    Some(false) => "✗",
                    None => "…",
                };
                let expanded = self.expanded_tools.contains(&index);
                let has_output = !content.is_empty();
                let toggle = format!("tool-expand-{index}");
                let mut body = div()
                    .flex()
                    .gap_2()
                    .items_center()
                    .child(div().text_color(theme.primary()).child(marker.to_owned()))
                    .child(div().flex_1().min_w_0().child(format!(
                        "{name} — {}",
                        crate::bridge::truncate(summary, 180)
                    )));
                if has_output {
                    body = body.child(
                        div()
                            .id(toggle)
                            .px_2()
                            .rounded_md()
                            .border_1()
                            .border_color(theme.border())
                            .text_size(px(11.0))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if this.expanded_tools.contains(&index) {
                                    this.expanded_tools.remove(&index);
                                } else {
                                    this.expanded_tools.insert(index);
                                }
                                cx.notify();
                            }))
                            .child(if expanded { "hide output" } else { "output" }),
                    );
                }
                let mut card = div()
                    .id(("row-tool", index))
                    .w_full()
                    .px_3()
                    .py_2()
                    .rounded_md()
                    .bg(theme.card())
                    .text_size(px(12.0))
                    .text_color(theme.muted_foreground())
                    .child(body);
                if expanded && has_output {
                    card = card.child(div().pt_2().child(terminal_output(
                        ("tool-output", index).into(),
                        content,
                        theme,
                    )));
                }
                card.into_any_element()
            }
        }
    }

    fn render_chat(&self, theme: &Theme, cx: &mut Context<Self>) -> impl IntoElement {
        let title = self
            .active
            .as_ref()
            .and_then(|id| self.sessions.iter().find(|brief| &brief.id == id))
            .map(|brief| self.display_title(brief))
            .unwrap_or_else(|| "No session".to_owned());

        let mut inner = div()
            .flex()
            .flex_col()
            .gap_2()
            .w_full()
            .max_w(px(860.0))
            .mx_auto()
            .px_4()
            .py_4();
        for (index, row) in self.rows.iter().enumerate() {
            inner = inner.child(self.render_row(row, theme, index, cx));
        }
        if !self.streaming.is_empty() {
            inner = inner.child(
                div()
                    .id("streaming")
                    .w_full()
                    .px_3()
                    .py_2()
                    .text_color(theme.foreground())
                    .text_size(px(14.0))
                    .line_height(px(20.0))
                    .child(format!("{}▌", self.streaming)),
            );
        }
        if self.rows.is_empty() && self.streaming.is_empty() && self.active.is_some() {
            inner = inner.child(
                div()
                    .pt(px(72.0))
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap_2()
                    .child(icon(Icon::Sparkles, 28.0, theme.muted_foreground()))
                    .child(
                        div()
                            .text_size(px(15.0))
                            .text_color(theme.foreground())
                            .child("Start the conversation"),
                    )
                    .child(
                        div()
                            .text_size(px(12.0))
                            .text_color(theme.muted_foreground())
                            .child("Messages you send appear here."),
                    ),
            );
        }
        let transcript = div()
            .id("transcript")
            .flex()
            .flex_col()
            .h_full()
            .overflow_y_scroll()
            .track_scroll(&self.transcript_scroll)
            .child(inner);

        let approval = self
            .active
            .as_ref()
            .and_then(|id| crate::bridge::approval_for(&self.approvals, id));

        let mut column = div().flex().flex_col().flex_1().min_w_0().child(
            div()
                .px_4()
                .py_3()
                .border_b_1()
                .border_color(theme.border())
                .flex()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .text_size(px(15.0))
                        .text_color(theme.foreground())
                        .child(title),
                ),
        );

        column = column.child(div().flex_1().min_h_0().overflow_hidden().child(transcript));

        if let Some(prompt) = approval {
            let allow_id = prompt.approval.clone();
            let deny_id = prompt.approval.clone();
            column = column.child(
                div()
                    .mx_4()
                    .mb_2()
                    .p_3()
                    .rounded_md()
                    .bg(theme.popover())
                    .border_1()
                    .border_color(theme.destructive())
                    .text_size(px(13.0))
                    .text_color(theme.foreground())
                    .child(format!("{} {}", prompt.verb, prompt.resource))
                    .child(
                        div()
                            .text_color(theme.muted_foreground())
                            .child(prompt.reason.clone()),
                    )
                    .child(
                        div()
                            .flex()
                            .gap_2()
                            .pt_2()
                            .child(
                                div()
                                    .id("approval-allow")
                                    .px_3()
                                    .py_1()
                                    .rounded_md()
                                    .bg(theme.primary())
                                    .text_color(theme.primary_foreground())
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.send(DesktopCommand::AnswerApproval {
                                            id: allow_id.clone(),
                                            allow: true,
                                            persist: false,
                                        });
                                        this.approvals.retain(|p| p.approval != allow_id);
                                        cx.notify();
                                    }))
                                    .child("Allow once"),
                            )
                            .child(
                                div()
                                    .id("approval-deny")
                                    .px_3()
                                    .py_1()
                                    .rounded_md()
                                    .border_1()
                                    .border_color(theme.border())
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.send(DesktopCommand::AnswerApproval {
                                            id: deny_id.clone(),
                                            allow: false,
                                            persist: false,
                                        });
                                        this.approvals.retain(|p| p.approval != deny_id);
                                        cx.notify();
                                    }))
                                    .child("Deny"),
                            ),
                    ),
            );
        }

        let stop_button: gpui::AnyElement = if self.streaming_active {
            div()
                .id("stop-turn")
                .px_3()
                .py_2()
                .rounded_md()
                .bg(theme.destructive())
                .text_color(theme.destructive_foreground())
                .text_size(px(13.0))
                .on_click(cx.listener(|this, _, _, cx| {
                    if let Some(session) = this.active.clone() {
                        this.send(DesktopCommand::Cancel(session));
                        this.streaming_active = false;
                        cx.notify();
                    }
                }))
                .child("Stop")
                .into_any_element()
        } else {
            div().into_any_element()
        };

        if self.picker_open {
            column = column.child(self.render_model_picker(theme, cx));
        }

        column = column.child(
            div()
                .px_4()
                .pb_3()
                .flex()
                .flex_col()
                .gap_2()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .rounded_lg()
                        .border_1()
                        .border_color(theme.border())
                        .bg(theme.input())
                        .on_action(cx.listener(Self::on_submit_composer))
                        .on_action(cx.listener(Self::on_newline_composer))
                        .px_3()
                        .py_2()
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .overflow_hidden()
                                .text_size(px(14.0))
                                .line_height(px(20.0))
                                .text_color(theme.foreground())
                                .child(self.composer.clone()),
                        )
                        .child(
                            div()
                                .id("model-pill")
                                .px_2()
                                .py_1()
                                .rounded_md()
                                .text_size(px(12.0))
                                .text_color(theme.muted_foreground())
                                .hover(|style| style.bg(theme.accent()))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.picker_open = !this.picker_open;
                                    if this.picker_open {
                                        this.models_loading = true;
                                        this.send(DesktopCommand::RefreshModels);
                                        let handle = this.model_filter.read(cx).focus_handle(cx);
                                        window.focus(&handle, cx);
                                    }
                                    cx.notify();
                                }))
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap_1()
                                        .child(
                                            self.current_model
                                                .clone()
                                                .unwrap_or_else(|| "model…".to_owned()),
                                        )
                                        .child(icon(
                                            Icon::ChevronDown,
                                            12.0,
                                            theme.muted_foreground(),
                                        )),
                                ),
                        )
                        .child(
                            div()
                                .id("composer-send")
                                .px_3()
                                .py_1()
                                .rounded_full()
                                .bg(theme.primary())
                                .text_color(theme.primary_foreground())
                                .text_size(px(12.0))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.submit_composer(cx);
                                }))
                                .child(icon(
                                    Icon::SendHorizontal,
                                    16.0,
                                    theme.primary_foreground(),
                                )),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_size(px(11.0))
                                .text_color(theme.muted_foreground())
                                .child("Enter to send · Shift+Enter for a new line"),
                        )
                        .child(stop_button),
                ),
        );

        let mut row = div()
            .flex()
            .flex_row()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .child(column);
        if self.show_inspector {
            row = row.child(self.render_inspector(theme, cx));
        }
        row.into_any_element()
    }

    fn render_inspector(&self, theme: &Theme, cx: &mut Context<Self>) -> impl IntoElement {
        let small = |text: String| {
            div()
                .text_size(px(12.0))
                .text_color(theme.muted_foreground())
                .child(text)
        };
        let heading = |text: &str| {
            div()
                .pt_3()
                .pb_1()
                .text_size(px(11.0))
                .text_color(theme.muted_foreground())
                .child(text.to_owned())
        };

        let window_text = self
            .context_window
            .map(|window| format!(" / {window}"))
            .unwrap_or_default();
        let mut body = div()
            .flex()
            .flex_col()
            .gap_1()
            .child(heading("Session"))
            .child(small(format!(
                "model: {}",
                self.current_model.as_deref().unwrap_or("—")
            )))
            .child(small(format!(
                "provider: {}",
                self.provider.as_deref().unwrap_or("—")
            )))
            .child(small(format!(
                "context: {}{} (usable {}) · thinking {}",
                self.context_used, window_text, self.context_usable, self.thinking
            )))
            .child(small(format!(
                "background tasks: {} · bots active: {}",
                self.background_tasks, self.bots_active
            )));

        body = body.child(heading("Approvals"));
        if self.approvals.is_empty() {
            body = body.child(small("none pending".to_owned()));
        }
        for (index, prompt) in self.approvals.iter().enumerate() {
            let allow_id = prompt.approval.clone();
            let deny_id = prompt.approval.clone();
            let mut card = div()
                .flex()
                .flex_col()
                .gap_1()
                .p_2()
                .rounded_md()
                .bg(theme.card())
                .child(small(format!("{} {}", prompt.verb, prompt.resource)))
                .child(small(prompt.reason.clone()));
            if let Some(preview) = &prompt.preview {
                let text = match preview {
                    ApprovalPreview::Diff {
                        path,
                        before,
                        after,
                    } => {
                        format!("{path}\n--- before ---\n{before}\n+++ after +++\n{after}")
                    }
                    ApprovalPreview::Command { program, args, cwd } => {
                        format!("$ (cd {cwd} && {program} {})", args.join(" "))
                    }
                    ApprovalPreview::Body { title, text } => {
                        format!("{title}\n{text}")
                    }
                };
                card = card.child(terminal_output(
                    ("approval-preview", index).into(),
                    &crate::bridge::cap_output(&text),
                    theme,
                ));
            }
            card = card.child(
                div()
                    .flex()
                    .gap_2()
                    .child(
                        div()
                            .id(format!("insp-allow-{index}"))
                            .px_2()
                            .py_1()
                            .rounded_md()
                            .bg(theme.primary())
                            .text_color(theme.primary_foreground())
                            .text_size(px(12.0))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.send(DesktopCommand::AnswerApproval {
                                    id: allow_id.clone(),
                                    allow: true,
                                    persist: false,
                                });
                                this.approvals.retain(|p| p.approval != allow_id);
                                cx.notify();
                            }))
                            .child("Allow"),
                    )
                    .child(
                        div()
                            .id(format!("insp-deny-{index}"))
                            .px_2()
                            .py_1()
                            .rounded_md()
                            .border_1()
                            .border_color(theme.border())
                            .text_size(px(12.0))
                            .text_color(theme.foreground())
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.send(DesktopCommand::AnswerApproval {
                                    id: deny_id.clone(),
                                    allow: false,
                                    persist: false,
                                });
                                this.approvals.retain(|p| p.approval != deny_id);
                                cx.notify();
                            }))
                            .child("Deny"),
                    ),
            );
            body = body.child(card);
        }

        body = body.child(heading("Workers"));
        let active_id = self.active.as_ref().map(|id| id.to_string());
        let mut shown_workers = 0usize;
        for worker in &self.workers {
            if active_id.as_deref() == Some(worker.session.as_str()) {
                shown_workers += 1;
                body = body.child(small(format!(
                    "{} · {} · {}",
                    worker.status, worker.objective, worker.notes_waiting
                )));
            }
        }
        if shown_workers == 0 {
            body = body.child(small("none for this session".to_owned()));
        }

        body = body.child(heading("Tasks"));
        let mut shown_tasks = 0usize;
        for task in &self.tasks {
            if self.active.as_ref() == Some(&task.session) {
                shown_tasks += 1;
                body = body.child(small(format!("{} · {:?}", task.name, task.state)));
            }
        }
        if shown_tasks == 0 {
            body = body.child(small("none for this session".to_owned()));
        }

        let plan_heading = self
            .plan
            .as_ref()
            .filter(|plan| !plan.steps.is_empty())
            .map(|plan| format!("Plan · {}", plan_progress(plan)))
            .unwrap_or_else(|| "Plan".to_owned());
        body = body.child(heading(&plan_heading));
        match &self.plan {
            Some(plan) if !plan.steps.is_empty() => {
                for step in &plan.steps {
                    let line = plan_step_line(step);
                    if step.status == "done" {
                        body = body.child(small(line));
                    } else {
                        body = body.child(
                            div()
                                .text_size(px(12.0))
                                .text_color(theme.foreground())
                                .child(line),
                        );
                    }
                }
            }
            _ => {
                body = body.child(small("No plan for this session.".to_owned()));
            }
        }

        body = body.child(heading("Activity"));
        if self.activities.is_empty() {
            body = body.child(small("No activity for this session.".to_owned()));
        } else {
            for activity in self.activities.iter().rev().take(12) {
                body = body.child(small(activity_line(activity)));
            }
        }

        div()
            .id("inspector-rail")
            .w(px(320.0))
            .h_full()
            .flex()
            .flex_col()
            .bg(theme.sidebar_background())
            .border_l_1()
            .border_color(theme.sidebar_border())
            .px_3()
            .py_2()
            .overflow_y_scroll()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .flex()
                            .gap_1()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_1()
                                    .id("rail-tab-inspector")
                                    .px_2()
                                    .py_1()
                                    .rounded_md()
                                    .text_size(px(13.0))
                                    .text_color(if self.rail_tab == RailTab::Inspector {
                                        theme.foreground()
                                    } else {
                                        theme.muted_foreground()
                                    })
                                    .hover(|style| style.bg(theme.accent()))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.rail_tab = RailTab::Inspector;
                                        cx.notify();
                                    }))
                                    .child(icon(Icon::PanelRight, 13.0, theme.muted_foreground()))
                                    .child("Inspector"),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_1()
                                    .id("rail-tab-preview")
                                    .px_2()
                                    .py_1()
                                    .rounded_md()
                                    .text_size(px(13.0))
                                    .text_color(if self.rail_tab == RailTab::Preview {
                                        theme.foreground()
                                    } else {
                                        theme.muted_foreground()
                                    })
                                    .hover(|style| style.bg(theme.accent()))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.rail_tab = RailTab::Preview;
                                        cx.notify();
                                    }))
                                    .child(icon(Icon::Eye, 13.0, theme.muted_foreground()))
                                    .child("Preview"),
                            ),
                    )
                    .child(
                        div()
                            .id("inspector-close")
                            .px_2()
                            .py_1()
                            .rounded_md()
                            .text_size(px(12.0))
                            .text_color(theme.muted_foreground())
                            .hover(|style| style.bg(theme.accent()))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.show_inspector = false;
                                cx.notify();
                            }))
                            .child(icon(Icon::X, 14.0, theme.muted_foreground())),
                    ),
            )
            .child(match self.rail_tab {
                RailTab::Inspector => body.into_any_element(),
                RailTab::Preview => self.render_preview_body(theme, cx).into_any_element(),
            })
            .into_any_element()
    }

    fn render_preview_body(&self, theme: &Theme, cx: &mut Context<Self>) -> impl IntoElement {
        let mut column = div()
            .flex()
            .flex_col()
            .gap_2()
            .pt_2()
            .child(self.preview_input.clone())
            .child(
                div()
                    .text_size(px(11.0))
                    .text_color(theme.muted_foreground())
                    .child("Read-only, under the workspace root (Enter or →)."),
            )
            .child(
                div()
                    .id("preview-open")
                    .px_3()
                    .py_1()
                    .rounded_md()
                    .bg(theme.primary())
                    .text_color(theme.primary_foreground())
                    .text_size(px(13.0))
                    .on_click(cx.listener(|this, _, _, cx| {
                        let path = this.preview_input.read(cx).text().trim().to_owned();
                        if !path.is_empty() {
                            this.send(DesktopCommand::ReadWorkspaceFile(path));
                        }
                        cx.notify();
                    }))
                    .child("Open"),
            );
        if let Some((path, text)) = &self.preview_text {
            column = column
                .child(
                    div()
                        .text_size(px(12.0))
                        .text_color(theme.foreground())
                        .child(path.clone()),
                )
                .child(crate::terminal_output::terminal_output_h(
                    "preview-body".into(),
                    text,
                    theme,
                    420.0,
                ));
        }
        column
    }

    fn render_model_picker(&self, theme: &Theme, cx: &mut Context<Self>) -> impl IntoElement {
        let query = self.model_filter.read(cx).text().to_owned();
        let needle = query.to_lowercase();
        let mut list = div()
            .id("model-list")
            .flex()
            .flex_col()
            .gap_1()
            .max_h(px(280.0))
            .overflow_y_scroll();
        let mut shown = 0usize;
        for model in &self.models {
            if !needle.is_empty() && !model.to_lowercase().contains(&needle) {
                continue;
            }
            shown += 1;
            let is_current = self.current_model.as_deref() == Some(model.as_str());
            let picked = model.clone();
            let mut row = div()
                .id(format!("model-row-{shown}"))
                .px_2()
                .py_1()
                .rounded_md()
                .flex()
                .items_center()
                .gap_2()
                .text_size(px(13.0))
                .on_click(cx.listener(move |this, _, _, cx| {
                    if let Some(session) = this.active.clone() {
                        this.models_loading = true;
                        this.picker_open = false;
                        this.send(DesktopCommand::SetModel {
                            session,
                            model: picked.clone(),
                        });
                    }
                    cx.notify();
                }));
            row = if is_current {
                row.bg(theme.secondary()).text_color(theme.foreground())
            } else {
                row.text_color(theme.muted_foreground())
                    .hover(|style| style.bg(theme.accent()))
            };
            list = list.child(
                row.child(if is_current {
                    icon(Icon::Check, 14.0, theme.primary()).into_any_element()
                } else {
                    div().w(px(14.0)).into_any_element()
                })
                .child(model.clone()),
            );
        }
        if shown == 0 {
            list = list.child(
                div()
                    .px_2()
                    .py_1()
                    .text_size(px(12.0))
                    .text_color(theme.muted_foreground())
                    .child(if self.models_loading {
                        "Loading models…"
                    } else {
                        "No models match."
                    }),
            );
        }

        div()
            .mx_4()
            .mt_2()
            .p_3()
            .flex()
            .flex_col()
            .gap_2()
            .rounded_md()
            .bg(theme.popover())
            .border_1()
            .border_color(theme.border())
            .child(self.model_filter.clone())
            .child(list)
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .id("model-refresh")
                            .px_2()
                            .py_1()
                            .rounded_md()
                            .border_1()
                            .border_color(theme.border())
                            .text_size(px(12.0))
                            .text_color(theme.foreground())
                            .hover(|style| style.bg(theme.accent()))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.models_loading = true;
                                this.send(DesktopCommand::RefreshModels);
                                cx.notify();
                            }))
                            .child(if self.models_loading {
                                "Refreshing…"
                            } else {
                                "Refresh"
                            }),
                    )
                    .child(
                        div()
                            .text_size(px(11.0))
                            .text_color(theme.destructive())
                            .child(self.models_error.clone().unwrap_or_default()),
                    ),
            )
            .into_any_element()
    }

    fn render_settings(&self, theme: &Theme, cx: &mut Context<Self>) -> impl IntoElement {
        let mut preset_row = div().flex().flex_wrap().gap_2();
        for name in Theme::names() {
            let selected = self.theme_name == name;
            let preset_name = name.to_owned();
            let mut chip = div()
                .id(format!("theme-chip-{name}"))
                .px_3()
                .py_1()
                .rounded_md()
                .border_1()
                .border_color(theme.border())
                .text_size(px(13.0))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.theme_name = preset_name.clone();
                    this.sync_composer_themes(cx);
                    cx.notify();
                }));
            chip = if selected {
                chip.bg(theme.primary())
                    .text_color(theme.primary_foreground())
            } else {
                chip.text_color(theme.foreground())
                    .hover(|style| style.bg(theme.accent()))
            };
            preset_row = preset_row.child(chip.child(name));
        }

        let mut mode_row = div().flex().gap_2();
        for (label, mode) in [
            ("Light", ColorMode::Light),
            ("Dark", ColorMode::Dark),
            ("System", ColorMode::System),
        ] {
            let selected = self.color_mode == mode;
            let mut chip = div()
                .id(format!("mode-chip-{label}"))
                .px_3()
                .py_1()
                .rounded_md()
                .border_1()
                .border_color(theme.border())
                .text_size(px(13.0))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.color_mode = mode;
                    this.sync_composer_themes(cx);
                    cx.notify();
                }));
            chip = if selected {
                chip.bg(theme.primary())
                    .text_color(theme.primary_foreground())
            } else {
                chip.text_color(theme.foreground())
                    .hover(|style| style.bg(theme.accent()))
            };
            mode_row = mode_row.child(chip.child(label));
        }

        let section_title = |kind: Icon, text: &str| {
            div()
                .flex()
                .items_center()
                .gap_2()
                .text_size(px(15.0))
                .text_color(theme.foreground())
                .child(icon(kind, 15.0, theme.primary()))
                .child(text.to_owned())
        };
        let small_line = |text: String| {
            div()
                .text_size(px(12.0))
                .text_color(theme.muted_foreground())
                .child(text)
        };

        let window_text = self
            .context_window
            .map(|window| format!(" / {window}"))
            .unwrap_or_default();
        let runtime_section = div()
            .flex()
            .flex_col()
            .gap_1()
            .child(section_title(Icon::Zap, "Runtime"))
            .child(small_line(format!("status: {}", self.status_line)))
            .child(small_line(format!(
                "model: {} · provider: {}",
                self.current_model.as_deref().unwrap_or("—"),
                self.provider.as_deref().unwrap_or("—")
            )))
            .child(small_line(format!(
                "workspace: {}",
                self.workspace_root
                    .as_ref()
                    .map(|root| root.display().to_string())
                    .unwrap_or_else(|| "—".to_owned())
            )))
            .child(small_line(format!(
                "context: {}{} (usable {}) · thinking {}",
                self.context_used, window_text, self.context_usable, self.thinking
            )))
            .child(small_line(format!(
                "background tasks: {} · bots active: {} · mcp: {}/{} · plugins loaded: {}",
                self.background_tasks,
                self.bots_active,
                self.mcp_connected,
                self.mcp_configured,
                self.plugins_loaded
            )));

        let mut mode_chips = div().flex().flex_wrap().gap_2();
        for mode in &self.allowed_modes {
            let selected = mode == &self.current_mode;
            let picked = mode.clone();
            let mut chip = div()
                .id(format!("settings-mode-{mode}"))
                .px_3()
                .py_1()
                .rounded_md()
                .border_1()
                .border_color(theme.border())
                .text_size(px(13.0))
                .on_click(cx.listener(move |this, _, _, cx| {
                    if let Some(session) = this.active.clone() {
                        this.send(DesktopCommand::SetMode {
                            session,
                            mode: picked.clone(),
                        });
                    }
                    cx.notify();
                }));
            chip = if selected {
                chip.bg(theme.primary())
                    .text_color(theme.primary_foreground())
            } else {
                chip.text_color(theme.foreground())
                    .hover(|style| style.bg(theme.accent()))
            };
            mode_chips = mode_chips.child(chip.child(mode.clone()));
        }
        let mode_section = div()
            .flex()
            .flex_col()
            .gap_1()
            .child(section_title(Icon::Check, "Permission mode"))
            .child(small_line(format!(
                "current: {}{}",
                if self.current_mode.is_empty() {
                    "—".to_owned()
                } else {
                    self.current_mode.clone()
                },
                if self.active.is_some() {
                    String::new()
                } else {
                    " (open a chat to change)".to_owned()
                }
            )))
            .child(mode_chips);

        let mut bots_section = div().flex().flex_col().gap_1().child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(section_title(Icon::Bot, "Bots"))
                .child(
                    div()
                        .id("settings-bots-refresh")
                        .flex()
                        .items_center()
                        .gap_1()
                        .px_2()
                        .py_1()
                        .rounded_md()
                        .border_1()
                        .border_color(theme.border())
                        .text_size(px(12.0))
                        .text_color(theme.foreground())
                        .hover(|style| style.bg(theme.accent()))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.send(DesktopCommand::RefreshBots);
                            cx.notify();
                        }))
                        .child(icon(Icon::RefreshCw, 12.0, theme.foreground()))
                        .child("Refresh"),
                ),
        );
        if self.bots.is_empty() {
            bots_section = bots_section.child(small_line("No bots.".to_owned()));
        }
        for bot in &self.bots {
            let task = bot
                .current_task
                .as_deref()
                .map(|task| format!(" · {task}"))
                .unwrap_or_default();
            bots_section = bots_section.child(small_line(format!(
                "{} ({}) · {:?}{}{}",
                bot.profile.name,
                bot.profile.role,
                bot.state,
                task,
                if bot.unread > 0 {
                    format!(" · {} unread", bot.unread)
                } else {
                    String::new()
                }
            )));
            let bot_id = bot.profile.id.clone();
            let mut controls = div().flex().flex_wrap().gap_1().pb_1();
            for (label, command) in [
                ("Chat", DesktopCommand::BotOpenChat(bot_id.clone())),
                ("New chat", DesktopCommand::BotNewChat(bot_id.clone())),
                (
                    "Pause",
                    DesktopCommand::BotControl {
                        bot: bot_id.clone(),
                        control: "pause".to_owned(),
                    },
                ),
                (
                    "Resume",
                    DesktopCommand::BotControl {
                        bot: bot_id.clone(),
                        control: "resume".to_owned(),
                    },
                ),
                (
                    "Stop",
                    DesktopCommand::BotControl {
                        bot: bot_id.clone(),
                        control: "stop".to_owned(),
                    },
                ),
                ("Delete", DesktopCommand::BotDelete(bot_id.clone())),
            ] {
                controls = controls.child(
                    div()
                        .id(format!("bot-{}-{label}", bot.profile.name))
                        .px_2()
                        .py_1()
                        .rounded_md()
                        .border_1()
                        .border_color(theme.border())
                        .text_size(px(12.0))
                        .text_color(theme.foreground())
                        .hover(|style| style.bg(theme.accent()))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if matches!(command, DesktopCommand::BotOpenChat(_)) {
                                this.route = Route::Chat;
                            }
                            this.send(command.clone());
                            cx.notify();
                        }))
                        .child(label),
                );
            }
            controls = controls
                .child(
                    div()
                        .id(format!("bot-{}-rename", bot.profile.name))
                        .px_2()
                        .py_1()
                        .rounded_md()
                        .border_1()
                        .border_color(theme.border())
                        .text_size(px(12.0))
                        .text_color(theme.foreground())
                        .hover(|style| style.bg(theme.accent()))
                        .on_click(cx.listener({
                            let bot_id = bot_id.clone();
                            move |this, _, _, cx| {
                                let name = this.bot_name_input.read(cx).text().trim().to_owned();
                                if !name.is_empty() {
                                    this.send(DesktopCommand::BotRename {
                                        bot: bot_id.clone(),
                                        name,
                                    });
                                }
                                cx.notify();
                            }
                        }))
                        .child("Rename (name ↑)"),
                )
                .child(
                    div()
                        .id(format!("bot-{}-role", bot.profile.name))
                        .px_2()
                        .py_1()
                        .rounded_md()
                        .border_1()
                        .border_color(theme.border())
                        .text_size(px(12.0))
                        .text_color(theme.foreground())
                        .hover(|style| style.bg(theme.accent()))
                        .on_click(cx.listener({
                            let bot_id = bot_id.clone();
                            move |this, _, _, cx| {
                                let role = this.bot_role_input.read(cx).text().trim().to_owned();
                                if !role.is_empty() {
                                    this.send(DesktopCommand::BotSetRole {
                                        bot: bot_id.clone(),
                                        role,
                                    });
                                }
                                cx.notify();
                            }
                        }))
                        .child("Set role (role ↑)"),
                );
            bots_section = bots_section.child(controls);
        }

        let action_button = |id: &'static str, label: &str, theme: &Theme| {
            div()
                .id(id)
                .px_3()
                .py_1()
                .rounded_md()
                .bg(theme.primary())
                .text_color(theme.primary_foreground())
                .text_size(px(13.0))
                .child(label.to_owned())
        };

        bots_section = bots_section
            .child(self.bot_name_input.clone())
            .child(self.bot_role_input.clone())
            .child(self.bot_desc_input.clone())
            .child(
                action_button("bot-create", "Create bot", theme).on_click(cx.listener(
                    |this, _, _, cx| {
                        let name = this.bot_name_input.read(cx).text().trim().to_owned();
                        if !name.is_empty() {
                            this.send(DesktopCommand::BotCreate {
                                name,
                                role: this.bot_role_input.read(cx).text().trim().to_owned(),
                                description: this.bot_desc_input.read(cx).text().trim().to_owned(),
                            });
                        }
                        cx.notify();
                    },
                )),
            );

        let mut skills_section = div().flex().flex_col().gap_1().child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(section_title(Icon::Sparkles, "Skills"))
                .child(
                    div()
                        .id("settings-skills-refresh")
                        .flex()
                        .items_center()
                        .gap_1()
                        .px_2()
                        .py_1()
                        .rounded_md()
                        .border_1()
                        .border_color(theme.border())
                        .text_size(px(12.0))
                        .text_color(theme.foreground())
                        .hover(|style| style.bg(theme.accent()))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.send(DesktopCommand::RefreshSkills);
                            cx.notify();
                        }))
                        .child(icon(Icon::RefreshCw, 12.0, theme.foreground()))
                        .child("Refresh"),
                ),
        );
        if self.skills.is_empty() {
            skills_section = skills_section.child(small_line("No skills.".to_owned()));
        }
        for skill in &self.skills {
            skills_section = skills_section.child(small_line(format!(
                "{} · {} · {} · scope {} · {}",
                skill.name,
                skill.description,
                if skill.enabled { "enabled" } else { "disabled" },
                skill.scope,
                skill.trust.label()
            )));
            let skill_name = skill.name.clone();
            let (toggle_label, toggle_command) = if skill.enabled {
                (
                    "Disable",
                    DesktopCommand::SkillDisable {
                        name: skill_name.clone(),
                    },
                )
            } else {
                (
                    "Enable",
                    DesktopCommand::SkillEnable {
                        name: skill_name.clone(),
                    },
                )
            };
            let controls = div()
                .flex()
                .flex_wrap()
                .gap_1()
                .pb_1()
                .child(
                    div()
                        .id(format!("skill-{}-toggle", skill.name))
                        .px_2()
                        .py_1()
                        .rounded_md()
                        .border_1()
                        .border_color(theme.border())
                        .text_size(px(12.0))
                        .text_color(theme.foreground())
                        .hover(|style| style.bg(theme.accent()))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.send(toggle_command.clone());
                            cx.notify();
                        }))
                        .child(toggle_label),
                )
                .child(
                    div()
                        .id(format!("skill-{}-delete", skill.name))
                        .px_2()
                        .py_1()
                        .rounded_md()
                        .border_1()
                        .border_color(theme.border())
                        .text_size(px(12.0))
                        .text_color(theme.foreground())
                        .hover(|style| style.bg(theme.accent()))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.send(DesktopCommand::SkillDelete {
                                name: skill_name.clone(),
                            });
                            cx.notify();
                        }))
                        .child("Delete"),
                );
            skills_section = skills_section.child(controls);
        }
        skills_section = skills_section
            .child(small_line(
                "New skills start with empty instructions; editing a skill's body is not supported yet."
                    .to_owned(),
            ))
            .child(self.skill_name_input.clone())
            .child(self.skill_desc_input.clone())
            .child(
                action_button("skill-create", "Create skill", theme).on_click(cx.listener(
                    |this, _, _, cx| {
                        let name = this.skill_name_input.read(cx).text().trim().to_owned();
                        if !name.is_empty() {
                            this.send(DesktopCommand::SkillCreate {
                                name,
                                description: this
                                    .skill_desc_input
                                    .read(cx)
                                    .text()
                                    .trim()
                                    .to_owned(),
                                body: String::new(),
                            });
                        }
                        cx.notify();
                    },
                )),
            );

        let mut cactus_section = div()
            .flex()
            .flex_col()
            .gap_1()
            .child(section_title(Icon::Bot, "Local models (Cactus)"))
            .child(small_line(
                "Speech/vision models run by the Cactus engine on this machine. Chat models come from your provider endpoint."
                    .to_owned(),
            ));
        if self.cactus_models.is_empty() {
            cactus_section = cactus_section.child(small_line("No models reported.".to_owned()));
        }
        for (index, model) in self.cactus_models.iter().enumerate() {
            let slug = model.id.clone();
            let mut controls = div().flex().gap_1();
            if model.downloaded {
                controls = controls.child(small_line(format!(
                    "downloaded{}",
                    model
                        .path
                        .as_deref()
                        .map(|path| format!(" · {path}"))
                        .unwrap_or_default()
                )));
                match model.id.as_str() {
                    "whistle" => {
                        controls = controls.child(
                            div()
                                .id(format!("cactus-voice-{index}"))
                                .px_2()
                                .py_1()
                                .rounded_md()
                                .border_1()
                                .border_color(theme.border())
                                .text_size(px(12.0))
                                .text_color(theme.foreground())
                                .hover(|style| style.bg(theme.accent()))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.send(DesktopCommand::EnableCactusVoice { asr: true });
                                    cx.notify();
                                }))
                                .child("Use for speech"),
                        );
                    }
                    "mirage" => {
                        controls = controls.child(
                            div()
                                .id(format!("cactus-vision-{index}"))
                                .px_2()
                                .py_1()
                                .rounded_md()
                                .border_1()
                                .border_color(theme.border())
                                .text_size(px(12.0))
                                .text_color(theme.foreground())
                                .hover(|style| style.bg(theme.accent()))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.send(DesktopCommand::EnableCactusVoice { asr: false });
                                    cx.notify();
                                }))
                                .child("Use for vision"),
                        );
                    }
                    _ => {
                        controls = controls.child(small_line(
                            "routing only (no runtime consumer yet)".to_owned(),
                        ));
                    }
                }
            } else {
                let downloading = self.cactus_downloading.as_deref() == Some(model.id.as_str());
                controls = controls.child(
                    div()
                        .id(format!("cactus-download-{index}"))
                        .px_2()
                        .py_1()
                        .rounded_md()
                        .border_1()
                        .border_color(theme.border())
                        .text_size(px(12.0))
                        .text_color(theme.foreground())
                        .hover(|style| style.bg(theme.accent()))
                        .on_click(cx.listener({
                            let slug = slug.clone();
                            move |this, _, _, cx| {
                                if this.cactus_downloading.is_none() {
                                    this.cactus_downloading = Some(slug.clone());
                                    this.send(DesktopCommand::DownloadCactus(slug.clone()));
                                }
                                cx.notify();
                            }
                        }))
                        .child(if downloading {
                            "Downloading…"
                        } else {
                            "Download"
                        }),
                );
            }
            cactus_section = cactus_section.child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(small_line(format!(
                        "{} ({}){}",
                        model.name,
                        model.id,
                        model
                            .size_bytes
                            .map(|size| format!(" · {}", fmt_size(size)))
                            .unwrap_or_default()
                    )))
                    .child(controls),
            );
        }

        let mut companion_section = div()
            .flex()
            .flex_col()
            .gap_1()
            .child(section_title(Icon::Sparkles, "Companion"))
            .child(small_line(
                "A living presence on this desktop: it attaches to this app's hub, speaks replies and listens through the microphone."
                    .to_owned(),
            ));

        let mut placement_row = div().flex().gap_2();
        for (label, mode) in [
            ("Off", CompanionMode::Off),
            ("Docked", CompanionMode::Docked),
            ("Cursor", CompanionMode::Cursor),
        ] {
            let selected = self.companion.mode == mode;
            let mut chip = div()
                .id(format!("companion-placement-{label}"))
                .px_3()
                .py_1()
                .rounded_md()
                .border_1()
                .border_color(theme.border())
                .text_size(px(13.0))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.send(if mode.is_on() {
                        DesktopCommand::StartCompanion {
                            mode: mode.as_str().to_owned(),
                            form: this.companion.form.as_str().to_owned(),
                            small: this.companion.small,
                        }
                    } else {
                        DesktopCommand::StopCompanion
                    });
                    cx.notify();
                }));
            chip = if selected {
                chip.bg(theme.primary())
                    .text_color(theme.primary_foreground())
            } else {
                chip.text_color(theme.foreground())
                    .hover(|style| style.bg(theme.accent()))
            };
            placement_row = placement_row.child(chip.child(label));
        }
        companion_section = companion_section
            .child(small_line("Placement".to_owned()))
            .child(placement_row);

        let mut form_row = div().flex().gap_2();
        for (label, form) in [
            ("Sphere", CompanionForm::Sphere),
            ("Cursor", CompanionForm::Cursor),
        ] {
            let selected = self.companion.form == form;
            let mut chip = div()
                .id(format!("companion-form-{label}"))
                .px_3()
                .py_1()
                .rounded_md()
                .border_1()
                .border_color(theme.border())
                .text_size(px(13.0))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.send(DesktopCommand::StartCompanion {
                        mode: this.companion.mode.as_str().to_owned(),
                        form: form.as_str().to_owned(),
                        small: this.companion.small,
                    });
                    cx.notify();
                }));
            chip = if selected {
                chip.bg(theme.primary())
                    .text_color(theme.primary_foreground())
            } else {
                chip.text_color(theme.foreground())
                    .hover(|style| style.bg(theme.accent()))
            };
            form_row = form_row.child(chip.child(label));
        }
        let small_label = if self.companion.small {
            "Small: on"
        } else {
            "Small: off"
        };
        companion_section = companion_section
            .child(small_line("Form".to_owned()))
            .child(form_row)
            .child(
                div()
                    .id("companion-small")
                    .px_3()
                    .py_1()
                    .rounded_md()
                    .border_1()
                    .border_color(theme.border())
                    .text_size(px(13.0))
                    .text_color(theme.foreground())
                    .hover(|style| style.bg(theme.accent()))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.send(DesktopCommand::StartCompanion {
                            mode: this.companion.mode.as_str().to_owned(),
                            form: this.companion.form.as_str().to_owned(),
                            small: !this.companion.small,
                        });
                        cx.notify();
                    }))
                    .child(small_label),
            );

        let companion_status = if self.companion_running {
            match self.companion_pid {
                Some(pid) => format!("Running (pid {pid})"),
                None => "Running".to_owned(),
            }
        } else if let Some(note) = self
            .companion_note
            .as_deref()
            .filter(|note| !note.trim().is_empty())
        {
            note.to_owned()
        } else {
            "Stopped".to_owned()
        };
        let companion_stop = self.companion_running;
        let companion_mode = if self.companion.mode.is_on() {
            self.companion.mode
        } else {
            CompanionMode::Docked
        };
        let companion_form = self.companion.form;
        let companion_small = self.companion.small;
        companion_section = companion_section
            .child(small_line(format!("status: {companion_status}")))
            .child(
                div()
                    .id("companion-toggle")
                    .px_3()
                    .py_1()
                    .rounded_md()
                    .bg(theme.primary())
                    .text_color(theme.primary_foreground())
                    .text_size(px(13.0))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.send(if companion_stop {
                            DesktopCommand::StopCompanion
                        } else {
                            DesktopCommand::StartCompanion {
                                mode: companion_mode.as_str().to_owned(),
                                form: companion_form.as_str().to_owned(),
                                small: companion_small,
                            }
                        });
                        cx.notify();
                    }))
                    .child(if companion_stop { "Stop" } else { "Start" }),
            );

        let voice = &self.companion_voice;
        companion_section = companion_section
            .child(small_line(format!(
                "voice: {}",
                if voice.enabled {
                    "enabled".to_owned()
                } else {
                    "disabled".to_owned()
                }
            )))
            .child(small_line(match &voice.asr_ready {
                Some(note) => format!("asr: {note}"),
                None => "asr: ready".to_owned(),
            }))
            .child(small_line(match &voice.tts_ready {
                Some(note) => format!("tts: {note}"),
                None => "tts: ready".to_owned(),
            }));

        let verify_section = div()
            .flex()
            .flex_col()
            .gap_1()
            .child(section_title(Icon::Terminal, "Acceptance check"))
            .child(small_line(
                "Command the active session must pass to finish. Empty session: open a chat first."
                    .to_owned(),
            ))
            .child(self.verify_input.clone())
            .child(
                div()
                    .flex()
                    .gap_2()
                    .child(
                        action_button("verify-set", "Set check", theme).on_click(cx.listener(
                            |this, _, _, cx| {
                                let command = this.verify_input.read(cx).text().trim().to_owned();
                                if let Some(session) = this.active.clone() {
                                    this.send(DesktopCommand::SetVerifyCommand {
                                        session,
                                        command: if command.is_empty() {
                                            None
                                        } else {
                                            Some(command)
                                        },
                                    });
                                }
                                cx.notify();
                            },
                        )),
                    )
                    .child(
                        div()
                            .id("verify-clear")
                            .px_3()
                            .py_1()
                            .rounded_md()
                            .border_1()
                            .border_color(theme.border())
                            .text_color(theme.foreground())
                            .text_size(px(13.0))
                            .on_click(cx.listener(|this, _, _, cx| {
                                if let Some(session) = this.active.clone() {
                                    this.send(DesktopCommand::SetVerifyCommand {
                                        session,
                                        command: None,
                                    });
                                }
                                cx.notify();
                            }))
                            .child("Clear"),
                    ),
            );

        let provider_section = div()
            .flex()
            .flex_col()
            .gap_1()
            .child(section_title(Icon::Globe, "Provider endpoint"))
            .child(small_line(
                "Base URL, the env var holding its key, and the provider name.".to_owned(),
            ))
            .child(self.provider_url_input.clone())
            .child(self.provider_keyenv_input.clone())
            .child(self.provider_name_input.clone())
            .child(
                action_button("provider-save", "Save provider", theme).on_click(cx.listener(
                    |this, _, _, cx| {
                        this.send(DesktopCommand::SetProvider {
                            base_url: this.provider_url_input.read(cx).text().trim().to_owned(),
                            api_key_env: this
                                .provider_keyenv_input
                                .read(cx)
                                .text()
                                .trim()
                                .to_owned(),
                            provider: this.provider_name_input.read(cx).text().trim().to_owned(),
                        });
                        cx.notify();
                    },
                )),
            );

        let mut allow_section = div().flex().flex_col().gap_1().child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(section_title(Icon::Check, "Allow list"))
                .child(
                    div()
                        .id("allow-refresh")
                        .flex()
                        .items_center()
                        .gap_1()
                        .px_2()
                        .py_1()
                        .rounded_md()
                        .border_1()
                        .border_color(theme.border())
                        .text_size(px(12.0))
                        .text_color(theme.foreground())
                        .hover(|style| style.bg(theme.accent()))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.send(DesktopCommand::RefreshAllowList);
                            cx.notify();
                        }))
                        .child(icon(Icon::RefreshCw, 12.0, theme.foreground()))
                        .child("Refresh"),
                ),
        );
        if self.allow_rules.is_empty() {
            allow_section = allow_section.child(small_line("No allow rules.".to_owned()));
        }
        for (index, rule) in self.allow_rules.iter().enumerate() {
            allow_section = allow_section.child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .text_size(px(12.0))
                            .text_color(theme.muted_foreground())
                            .child(format_rule(rule)),
                    )
                    .child(
                        div()
                            .id(format!("allow-remove-{index}"))
                            .px_2()
                            .py_1()
                            .rounded_md()
                            .border_1()
                            .border_color(theme.border())
                            .text_size(px(12.0))
                            .text_color(theme.destructive())
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.send(DesktopCommand::Unallow { index });
                                cx.notify();
                            }))
                            .child("Remove"),
                    ),
            );
        }
        allow_section = allow_section.child(self.allow_input.clone()).child(
            action_button("allow-add", "Add rule for active session", theme).on_click(cx.listener(
                |this, _, _, cx| {
                    let amendment = this.allow_input.read(cx).text().trim().to_owned();
                    if let Some(session) = this.active.clone()
                        && !amendment.is_empty()
                    {
                        this.send(DesktopCommand::AllowAmendment { session, amendment });
                    }
                    cx.notify();
                },
            )),
        );

        let about_section = div()
            .flex()
            .flex_col()
            .gap_1()
            .child(section_title(Icon::Sparkles, "About"))
            .child(small_line(format!(
                "Vikram Desktop v{} (GPUI native)",
                env!("CARGO_PKG_VERSION")
            )))
            .child(small_line(format!(
                "config: {}",
                vikram_runtime::config::config_path().display()
            )))
            .child(small_line(format!(
                "home: {}",
                vikram_runtime::config::vikram_home().display()
            )))
            .child(small_line(format!(
                "sessions: {} · bots: {}",
                self.sessions.len(),
                self.bots.len()
            )));

        let connections_section = div()
            .flex()
            .flex_col()
            .gap_1()
            .child(section_title(Icon::Globe, "Connections"))
            .child(small_line(match &self.hub_info {
                Some(hub) => format!("hub {} ({}) · pid {}", hub.addr, hub.surface, hub.pid),
                None => "no live hub discovery file".to_owned(),
            }))
            .child(small_line(format!("gateway status: {}", self.status_line)));

        let keybinds_section = div()
            .flex()
            .flex_col()
            .gap_1()
            .child(section_title(Icon::Terminal, "Keyboard shortcuts"))
            .child(small_line("Ctrl/Cmd+K — command palette".to_owned()))
            .child(small_line("Ctrl/Cmd+N — new session".to_owned()))
            .child(small_line(
                "Enter — send · Shift+Enter — new line".to_owned(),
            ))
            .child(small_line(
                "Palette: ↑↓ navigate · Enter run · Esc close".to_owned(),
            ))
            .child(small_line("Shift-click a chat — pin/unpin".to_owned()));

        let backup_section = div()
            .flex()
            .flex_col()
            .gap_1()
            .child(section_title(Icon::Download, "Backup & export"))
            .child(small_line(
                "Export the active session's transcript to the workspace root.".to_owned(),
            ))
            .child(
                action_button("backup-export", "Export active session (markdown)", theme).on_click(
                    cx.listener(|this, _, _, cx| {
                        if let Some(session) = this.active.clone() {
                            this.send(DesktopCommand::ExportSession {
                                session,
                                format: "markdown".to_owned(),
                            });
                        }
                        cx.notify();
                    }),
                ),
            )
            .child(small_line(
                "Full machine backup lives in ~/.vikram (CLI-managed).".to_owned(),
            ));

        let unavailable_section = div()
            .flex()
            .flex_col()
            .gap_1()
            .child(section_title(Icon::Shield, "Not available yet"))
            .child(small_line(
                "Notifications — no desktop notification backend wired yet."
                    .to_owned(),
            ))
            .child(small_line(
                "Vault & billing — Vikram has no equivalent surfaces; secrets stay in env vars (see Provider)."
                    .to_owned(),
            ))
            .child(small_line(
                "Plugins & web access — no Vikram desktop equivalents yet."
                    .to_owned(),
            ));

        div()
            .id("settings-scroll")
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .p_6()
            .gap_4()
            .overflow_y_scroll()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(px(20.0))
                            .text_color(theme.foreground())
                            .child("Settings"),
                    )
                    .child(
                        div()
                            .id("settings-back")
                            .px_3()
                            .py_1()
                            .rounded_md()
                            .border_1()
                            .border_color(theme.border())
                            .text_color(theme.foreground())
                            .text_size(px(13.0))
                            .hover(|style| style.bg(theme.accent()))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.route = Route::Chat;
                                cx.notify();
                            }))
                            .child("Back to chat"),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .text_size(px(15.0))
                    .text_color(theme.foreground())
                    .child(icon(Icon::Sparkles, 15.0, theme.primary()))
                    .child("Appearance"),
            )
            .child(
                div()
                    .text_size(px(12.0))
                    .text_color(theme.muted_foreground())
                    .child(format!("Theme — {}", theme.preset)),
            )
            .child(preset_row)
            .child(
                div()
                    .text_size(px(12.0))
                    .text_color(theme.muted_foreground())
                    .child("Color mode"),
            )
            .child(mode_row)
            .child(
                div()
                    .text_size(px(12.0))
                    .text_color(theme.muted_foreground())
                    .child(format!("Gateway: {}", self.status_line)),
            )
            .child(runtime_section)
            .child(mode_section)
            .child(bots_section)
            .child(skills_section)
            .child(verify_section)
            .child(provider_section)
            .child(cactus_section)
            .child(companion_section)
            .child(allow_section)
            .child(about_section)
            .child(connections_section)
            .child(keybinds_section)
            .child(backup_section)
            .child(unavailable_section)
            .into_any_element()
    }
}

impl Focusable for DesktopApp {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl DesktopApp {
    fn render_palette(&self, theme: &Theme, cx: &mut Context<Self>) -> impl IntoElement {
        let rows = self.palette_rows();
        let effective = if rows.is_empty() {
            0
        } else {
            self.palette_selection.min(rows.len() - 1)
        };
        let mut list = div()
            .id("palette-list")
            .flex()
            .flex_col()
            .gap_1()
            .max_h(px(320.0))
            .overflow_y_scroll();
        for (index, row) in rows.iter().enumerate() {
            let action = row.action.clone();
            let mut line = div()
                .id(format!("palette-row-{index}"))
                .px_3()
                .py_2()
                .rounded_md()
                .flex()
                .items_center()
                .justify_between()
                .text_size(px(13.0))
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.activate_palette(action.clone(), window, cx);
                }));
            line = if index == effective {
                line.bg(theme.secondary()).text_color(theme.foreground())
            } else {
                line.text_color(theme.muted_foreground())
                    .hover(|style| style.bg(theme.accent()))
            };
            list = list.child(
                line.child(row.label.clone()).child(
                    div()
                        .text_size(px(11.0))
                        .text_color(theme.muted_foreground())
                        .child(row.hint.clone()),
                ),
            );
        }
        if rows.is_empty() {
            list = list.child(
                div()
                    .px_3()
                    .py_2()
                    .text_size(px(13.0))
                    .text_color(theme.muted_foreground())
                    .child("No matching commands."),
            );
        }

        div()
            .absolute()
            .top_0()
            .left_0()
            .right_0()
            .bottom_0()
            .bg(hsla(0.0, 0.0, 0.0, 0.45))
            .flex()
            .flex_col()
            .items_center()
            .pt(px(96.0))
            .child(
                div()
                    .id("palette-panel")
                    .w(px(560.0))
                    .p_3()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .rounded_lg()
                    .bg(theme.popover())
                    .border_1()
                    .border_color(theme.border())
                    .shadow_lg()
                    .child(
                        div()
                            .px_2()
                            .py_2()
                            .rounded_md()
                            .bg(theme.input())
                            .border_1()
                            .border_color(theme.border())
                            .text_size(px(14.0))
                            .text_color(theme.foreground())
                            .child(if self.palette_rename {
                                format!("Rename: {}▌", self.palette_query)
                            } else if self.palette_query.is_empty() {
                                "Type a command…".to_owned()
                            } else {
                                format!("{}▌", self.palette_query)
                            }),
                    )
                    .child(list)
                    .child(
                        div()
                            .px_2()
                            .text_size(px(11.0))
                            .text_color(theme.muted_foreground())
                            .child("↑↓ navigate · Enter run · Esc close"),
                    ),
            )
            .into_any_element()
    }
}

impl DesktopApp {
    fn render_capabilities(&self, theme: &Theme, cx: &mut Context<Self>) -> impl IntoElement {
        let small = |text: String| {
            div()
                .text_size(px(12.0))
                .text_color(theme.muted_foreground())
                .child(text)
        };
        let tab =
            |label: String, selected: bool, tab: CapTab, theme: &Theme, cx: &mut Context<Self>| {
                div()
                    .id(format!("cap-tab-{label}"))
                    .px_2()
                    .py_1()
                    .rounded_md()
                    .text_size(px(13.0))
                    .text_color(if selected {
                        theme.foreground()
                    } else {
                        theme.muted_foreground()
                    })
                    .hover(|style| style.bg(theme.accent()))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.cap_tab = tab;
                        if tab != CapTab::Skills {
                            this.skill_detail = None;
                            this.skill_detail_name = None;
                        }
                        cx.notify();
                    }))
                    .child(label)
            };

        let mut body = div()
            .id("cap-scroll")
            .flex()
            .flex_col()
            .gap_1()
            .flex_1()
            .min_h_0()
            .overflow_y_scroll();

        match self.cap_tab {
            CapTab::Skills => {
                if self.skills.is_empty() {
                    body = body.child(small("No skills installed.".to_owned()));
                }
                for skill in &self.skills {
                    let skill_name = skill.name.clone();
                    let selected = self.skill_detail_name.as_deref() == Some(skill.name.as_str());
                    let mut row = div()
                        .id(format!("cap-skill-{}", skill.name))
                        .px_2()
                        .py_1()
                        .rounded_md()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.skill_detail = None;
                            this.skill_detail_name = Some(skill_name.clone());
                            this.send(DesktopCommand::SkillDetail(skill_name.clone()));
                            cx.notify();
                        }));
                    row = if selected {
                        row.bg(theme.secondary())
                    } else {
                        row.hover(|style| style.bg(theme.accent()))
                    };
                    body = body.child(row.child(small(format!(
                        "{} · {} · {} · {} · {}",
                        skill.name,
                        crate::bridge::truncate(&skill.description, 80),
                        if skill.enabled { "enabled" } else { "disabled" },
                        skill.scope,
                        skill.trust.label()
                    ))));
                }
                if let Some(detail) = &self.skill_detail {
                    let mut block = div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .px_2()
                        .py_2()
                        .child(
                            div()
                                .text_size(px(15.0))
                                .text_color(theme.foreground())
                                .child(detail.name.clone()),
                        )
                        .child(small(detail.path.display().to_string()))
                        .child(small(detail.description.clone()))
                        .child(small(if detail.allowed_tools.is_empty() {
                            "Tools: —".to_owned()
                        } else {
                            format!("Tools: {}", detail.allowed_tools.join(", "))
                        }));
                    if detail.instructions.trim().is_empty() {
                        block =
                            block.child(small("No instructions loaded for this skill.".to_owned()));
                    } else {
                        block = block.child(crate::terminal_output::terminal_output_h(
                            "cap-skill-detail".into(),
                            &cap_output(&detail.instructions),
                            theme,
                            320.0,
                        ));
                    }
                    body = body.child(block);
                }
                body = body.child(small(
                    "Create, enable and delete skills in Settings ▸ Skills.".to_owned(),
                ));
            }
            CapTab::Tools => {
                if self.tools.is_empty() {
                    body = body.child(small("No tools reported by the runtime.".to_owned()));
                }
                for (index, (spec, enabled)) in self.tools.iter().enumerate() {
                    let name = spec.name.clone();
                    let on = *enabled;
                    body = body.child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .px_2()
                            .py_1()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .flex_col()
                                    .child(
                                        div()
                                            .text_size(px(13.0))
                                            .text_color(theme.foreground())
                                            .child(name.clone()),
                                    )
                                    .child(small(crate::bridge::truncate(&spec.description, 110))),
                            )
                            .child(
                                div()
                                    .id(format!("tool-toggle-{index}"))
                                    .px_2()
                                    .py_1()
                                    .rounded_md()
                                    .border_1()
                                    .border_color(theme.border())
                                    .text_size(px(12.0))
                                    .text_color(if on {
                                        theme.primary()
                                    } else {
                                        theme.muted_foreground()
                                    })
                                    .hover(|style| style.bg(theme.accent()))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.send(DesktopCommand::ToolSetEnabled {
                                            name: name.clone(),
                                            enabled: !on,
                                        });
                                        cx.notify();
                                    }))
                                    .child(if on { "On" } else { "Off" }),
                            ),
                    );
                }
            }
            CapTab::Mcp => {
                if self.mcp_servers.is_empty() {
                    body = body.child(small("No MCP servers configured.".to_owned()));
                }
                for (index, (name, detail, count)) in self.mcp_servers.iter().enumerate() {
                    let server = name.clone();
                    body = body.child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .px_2()
                            .py_1()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .flex_col()
                                    .child(
                                        div()
                                            .text_size(px(13.0))
                                            .text_color(theme.foreground())
                                            .child(name.clone()),
                                    )
                                    .child(small(format!(
                                        "{} · {} tools",
                                        crate::bridge::truncate(detail, 90),
                                        count
                                    ))),
                            )
                            .child(
                                div()
                                    .id(format!("mcp-toggle-{index}"))
                                    .px_2()
                                    .py_1()
                                    .rounded_md()
                                    .border_1()
                                    .border_color(theme.border())
                                    .text_size(px(12.0))
                                    .text_color(theme.foreground())
                                    .hover(|style| style.bg(theme.accent()))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.send(DesktopCommand::McpToggleVisibility(
                                            server.clone(),
                                        ));
                                        cx.notify();
                                    }))
                                    .child("Toggle visibility"),
                            ),
                    );
                }
            }
        }

        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .p_6()
            .gap_3()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(icon(Icon::LayoutGrid, 18.0, theme.primary()))
                    .child(
                        div()
                            .text_size(px(20.0))
                            .text_color(theme.foreground())
                            .child("Capabilities"),
                    ),
            )
            .child(
                div()
                    .flex()
                    .gap_2()
                    .child(tab(
                        format!("Skills {}", self.skills.len()),
                        self.cap_tab == CapTab::Skills,
                        CapTab::Skills,
                        theme,
                        cx,
                    ))
                    .child(tab(
                        format!("Tools {}", self.tools.len()),
                        self.cap_tab == CapTab::Tools,
                        CapTab::Tools,
                        theme,
                        cx,
                    ))
                    .child(tab(
                        "MCP".to_owned(),
                        self.cap_tab == CapTab::Mcp,
                        CapTab::Mcp,
                        theme,
                        cx,
                    )),
            )
            .child(body)
            .into_any_element()
    }

    fn render_artifacts(&self, theme: &Theme, cx: &mut Context<Self>) -> impl IntoElement {
        let small = |text: String| {
            div()
                .text_size(px(12.0))
                .text_color(theme.muted_foreground())
                .child(text)
        };
        let images = self.artifacts.iter().filter(|a| a.is_image).count();
        let files = self.artifacts.len() - images;
        let now = now_ms();
        let filtered: Vec<&crate::bridge::ArtifactRow> = self
            .artifacts
            .iter()
            .filter(|row| match self.artifact_tab {
                ArtifactTab::All => true,
                ArtifactTab::Images => row.is_image,
                ArtifactTab::Files => !row.is_image,
                ArtifactTab::Links => false,
            })
            .collect();

        let tab = |label: String,
                   selected: bool,
                   tab: ArtifactTab,
                   theme: &Theme,
                   cx: &mut Context<Self>| {
            div()
                .id(format!("artifact-tab-{label}"))
                .px_2()
                .py_1()
                .rounded_md()
                .text_size(px(13.0))
                .text_color(if selected {
                    theme.foreground()
                } else {
                    theme.muted_foreground()
                })
                .hover(|style| style.bg(theme.accent()))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.artifact_tab = tab;
                    cx.notify();
                }))
                .child(label)
        };

        let mut list = div()
            .id("artifacts-scroll")
            .flex()
            .flex_col()
            .gap_1()
            .flex_1()
            .min_h_0()
            .overflow_y_scroll();
        if filtered.is_empty() {
            list = list.child(
                div()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap_2()
                    .pt(px(72.0))
                    .child(icon(Icon::Layers, 28.0, theme.muted_foreground()))
                    .child(
                        div()
                            .text_size(px(15.0))
                            .text_color(theme.foreground())
                            .child(match self.artifact_tab {
                                ArtifactTab::Links => "No links found yet",
                                _ => "No artifacts found",
                            }),
                    )
                    .child(small(match self.artifact_tab {
                        ArtifactTab::Links => {
                            "Links shared in sessions will appear here.".to_owned()
                        }
                        _ => {
                            "Generated images and file outputs in this workspace will appear here."
                                .to_owned()
                        }
                    })),
            );
        }
        for row in filtered {
            list = list.child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .px_2()
                    .py_1()
                    .child(icon(
                        if row.is_image {
                            Icon::Sparkles
                        } else {
                            Icon::FileText
                        },
                        14.0,
                        theme.muted_foreground(),
                    ))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .child(
                                div()
                                    .text_size(px(13.0))
                                    .text_color(theme.foreground())
                                    .child(row.path.clone()),
                            )
                            .child(small(format!(
                                "{} · {}",
                                fmt_size(row.size_bytes),
                                session_age(row.modified_ms, now)
                            ))),
                    ),
            );
        }

        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .p_6()
            .gap_3()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(icon(Icon::Layers, 18.0, theme.primary()))
                            .child(
                                div()
                                    .text_size(px(20.0))
                                    .text_color(theme.foreground())
                                    .child("Artifacts"),
                            ),
                    )
                    .child(
                        div()
                            .id("artifacts-refresh")
                            .px_2()
                            .py_1()
                            .rounded_md()
                            .border_1()
                            .border_color(theme.border())
                            .text_size(px(12.0))
                            .text_color(theme.foreground())
                            .hover(|style| style.bg(theme.accent()))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.send(DesktopCommand::RefreshArtifacts);
                                cx.notify();
                            }))
                            .child("Refresh"),
                    ),
            )
            .child(
                div()
                    .flex()
                    .gap_2()
                    .child(tab(
                        format!("All {}", self.artifacts.len()),
                        self.artifact_tab == ArtifactTab::All,
                        ArtifactTab::All,
                        theme,
                        cx,
                    ))
                    .child(tab(
                        format!("Images {images}"),
                        self.artifact_tab == ArtifactTab::Images,
                        ArtifactTab::Images,
                        theme,
                        cx,
                    ))
                    .child(tab(
                        format!("Files {files}"),
                        self.artifact_tab == ArtifactTab::Files,
                        ArtifactTab::Files,
                        theme,
                        cx,
                    ))
                    .child(tab(
                        "Links 0".to_owned(),
                        self.artifact_tab == ArtifactTab::Links,
                        ArtifactTab::Links,
                        theme,
                        cx,
                    )),
            )
            .child(small(
                "Recent files under this workspace root (host-local scan).".to_owned(),
            ))
            .child(list)
            .into_any_element()
    }

    fn select_platform(&mut self, name: String, cx: &mut Context<Self>) {
        self.selected_platform = Some(name.clone());
        let fields = self
            .platforms
            .iter()
            .find(|platform| platform.name == name)
            .map(|platform| platform.fields.clone())
            .unwrap_or_default();
        self.cred_inputs = fields
            .into_iter()
            .map(|field| {
                let input = themed_input(cx, &field);
                (field, input)
            })
            .collect();
        cx.notify();
    }

    fn render_messaging(&self, theme: &Theme, cx: &mut Context<Self>) -> impl IntoElement {
        let small = |text: String| {
            div()
                .text_size(px(12.0))
                .text_color(theme.muted_foreground())
                .child(text)
        };
        let mut list = div()
            .id("messaging-list")
            .w(px(280.0))
            .flex()
            .flex_col()
            .gap_1()
            .p_3()
            .border_r_1()
            .border_color(theme.sidebar_border())
            .overflow_y_scroll();
        if self.platforms.is_empty() {
            list = list.child(small("No platforms reported.".to_owned()));
        }
        for (index, platform) in self.platforms.iter().enumerate() {
            let selected = self.selected_platform.as_deref() == Some(platform.name.as_str());
            let name = platform.name.clone();
            let mut row = div()
                .id(("platform-row", index))
                .flex()
                .items_center()
                .gap_2()
                .px_2()
                .py_2()
                .rounded_md()
                .text_size(px(13.0))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.select_platform(name.clone(), cx);
                }));
            row = if selected {
                row.bg(theme.secondary()).text_color(theme.foreground())
            } else {
                row.text_color(theme.muted_foreground())
                    .hover(|style| style.bg(theme.accent()))
            };
            list = list.child(
                row.child(
                    div()
                        .size(px(8.0))
                        .rounded_full()
                        .bg(if platform.configured {
                            theme.primary()
                        } else {
                            theme.border()
                        }),
                )
                .child(div().flex_1().child(platform.name.clone())),
            );
        }

        let mut detail = div().flex().flex_col().gap_2().flex_1().min_w_0().p_5();
        match self
            .selected_platform
            .as_deref()
            .and_then(|name| self.platforms.iter().find(|p| p.name == name))
        {
            Some(platform) => {
                detail = detail
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .text_size(px(18.0))
                                    .text_color(theme.foreground())
                                    .child(platform.name.clone()),
                            )
                            .child(small(if platform.configured {
                                "Configured".to_owned()
                            } else {
                                "Needs setup".to_owned()
                            }))
                            .child({
                                let platform_name = platform.name.clone();
                                let enabled = platform.enabled;
                                div()
                                    .id(format!("platform-toggle-{}", platform.name))
                                    .px_2()
                                    .py_1()
                                    .rounded_md()
                                    .border_1()
                                    .border_color(theme.border())
                                    .text_size(px(12.0))
                                    .text_color(if enabled {
                                        theme.primary()
                                    } else {
                                        theme.muted_foreground()
                                    })
                                    .hover(|style| style.bg(theme.accent()))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.send(DesktopCommand::SetPlatformEnabled {
                                            platform: platform_name.clone(),
                                            enabled: !enabled,
                                        });
                                        cx.notify();
                                    }))
                                    .child(if enabled { "Enabled" } else { "Enable" })
                            }),
                    )
                    .child(small(
                        "Credentials are stored in ~/.vikram/.env on this machine (0600) and never shown back."
                            .to_owned(),
                    ));
                for (field, input) in &self.cred_inputs {
                    let platform_name = platform.name.clone();
                    let field_name = field.clone();
                    detail = detail.child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(small(field_name.clone()))
                            .child(input.clone())
                            .child(
                                div()
                                    .id(format!("cred-save-{field_name}"))
                                    .px_3()
                                    .py_1()
                                    .rounded_md()
                                    .bg(theme.primary())
                                    .text_color(theme.primary_foreground())
                                    .text_size(px(12.0))
                                    .on_click(cx.listener({
                                        let input = input.clone();
                                        let platform_name = platform_name.clone();
                                        let field_name = field_name.clone();
                                        move |this, _, _, cx| {
                                            let value = input.read(cx).text().trim().to_owned();
                                            if !value.is_empty() {
                                                this.send(DesktopCommand::SetCredential {
                                                    platform: platform_name.clone(),
                                                    field: field_name.clone(),
                                                    value,
                                                });
                                            }
                                            cx.notify();
                                        }
                                    }))
                                    .child("Save"),
                            ),
                    );
                }
            }
            None => {
                detail = detail.child(
                    div()
                        .flex()
                        .flex_col()
                        .items_center()
                        .gap_2()
                        .pt(px(72.0))
                        .child(icon(Icon::MessageSquare, 28.0, theme.muted_foreground()))
                        .child(
                            div()
                                .text_size(px(15.0))
                                .text_color(theme.foreground())
                                .child("Select a platform"),
                        )
                        .child(small(
                            "Gateway platforms configured on this machine.".to_owned(),
                        )),
                );
            }
        }

        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .px_5()
                    .pt_5()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(icon(Icon::MessageSquare, 18.0, theme.primary()))
                            .child(
                                div()
                                    .text_size(px(20.0))
                                    .text_color(theme.foreground())
                                    .child("Messaging"),
                            ),
                    )
                    .child(
                        div()
                            .id("messaging-refresh")
                            .px_2()
                            .py_1()
                            .rounded_md()
                            .border_1()
                            .border_color(theme.border())
                            .text_size(px(12.0))
                            .text_color(theme.foreground())
                            .hover(|style| style.bg(theme.accent()))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.send(DesktopCommand::RefreshPlatforms);
                                cx.notify();
                            }))
                            .child("Refresh"),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_1()
                    .min_h_0()
                    .child(list)
                    .child(detail),
            )
            .into_any_element()
    }

    fn render_cron(&self, theme: &Theme, cx: &mut Context<Self>) -> impl IntoElement {
        let small = |text: String| {
            div()
                .text_size(px(12.0))
                .text_color(theme.muted_foreground())
                .child(text)
        };
        let mut list = div()
            .id("cron-scroll")
            .flex()
            .flex_col()
            .gap_1()
            .flex_1()
            .min_h_0()
            .overflow_y_scroll();
        if self.cron_jobs.is_empty() {
            list = list.child(small("No scheduled jobs on this machine yet.".to_owned()));
        }
        for (index, job) in self.cron_jobs.iter().enumerate() {
            let needle = job.id.clone();
            let mut row = div()
                .flex()
                .flex_col()
                .gap_1()
                .p_3()
                .rounded_md()
                .bg(theme.card())
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(div().size(px(8.0)).rounded_full().bg(if job.enabled {
                            theme.primary()
                        } else {
                            theme.border()
                        }))
                        .child(
                            div()
                                .flex_1()
                                .text_size(px(14.0))
                                .text_color(theme.foreground())
                                .child(job.name.clone()),
                        )
                        .child(small(format!(
                            "next {} · last {}",
                            cron_when(job.next_run_ms),
                            cron_when(job.last_run_ms)
                        ))),
                )
                .child(small(format!(
                    "{} · {}",
                    job.schedule,
                    crate::bridge::truncate(&job.prompt_preview, 110)
                )));
            let toggle_needle = needle.clone();
            let delete_needle = needle.clone();
            let enabled = job.enabled;
            row = row.child(
                div()
                    .flex()
                    .gap_2()
                    .child(
                        div()
                            .id(format!("cron-toggle-{index}"))
                            .px_2()
                            .py_1()
                            .rounded_md()
                            .border_1()
                            .border_color(theme.border())
                            .text_size(px(12.0))
                            .text_color(theme.foreground())
                            .hover(|style| style.bg(theme.accent()))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.send(DesktopCommand::CronSetEnabled {
                                    needle: toggle_needle.clone(),
                                    enabled: !enabled,
                                });
                                cx.notify();
                            }))
                            .child(if enabled { "Pause" } else { "Resume" }),
                    )
                    .child(
                        div()
                            .id(format!("cron-delete-{index}"))
                            .px_2()
                            .py_1()
                            .rounded_md()
                            .border_1()
                            .border_color(theme.border())
                            .text_size(px(12.0))
                            .text_color(theme.destructive())
                            .hover(|style| style.bg(theme.accent()))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.send(DesktopCommand::CronDelete(delete_needle.clone()));
                                cx.notify();
                            }))
                            .child("Delete"),
                    ),
            );
            list = list.child(row);
        }

        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .p_6()
            .gap_3()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(icon(Icon::CalendarClock, 18.0, theme.primary()))
                            .child(
                                div()
                                    .text_size(px(20.0))
                                    .text_color(theme.foreground())
                                    .child("Scheduled jobs"),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .id("cron-refresh")
                                    .px_2()
                                    .py_1()
                                    .rounded_md()
                                    .border_1()
                                    .border_color(theme.border())
                                    .text_size(px(12.0))
                                    .text_color(theme.foreground())
                                    .hover(|style| style.bg(theme.accent()))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.send(DesktopCommand::RefreshCronJobs);
                                        cx.notify();
                                    }))
                                    .child("Refresh"),
                            )
                            .child(
                                div()
                                    .id("cron-back")
                                    .px_3()
                                    .py_1()
                                    .rounded_md()
                                    .border_1()
                                    .border_color(theme.border())
                                    .text_color(theme.foreground())
                                    .text_size(px(13.0))
                                    .hover(|style| style.bg(theme.accent()))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.route = Route::Chat;
                                        cx.notify();
                                    }))
                                    .child("Back to chat"),
                            ),
                    ),
            )
            .child(small("Host-local daemon jobs on this machine.".to_owned()))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(self.cron_name_input.clone())
                    .child(self.cron_schedule_input.clone())
                    .child(self.cron_prompt_input.clone())
                    .child(
                        div()
                            .id("cron-create")
                            .px_3()
                            .py_1()
                            .rounded_md()
                            .bg(theme.primary())
                            .text_color(theme.primary_foreground())
                            .text_size(px(13.0))
                            .on_click(cx.listener(|this, _, _, cx| {
                                let name = this.cron_name_input.read(cx).text().trim().to_owned();
                                let schedule =
                                    this.cron_schedule_input.read(cx).text().trim().to_owned();
                                let prompt =
                                    this.cron_prompt_input.read(cx).text().trim().to_owned();
                                if !name.is_empty() && !schedule.is_empty() && !prompt.is_empty() {
                                    this.send(DesktopCommand::CronCreate {
                                        name,
                                        schedule,
                                        prompt,
                                    });
                                }
                                cx.notify();
                            }))
                            .child("Create job"),
                    ),
            )
            .child(small(
                "BLUEPRINTS — click to fill the form above.".to_owned(),
            ))
            .child({
                let mut blueprints = div().flex().flex_col().gap_1();
                for (name, schedule, prompt) in [
                    (
                        "Morning briefing",
                        "0 8 * * *",
                        "Summarize today's important unread mail and top news headlines in a short morning briefing.",
                    ),
                    (
                        "Important-mail monitor",
                        "0 9 * * 1-5",
                        "Check for important unread mail since yesterday and summarize anything urgent.",
                    ),
                    (
                        "Weekly review",
                        "0 18 * * 5",
                        "Review this week's work and summarize what was accomplished, what is still open, and suggested next steps.",
                    ),
                    (
                        "Workday start reminder",
                        "0 9 * * 1-5",
                        "Remind me of today's goals and the first concrete step for the workday.",
                    ),
                    (
                        "Custom reminder",
                        "",
                        "",
                    ),
                    (
                        "Evening wind-down",
                        "0 21 * * *",
                        "Write a short evening wind-down: recap today in three lines and one suggestion for tomorrow.",
                    ),
                    (
                        "Topic news digest",
                        "0 9 * * *",
                        "Fetch today's top headlines on technology and AI and produce a concise digest with source links.",
                    ),
                    (
                        "Bills & renewals reminder",
                        "0 10 1 * *",
                        "List any bills or renewals due this month and flag anything needing action.",
                    ),
                    (
                        "Price & availability watch",
                        "0 12 * * *",
                        "Check prices/availability for items I am tracking and report any changes. If nothing is being tracked, say so.",
                    ),
                    (
                        "Competitor news watch",
                        "0 8 * * 1",
                        "Summarize competitor news from the past week: launches, pricing and notable moves.",
                    ),
                    (
                        "Habit check-in",
                        "0 20 * * *",
                        "Ask a short habit check-in: what did I do today toward my main habit, and what is tomorrow's smallest step?",
                    ),
                    (
                        "Hydration & movement nudge",
                        "0 * * * *",
                        "Give a one-line hydration and movement nudge.",
                    ),
                    (
                        "Weekly meal plan",
                        "0 18 * * 0",
                        "Draft a simple weekly meal plan (7 dinners) that is quick to cook on weeknights.",
                    ),
                    (
                        "Daily learning drip",
                        "0 7 * * *",
                        "Teach one small, useful concept in under 150 words, with one concrete example.",
                    ),
                    (
                        "Gratitude & reflection prompt",
                        "0 22 * * *",
                        "Offer a two-minute gratitude and reflection prompt for tonight.",
                    ),
                    (
                        "On-this-day discovery",
                        "0 8 * * *",
                        "Share one interesting historical event that happened on this day, in a few sentences.",
                    ),
                ] {
                    blueprints = blueprints.child(
                        div()
                            .id(format!("cron-blueprint-{name}"))
                            .flex()
                            .items_center()
                            .gap_2()
                            .px_2()
                            .py_1()
                            .rounded_md()
                            .hover(|style| style.bg(theme.accent()))
                            .on_click(cx.listener({
                                let name = name.to_owned();
                                let schedule = schedule.to_owned();
                                let prompt = prompt.to_owned();
                                move |this, _, _, cx| {
                                    this.cron_name_input.update(cx, |input, cx| {
                                        input.set_text(name.clone(), cx);
                                    });
                                    this.cron_schedule_input.update(cx, |input, cx| {
                                        input.set_text(schedule.clone(), cx);
                                    });
                                    this.cron_prompt_input.update(cx, |input, cx| {
                                        input.set_text(prompt.clone(), cx);
                                    });
                                    cx.notify();
                                }
                            }))
                            .child(icon(Icon::Zap, 13.0, theme.muted_foreground()))
                            .child(
                                div()
                                    .text_size(px(13.0))
                                    .text_color(theme.muted_foreground())
                                    .child(name),
                            ),
                    );
                }
                blueprints
            })
            .child(list)
            .into_any_element()
    }

    fn render_import(&self, theme: &Theme, cx: &mut Context<Self>) -> impl IntoElement {
        let small = |text: String| {
            div()
                .text_size(px(12.0))
                .text_color(theme.muted_foreground())
                .child(text)
        };
        let now = now_ms();
        let claude_count = self
            .imports
            .iter()
            .filter(|s| s.source == ExternalSource::ClaudeCode)
            .count();
        let codex_count = self
            .imports
            .iter()
            .filter(|s| s.source == ExternalSource::Codex)
            .count();
        let filtered: Vec<&ExternalSession> = self
            .imports
            .iter()
            .filter(|s| self.import_tab.matches(s.source))
            .collect();
        let selected = self
            .imports
            .iter()
            .find(|s| self.import_selected.as_ref() == Some(&s.path));

        let tab = |label: String,
                   id: &'static str,
                   selected_tab: bool,
                   tab: ImportTab,
                   theme: &Theme,
                   cx: &mut Context<Self>| {
            div()
                .id(id)
                .px_2()
                .py_1()
                .rounded_md()
                .text_size(px(13.0))
                .text_color(if selected_tab {
                    theme.foreground()
                } else {
                    theme.muted_foreground()
                })
                .hover(|style| style.bg(theme.accent()))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.import_tab = tab;
                    let keep = match &this.import_selected {
                        Some(path) => this
                            .imports
                            .iter()
                            .any(|s| &s.path == path && tab.matches(s.source)),
                        None => false,
                    };
                    if !keep {
                        this.import_selected = None;
                        this.import_preview_path = None;
                        this.import_preview.clear();
                        this.import_preview_loading = false;
                    }
                    cx.notify();
                }))
                .child(label)
        };

        let mut list = div()
            .id("import-scroll")
            .flex()
            .flex_col()
            .gap_1()
            .flex_1()
            .min_h_0()
            .overflow_y_scroll();
        if filtered.is_empty() {
            list = list.child(small(if self.imports_loaded {
                "No Claude Code or Codex sessions found on this computer yet. \
                 Sessions appear here from ~/.claude/projects and ~/.codex/sessions."
                    .to_owned()
            } else {
                "Looking for sessions on this computer…".to_owned()
            }));
        }
        for (index, session) in filtered.iter().enumerate() {
            let is_selected = self.import_selected.as_ref() == Some(&session.path);
            let path = session.path.clone();
            let source = session.source;
            let mut row = div()
                .id(format!("import-row-{index}"))
                .flex()
                .flex_col()
                .gap_1()
                .px_2()
                .py_2()
                .rounded_md()
                .hover(|style| style.bg(theme.accent()))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.select_import(path.clone(), source);
                    cx.notify();
                }))
                .child(
                    div()
                        .text_size(px(13.0))
                        .text_color(theme.foreground())
                        .child(crate::bridge::truncate(&session.title, 48)),
                )
                .child(small(format!(
                    "{} · {} · {} messages",
                    session.source.label(),
                    session_age(session.updated_ms, now),
                    session.message_count
                )))
                .child(small(crate::bridge::truncate(&session.preview, 90)));
            if is_selected {
                row = row.bg(theme.accent());
            }
            list = list.child(row);
        }

        let mut preview_body = div()
            .id("import-preview-scroll")
            .flex()
            .flex_col()
            .gap_3()
            .flex_1()
            .min_h_0()
            .overflow_y_scroll();
        if selected.is_none() {
            preview_body = preview_body.child(small(
                "Select a session on the left to preview its messages.".to_owned(),
            ));
        } else if self.import_preview_loading || self.import_preview_path != self.import_selected {
            preview_body = preview_body.child(small("Loading preview…".to_owned()));
        } else if self.import_preview.is_empty() {
            preview_body = preview_body.child(small(
                "No readable messages in this session file.".to_owned(),
            ));
        } else {
            for message in &self.import_preview {
                let body_color = match message.role {
                    ExternalRole::User | ExternalRole::Assistant => theme.foreground(),
                    ExternalRole::Tool => theme.muted_foreground(),
                };
                preview_body = preview_body.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(
                            div()
                                .text_size(px(11.0))
                                .text_color(theme.muted_foreground())
                                .child(message.role.label().to_uppercase()),
                        )
                        .child(
                            div()
                                .text_size(px(13.0))
                                .text_color(body_color)
                                .child(message.text.clone()),
                        ),
                );
            }
        }

        let start_enabled = selected.is_some() && !self.importing;
        let mut start_button = div()
            .id("import-start")
            .px_3()
            .py_1()
            .rounded_md()
            .text_size(px(13.0))
            .bg(if start_enabled {
                theme.primary()
            } else {
                theme.muted()
            })
            .text_color(if start_enabled {
                theme.primary_foreground()
            } else {
                theme.muted_foreground()
            })
            .child(if self.importing {
                "Starting…"
            } else {
                "Start new session from transcript"
            });
        if let Some(session) = selected {
            let path = session.path.clone();
            let source = session.source;
            start_button = start_button.on_click(cx.listener(move |this, _, _, cx| {
                this.importing = true;
                this.send(DesktopCommand::ImportExternal {
                    source_path: path.clone(),
                    source,
                });
                cx.notify();
            }));
        }
        let start_reason = if self.importing {
            "Starting the new session…".to_owned()
        } else if selected.is_none() {
            "Select a session to start from its transcript.".to_owned()
        } else {
            "Starting creates a new session and posts this transcript into it as a host \
             message — no turn runs and the agent will not reply to it. Nothing is sent \
             until you click Start."
                .to_owned()
        };
        let preview_note = match selected {
            Some(session)
                if session.message_count > self.import_preview.len()
                    && !self.import_preview.is_empty() =>
            {
                small(format!(
                    "Showing the first {} of {} messages (import uses the same preview, capped).",
                    self.import_preview.len(),
                    session.message_count
                ))
                .into_any_element()
            }
            _ => div().into_any_element(),
        };

        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .p_6()
            .gap_3()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(icon(Icon::Download, 18.0, theme.primary()))
                            .child(
                                div()
                                    .text_size(px(20.0))
                                    .text_color(theme.foreground())
                                    .child("Continue from another app"),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .id("import-refresh")
                                    .flex()
                                    .items_center()
                                    .gap_1()
                                    .px_2()
                                    .py_1()
                                    .rounded_md()
                                    .border_1()
                                    .border_color(theme.border())
                                    .text_size(px(12.0))
                                    .text_color(theme.foreground())
                                    .hover(|style| style.bg(theme.accent()))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.imports_loaded = false;
                                        this.send(DesktopCommand::RefreshImports);
                                        cx.notify();
                                    }))
                                    .child(icon(Icon::RefreshCw, 13.0, theme.foreground()))
                                    .child("Refresh"),
                            )
                            .child(
                                div()
                                    .id("import-close")
                                    .flex()
                                    .items_center()
                                    .gap_1()
                                    .px_2()
                                    .py_1()
                                    .rounded_md()
                                    .border_1()
                                    .border_color(theme.border())
                                    .text_size(px(12.0))
                                    .text_color(theme.foreground())
                                    .hover(|style| style.bg(theme.accent()))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.route = Route::Chat;
                                        cx.notify();
                                    }))
                                    .child(icon(Icon::X, 13.0, theme.foreground()))
                                    .child("Close"),
                            ),
                    ),
            )
            .child(small(
                "Import a Claude Code or Codex session from this computer \
                 (~/.claude/projects, ~/.codex/sessions)."
                    .to_owned(),
            ))
            .child(
                div()
                    .flex()
                    .gap_2()
                    .child(tab(
                        format!("All {}", self.imports.len()),
                        "import-tab-all",
                        self.import_tab == ImportTab::All,
                        ImportTab::All,
                        theme,
                        cx,
                    ))
                    .child(tab(
                        format!("Claude Code {claude_count}"),
                        "import-tab-claude",
                        self.import_tab == ImportTab::ClaudeCode,
                        ImportTab::ClaudeCode,
                        theme,
                        cx,
                    ))
                    .child(tab(
                        format!("Codex {codex_count}"),
                        "import-tab-codex",
                        self.import_tab == ImportTab::Codex,
                        ImportTab::Codex,
                        theme,
                        cx,
                    )),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_1()
                    .min_h_0()
                    .gap_3()
                    .child(
                        div()
                            .w(px(320.0))
                            .flex()
                            .flex_col()
                            .gap_2()
                            .min_h_0()
                            .child(small("SESSIONS ON THIS COMPUTER".to_owned()))
                            .child(list)
                            .child(div().when(self.imports_skipped_huge > 0, |div| {
                                div.child(small(format!(
                                    "{} session file(s) over 8 MiB were skipped.",
                                    self.imports_skipped_huge
                                )))
                            })),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap_2()
                            .min_h_0()
                            .p_3()
                            .rounded_md()
                            .border_1()
                            .border_color(theme.border())
                            .bg(theme.card())
                            .child(match selected {
                                Some(session) => div()
                                    .flex()
                                    .flex_col()
                                    .gap_1()
                                    .child(
                                        div()
                                            .text_size(px(14.0))
                                            .text_color(theme.foreground())
                                            .child(crate::bridge::truncate(&session.title, 80)),
                                    )
                                    .child(small(format!(
                                        "{} · {} ago · {} messages · {}",
                                        session.source.label(),
                                        session_age(session.updated_ms, now),
                                        session.message_count,
                                        crate::bridge::truncate(
                                            &session.path.display().to_string(),
                                            80
                                        )
                                    )))
                                    .into_any_element(),
                                None => small("No session selected.".to_owned()).into_any_element(),
                            })
                            .child(preview_body)
                            .child(preview_note)
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .child(start_button)
                                    .child(div().flex_1().min_w_0().child(small(start_reason))),
                            ),
                    ),
            )
            .into_any_element()
    }

    fn render_topbar(&self, theme: &Theme, cx: &mut Context<Self>) -> impl IntoElement {
        let button = |id: &'static str, kind: Icon, theme: &Theme| {
            div()
                .id(id)
                .p_1()
                .rounded_md()
                .text_color(theme.muted_foreground())
                .hover(|style| style.bg(theme.accent()))
                .child(icon(kind, 16.0, theme.muted_foreground()))
        };
        div()
            .id("topbar")
            .h(px(38.0))
            .w_full()
            .px_3()
            .flex()
            .items_center()
            .justify_between()
            .bg(theme.sidebar_background())
            .border_b_1()
            .border_color(theme.sidebar_border())
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        button("topbar-sidebar", Icon::PanelLeft, theme).on_click(cx.listener(
                            |this, _, _, cx| {
                                this.sidebar_open = !this.sidebar_open;
                                cx.notify();
                            },
                        )),
                    )
                    .child(
                        div()
                            .text_size(px(13.0))
                            .text_color(theme.foreground())
                            .child("Vikram"),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .child(
                        button("topbar-palette", Icon::Command, theme).on_click(cx.listener(
                            |this, _, window, cx| {
                                this.palette_open = true;
                                this.palette_rename = false;
                                this.palette_query.clear();
                                this.palette_selection = 0;
                                this.send(DesktopCommand::RefreshMode);
                                window.focus(&this.focus_handle, cx);
                                cx.notify();
                            },
                        )),
                    )
                    .child(
                        button("topbar-inspector", Icon::PanelRight, theme).on_click(cx.listener(
                            |this, _, _, cx| {
                                this.show_inspector = !this.show_inspector;
                                cx.notify();
                            },
                        )),
                    )
                    .child(
                        button("topbar-settings", Icon::Settings, theme).on_click(cx.listener(
                            |this, _, _, cx| {
                                this.goto_settings(cx);
                            },
                        )),
                    ),
            )
            .into_any_element()
    }
}

impl Render for DesktopApp {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.theme();
        let main: gpui::AnyElement = match self.route {
            Route::Chat => self.render_chat(&theme, cx).into_any_element(),
            Route::Settings => self.render_settings(&theme, cx).into_any_element(),
            Route::Capabilities => self.render_capabilities(&theme, cx).into_any_element(),
            Route::Placeholder(PlaceholderKind::Messaging) => {
                self.render_messaging(&theme, cx).into_any_element()
            }
            Route::Placeholder(PlaceholderKind::Scheduled) => {
                self.render_cron(&theme, cx).into_any_element()
            }
            Route::Placeholder(PlaceholderKind::Artifacts) => {
                self.render_artifacts(&theme, cx).into_any_element()
            }
            Route::Placeholder(PlaceholderKind::ImportSession) => {
                self.render_import(&theme, cx).into_any_element()
            }
        };
        let sidebar: gpui::AnyElement = if self.sidebar_open {
            self.render_sidebar(&theme, cx).into_any_element()
        } else {
            div().into_any_element()
        };

        let mut root = div()
            .id("desktop-root")
            .relative()
            .track_focus(&self.focus_handle(cx))
            .on_key_down(cx.listener(Self::on_root_key_down))
            .flex()
            .flex_col()
            .size_full()
            .bg(theme.background())
            .child(self.render_topbar(&theme, cx))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_1()
                    .min_h_0()
                    .child(sidebar)
                    .child(main),
            )
            .child(
                div()
                    .id("statusbar")
                    .w_full()
                    .px_3()
                    .py_1()
                    .border_t_1()
                    .border_color(theme.border())
                    .bg(theme.card())
                    .flex()
                    .items_center()
                    .justify_between()
                    .text_size(px(11.0))
                    .text_color(theme.muted_foreground())
                    .child(
                        self.notice
                            .clone()
                            .unwrap_or_else(|| self.status_line.clone()),
                    )
                    .child(format!(
                        "{} · v{}",
                        self.current_model.as_deref().unwrap_or("—"),
                        env!("CARGO_PKG_VERSION")
                    )),
            );
        if self.palette_open {
            root = root.child(self.render_palette(&theme, cx));
        }
        root.into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn routes_exist() {
        assert_ne!(Route::Chat, Route::Settings);
    }

    #[test]
    fn ages_format() {
        let now = 1_000_000_000_000u64;
        assert_eq!(session_age(now, now), "now");
        assert_eq!(session_age(now - 5 * 60_000, now), "5m");
        assert_eq!(session_age(now - 3 * 3_600_000, now), "3h");
        assert_eq!(session_age(now - 10 * 86_400_000, now), "10d");
        assert_eq!(session_age(now - 62 * 86_400_000, now), "2mo");
    }

    #[test]
    fn plan_glyphs_lines_and_progress() {
        use vikram_runtime::types::PlanStepView;

        assert_eq!(plan_step_glyph("done"), "✓");
        assert_eq!(plan_step_glyph("in_progress"), "▸");
        assert_eq!(plan_step_glyph("pending"), "·");
        assert_eq!(plan_step_glyph("anything"), "·");
        let done = PlanStepView {
            title: "Read".to_owned(),
            status: "done".to_owned(),
        };
        assert_eq!(plan_step_line(&done), "✓ Read");
        let plan = PlanView {
            steps: vec![
                done,
                PlanStepView {
                    title: "Write".to_owned(),
                    status: "in_progress".to_owned(),
                },
                PlanStepView {
                    title: "Test".to_owned(),
                    status: "pending".to_owned(),
                },
            ],
        };
        assert_eq!(plan_progress(&plan), "1/3");
        assert_eq!(plan.current(), Some("Write"));
    }

    #[test]
    fn plan_retention_filters_to_active_session() {
        let active = SessionId::new("ses_1");
        let plan = PlanView { steps: Vec::new() };
        assert!(
            retain_plan_for_active(Some(&active), &SessionId::new("ses_2"), plan.clone()).is_none()
        );
        assert!(retain_plan_for_active(None, &active, plan.clone()).is_none());
        assert_eq!(
            retain_plan_for_active(Some(&active), &active, plan),
            Some(PlanView { steps: Vec::new() })
        );
    }

    fn activity(session: &str, summary: &str) -> ActivityEvent {
        use vikram_runtime::types::ActivityKind;

        ActivityEvent {
            id: "act_1".to_owned(),
            kind: ActivityKind::Ran,
            bot: None,
            parent_agent: None,
            session: SessionId::new(session),
            turn: None,
            call: None,
            summary: summary.to_owned(),
            resource: None,
            content: None,
            detail: None,
            exit_code: None,
            ok: true,
            duration_ms: None,
            metadata: None,
            seq: 0,
        }
    }

    #[test]
    fn activity_retention_filters_and_caps() {
        let active = SessionId::new("ses_1");
        let mut activities = Vec::new();
        push_activity_for_active(
            &mut activities,
            Some(&active),
            activity("ses_2", "other session"),
        );
        assert!(activities.is_empty());

        for index in 0..(MAX_ACTIVITIES + 5) {
            push_activity_for_active(
                &mut activities,
                Some(&active),
                activity("ses_1", &format!("run {index}")),
            );
        }
        assert_eq!(activities.len(), MAX_ACTIVITIES);
        assert_eq!(
            activities.first().map(|a| a.summary.as_str()),
            Some("run 5")
        );
        assert_eq!(
            activities.last().map(|a| a.summary.as_str()),
            Some(format!("run {}", MAX_ACTIVITIES + 4).as_str())
        );
    }

    #[test]
    fn activity_line_labels_and_collapses_summary() {
        assert_eq!(
            activity_line(&activity("ses_1", "cargo\n  test")),
            "Ran · cargo test"
        );
        let mut fallback = activity("ses_1", "  ");
        fallback.resource = Some("src/app.rs".to_owned());
        assert_eq!(activity_line(&fallback), "Ran · src/app.rs");
        let mut bare = activity("ses_1", "");
        bare.kind = vikram_runtime::types::ActivityKind::WebSearch;
        assert_eq!(activity_line(&bare), "Web Search");
    }
}
