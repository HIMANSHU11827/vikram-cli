//! OpenCode v2 pixel-faithful terminal UI over `vikram-kernel` (`Op`/`EventMsg` + `SharedBeliefStore`).

pub mod clipboard;
pub mod doctor;
pub mod error_display;
pub mod inspector;
pub mod keymap;
pub mod media_stream;
pub mod onboarding;
pub mod plasma;
pub mod render;
pub mod spinner;
pub mod state;
pub mod tab_store;
pub mod theme;
pub mod viewport_gfx;

pub use clipboard::{ClipboardImage, copy_to_clipboard, osc52_sequence};
pub use doctor::{TuiDoctorCheck, TuiDoctorProvider, TuiDoctorStatus};
pub use inspector::{
    TuiRuntimeInspectorEntry, TuiRuntimeInspectorProvider, TuiRuntimeInspectorSnapshot,
    TuiRuntimeInspectorStatus, TuiRuntimeSurface,
};
pub use keymap::KeyAction;
pub use onboarding::{
    ConfinementOption, OnboardingState, PermissionOption, PermissionsOnboardingState,
    render_onboarding, render_permissions_onboarding, run_confinement_onboarding_tui,
    run_permissions_onboarding_tui,
};
pub use plasma::PlasmaIndicator;
pub use render::SidebarHitTarget;
pub use spinner::{CLAUDE_SPINNER_FRAMES, CLAUDE_SPINNER_INTERVAL_MS, ClaudeSpinner};
pub use state::{
    LiveViewportFrame, LiveViewportKind, PendingApprovalsOp, PendingTaskOp, Route, TabSnapshot,
    TextSelection, TuiCheckpointItem, TuiPermissionPosture, TuiReasoningMode, TuiState,
    TuiTaskItem, WorkspaceEntity, parse_dropped_paths,
};
pub use theme::{ThemeName, ThemePalette};
pub use viewport_gfx::{ViewportGraphics, ViewportSlot};

use crossterm::event::{
    DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
    Event as CrosstermEvent, EventStream, KeyboardEnhancementFlags, PopKeyboardEnhancementFlags,
    PushKeyboardEnhancementFlags,
};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use futures_util::StreamExt;
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use std::collections::HashMap;
use std::future::Future;
use std::io::{self, Stdout, stdout};
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;
use thiserror::Error;
use tokio::sync::{broadcast, mpsc};
use tokio::time::MissedTickBehavior;
use vikram_kernel::{
    BlackboardTuple, EventBus, EventMsg, KernelStore, Op, SessionSummary, SharedBeliefStore,
    Submission, TokenPrice, TokenUsage, estimate_cost_usd,
};

const MAX_EVENT_COALESCE_BATCH: usize = 256;

/// Minimum time between streaming-delta presentations while output is arriving.
const STREAM_RENDER_BUDGET: Duration = Duration::from_millis(50);

/// Redraw classification for kernel events.
///
/// Only append-only assistant text and thinking chunks are incremental. Every
/// other kernel event can change interaction state or signal completion/failure,
/// so it must be presented immediately.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RenderEventKind {
    StreamingDelta,
    Urgent,
}

impl RenderEventKind {
    fn merge(self, other: Self) -> Self {
        match (self, other) {
            (Self::Urgent, _) | (_, Self::Urgent) => Self::Urgent,
            _ => Self::StreamingDelta,
        }
    }
}

fn render_event_kind(msg: &EventMsg) -> RenderEventKind {
    match msg {
        EventMsg::TextDelta { .. } | EventMsg::ThinkingDelta { .. } => {
            RenderEventKind::StreamingDelta
        }
        _ => RenderEventKind::Urgent,
    }
}

/// Decide whether an event may be presented now.
///
/// Urgent events always draw immediately. Streaming deltas draw immediately when
/// no frame has been drawn yet, otherwise only after the render budget elapsed.
fn should_draw_now(
    kind: RenderEventKind,
    last_draw_at: Option<std::time::Instant>,
    now: std::time::Instant,
) -> bool {
    match kind {
        RenderEventKind::Urgent => true,
        RenderEventKind::StreamingDelta => last_draw_at.is_none_or(|last_draw_at| {
            now.saturating_duration_since(last_draw_at) >= STREAM_RENDER_BUDGET
        }),
    }
}

/// Custom slash command loaded from `.vikram/command(s)/` or `~/.vikram/command(s)/`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TuiCustomCommand {
    pub name: String,
    pub description: String,
    pub template: String,
    pub agent: Option<String>,
    pub model: Option<String>,
    pub subagent: Option<bool>,
}

impl TuiCustomCommand {
    /// Expand command template using OpenCode-compatible argument and placeholder rules.
    pub fn expand(&self, args: &str) -> String {
        vikram_kernel::expand_command_template(&self.template, args)
    }
}

/// Peer message displayed and composed in the TUI Hive group chat modal.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TuiHiveMessage {
    pub from_member: String,
    pub to_member: Option<String>,
    pub body: String,
    pub ts_ms: u64,
}

/// Detailed Hive metadata and recent messages exposed to the sidebar and Hive chat modal.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TuiHiveInfo {
    pub id: String,
    pub name: String,
    pub description: String,
    pub members: Vec<(String, String)>,
    pub messages: Vec<TuiHiveMessage>,
}

/// Summary row for a built-in or custom provider exposed to the TUI `/provider` picker.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TuiProviderItem {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub base_url: String,
    pub model: String,
    pub key_status: String,
    pub api_key_env: String,
    pub custom: bool,
}

/// Discovered custom agent metadata exposed to TUI command resolution and `/custom-agents`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TuiCustomAgent {
    pub name: String,
    pub description: Option<String>,
    pub mode: String,
    /// Effective agent model formatted as `provider/model#variant`.
    pub model: Option<String>,
    pub prompt: Option<String>,
    pub steps: Option<u64>,
    pub tools: Vec<(String, bool)>,
    pub has_permission: bool,
    pub has_temperature: bool,
    pub has_options: bool,
    pub hidden: bool,
    pub source: String,
}

/// Detailed persistent specialist bot metadata exposed to the sidebar and Bot workspace tab.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TuiBotInfo {
    pub name: String,
    pub role: String,
    pub soul: String,
    pub preferred_model: Option<String>,
    pub allowed_tools: Vec<String>,
}

/// Optional workspace runtime metadata rendered in TUI slash commands, `@skill`, and sidebar.
#[derive(Clone, Debug, Default)]
pub struct TuiRuntimeInfo {
    pub skills: Vec<(String, String)>,
    pub plugins: Vec<(String, String)>,
    pub mcp_servers: Vec<(String, usize, Option<String>)>,
    pub cron_jobs: Vec<(String, String, bool)>,
    pub bots: Vec<(String, String)>,
    pub bot_details: Vec<TuiBotInfo>,
    pub hives: Vec<(String, usize)>,
    pub custom_commands: Vec<TuiCustomCommand>,
    pub custom_agents: Vec<TuiCustomAgent>,
    pub hive_details: Vec<TuiHiveInfo>,
    pub providers: Vec<TuiProviderItem>,
    pub recent_sessions: Vec<SessionSummary>,
}

/// Callback invoked when the user switches provider or model inside the TUI (`/provider` or `/model`).
pub type ProviderSwitchFn =
    Arc<dyn Fn(&str, Option<&str>) -> std::result::Result<(String, String), String> + Send + Sync>;

/// Callback invoked when the user changes the permission posture inside the TUI (`/permissions`).
pub type PermissionSwitchFn =
    Arc<dyn Fn(TuiPermissionPosture) -> std::result::Result<(), String> + Send + Sync>;

/// Callback invoked when the user connects a provider and supplies its API key (`/connect`).
///
/// Receives `(provider_id, api_key)` and returns `(provider_id, model_label)` on success,
/// mirroring [`ProviderSwitchFn`].
pub type ProviderConnectFn =
    Arc<dyn Fn(&str, &str) -> std::result::Result<(String, String), String> + Send + Sync>;

/// Read-only provider of live model ID lists for the `/model` picker.
pub trait TuiModelProvider: Send + Sync {
    fn models(
        &self,
        provider_id: &str,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<String>, String>> + Send + '_>>;
}

/// Callback invoked when the user changes thinking / reasoning effort inside the TUI (`/thinking`).
pub type ReasoningSwitchFn =
    Arc<dyn Fn(TuiReasoningMode) -> std::result::Result<(), String> + Send + Sync>;

/// Draft payload for creating or updating a specialist bot from the TUI palette.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TuiBotDraft {
    pub name: String,
    pub role: Option<String>,
    pub soul: Option<String>,
    pub preferred_model: Option<String>,
    pub allowed_tools: Option<Vec<String>>,
}

/// Draft payload for creating or updating a hive from the TUI palette.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TuiHiveDraft {
    pub name: String,
    pub description: Option<String>,
    /// Member specs using CLI syntax (`bot:<name>:<role>`, `subagent:<name>:<role>`).
    pub members: Option<Vec<String>>,
}

/// Async bridge for durable bot/hive registry mutations from the TUI palettes.
pub trait TuiEntityProvider: Send + Sync {
    fn save_bot<'a>(
        &'a self,
        draft: TuiBotDraft,
        rename_from: Option<String>,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + 'a>>;
    fn delete_bot<'a>(
        &'a self,
        name: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<bool, String>> + Send + 'a>>;
    fn save_hive<'a>(
        &'a self,
        draft: TuiHiveDraft,
        rename_from_id: Option<String>,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + 'a>>;
    fn delete_hive<'a>(
        &'a self,
        id: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<bool, String>> + Send + 'a>>;
}

/// Async bridge for listing, inspecting, and killing background processes from the TUI.
pub trait TuiTaskProvider: Send + Sync {
    fn list_tasks(&self) -> Pin<Box<dyn Future<Output = Vec<TuiTaskItem>> + Send + '_>>;
    fn kill_task(
        &self,
        id: &str,
    ) -> Pin<Box<dyn Future<Output = Result<bool, String>> + Send + '_>>;
    fn read_task_tail(
        &self,
        id: &str,
        max_bytes: usize,
    ) -> Pin<Box<dyn Future<Output = Result<String, String>> + Send + '_>>;
}

#[derive(Debug, Error)]
pub enum TuiError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("kernel error: {0}")]
    Kernel(#[from] vikram_kernel::KernelError),
    #[error("submission channel closed")]
    ChannelClosed,
}

#[derive(Clone, Debug)]
pub struct TuiConfig {
    pub session_id: String,
    pub workspace_root: PathBuf,
    pub model_label: String,
    pub provider_label: String,
    pub theme_name: String,
    pub permission_posture: TuiPermissionPosture,
    pub reasoning_mode: TuiReasoningMode,
    pub runtime_info: TuiRuntimeInfo,
    /// Per-model token prices (USD per million tokens) from `config.json`.
    pub pricing: HashMap<String, TokenPrice>,
    /// Context window size in tokens from `config.json` (default 200,000).
    pub context_window: u64,
    /// Path to the durable per-workspace tab store (`None` disables persistence).
    pub tabs_store_path: Option<PathBuf>,
}

/// RAII terminal mode guard restoring raw mode, alt screen, mouse capture, and kitty flags on drop.
struct TerminalGuard {
    keyboard_enhanced: bool,
}

impl TerminalGuard {
    fn enter() -> io::Result<Self> {
        enable_raw_mode()?;
        let mut out = stdout();
        if let Err(err) = execute!(
            out,
            EnterAlternateScreen,
            EnableMouseCapture,
            EnableBracketedPaste
        ) {
            let _ = disable_raw_mode();
            return Err(err);
        }

        // Best-effort Kitty keyboard enhancement for Shift+Enter / disambiguated Esc.
        let keyboard_enhanced = execute!(
            out,
            PushKeyboardEnhancementFlags(
                KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES
                    | KeyboardEnhancementFlags::REPORT_EVENT_TYPES
            )
        )
        .is_ok();

        Ok(Self { keyboard_enhanced })
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let mut out = stdout();
        if self.keyboard_enhanced {
            let _ = execute!(out, PopKeyboardEnhancementFlags);
        }
        let _ = execute!(
            out,
            DisableBracketedPaste,
            DisableMouseCapture,
            LeaveAlternateScreen
        );
        let _ = disable_raw_mode();
    }
}

/// Run the interactive OpenCode v2 TUI event loop until the user exits or the channel closes.
pub async fn run_tui(
    config: TuiConfig,
    submit_tx: mpsc::Sender<Submission>,
    bus: EventBus,
    belief: SharedBeliefStore,
) -> Result<(), TuiError> {
    run_tui_with_callbacks(config, submit_tx, bus, belief, None).await
}

/// Run the interactive OpenCode v2 TUI with an optional live provider/model hot-swap callback.
pub async fn run_tui_with_callbacks(
    config: TuiConfig,
    submit_tx: mpsc::Sender<Submission>,
    bus: EventBus,
    belief: SharedBeliefStore,
    on_provider_switch: Option<ProviderSwitchFn>,
) -> Result<(), TuiError> {
    run_tui_with_services(config, submit_tx, bus, belief, on_provider_switch, None).await
}

/// Run the interactive OpenCode v2 TUI with optional provider/model switch callback and task provider.
pub async fn run_tui_with_services(
    config: TuiConfig,
    submit_tx: mpsc::Sender<Submission>,
    bus: EventBus,
    belief: SharedBeliefStore,
    on_provider_switch: Option<ProviderSwitchFn>,
    task_provider: Option<Arc<dyn TuiTaskProvider>>,
) -> Result<(), TuiError> {
    run_tui_with_all_services(
        config,
        submit_tx,
        bus,
        belief,
        on_provider_switch,
        None,
        None,
        task_provider,
        None,
        None,
        None,
    )
    .await
}

/// Run the interactive TUI with provider/model switching, task manager, and bot/hive registry services.
#[allow(clippy::too_many_arguments)]
pub async fn run_tui_with_all_services(
    config: TuiConfig,
    submit_tx: mpsc::Sender<Submission>,
    bus: EventBus,
    belief: SharedBeliefStore,
    on_provider_switch: Option<ProviderSwitchFn>,
    on_permission_switch: Option<PermissionSwitchFn>,
    on_reasoning_switch: Option<ReasoningSwitchFn>,
    task_provider: Option<Arc<dyn TuiTaskProvider>>,
    entity_provider: Option<Arc<dyn TuiEntityProvider>>,
    on_provider_connect: Option<ProviderConnectFn>,
    model_provider: Option<Arc<dyn TuiModelProvider>>,
) -> Result<(), TuiError> {
    run_tui_with_full_services(
        config,
        submit_tx,
        bus,
        belief,
        on_provider_switch,
        on_permission_switch,
        on_reasoning_switch,
        task_provider,
        entity_provider,
        None,
        on_provider_connect,
        model_provider,
    )
    .await
}

/// Run the interactive TUI with an additional read-only doctor provider.
///
/// The doctor provider only supplies check results; the TUI exposes no repair action.
#[allow(clippy::too_many_arguments)]
pub async fn run_tui_with_full_services(
    config: TuiConfig,
    submit_tx: mpsc::Sender<Submission>,
    bus: EventBus,
    belief: SharedBeliefStore,
    on_provider_switch: Option<ProviderSwitchFn>,
    on_permission_switch: Option<PermissionSwitchFn>,
    on_reasoning_switch: Option<ReasoningSwitchFn>,
    task_provider: Option<Arc<dyn TuiTaskProvider>>,
    entity_provider: Option<Arc<dyn TuiEntityProvider>>,
    doctor_provider: Option<Arc<dyn TuiDoctorProvider>>,
    on_provider_connect: Option<ProviderConnectFn>,
    model_provider: Option<Arc<dyn TuiModelProvider>>,
) -> Result<(), TuiError> {
    run_tui_with_runtime_inspector_services(
        config,
        submit_tx,
        bus,
        belief,
        on_provider_switch,
        on_permission_switch,
        on_reasoning_switch,
        task_provider,
        entity_provider,
        doctor_provider,
        None,
        on_provider_connect,
        model_provider,
    )
    .await
}

/// Run the interactive TUI with an additional read-only unified runtime inspector provider.
///
/// The inspector provider supplies one snapshot covering every runtime surface;
/// the TUI exposes no mutating action inside the inspector panel.
#[allow(clippy::too_many_arguments)]
pub async fn run_tui_with_runtime_inspector_services(
    config: TuiConfig,
    submit_tx: mpsc::Sender<Submission>,
    bus: EventBus,
    belief: SharedBeliefStore,
    on_provider_switch: Option<ProviderSwitchFn>,
    on_permission_switch: Option<PermissionSwitchFn>,
    on_reasoning_switch: Option<ReasoningSwitchFn>,
    task_provider: Option<Arc<dyn TuiTaskProvider>>,
    entity_provider: Option<Arc<dyn TuiEntityProvider>>,
    doctor_provider: Option<Arc<dyn TuiDoctorProvider>>,
    inspector_provider: Option<Arc<dyn TuiRuntimeInspectorProvider>>,
    on_provider_connect: Option<ProviderConnectFn>,
    model_provider: Option<Arc<dyn TuiModelProvider>>,
) -> Result<(), TuiError> {
    let _guard = TerminalGuard::enter()?;
    // Probe Sixel/Kitty/iTerm2 capabilities AFTER entering raw mode and BEFORE creating EventStream.
    let probed_gfx = viewport_gfx::ViewportGraphics::probe_terminal();
    let backend = CrosstermBackend::new(stdout());
    let mut terminal = Terminal::new(backend)?;
    terminal.clear()?;

    run_tui_loop(
        &mut terminal,
        config,
        submit_tx,
        bus,
        belief,
        on_provider_switch,
        on_permission_switch,
        on_reasoning_switch,
        task_provider,
        entity_provider,
        doctor_provider,
        inspector_provider,
        on_provider_connect,
        model_provider,
        probed_gfx,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn run_tui_loop(
    terminal: &mut Terminal<CrosstermBackend<Stdout>>,
    config: TuiConfig,
    submit_tx: mpsc::Sender<Submission>,
    bus: EventBus,
    belief: SharedBeliefStore,
    on_provider_switch: Option<ProviderSwitchFn>,
    on_permission_switch: Option<PermissionSwitchFn>,
    on_reasoning_switch: Option<ReasoningSwitchFn>,
    task_provider: Option<Arc<dyn TuiTaskProvider>>,
    entity_provider: Option<Arc<dyn TuiEntityProvider>>,
    doctor_provider: Option<Arc<dyn TuiDoctorProvider>>,
    inspector_provider: Option<Arc<dyn TuiRuntimeInspectorProvider>>,
    on_provider_connect: Option<ProviderConnectFn>,
    model_provider: Option<Arc<dyn TuiModelProvider>>,
    probed_gfx: viewport_gfx::ViewportGraphics,
) -> Result<(), TuiError> {
    let mut state = TuiState::new(config.clone());
    state.viewport_gfx = probed_gfx;
    let mut event_rx = bus.subscribe();

    // Hydrate durable history for every open tab before entering the live loop.
    let tab_sessions: Vec<String> = state
        .tabs
        .iter()
        .map(|tab| tab.session_id.clone())
        .collect();
    let mut events_by_session = HashMap::with_capacity(tab_sessions.len());
    let mut last_seq = 0u64;
    for sid in tab_sessions {
        let events = bus.store().list_events(&sid, 0).await?;
        for ev in &events {
            last_seq = last_seq.max(ev.seq);
        }
        events_by_session.insert(sid, events);
    }
    state.hydrate_tabs_from_store_events(&events_by_session);
    if let Some(notice) = state.pending_persist_notice.take() {
        state.toasts.push(
            state::ToastLevel::Warning,
            notice,
            std::time::Instant::now(),
        );
    }
    state.apply_belief(&belief.load());

    let mut term_events = EventStream::new();
    let mut anim_tick = tokio::time::interval(Duration::from_millis(40));
    anim_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);

    let mut bus_closed = false;
    let mut dirty = true;
    // Streaming state stays pending when its presentation is budgeted out.
    let mut streaming_dirty = false;
    let mut last_draw_at = None;
    let mut mouse_enabled = state.mouse_capture_enabled;
    let (encode_tx, mut encode_rx) = mpsc::unbounded_channel::<viewport_gfx::EncodeResult>();
    let mut inflight_encode: Option<viewport_gfx::EncodeKey> = None;
    let mut media_handle: Option<media_stream::MediaStreamHandle> = None;

    loop {
        if let Some(notice) = state.pending_persist_notice.take() {
            state.toasts.push(
                state::ToastLevel::Warning,
                notice,
                std::time::Instant::now(),
            );
            dirty = true;
        }
        if let Some(req) = state.pending_media_stream.take() {
            match req {
                media_stream::MediaStreamRequest::Stop => {
                    media_handle = None;
                }
                media_stream::MediaStreamRequest::Video { source, fps } => {
                    media_handle = Some(media_stream::spawn_video_stream(source, fps));
                }
                media_stream::MediaStreamRequest::LiveDesktop { fps } => {
                    media_handle = Some(media_stream::spawn_desktop_stream(fps));
                }
            }
            dirty = true;
        }
        if let Some(handle) = media_handle.as_ref() {
            handle.set_paused(state.media_stream_paused);
        }
        if let Some(text) = state.pending_clipboard_copy.take() {
            clipboard::copy_to_clipboard(&text);
        }
        if let Some(path) = state.pending_external_open.take() {
            let cmd = if cfg!(target_os = "macos") {
                "open"
            } else {
                "xdg-open"
            };
            let _ = std::process::Command::new(cmd)
                .arg(&path)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn();
        }
        if let Some((bg_sid, op)) = state.pending_bg_submission.take() {
            let sub = state.make_submission_for_session(bg_sid, op);
            if submit_tx.send(sub).await.is_err() {
                return Err(TuiError::ChannelClosed);
            }
        }
        if state.mouse_capture_enabled != mouse_enabled {
            if state.mouse_capture_enabled {
                execute!(stdout(), EnableMouseCapture)?;
            } else {
                execute!(stdout(), DisableMouseCapture)?;
            }
            mouse_enabled = state.mouse_capture_enabled;
        }

        if let Some(vp) = &state.live_viewport {
            let size = terminal
                .size()
                .ok()
                .map(|s| (s.width, s.height))
                .unwrap_or((state.last_viewport_width, state.last_viewport_height));
            let target = if matches!(
                state.dialog,
                Some(state::DialogState::LiveViewportModal { .. })
            ) {
                render::live_viewport_modal_image_rect(size.0, size.1).map(|r| {
                    (
                        ViewportSlot::Modal,
                        r,
                        state.viewport_zoom,
                        state.viewport_pan_x,
                        state.viewport_pan_y,
                    )
                })
            } else {
                render::sidebar_viewport_image_rect(&state, size.0, size.1)
                    .map(|r| (ViewportSlot::Sidebar, r, 1u8, 50u8, 50u8))
            };
            if let Some((slot, rect, zoom, pan_x, pan_y)) = target
                && let Some(job) = state.viewport_gfx.prepare_encode_job_zoomed(
                    slot,
                    vp.frame_id,
                    rect.width,
                    rect.height,
                    zoom,
                    pan_x,
                    pan_y,
                )
                && inflight_encode != Some(job.key)
            {
                let key = job.key;
                inflight_encode = Some(key);
                let tx = encode_tx.clone();
                tokio::task::spawn_blocking(move || {
                    if let Some(res) = job.run() {
                        let _ = tx.send(res);
                    }
                });
            }
        }

        if state.needs_terminal_clear {
            state.needs_terminal_clear = false;
            terminal.clear()?;
            dirty = true;
        }

        let now = std::time::Instant::now();
        let streaming_due =
            streaming_dirty && should_draw_now(RenderEventKind::StreamingDelta, last_draw_at, now);
        // Exit is the one exception to the budget: never discard the final
        // streaming state merely because the budget window is still open.
        let final_flush = state.should_quit && streaming_dirty;
        if dirty || streaming_due || final_flush {
            terminal.draw(|frame| render::render_tui(frame, &state))?;
            dirty = false;
            streaming_dirty = false;
            last_draw_at = Some(std::time::Instant::now());
        }

        if state.should_quit {
            break;
        }

        let (media_rx_opt, media_status_opt) = match media_handle.as_mut() {
            Some(h) => (Some(&mut h.rx), Some(&mut h.status_rx)),
            None => (None, None),
        };
        let mut clear_media_handle = false;

        tokio::select! {
            maybe_term = term_events.next() => {
                let Some(Ok(term_ev)) = maybe_term else {
                    // Route EOF through the normal exit path so pending streaming
                    // state is flushed before the loop terminates.
                    state.should_quit = true;
                    continue;
                };
                let size = terminal.size().ok();
                let width = size.map(|s| s.width).unwrap_or(100);
                let height = size.map(|s| s.height).unwrap_or(32);
                state.last_viewport_width = width;
                state.last_viewport_height = height;
                let ops = match term_ev {
                    CrosstermEvent::Key(key) => {
                        dirty = true;
                        state.handle_key(key, width)
                    }
                    CrosstermEvent::Paste(text) => {
                        state.handle_paste(&text);
                        dirty = true;
                        Vec::new()
                    }
                    CrosstermEvent::Mouse(mouse) => {
                        if state.handle_mouse_with_size(mouse, width, height) {
                            dirty = true;
                        }
                        Vec::new()
                    }
                    CrosstermEvent::Resize(w, h) => {
                        state.last_viewport_width = w;
                        state.last_viewport_height = h;
                        dirty = true;
                        Vec::new()
                    }
                    CrosstermEvent::FocusGained | CrosstermEvent::FocusLost => Vec::new(),
                };

                if let Some((pid, model_opt)) = state.pending_provider_switch.take() {
                    // Variant is retained for diagnostics until the switch is consumed; it is
                    // not applied by the runtime (no per-request variant mechanism).
                    state.pending_model_variant = None;
                    let outcome = match &on_provider_switch {
                        Some(cb) => cb(&pid, model_opt.as_deref()),
                        None => Err("live provider switching not wired in this session".to_owned()),
                    };
                    state.apply_provider_switch_result(outcome);
                    dirty = true;
                }
                if !ops.is_empty() && dispatch_ops(&mut state, &submit_tx, ops).await.is_err() {
                    return Err(TuiError::ChannelClosed);
                }
                let mouse_ops = state.drain_mouse_ops();
                if !mouse_ops.is_empty()
                    && dispatch_ops(&mut state, &submit_tx, mouse_ops)
                        .await
                        .is_err()
                {
                    return Err(TuiError::ChannelClosed);
                }
                if let Some(resume_sid) = state.pending_resume_session.take() {
                    let events = bus.store().list_events(&resume_sid, 0).await?;
                    state.resume_session_from_events(&resume_sid, &events);
                    state.apply_belief(&belief.load());
                    dirty = true;
                }
                if let Some((pid, key)) = state.pending_provider_connect.take() {
                    let outcome = match &on_provider_connect {
                        Some(cb) => cb(&pid, &key),
                        None => Err("provider connect not wired in this session".to_owned()),
                    };
                    state.apply_provider_connect_result(outcome);
                    dirty = true;
                }
                if let Some(pid) = state.pending_model_fetch.take()
                    && process_pending_model_fetch(&mut state, model_provider.as_deref(), &pid)
                        .await
                {
                    dirty = true;
                }
                if let Some(posture) = state.pending_permission_switch.take() {
                    let outcome = match &on_permission_switch {
                        Some(cb) => cb(posture),
                        None => Err("permission switching not wired in this session".to_owned()),
                    };
                    state.apply_permission_switch_result(posture, outcome);
                    dirty = true;
                }
                if let Some(mode) = state.pending_reasoning_switch.take() {
                    let outcome = match &on_reasoning_switch {
                        Some(cb) => cb(mode),
                        None => Err("thinking switching not wired in this session".to_owned()),
                    };
                    state.apply_reasoning_switch_result(mode, outcome);
                    dirty = true;
                }
                if process_pending_entity_ops(&mut state, entity_provider.as_deref()).await {
                    dirty = true;
                }
                if process_pending_store_ops(&mut state, bus.store()).await? {
                    dirty = true;
                }
                if process_pending_task_op(&mut state, task_provider.as_deref()).await {
                    dirty = true;
                }
                if process_pending_doctor_op(&mut state, doctor_provider.as_deref()).await {
                    dirty = true;
                }
                if process_pending_runtime_inspector_op(
                    &mut state,
                    inspector_provider.as_deref(),
                )
                .await
                {
                    dirty = true;
                }
            }
            bus_res = event_rx.recv(), if !bus_closed => {
                match bus_res {
                    Ok(ev) => {
                        let mut saw_belief = matches!(ev.msg, vikram_kernel::EventMsg::BeliefUpdated { .. });
                        let mut render_kind = RenderEventKind::StreamingDelta;
                        let mut applied_event = false;
                        let mut active_turn_finished = false;
                        if ev.seq > last_seq {
                            last_seq = ev.seq;
                            applied_event = true;
                            render_kind = render_kind.merge(render_event_kind(&ev.msg));
                            if ev.session_id == state.session_id
                                && matches!(&ev.msg, EventMsg::TurnFinished { .. })
                            {
                                active_turn_finished = true;
                            }
                            state.apply_event(&ev);
                        }
                        for _ in 0..MAX_EVENT_COALESCE_BATCH {
                            match event_rx.try_recv() {
                                Ok(more) => {
                                    if matches!(more.msg, vikram_kernel::EventMsg::BeliefUpdated { .. }) {
                                        saw_belief = true;
                                    }
                                    if more.seq > last_seq {
                                        last_seq = more.seq;
                                        applied_event = true;
                                        render_kind = render_kind.merge(render_event_kind(&more.msg));
                                        if more.session_id == state.session_id
                                            && matches!(&more.msg, EventMsg::TurnFinished { .. })
                                        {
                                            active_turn_finished = true;
                                        }
                                        state.apply_event(&more);
                                    }
                                }
                                Err(_) => break,
                            }
                        }
                        if active_turn_finished {
                            let queue_ops = state.take_ready_queue_ops();
                            if !queue_ops.is_empty() {
                                if dispatch_ops(&mut state, &submit_tx, queue_ops).await.is_err() {
                                    return Err(TuiError::ChannelClosed);
                                }
                                dirty = true;
                            }
                        }
                        if saw_belief {
                            state.apply_belief(&belief.load());
                            render_kind = RenderEventKind::Urgent;
                        }
                        let entity_changed =
                            process_pending_entity_ops(&mut state, entity_provider.as_deref()).await;
                        let store_changed = process_pending_store_ops(&mut state, bus.store()).await?;
                        let task_changed = process_pending_task_op(&mut state, task_provider.as_deref()).await;
                        let doctor_changed =
                            process_pending_doctor_op(&mut state, doctor_provider.as_deref()).await;
                        let inspector_changed = process_pending_runtime_inspector_op(
                            &mut state,
                            inspector_provider.as_deref(),
                        )
                        .await;
                        if entity_changed
                            || store_changed
                            || task_changed
                            || doctor_changed
                            || inspector_changed
                        {
                            // Store/task work can open or change a dialog, so it is
                            // urgent even when the triggering kernel event was a delta.
                            render_kind = RenderEventKind::Urgent;
                        }
                        if applied_event
                            || saw_belief
                            || entity_changed
                            || store_changed
                            || task_changed
                            || doctor_changed
                            || inspector_changed
                        {
                            if should_draw_now(
                                render_kind,
                                last_draw_at,
                                std::time::Instant::now(),
                            ) {
                                dirty = true;
                            } else {
                                // Keep the state pending; the trailing deadline
                                // below guarantees it is not stranded.
                                streaming_dirty = true;
                            }
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        state.apply_belief(&belief.load());
                        dirty = true;
                    }
                    Err(broadcast::error::RecvError::Closed) => {
                        bus_closed = true;
                    }
                }
            }
            // Wake at the streaming budget deadline so a suppressed frame is
            // always presented, even if no further kernel event arrives.
            _ = async {
                let deadline = last_draw_at
                    .map(|last_draw_at| last_draw_at + STREAM_RENDER_BUDGET)
                    .unwrap_or_else(std::time::Instant::now);
                tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)).await;
            }, if streaming_dirty => {}
            _ = anim_tick.tick() => {
                let snap = belief.load();
                if snap.version != state.belief_version {
                    state.apply_belief(&snap);
                    dirty = true;
                }
                if state.tick_40ms() {
                    dirty = true;
                }
            }
            Some(encoded) = encode_rx.recv() => {
                if inflight_encode == Some(encoded.key) {
                    inflight_encode = None;
                }
                state.viewport_gfx.store_encoded(encoded);
                dirty = true;
            }
            maybe_stream_frame = async {
                match media_rx_opt {
                    Some(rx) => {
                        if rx.changed().await.is_ok() {
                            rx.borrow_and_update().clone()
                        } else {
                            None
                        }
                    }
                    None => std::future::pending().await,
                }
            } => {
                if let Some(frame) = maybe_stream_frame {
                    state.apply_stream_frame(&frame);
                    dirty = true;
                } else {
                    clear_media_handle = true;
                }
            }
            maybe_stream_status = async {
                match media_status_opt {
                    Some(st) => st.recv().await,
                    None => std::future::pending().await,
                }
            } => {
                if let Some(msg) = maybe_stream_status {
                    state.toasts.push(state::ToastLevel::Info, msg, std::time::Instant::now());
                    dirty = true;
                }
            }
        }
        if clear_media_handle {
            media_handle = None;
            state.media_stream_active = false;
            dirty = true;
        }
    }

    Ok(())
}

async fn process_pending_store_ops(
    state: &mut TuiState,
    store: &KernelStore,
) -> Result<bool, TuiError> {
    let mut changed = false;

    if state.pending_registry_refresh {
        state.pending_registry_refresh = false;
        if refresh_registry_from_store(state, store).await? {
            changed = true;
        }
    }

    if let Some(entity) = state.pending_entity_hydrate.take() {
        let sid = state
            .tabs
            .iter()
            .find(|t| t.entity == entity)
            .map(|t| t.session_id.clone())
            .unwrap_or_else(|| entity.session_id());
        let events = store.list_events(&sid, 0).await?;
        state.hydrate_entity_from_events(&entity, &events);
        changed = true;
    }

    if state.pending_diff_refresh {
        state.pending_diff_refresh = false;
        let ws = state.workspace_root.clone();
        let (title, lines) = tokio::task::spawn_blocking(move || load_workspace_diff(&ws))
            .await
            .unwrap_or_else(|e| {
                (
                    "Git Diff".to_owned(),
                    vec![format!("Failed loading diff: {e}")],
                )
            });
        state.dialog = Some(state::DialogState::DiffViewer {
            title,
            lines,
            scroll: 0,
        });
        changed = true;
    }

    if state.pending_checkpoints_refresh {
        state.pending_checkpoints_refresh = false;
        open_checkpoint_picker_from_store(state, store).await?;
        changed = true;
    }

    if let Some(ckpt_id) = state.pending_checkpoint_restore.take() {
        restore_checkpoint_from_store(state, store, &ckpt_id).await?;
        changed = true;
    }

    if state.pending_usage_refresh {
        state.pending_usage_refresh = false;
        push_usage_summary_from_store(state, store).await?;
        changed = true;
    }

    if state.pending_tickets_refresh {
        state.pending_tickets_refresh = false;
        push_tickets_summary_from_store(state, store).await?;
        changed = true;
    }

    if let Some(op) = state.pending_approvals_op.take() {
        process_approvals_op_from_store(state, store, op).await?;
        changed = true;
    }

    if let Some(query) = state.pending_memory_query.take() {
        push_memory_summary_from_workspace(state, &query).await;
        changed = true;
    }

    if state.pending_dream_refresh {
        state.pending_dream_refresh = false;
        push_dream_status_from_store(state, store).await?;
        changed = true;
    }

    if process_pending_hive_ops(state, store).await? {
        changed = true;
    }

    Ok(changed)
}

pub(crate) async fn process_pending_entity_ops(
    state: &mut TuiState,
    provider: Option<&dyn TuiEntityProvider>,
) -> bool {
    let mut changed = false;
    let now = std::time::Instant::now();

    if let Some((draft, rename_from)) = state.pending_bot_save.take() {
        changed = true;
        let label = draft.name.clone();
        match provider {
            Some(p) => match p.save_bot(draft, rename_from).await {
                Ok(()) => {
                    state.toasts.push(
                        state::ToastLevel::Success,
                        format!("Saved bot `{label}`"),
                        now,
                    );
                    state.pending_registry_refresh = true;
                }
                Err(err) => {
                    state.toasts.push(
                        state::ToastLevel::Error,
                        format!("Bot save failed: {err}"),
                        now,
                    );
                }
            },
            None => {
                state.toasts.push(
                    state::ToastLevel::Warning,
                    "Bot registry is not wired in this session".to_owned(),
                    now,
                );
            }
        }
    }

    if let Some(name) = state.pending_bot_delete.take() {
        changed = true;
        match provider {
            Some(p) => match p.delete_bot(&name).await {
                Ok(true) => {
                    state.toasts.push(
                        state::ToastLevel::Success,
                        format!("Deleted bot `{name}`"),
                        now,
                    );
                    state.pending_registry_refresh = true;
                }
                Ok(false) => {
                    state.toasts.push(
                        state::ToastLevel::Warning,
                        format!("Bot `{name}` not found"),
                        now,
                    );
                }
                Err(err) => {
                    state.toasts.push(
                        state::ToastLevel::Error,
                        format!("Bot delete failed: {err}"),
                        now,
                    );
                }
            },
            None => {
                state.toasts.push(
                    state::ToastLevel::Warning,
                    "Bot registry is not wired in this session".to_owned(),
                    now,
                );
            }
        }
    }

    if let Some((draft, rename_from_id)) = state.pending_hive_save.take() {
        changed = true;
        let label = draft.name.clone();
        match provider {
            Some(p) => match p.save_hive(draft, rename_from_id).await {
                Ok(()) => {
                    state.toasts.push(
                        state::ToastLevel::Success,
                        format!("Saved hive `{label}`"),
                        now,
                    );
                    state.pending_registry_refresh = true;
                }
                Err(err) => {
                    state.toasts.push(
                        state::ToastLevel::Error,
                        format!("Hive save failed: {err}"),
                        now,
                    );
                }
            },
            None => {
                state.toasts.push(
                    state::ToastLevel::Warning,
                    "Hive registry is not wired in this session".to_owned(),
                    now,
                );
            }
        }
    }

    if let Some(id) = state.pending_hive_delete.take() {
        changed = true;
        match provider {
            Some(p) => match p.delete_hive(&id).await {
                Ok(true) => {
                    state.toasts.push(
                        state::ToastLevel::Success,
                        format!("Deleted hive `{id}`"),
                        now,
                    );
                    state.pending_registry_refresh = true;
                }
                Ok(false) => {
                    state.toasts.push(
                        state::ToastLevel::Warning,
                        format!("Hive `{id}` not found"),
                        now,
                    );
                }
                Err(err) => {
                    state.toasts.push(
                        state::ToastLevel::Error,
                        format!("Hive delete failed: {err}"),
                        now,
                    );
                }
            },
            None => {
                state.toasts.push(
                    state::ToastLevel::Warning,
                    "Hive registry is not wired in this session".to_owned(),
                    now,
                );
            }
        }
    }

    changed
}

pub(crate) async fn process_pending_task_op(
    state: &mut TuiState,
    task_provider: Option<&dyn TuiTaskProvider>,
) -> bool {
    let Some(op) = state.pending_task_op.take() else {
        return false;
    };

    let Some(provider) = task_provider else {
        state.dialog = None;
        state.push_notice(
            "Background task manager not wired in this session".to_owned(),
            false,
        );
        return true;
    };

    let now = std::time::Instant::now();
    match op {
        PendingTaskOp::ListAndOpen => {
            let items = provider.list_tasks().await;
            state.dialog = Some(state::DialogState::TaskManager { items, selected: 0 });
        }
        PendingTaskOp::Refresh => {
            let prev_selected = match &state.dialog {
                Some(state::DialogState::TaskManager { selected, .. }) => *selected,
                _ => 0,
            };
            let items = provider.list_tasks().await;
            let selected = if items.is_empty() {
                0
            } else {
                prev_selected.min(items.len() - 1)
            };
            state.dialog = Some(state::DialogState::TaskManager { items, selected });
        }
        PendingTaskOp::Kill(id) => {
            let had_dialog = matches!(state.dialog, Some(state::DialogState::TaskManager { .. }));
            match provider.kill_task(&id).await {
                Ok(true) => {
                    let msg = format!("Killed background task {id}");
                    state
                        .toasts
                        .push(state::ToastLevel::Success, msg.clone(), now);
                    if !had_dialog {
                        state.push_notice(msg, false);
                    }
                }
                Ok(false) => {
                    let msg = format!("Background task `{id}` is not running or not found");
                    state
                        .toasts
                        .push(state::ToastLevel::Warning, msg.clone(), now);
                    if !had_dialog {
                        state.push_notice(msg, false);
                    }
                }
                Err(err) => {
                    let msg = format!("Failed killing `{id}`: {err}");
                    state
                        .toasts
                        .push(state::ToastLevel::Error, msg.clone(), now);
                    if !had_dialog {
                        state.push_notice(msg, true);
                    }
                }
            }
            if let Some(state::DialogState::TaskManager { selected, .. }) = state.dialog {
                let items = provider.list_tasks().await;
                let clamped = if items.is_empty() {
                    0
                } else {
                    selected.min(items.len() - 1)
                };
                state.dialog = Some(state::DialogState::TaskManager {
                    items,
                    selected: clamped,
                });
            }
        }
        PendingTaskOp::InspectTail(id) => {
            const TAIL_MAX_BYTES: usize = 8192;
            match provider.read_task_tail(&id, TAIL_MAX_BYTES).await {
                Ok(output) => {
                    let body = if output.trim().is_empty() {
                        format!("Task {id}: (no output)")
                    } else {
                        format!("Task {id} output:\n{output}")
                    };
                    state.push_notice(body, false);
                }
                Err(err) => {
                    state.push_notice(format!("Failed reading task `{id}`: {err}"), true);
                }
            }
        }
    }

    true
}

pub(crate) async fn process_pending_model_fetch(
    state: &mut TuiState,
    model_provider: Option<&dyn TuiModelProvider>,
    provider_id: &str,
) -> bool {
    let Some(provider) = model_provider else {
        state.apply_model_fetch_result(Err("model list unavailable".to_owned()));
        return true;
    };
    let result = provider.models(provider_id).await;
    state.apply_model_fetch_result(result);
    true
}

pub(crate) async fn process_pending_doctor_op(
    state: &mut TuiState,
    doctor_provider: Option<&dyn TuiDoctorProvider>,
) -> bool {
    let Some(op) = state.pending_doctor_op.take() else {
        return false;
    };

    match op {
        state::PendingDoctorOp::Load => {
            let Some(provider) = doctor_provider else {
                state.set_doctor_panel(
                    Vec::new(),
                    Some(state::DoctorPanelNote::Unavailable(
                        "doctor data unavailable".to_owned(),
                    )),
                );
                return true;
            };
            match provider.doctor_checks().await {
                Ok(checks) => {
                    state.set_doctor_panel(checks, None);
                }
                Err(err) => {
                    state.set_doctor_panel(
                        Vec::new(),
                        Some(state::DoctorPanelNote::Unavailable(format!(
                            "doctor data unavailable: {err}"
                        ))),
                    );
                }
            }
        }
    }

    true
}

pub(crate) async fn process_pending_runtime_inspector_op(
    state: &mut TuiState,
    inspector_provider: Option<&dyn TuiRuntimeInspectorProvider>,
) -> bool {
    let Some(op) = state.pending_runtime_inspector_op.take() else {
        return false;
    };

    match op {
        state::PendingRuntimeInspectorOp::Load => {
            let Some(provider) = inspector_provider else {
                state.set_runtime_inspector_panel(
                    Vec::new(),
                    Some(state::RuntimeInspectorNote::Unavailable(
                        "runtime inspector data unavailable".to_owned(),
                    )),
                );
                return true;
            };
            match provider.runtime_inspector_snapshot().await {
                Ok(snapshot) => {
                    state.set_runtime_inspector_panel(snapshot.entries, None);
                }
                Err(err) => {
                    state.set_runtime_inspector_panel(
                        Vec::new(),
                        Some(state::RuntimeInspectorNote::Unavailable(format!(
                            "runtime inspector data unavailable: {err}"
                        ))),
                    );
                }
            }
        }
    }

    true
}

const MAX_DIFF_LINES: usize = 2000;

pub(crate) fn load_workspace_diff(workspace_root: &std::path::Path) -> (String, Vec<String>) {
    let status_out = match std::process::Command::new("git")
        .args(["status", "--short"])
        .current_dir(workspace_root)
        .output()
    {
        Ok(out) if out.status.success() => out,
        _ => {
            return (
                "Git Diff".to_owned(),
                vec!["Not a git repository (or git unavailable).".to_owned()],
            );
        }
    };

    let status_lines: Vec<String> = String::from_utf8_lossy(&status_out.stdout)
        .lines()
        .map(str::to_owned)
        .filter(|l| !l.trim().is_empty())
        .collect();

    let mut diff_text = std::process::Command::new("git")
        .args(["diff"])
        .current_dir(workspace_root)
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default();

    let mut staged = false;
    if diff_text.trim().is_empty() {
        let cached = std::process::Command::new("git")
            .args(["diff", "--cached"])
            .current_dir(workspace_root)
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
            .unwrap_or_default();
        if !cached.trim().is_empty() {
            diff_text = cached;
            staged = true;
        }
    }

    let mut lines = Vec::new();
    if !status_lines.is_empty() {
        lines.extend(status_lines);
        if !diff_text.trim().is_empty() {
            lines.push(String::new());
        }
    }
    if !diff_text.trim().is_empty() {
        lines.extend(diff_text.lines().map(str::to_owned));
    }

    if lines.len() > MAX_DIFF_LINES {
        lines.truncate(MAX_DIFF_LINES - 1);
        lines.push(format!("... (diff truncated at {MAX_DIFF_LINES} lines)"));
    }

    let title = if staged {
        "Git Diff (staged)".to_owned()
    } else {
        "Git Diff".to_owned()
    };
    (title, lines)
}

pub(crate) async fn open_checkpoint_picker_from_store(
    state: &mut TuiState,
    store: &KernelStore,
) -> Result<(), TuiError> {
    let tuples = store
        .query_tuples("checkpoints", Some("file_snapshot"), 0)
        .await?;
    let mut items: Vec<TuiCheckpointItem> = tuples
        .into_iter()
        .filter_map(|t| {
            let path = t.payload.get("path")?.as_str()?.to_owned();
            let id = t
                .payload
                .get("id")
                .and_then(|v| v.as_str())
                .unwrap_or(&t.id)
                .to_owned();
            let action = t
                .payload
                .get("action")
                .and_then(|v| v.as_str())
                .unwrap_or("edit")
                .to_owned();
            let byte_len = t
                .payload
                .get("byte_len")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            let existed_before = t
                .payload
                .get("existed_before")
                .and_then(|v| v.as_bool())
                .unwrap_or(true);
            let cas_uri = t
                .payload
                .get("cas_uri")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            let created_ms = t
                .payload
                .get("created_ms")
                .and_then(|v| v.as_u64())
                .unwrap_or(t.created_ms);
            Some(TuiCheckpointItem {
                id,
                action,
                path,
                byte_len,
                existed_before,
                cas_uri,
                created_ms,
            })
        })
        .collect();

    items.sort_by(|a, b| {
        b.created_ms
            .cmp(&a.created_ms)
            .then_with(|| b.id.cmp(&a.id))
    });
    items.truncate(30);

    if items.is_empty() {
        state.push_notice("No file checkpoints recorded yet".to_owned(), false);
    } else {
        state.dialog = Some(state::DialogState::CheckpointPicker { items, selected: 0 });
    }
    Ok(())
}

fn resolve_safe_checkpoint_path(
    workspace_root: &std::path::Path,
    rel_path: &str,
) -> Result<PathBuf, String> {
    use std::path::{Component, Path};

    if rel_path.is_empty() || rel_path.contains('\0') {
        return Err("invalid checkpoint path".to_owned());
    }
    let p = Path::new(rel_path);
    if p.is_absolute() {
        return Err(format!("refusing absolute checkpoint path `{rel_path}`"));
    }

    let mut clean_parts: Vec<String> = Vec::new();
    for comp in p.components() {
        match comp {
            Component::Normal(seg) => {
                let s = seg.to_string_lossy();
                if !s.is_empty() {
                    clean_parts.push(s.into_owned());
                }
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(format!("refusing unsafe checkpoint path `{rel_path}`"));
            }
        }
    }
    if clean_parts.is_empty() {
        return Err("invalid empty checkpoint path".to_owned());
    }
    for part in &clean_parts {
        let lower = part.to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            ".git" | ".ssh" | ".aws" | ".gnupg" | ".kube" | ".vikram" | ".env"
        ) || lower.starts_with(".env.")
        {
            return Err(format!("refusing protected checkpoint path `{rel_path}`"));
        }
    }

    let ws_canon = std::fs::canonicalize(workspace_root)
        .map_err(|e| format!("workspace root invalid: {e}"))?;
    let target = workspace_root.join(p);
    let mut probe = target.as_path();
    while !probe.exists() {
        let Some(parent) = probe.parent() else {
            break;
        };
        probe = parent;
    }
    if probe.exists() {
        let canon_probe = std::fs::canonicalize(probe)
            .map_err(|e| format!("failed resolving `{rel_path}`: {e}"))?;
        if !canon_probe.starts_with(&ws_canon) {
            return Err(format!("checkpoint path `{rel_path}` escapes workspace"));
        }
    }
    Ok(target)
}

fn atomic_write_sync(target: &std::path::Path, bytes: &[u8], seq: u64) -> Result<(), String> {
    use std::io::Write;

    let parent = target
        .parent()
        .ok_or_else(|| format!("path `{}` has no parent directory", target.display()))?;
    if !parent.exists() {
        std::fs::create_dir_all(parent).map_err(|e| format!("create_dir_all failed: {e}"))?;
    }
    let file_name = target
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("file");
    let tmp_path = parent.join(format!(
        ".{file_name}.vikram-undo-{}-{}-{seq}",
        std::process::id(),
        vikram_kernel::now_ms()
    ));

    let write_res: Result<(), String> = (|| {
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)
            .map_err(|e| format!("open temp file failed: {e}"))?;
        f.write_all(bytes)
            .map_err(|e| format!("write temp file failed: {e}"))?;
        f.sync_all()
            .map_err(|e| format!("sync temp file failed: {e}"))?;
        drop(f);
        std::fs::rename(&tmp_path, target).map_err(|e| format!("atomic rename failed: {e}"))?;
        Ok(())
    })();

    if write_res.is_err() {
        let _ = std::fs::remove_file(&tmp_path);
    }
    write_res
}

pub(crate) async fn restore_checkpoint_from_store(
    state: &mut TuiState,
    store: &KernelStore,
    ckpt_id: &str,
) -> Result<(), TuiError> {
    let now = std::time::Instant::now();
    let tuples = store
        .query_tuples("checkpoints", Some("file_snapshot"), 0)
        .await?;
    let Some(tuple) = tuples
        .into_iter()
        .find(|t| t.id == ckpt_id || t.payload.get("id").and_then(|v| v.as_str()) == Some(ckpt_id))
    else {
        state.toasts.push(
            state::ToastLevel::Error,
            format!("Checkpoint `{ckpt_id}` not found"),
            now,
        );
        return Ok(());
    };

    let Some(rel_path) = tuple.payload.get("path").and_then(|v| v.as_str()) else {
        state.toasts.push(
            state::ToastLevel::Error,
            format!("Checkpoint `{ckpt_id}` missing path"),
            now,
        );
        return Ok(());
    };
    let existed_before = tuple
        .payload
        .get("existed_before")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    let cas_uri = tuple
        .payload
        .get("cas_uri")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    let target = match resolve_safe_checkpoint_path(&state.workspace_root, rel_path) {
        Ok(path) => path,
        Err(err) => {
            state.toasts.push(state::ToastLevel::Error, err, now);
            return Ok(());
        }
    };

    if existed_before {
        let Some(uri) = cas_uri else {
            state.toasts.push(
                state::ToastLevel::Error,
                format!("Checkpoint `{ckpt_id}` missing CAS URI"),
                now,
            );
            return Ok(());
        };
        let Some(bytes) = store.get_artifact(&uri).await? else {
            state.toasts.push(
                state::ToastLevel::Error,
                format!("Artifact `{uri}` not found"),
                now,
            );
            return Ok(());
        };
        let seq = state.next_sub_seq;
        state.next_sub_seq = state.next_sub_seq.saturating_add(1);
        let write_target = target.clone();
        let res =
            tokio::task::spawn_blocking(move || atomic_write_sync(&write_target, &bytes, seq))
                .await
                .map_err(|e| TuiError::Io(std::io::Error::other(e)))?;
        if let Err(err) = res {
            state.toasts.push(
                state::ToastLevel::Error,
                format!("Restore failed: {err}"),
                now,
            );
            return Ok(());
        }
    } else {
        let remove_target = target.clone();
        let rel_copy = rel_path.to_owned();
        let remove_res: Result<(), String> = tokio::task::spawn_blocking(move || {
            match std::fs::symlink_metadata(&remove_target) {
                Ok(meta) => {
                    if meta.is_dir() {
                        return Err(format!("Cannot remove directory `{rel_copy}`"));
                    }
                    std::fs::remove_file(&remove_target)
                        .map_err(|e| format!("Failed removing `{rel_copy}`: {e}"))?;
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => {
                    return Err(format!("Failed inspecting `{rel_copy}`: {err}"));
                }
            }
            Ok(())
        })
        .await
        .map_err(|e| TuiError::Io(std::io::Error::other(e)))?;
        if let Err(err) = remove_res {
            state.toasts.push(state::ToastLevel::Error, err, now);
            return Ok(());
        }
    }

    state.dialog = None;
    state.prompt.reload_workspace_files(&state.workspace_root);
    state.toasts.push(
        state::ToastLevel::Success,
        format!("Restored {rel_path}"),
        now,
    );
    Ok(())
}

pub(crate) async fn push_usage_summary_from_store(
    state: &mut TuiState,
    store: &KernelStore,
) -> Result<(), TuiError> {
    let sessions = store.list_sessions(25).await?;
    let mut total_usage = TokenUsage::default();
    let mut total_turns = 0usize;
    let mut per_session: Vec<(String, usize, TokenUsage)> = Vec::new();

    for summary in &sessions {
        let events = store.list_events(&summary.session_id, 0).await?;
        let mut ses_usage = TokenUsage::default();
        let mut ses_turns = 0usize;
        for ev in &events {
            if let EventMsg::TurnFinished { usage, .. } = &ev.msg {
                ses_usage = ses_usage.saturating_add(usage);
                ses_turns += 1;
            }
        }
        if ses_turns > 0 {
            total_usage = total_usage.saturating_add(&ses_usage);
            total_turns += ses_turns;
            per_session.push((summary.session_id.clone(), ses_turns, ses_usage));
        }
    }

    let format_cost = |cost: Option<f64>| match cost {
        Some(cost) => format!("${cost:.4}"),
        None => "unpriced".to_owned(),
    };
    let active_cost = format_cost(estimate_cost_usd(
        &state.pricing,
        &state.model_label,
        &state.usage,
    ));
    let total_cost = format_cost(estimate_cost_usd(
        &state.pricing,
        &state.model_label,
        &total_usage,
    ));

    let mut items = vec![
        state::ActionPaletteItem {
            label: "Active session".to_owned(),
            detail: format!(
                "in={} out={} rsn={} cache_r={} cache={:.1}% total={} est={}",
                state.usage.input_tokens,
                state.usage.output_tokens,
                state.usage.reasoning_tokens,
                state.usage.cache_read_tokens,
                state.usage.cache_read_rate_pct(),
                state.usage.total_tokens(),
                active_cost
            ),
            action: state::PaletteAction::Close,
        },
        state::ActionPaletteItem {
            label: format!("Recent total · {} session(s)", sessions.len()),
            detail: format!(
                "{} turn(s) · in={} out={} rsn={} cache={:.1}% total={} est={}",
                total_turns,
                total_usage.input_tokens,
                total_usage.output_tokens,
                total_usage.reasoning_tokens,
                total_usage.cache_read_rate_pct(),
                total_usage.total_tokens(),
                total_cost
            ),
            action: state::PaletteAction::Close,
        },
    ];

    for (sid, turns, u) in per_session.iter().take(8) {
        let cost = format_cost(estimate_cost_usd(&state.pricing, &state.model_label, u));
        items.push(state::ActionPaletteItem {
            label: sid.clone(),
            detail: format!(
                "{turns}t · in={} out={} rsn={} total={} est={}",
                u.input_tokens,
                u.output_tokens,
                u.reasoning_tokens,
                u.total_tokens(),
                cost
            ),
            action: state::PaletteAction::Close,
        });
    }

    state.open_action_palette(
        "Token Usage",
        "type to filter · enter close · esc close",
        "No token usage recorded yet.",
        items,
        true,
    );
    Ok(())
}

pub(crate) async fn push_dream_status_from_store(
    state: &mut TuiState,
    store: &KernelStore,
) -> Result<(), TuiError> {
    let sessions = store.list_sessions(100).await?;
    let (memory_lines, compiled_skills) = state.dream_workspace_status();

    let mut items = vec![
        state::ActionPaletteItem {
            label: "Recorded episodes".to_owned(),
            detail: format!("{} session(s) in kernel store", sessions.len()),
            action: state::PaletteAction::Close,
        },
        state::ActionPaletteItem {
            label: "Consolidated memory".to_owned(),
            detail: match memory_lines {
                Some(lines) => format!("MEMORY.md ({lines} lines)"),
                None => "Not yet consolidated (.vikram/memory/MEMORY.md missing)".to_owned(),
            },
            action: state::PaletteAction::Close,
        },
        state::ActionPaletteItem {
            label: "Compiled skills".to_owned(),
            detail: if compiled_skills.is_empty() {
                "0 compiled skills".to_owned()
            } else {
                format!(
                    "{} skill(s): {}",
                    compiled_skills.len(),
                    compiled_skills.join(", ")
                )
            },
            action: state::PaletteAction::Close,
        },
    ];

    for skill in &compiled_skills {
        items.push(state::ActionPaletteItem {
            label: skill.clone(),
            detail: format!("compiled skill (.vikram/memory/skills/{skill}/SKILL.md)"),
            action: state::PaletteAction::Close,
        });
    }

    state.open_action_palette(
        "Dreamer Consolidation Status",
        "type to filter · enter close · esc close",
        "No Dreamer status recorded yet.",
        items,
        true,
    );
    Ok(())
}

pub(crate) async fn process_approvals_op_from_store(
    state: &mut TuiState,
    store: &KernelStore,
    op: PendingApprovalsOp,
) -> Result<(), TuiError> {
    let tuples = store
        .query_tuples("approval_rules", None, vikram_kernel::now_ms())
        .await?;

    match op {
        PendingApprovalsOp::List => {
            if tuples.is_empty() {
                state.push_notice("No permanent tool approvals recorded.".to_owned(), false);
                return Ok(());
            }
            let items: Vec<state::ActionPaletteItem> = tuples
                .iter()
                .map(|t| {
                    let tool = t
                        .payload
                        .get("tool")
                        .and_then(|v| v.as_str())
                        .unwrap_or_else(|| t.id.strip_prefix("approval_rule:").unwrap_or(&t.id))
                        .to_owned();
                    let detail = match t.payload.get("preview").and_then(|v| v.as_str()) {
                        Some(preview) => format!("{preview} · {}", t.id),
                        None => t.id.clone(),
                    };
                    state::ActionPaletteItem {
                        label: tool.clone(),
                        detail,
                        action: state::PaletteAction::RevokeApproval(tool),
                    }
                })
                .collect();
            state.open_action_palette(
                "Permanent Tool Approvals",
                "enter revoke selected · type to filter · esc close",
                "No permanent tool approvals recorded.",
                items,
                true,
            );
        }
        PendingApprovalsOp::Clear => {
            if tuples.is_empty() {
                state.push_notice("No permanent tool approvals to clear.".to_owned(), false);
                return Ok(());
            }
            let count = tuples.len();
            for mut t in tuples {
                t.expires_ms = 0;
                store.put_tuple(t).await?;
            }
            state.push_notice(
                format!("Cleared {count} permanent tool approval(s)."),
                false,
            );
        }
        PendingApprovalsOp::Revoke(tool) => {
            let expected_id = format!("approval_rule:{tool}");
            let mut revoked = 0usize;
            for mut t in tuples {
                let matches_tool =
                    t.payload.get("tool").and_then(|v| v.as_str()) == Some(tool.as_str());
                if matches_tool || t.id == expected_id || t.id == tool {
                    t.expires_ms = 0;
                    store.put_tuple(t).await?;
                    revoked += 1;
                }
            }
            if revoked == 0 {
                state.push_notice(format!("No permanent approval found for `{tool}`."), false);
            } else {
                state.push_notice(
                    format!("Revoked permanent approval for `{tool}` ({revoked} rule(s))."),
                    false,
                );
            }
        }
    }
    Ok(())
}

fn collect_memory_markdown_files(
    root: &std::path::Path,
    dir: &std::path::Path,
    out: &mut Vec<(String, String)>,
) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        if name.to_str() == Some(".git") {
            continue;
        }
        if path.is_dir() {
            collect_memory_markdown_files(root, &path, out);
        } else if path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("md"))
            && let Ok(content) = std::fs::read_to_string(&path)
        {
            let rel = path
                .strip_prefix(root)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            out.push((rel, content));
        }
    }
}

pub(crate) async fn push_memory_summary_from_workspace(state: &mut TuiState, query: &str) {
    let mem_dir = state.workspace_root.join(".vikram").join("memory");
    let query_owned = query.trim().to_owned();
    let files = tokio::task::spawn_blocking(move || {
        let mut found = Vec::new();
        if mem_dir.is_dir() {
            collect_memory_markdown_files(&mem_dir, &mem_dir, &mut found);
            found.sort_by(|a, b| a.0.cmp(&b.0));
        }
        found
    })
    .await
    .unwrap_or_default();

    if files.is_empty() {
        state.push_notice(
            "Memory is empty (no .md files in .vikram/memory/).".to_owned(),
            false,
        );
        return;
    }

    if query_owned.is_empty() {
        let items: Vec<state::ActionPaletteItem> = files
            .iter()
            .map(|(rel, content)| {
                let line_count = content.lines().count();
                let preview = content
                    .lines()
                    .map(str::trim)
                    .find(|l| !l.is_empty())
                    .unwrap_or("(empty)");
                let clipped: String = preview.chars().take(80).collect();
                state::ActionPaletteItem {
                    label: rel.clone(),
                    detail: format!("{line_count} lines · {clipped}"),
                    action: state::PaletteAction::ShowNotice(content.clone()),
                }
            })
            .collect();
        state.open_action_palette(
            "Memory Files",
            "enter view contents · type to filter · esc close",
            "Memory is empty (no .md files in .vikram/memory/).",
            items,
            true,
        );
        return;
    }

    let q_lower = query_owned.to_lowercase();
    let mut items = Vec::new();
    for (rel, content) in &files {
        for (idx, line) in content.lines().enumerate() {
            if line.to_lowercase().contains(&q_lower) {
                let clipped: String = line.trim().chars().take(100).collect();
                items.push(state::ActionPaletteItem {
                    label: format!("{rel}:{}", idx + 1),
                    detail: clipped.clone(),
                    action: state::PaletteAction::ShowNotice(format!(
                        "{rel}:{}\n{}",
                        idx + 1,
                        line.trim()
                    )),
                });
                if items.len() >= 50 {
                    break;
                }
            }
        }
        if items.len() >= 50 {
            break;
        }
    }

    if items.is_empty() {
        state.push_notice(format!("No memory matches for `{query_owned}`."), false);
    } else {
        state.open_action_palette(
            &format!("Memory Matches · `{query_owned}`"),
            "enter view match · type to filter · esc close",
            "No memory matches.",
            items,
            true,
        );
    }
}

pub(crate) async fn push_tickets_summary_from_store(
    state: &mut TuiState,
    store: &KernelStore,
) -> Result<(), TuiError> {
    let mut tuples = store.query_tuples("tickets", Some("ticket"), 0).await?;
    tuples.sort_by(|a, b| {
        b.created_ms
            .cmp(&a.created_ms)
            .then_with(|| b.id.cmp(&a.id))
    });
    if tuples.is_empty() {
        state.push_notice("No tickets recorded.".to_owned(), false);
        return Ok(());
    }

    let mut items = Vec::with_capacity(tuples.len());
    for t in tuples {
        let id = t
            .payload
            .get("id")
            .and_then(|v| v.as_str())
            .unwrap_or(&t.id)
            .to_owned();
        let status = t
            .payload
            .get("status")
            .and_then(|v| v.as_str())
            .unwrap_or("open")
            .to_owned();
        let priority = t
            .payload
            .get("priority")
            .and_then(|v| v.as_str())
            .unwrap_or("normal")
            .to_owned();
        let title = t
            .payload
            .get("title")
            .and_then(|v| v.as_str())
            .unwrap_or("(untitled)")
            .to_owned();
        let assignee = t
            .payload
            .get("assignee")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let detail = match &assignee {
            Some(a) => format!("[{status}] [{priority}] @{a}"),
            None => format!("[{status}] [{priority}]"),
        };
        let full = match &assignee {
            Some(a) => format!("Ticket {id}: [{status}] [{priority}] {title} (@{a})"),
            None => format!("Ticket {id}: [{status}] [{priority}] {title}"),
        };
        items.push(state::ActionPaletteItem {
            label: format!("{id} · {title}"),
            detail,
            action: state::PaletteAction::ShowNotice(full),
        });
    }
    state.open_action_palette(
        "Tickets",
        "enter details · type to filter · esc close",
        "No tickets recorded.",
        items,
        true,
    );
    Ok(())
}

pub(crate) async fn refresh_registry_from_store(
    state: &mut TuiState,
    store: &KernelStore,
) -> Result<bool, TuiError> {
    let now = vikram_kernel::now_ms();
    let bot_tuples = store
        .query_tuples("bots", Some("bot_definition"), now)
        .await?;
    let mut bots = Vec::with_capacity(bot_tuples.len());
    let mut bot_details = Vec::with_capacity(bot_tuples.len());
    for tuple in bot_tuples {
        let Some(name) = tuple
            .payload
            .get("name")
            .and_then(|v| v.as_str())
            .map(str::to_owned)
        else {
            continue;
        };
        let role = tuple
            .payload
            .get("role")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_owned();
        let soul = tuple
            .payload
            .get("soul_prompt")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_owned();
        let preferred_model = tuple
            .payload
            .get("preferred_model")
            .and_then(|v| v.as_str())
            .map(str::to_owned);
        let mut allowed_tools: Vec<String> = tuple
            .payload
            .get("allowed_tools")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default();
        allowed_tools.sort();
        bots.push((name.clone(), role.clone()));
        bot_details.push(TuiBotInfo {
            name,
            role,
            soul,
            preferred_model,
            allowed_tools,
        });
    }

    let hive_tuples = store
        .query_tuples("hives", Some("hive_definition"), now)
        .await?;
    let mut hives = Vec::with_capacity(hive_tuples.len());
    let mut hive_details = Vec::with_capacity(hive_tuples.len());
    for tuple in hive_tuples {
        let Some(id) = tuple
            .payload
            .get("id")
            .and_then(|v| v.as_str())
            .map(str::to_owned)
        else {
            continue;
        };
        let name = tuple
            .payload
            .get("name")
            .and_then(|v| v.as_str())
            .unwrap_or(&id)
            .to_owned();
        let description = tuple
            .payload
            .get("description")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_owned();
        let members: Vec<(String, String)> = tuple
            .payload
            .get("members")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|m| {
                        let mid = m.get("id")?.as_str()?.to_owned();
                        let role = m.get("role").and_then(|v| v.as_str()).unwrap_or("");
                        let kind_raw = m
                            .get("kind")
                            .and_then(|k| k.get("kind"))
                            .and_then(|v| v.as_str())
                            .unwrap_or("agent");
                        let norm_kind = if kind_raw.eq_ignore_ascii_case("bot") {
                            "bot"
                        } else {
                            "agent"
                        };
                        let label = if role.trim().is_empty() {
                            norm_kind.to_owned()
                        } else {
                            format!("{norm_kind} · {role}")
                        };
                        Some((mid, label))
                    })
                    .collect()
            })
            .unwrap_or_default();
        let active_space = state.hive_msgs_space_for(&id);
        let messages = load_hive_messages_from_store(store, &active_space, now).await?;
        let active_sid = state.active_session_id_for_hive(&id);
        state
            .hive_session_messages
            .insert(active_sid, messages.clone());
        hives.push((name.clone(), members.len()));
        hive_details.push(TuiHiveInfo {
            id,
            name,
            description,
            members,
            messages,
        });
    }

    state.runtime_info.bots = bots;
    state.runtime_info.bot_details = bot_details;
    state.runtime_info.hives = hives;
    state.runtime_info.hive_details = hive_details;
    Ok(true)
}

async fn load_hive_messages_from_store(
    store: &KernelStore,
    space: &str,
    now_ms: u64,
) -> Result<Vec<TuiHiveMessage>, TuiError> {
    let tuples = store
        .query_tuples(space, Some("hive_message"), now_ms)
        .await?;
    let mut messages: Vec<TuiHiveMessage> = tuples
        .into_iter()
        .filter_map(|t| {
            let from_member = t.payload.get("from_member")?.as_str()?.to_owned();
            let to_member = t
                .payload
                .get("to_member")
                .and_then(|v| v.as_str())
                .map(str::to_owned);
            let body = t.payload.get("body")?.as_str()?.to_owned();
            let ts_ms = t
                .payload
                .get("ts_ms")
                .and_then(|v| v.as_u64())
                .unwrap_or(t.created_ms);
            Some(TuiHiveMessage {
                from_member,
                to_member,
                body,
                ts_ms,
            })
        })
        .collect();
    messages.sort_by_key(|m| m.ts_ms);
    Ok(messages)
}

async fn process_pending_hive_ops(
    state: &mut TuiState,
    store: &KernelStore,
) -> Result<bool, TuiError> {
    let mut changed = false;

    if let Some((hive_id, body)) = state.pending_hive_post.take() {
        let ts_ms = vikram_kernel::now_ms();
        let seq = state.next_sub_seq;
        state.next_sub_seq = state.next_sub_seq.saturating_add(1);
        let msg_id = format!("hmsg-user-{ts_ms}-{seq}");
        let space = state.hive_msgs_space_for(&hive_id);
        let mut tuple = BlackboardTuple {
            id: msg_id.clone(),
            space,
            kind: "hive_message".to_owned(),
            payload: Default::default(),
            owner: "user".to_owned(),
            expires_ms: i64::MAX as u64,
            created_ms: ts_ms,
        };
        tuple.payload["id"] = msg_id.into();
        tuple.payload["hive_id"] = hive_id.into();
        tuple.payload["from_member"] = "user".into();
        tuple.payload["to_member"] = Default::default();
        tuple.payload["body"] = body.into();
        tuple.payload["artifact_uri"] = Default::default();
        tuple.payload["ts_ms"] = ts_ms.into();

        store.put_tuple(tuple).await?;
        changed = true;
    }

    if let Some(hive_id) = state.pending_hive_refresh.take() {
        let space = state.hive_msgs_space_for(&hive_id);
        let messages =
            load_hive_messages_from_store(store, &space, vikram_kernel::now_ms()).await?;
        let active_sid = state.active_session_id_for_hive(&hive_id);
        state
            .hive_session_messages
            .insert(active_sid, messages.clone());

        if let Some(hive) = state
            .runtime_info
            .hive_details
            .iter_mut()
            .find(|h| h.id == hive_id || h.name.eq_ignore_ascii_case(&hive_id))
        {
            hive.messages = messages.clone();
        }
        if let Some(state::DialogState::HiveChat {
            hive_id: active_id,
            messages: dialog_msgs,
            ..
        }) = state.dialog.as_mut()
            && active_id == &hive_id
        {
            *dialog_msgs = messages;
        }
        changed = true;
    }

    Ok(changed)
}

async fn dispatch_ops(
    state: &mut TuiState,
    submit_tx: &mpsc::Sender<Submission>,
    ops: Vec<Op>,
) -> Result<(), ()> {
    for op in ops {
        let sub = state.make_submission(op);
        if submit_tx.send(sub).await.is_err() {
            return Err(());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{
        DialogState, PaletteCommand, PendingDoctorOp, PendingRuntimeInspectorOp, QueueDialogMode,
        TranscriptRow,
    };
    use crate::tab_store::{
        PersistedCwdState, PersistedEntity, PersistedTab, PersistedTabsFile,
        load_for_cwd as load_persisted_tabs, save_for_cwd,
    };
    use crate::theme::{dim_color, rgb_tint};
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use ratatui::backend::TestBackend;
    use ratatui::buffer::Buffer;
    use ratatui::style::Color;
    use std::time::Instant;
    use tempfile::TempDir;
    use vikram_kernel::{
        ApprovalDecision, Event, EventMsg, OutcomeSummary, PendingAwakeable, SessionBelief,
        SessionState, TokenUsage, TurnOutcome,
    };

    fn test_config(workspace: PathBuf) -> TuiConfig {
        TuiConfig {
            session_id: "ses-test".into(),
            workspace_root: workspace,
            model_label: "claude-sonnet-4".into(),
            provider_label: "anthropic".into(),
            theme_name: "opencode-v2-dark".into(),
            permission_posture: TuiPermissionPosture::AcceptEdits,
            reasoning_mode: TuiReasoningMode::Default,
            runtime_info: TuiRuntimeInfo::default(),
            pricing: HashMap::new(),
            context_window: 200_000,
            tabs_store_path: None,
        }
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn ctrl(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
    }

    fn render_to_buffer(state: &TuiState, width: u16, height: u16) -> Buffer {
        let backend = TestBackend::new(width, height);
        let mut terminal = Terminal::new(backend).expect("test terminal");
        terminal
            .draw(|frame| render::render_tui(frame, state))
            .expect("draw frame");
        terminal.backend().buffer().clone()
    }

    fn buffer_text(buf: &Buffer) -> String {
        let area = buf.area;
        let mut out = String::new();
        for y in 0..area.height {
            for x in 0..area.width {
                out.push_str(buf.cell((x, y)).map(|c| c.symbol()).unwrap_or(" "));
            }
            out.push('\n');
        }
        out
    }

    fn mk_event(seq: u64, msg: EventMsg) -> Event {
        Event {
            seq,
            session_id: "ses-test".into(),
            epoch: 1,
            ts_ms: 1_700_000_000_000 + seq,
            msg,
        }
    }

    fn open_queue_panel(state: &mut TuiState) {
        state.handle_key(ctrl('x'), 120);
        state.handle_key(key(KeyCode::Char('k')), 120);
    }

    #[test]
    fn editable_queue_panel_enqueues_edits_and_removes_messages() {
        let dir = TempDir::new().expect("tempdir");
        let mut state = TuiState::new(test_config(dir.path().to_path_buf()));
        state.is_running = true;

        open_queue_panel(&mut state);
        assert!(state.dialog.is_some(), "queue panel should open");

        state.handle_key(key(KeyCode::Char('a')), 120);
        for ch in "follow upx".chars() {
            state.handle_key(key(KeyCode::Char(ch)), 120);
        }
        state.handle_key(key(KeyCode::Enter), 120);

        let queued = buffer_text(&render_to_buffer(&state, 120, 40));
        assert!(
            queued.contains("Queue"),
            "queue panel should render:\n{queued}"
        );
        assert!(
            queued.contains("follow upx"),
            "queued message should render:\n{queued}"
        );

        state.handle_key(key(KeyCode::Char('e')), 120);
        state.handle_key(key(KeyCode::Backspace), 120);
        state.handle_key(key(KeyCode::Char('!')), 120);
        state.handle_key(key(KeyCode::Enter), 120);

        let edited = buffer_text(&render_to_buffer(&state, 120, 40));
        assert!(
            edited.contains("follow up!"),
            "edited message should render:\n{edited}"
        );

        state.handle_key(key(KeyCode::Char('d')), 120);
        let removed = buffer_text(&render_to_buffer(&state, 120, 40));
        assert!(
            !removed.contains("follow up!"),
            "removed message should not render:\n{removed}"
        );
    }

    #[test]
    fn queue_panel_promotes_message_to_immediate_steer() {
        let dir = TempDir::new().expect("tempdir");
        let mut state = TuiState::new(test_config(dir.path().to_path_buf()));
        state.is_running = true;

        open_queue_panel(&mut state);
        state.handle_key(key(KeyCode::Char('a')), 120);
        for ch in "urgent".chars() {
            state.handle_key(key(KeyCode::Char(ch)), 120);
        }
        state.handle_key(key(KeyCode::Enter), 120);

        let ops = state.handle_key(key(KeyCode::Char('p')), 120);
        assert_eq!(
            ops,
            vec![Op::UserPrompt {
                text: "urgent".into(),
                delivery: vikram_kernel::DeliveryMode::Steer,
            }]
        );
    }

    #[test]
    fn queued_message_is_released_after_turn_finishes() {
        let dir = TempDir::new().expect("tempdir");
        let mut state = TuiState::new(test_config(dir.path().to_path_buf()));
        state.is_running = true;

        open_queue_panel(&mut state);
        state.handle_key(key(KeyCode::Char('a')), 120);
        for ch in "follow up".chars() {
            state.handle_key(key(KeyCode::Char(ch)), 120);
        }
        state.handle_key(key(KeyCode::Enter), 120);

        state.apply_event(&mk_event(
            1,
            EventMsg::TurnFinished {
                outcome: TurnOutcome::Completed,
                usage: TokenUsage::default(),
            },
        ));

        assert_eq!(
            state.take_ready_queue_ops(),
            vec![Op::UserPrompt {
                text: "follow up".into(),
                delivery: vikram_kernel::DeliveryMode::Queue,
            }]
        );
    }

    #[test]
    fn render_budget_coalesces_streaming_deltas_inside_one_window() {
        let started = Instant::now();
        let last_draw = Some(started);
        let mut draws = 0;

        for offset_ms in [1, 10, 25, 49] {
            if should_draw_now(
                RenderEventKind::StreamingDelta,
                last_draw,
                started + Duration::from_millis(offset_ms),
            ) {
                draws += 1;
            }
        }

        assert_eq!(draws, 0);
        assert!(should_draw_now(
            RenderEventKind::StreamingDelta,
            last_draw,
            started + Duration::from_millis(50),
        ));
    }

    #[test]
    fn render_budget_urgent_event_forces_an_immediate_draw() {
        let started = Instant::now();

        assert_eq!(
            render_event_kind(&EventMsg::TextDelta {
                text: "stream".into(),
            }),
            RenderEventKind::StreamingDelta,
        );
        assert_eq!(
            render_event_kind(&EventMsg::ThinkingDelta {
                text: "think".into(),
            }),
            RenderEventKind::StreamingDelta,
        );
        assert_eq!(
            render_event_kind(&EventMsg::Error {
                message: "failed".into(),
            }),
            RenderEventKind::Urgent,
        );
        assert!(should_draw_now(
            RenderEventKind::Urgent,
            Some(started),
            started + Duration::from_millis(1),
        ));
    }

    #[test]
    fn render_budget_keeps_suppressed_stream_pending_for_final_flush() {
        let started = Instant::now();
        let last_draw = Some(started);
        let mut pending = true;

        if should_draw_now(
            RenderEventKind::StreamingDelta,
            last_draw,
            started + Duration::from_millis(10),
        ) {
            pending = false;
        }

        assert!(pending, "suppressed stream must remain pending");
        assert!(should_draw_now(
            RenderEventKind::StreamingDelta,
            last_draw,
            started + Duration::from_millis(50),
        ));
    }

    #[test]
    fn home_screen_renders_half_block_vikram_logo_and_centered_prompt_at_100x32() {
        let dir = TempDir::new().expect("tempdir");
        let state = TuiState::new(test_config(dir.path().to_path_buf()));
        let buf = render_to_buffer(&state, 100, 32);
        let txt = buffer_text(&buf);

        // Logo uses half-block characters ▀ / ▄ / █
        assert!(
            txt.contains('▀') && (txt.contains('▄') || txt.contains('█')),
            "expected half-block logo characters in:\n{txt}"
        );
        // Centered prompt metadata and half-cell bottom lip ╹▀▀▀
        assert!(txt.contains("Accept edit · claude-sonnet-4 anthropic"));
        assert!(txt.contains('╹'));
        assert!(txt.contains("Ask anything..."));
        assert!(txt.contains("vikram v"));

        // Verify base background color (#080808) at corner.
        assert_eq!(buf.cell((0, 0)).unwrap().bg, Color::Rgb(0x08, 0x08, 0x08));
    }

    #[test]
    fn session_screen_sidebar_auto_opens_at_140x40_and_hides_at_100x32() {
        let dir = TempDir::new().expect("tempdir");
        let mut state = TuiState::new(test_config(dir.path().to_path_buf()));

        // Submit user prompt via keystrokes + Enter.
        for ch in "inspect repo".chars() {
            state.handle_key(key(KeyCode::Char(ch)), 140);
        }
        let ops = state.handle_key(key(KeyCode::Enter), 140);
        assert_eq!(ops.len(), 1);
        assert!(matches!(ops[0], Op::UserPrompt { .. }));
        assert_eq!(state.route, Route::Session);

        // Stream kernel events: TurnStarted -> ThinkingDelta -> TextDelta -> ToolCallStarted -> Completed.
        state.apply_event(&mk_event(1, EventMsg::TurnStarted));
        state.apply_event(&mk_event(
            2,
            EventMsg::ThinkingDelta {
                text: "Checking crate layout".into(),
            },
        ));
        state.apply_event(&mk_event(
            3,
            EventMsg::TextDelta {
                text: "Here is what I found in `src/lib.rs`.".into(),
            },
        ));
        state.apply_event(&mk_event(
            4,
            EventMsg::ToolCallStarted {
                call_id: "call-1".into(),
                tool: "fs.read".into(),
                effect_class: "read_only".into(),
                summary: Some("src/lib.rs".into()),
                input_preview: None,
            },
        ));

        // Populate SharedBeliefStore and apply snapshot.
        let belief_store = SharedBeliefStore::new();
        belief_store.update(|snap| {
            snap.active_sessions.insert(
                "ses-test".into(),
                SessionBelief {
                    session_id: "ses-test".into(),
                    epoch: 1,
                    state: SessionState::Running,
                    active_step: 2,
                    active_tools: vec!["fs.read".into()],
                    summary: Some("Inspecting workspace".into()),
                },
            );
            snap.active_sessions.insert(
                "hive-worker-1".into(),
                SessionBelief {
                    session_id: "hive-worker-1".into(),
                    epoch: 1,
                    state: SessionState::Running,
                    active_step: 1,
                    active_tools: vec![],
                    summary: Some("Indexing symbols".into()),
                },
            );
            snap.pending_awakeables.push(PendingAwakeable {
                awakeable_id: "awk-1".into(),
                session_id: "ses-test".into(),
                label: "await CI".into(),
                created_ms: 42,
            });
            snap.push_outcome(OutcomeSummary {
                session_id: "ses-prev".into(),
                epoch: 1,
                outcome: TurnOutcome::Completed,
                ts_ms: 10,
            });
        });
        state.apply_belief(&belief_store.load());

        // Advance tick so Knight Rider scanner moves.
        let t0 = Instant::now();
        assert!(state.tick_40ms_at(t0));

        // At 140x40, 42-col sidebar auto-opens and displays live belief data + Knight Rider scanner.
        let wide_buf = render_to_buffer(&state, 140, 40);
        let wide_txt = buffer_text(&wide_buf);
        assert!(wide_txt.contains("inspect repo"));
        assert!(wide_txt.contains("Thinking:"));
        assert!(wide_txt.contains("Checking crate layout"));
        assert!(wide_txt.contains("Here is what I found"));
        assert!(wide_txt.contains("fs.read"));
        assert!(wide_txt.contains("AGENTS"));
        assert!(
            !render::build_sidebar_content(&state, 38)
                .iter()
                .any(|(l, _)| l.to_string().contains("vikram")),
            "main coordinator `vikram` must not appear under AGENTS:\n{wide_txt}"
        );
        assert!(wide_txt.contains("hive-worker-1"));
        assert!(!wide_txt.contains("BOTS"));
        assert!(!wide_txt.contains("HIVES"));
        assert!(wide_txt.contains("Active Tools"));
        assert!(wide_txt.contains("Awakeables"));
        assert!(wide_txt.contains("await CI"));
        assert!(wide_txt.contains('■')); // Knight Rider active scanner cell

        // Complete tool call and verify checkmark + duration render.
        state.apply_event(&mk_event(
            5,
            EventMsg::ToolCallCompleted {
                call_id: "call-1".into(),
                tool: "fs.read".into(),
                ok: true,
                duration_ms: 37,
                artifact_uri: Some("artifact://lib".into()),
                output_preview: None,
            },
        ));
        state.apply_event(&mk_event(
            6,
            EventMsg::TurnFinished {
                outcome: TurnOutcome::Completed,
                usage: TokenUsage {
                    input_tokens: 1200,
                    output_tokens: 350,
                    reasoning_tokens: 0,
                    cache_read_tokens: 400,
                    cache_write_tokens: 0,
                },
            },
        ));
        let done_buf = render_to_buffer(&state, 140, 40);
        let done_txt = buffer_text(&done_buf);
        assert!(done_txt.contains("✓"));
        assert!(done_txt.contains("37ms"));
        assert!(done_txt.contains("artifact://lib"));
        assert!(done_txt.contains("1.2k"));

        // At 100x32, sidebar auto-hides.
        let narrow_buf = render_to_buffer(&state, 100, 32);
        let narrow_txt = buffer_text(&narrow_buf);
        assert!(!narrow_txt.contains("AGENTS"));
    }

    #[test]
    fn approval_requested_renders_permission_prompt_and_emits_all_three_decisions() {
        let dir = TempDir::new().expect("tempdir");

        // 1. AllowOnce (default pill 0 + Enter)
        let mut s1 = TuiState::new(test_config(dir.path().to_path_buf()));
        s1.apply_event(&mk_event(
            1,
            EventMsg::ApprovalRequested {
                request_id: "req-1".into(),
                tool: "shell.exec".into(),
                preview: "cargo test".into(),
            },
        ));
        let buf = render_to_buffer(&s1, 100, 32);
        let txt = buffer_text(&buf);
        assert!(txt.contains("Permission required"));
        assert!(txt.contains("shell.exec"));
        assert!(txt.contains("[ Allow once ]"));
        assert!(txt.contains("[ Always allow ]"));
        assert!(txt.contains("[ Reject ]"));

        let ops = s1.handle_key(key(KeyCode::Enter), 100);
        assert_eq!(
            ops,
            vec![Op::Approve {
                request_id: "req-1".into(),
                decision: ApprovalDecision::AllowOnce,
            }]
        );
        assert!(s1.pending_approval.is_none());

        // 2. AllowSession (Right -> Enter)
        let mut s2 = TuiState::new(test_config(dir.path().to_path_buf()));
        s2.apply_event(&mk_event(
            1,
            EventMsg::ApprovalRequested {
                request_id: "req-2".into(),
                tool: "fs.write".into(),
                preview: "write foo.rs".into(),
            },
        ));
        assert!(s2.handle_key(key(KeyCode::Right), 100).is_empty());
        let ops2 = s2.handle_key(key(KeyCode::Enter), 100);
        assert_eq!(
            ops2,
            vec![Op::Approve {
                request_id: "req-2".into(),
                decision: ApprovalDecision::AllowSession,
            }]
        );

        // 3. Deny with rejection reason (Right x2 -> Enter -> type reason -> Enter)
        let mut s3 = TuiState::new(test_config(dir.path().to_path_buf()));
        s3.apply_event(&mk_event(
            1,
            EventMsg::ApprovalRequested {
                request_id: "req-3".into(),
                tool: "shell.exec".into(),
                preview: "rm -rf /tmp/x".into(),
            },
        ));
        s3.handle_key(key(KeyCode::Right), 100);
        s3.handle_key(key(KeyCode::Right), 100);
        assert!(s3.handle_key(key(KeyCode::Enter), 100).is_empty());
        for ch in "unsafe command".chars() {
            s3.handle_key(key(KeyCode::Char(ch)), 100);
        }
        let reason_buf = render_to_buffer(&s3, 100, 32);
        assert!(buffer_text(&reason_buf).contains("unsafe command"));

        let ops3 = s3.handle_key(key(KeyCode::Enter), 100);
        assert_eq!(
            ops3,
            vec![Op::Approve {
                request_id: "req-3".into(),
                decision: ApprovalDecision::Deny {
                    reason: Some("unsafe command".into()),
                },
            }]
        );
    }

    #[test]
    fn command_palette_scrim_theme_picker_and_at_slash_autocomplete_work() {
        let dir = TempDir::new().expect("tempdir");
        std::fs::write(dir.path().join("alpha_module.rs"), "fn main() {}").expect("write file");
        std::fs::write(dir.path().join("beta_notes.md"), "# notes").expect("write file");

        let mut state = TuiState::new(test_config(dir.path().to_path_buf()));
        let base_buf = render_to_buffer(&state, 100, 32);
        let corner_before = base_buf.cell((1, 1)).unwrap().bg;

        // Ctrl+P opens Command Palette with dimmed modal scrim.
        state.handle_key(ctrl('p'), 100);
        assert!(matches!(
            state.dialog,
            Some(DialogState::CommandPalette { .. })
        ));
        let modal_buf = render_to_buffer(&state, 100, 32);
        let modal_txt = buffer_text(&modal_buf);
        assert!(modal_txt.contains("Command Palette"));
        assert!(modal_txt.contains("Switch theme"));
        // Corner cell outside dialog was dimmed toward black (0.59 tint).
        assert_eq!(
            modal_buf.cell((1, 1)).unwrap().bg,
            rgb_tint(corner_before, Color::Rgb(0, 0, 0), 0.59)
        );

        // Close palette, open ThemePicker via <leader>t, switch to TokyoNight.
        state.handle_key(key(KeyCode::Esc), 100);
        assert!(state.dialog.is_none());
        state.handle_key(ctrl('x'), 100);
        state.handle_key(key(KeyCode::Char('t')), 100);
        assert!(matches!(
            state.dialog,
            Some(DialogState::ThemePicker { .. })
        ));
        // Move to TokyoNight (index 4).
        for _ in 0..4 {
            state.handle_key(key(KeyCode::Down), 100);
        }
        state.handle_key(key(KeyCode::Enter), 100);
        assert_eq!(state.theme.name, ThemeName::TokyoNight);
        assert_eq!(state.theme.bg_base, Color::Rgb(0x1a, 0x1b, 0x26));

        // Test `@file` fuzzy autocomplete.
        for ch in "@alpha".chars() {
            state.handle_key(key(KeyCode::Char(ch)), 100);
        }
        let ac_buf = render_to_buffer(&state, 100, 32);
        assert!(buffer_text(&ac_buf).contains("@alpha_module.rs"));
        state.handle_key(key(KeyCode::Tab), 100);
        assert!(state.prompt.lines[0].contains("@alpha_module.rs"));

        // Clear prompt and test `/compact` autocomplete + execution.
        state.prompt.lines = vec![String::new()];
        state.prompt.cursor_col = 0;
        for ch in "/comp".chars() {
            state.handle_key(key(KeyCode::Char(ch)), 100);
        }
        let slash_buf = render_to_buffer(&state, 100, 32);
        assert!(buffer_text(&slash_buf).contains("/compact"));
        let ops = state.handle_key(key(KeyCode::Enter), 100);
        assert_eq!(ops, vec![Op::CompactNow]);
    }

    #[test]
    fn double_esc_within_5s_sends_interrupt_and_leader_c_sends_compact() {
        let dir = TempDir::new().expect("tempdir");
        let mut state = TuiState::new(test_config(dir.path().to_path_buf()));
        state.apply_event(&mk_event(1, EventMsg::TurnStarted));

        let t0 = Instant::now();
        // First Esc arms interrupt without sending Op.
        let ops1 = state.handle_key_at(key(KeyCode::Esc), 100, t0);
        assert!(ops1.is_empty());
        assert!(state.esc_interrupt_armed());

        let armed_buf = render_to_buffer(&state, 100, 32);
        assert!(buffer_text(&armed_buf).contains("esc again to interrupt"));

        // Second Esc within 5s sends Op::Interrupt.
        let ops2 = state.handle_key_at(key(KeyCode::Esc), 100, t0 + Duration::from_secs(2));
        assert_eq!(ops2, vec![Op::Interrupt]);
        assert!(!state.esc_interrupt_armed());

        // <leader>c sends Op::CompactNow.
        state.handle_key_at(ctrl('x'), 100, t0 + Duration::from_secs(3));
        assert!(state.leader_active());
        let ops3 = state.handle_key_at(key(KeyCode::Char('c')), 100, t0 + Duration::from_secs(3));
        assert_eq!(ops3, vec![Op::CompactNow]);

        // Compaction event renders divider row.
        state.apply_event(&mk_event(
            2,
            EventMsg::ContextCompacted {
                node_id: "lcm-1".into(),
                folded_messages: 14,
                saved_chars: 8200,
            },
        ));
        assert!(matches!(
            state.transcript.last(),
            Some(TranscriptRow::CompactionDivider {
                folded_messages: 14,
                saved_chars: 8200,
                ..
            })
        ));
    }

    #[test]
    fn theme_color_helpers_and_presets_match_exact_specs() {
        let dark = ThemeName::OpenCodeV2Dark.palette();
        assert_eq!(dark.bg_base, Color::Rgb(0x08, 0x08, 0x08));
        assert_eq!(dark.primary, Color::Rgb(0x76, 0x99, 0xfe));
        assert_eq!(dark.secondary, Color::Rgb(0xa3, 0x83, 0xe2));
        assert_eq!(dark.accent, Color::Rgb(0x9e, 0xe7, 0x7a));

        let light = ThemeName::OpenCodeV2Light.palette();
        assert_eq!(light.bg_base, Color::Rgb(0xff, 0xff, 0xff));
        assert_eq!(light.text, Color::Rgb(0x10, 0x10, 0x10));

        let classic = ThemeName::OpenCodeClassic.palette();
        assert_eq!(classic.bg_base, Color::Rgb(0x0a, 0x0a, 0x0a));
        assert_eq!(classic.brand, Color::Rgb(0xfa, 0xb2, 0x83));

        let cat = ThemeName::Catppuccin.palette();
        assert_eq!(cat.bg_base, Color::Rgb(0x1e, 0x1e, 0x2e));
        assert_eq!(cat.primary, Color::Rgb(0x89, 0xb4, 0xfa));

        assert_eq!(
            rgb_tint(Color::Rgb(0, 0, 0), Color::Rgb(100, 200, 255), 0.5),
            Color::Rgb(50, 100, 128)
        );
        assert_eq!(
            dim_color(Color::Rgb(200, 100, 50), 0.5),
            Color::Rgb(100, 50, 25)
        );
    }

    #[test]
    fn pasted_chips_shell_mode_markdown_diffs_scroll_and_toasts_render_cleanly() {
        let dir = TempDir::new().expect("tempdir");
        let mut state = TuiState::new(test_config(dir.path().to_path_buf()));

        // Tab cycles permission postures: accept edit -> plan -> auto -> ... -> ask.
        assert_eq!(state.permission_posture, TuiPermissionPosture::AcceptEdits);
        state.handle_key(key(KeyCode::Tab), 100);
        assert!(state.dialog.is_none());
        assert_eq!(
            state.pending_permission_switch,
            Some(TuiPermissionPosture::Plan)
        );
        let mut seen = vec![TuiPermissionPosture::Plan];
        for _ in 0..6 {
            state.pending_permission_switch = None;
            state.handle_key(key(KeyCode::Tab), 100);
            let next = state.pending_permission_switch.unwrap();
            state.permission_posture = next;
            seen.push(next);
        }
        assert_eq!(seen.len(), 7);
        assert_eq!(seen[6], TuiPermissionPosture::Ask);
        assert_eq!(seen[0], TuiPermissionPosture::Plan);

        // Shift+Tab also cycles postures directly without opening a dialog.
        state.permission_posture = TuiPermissionPosture::AcceptEdits;
        state.pending_permission_switch = None;
        state.handle_key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT), 100);
        assert!(state.dialog.is_none());
        assert_eq!(
            state.pending_permission_switch,
            Some(TuiPermissionPosture::Plan)
        );
        // Restore default posture for the rest of the test.
        state.permission_posture = TuiPermissionPosture::AcceptEdits;
        state.pending_permission_switch = None;

        // `!` at col 0 enters shell mode; multi-line paste creates `[Pasted ~3 lines]` chip.
        state.handle_key(key(KeyCode::Char('!')), 100);
        assert!(state.prompt.shell_mode);
        state.prompt.handle_paste("line1\nline2\nline3");
        let chip_buf = render_to_buffer(&state, 100, 32);
        let chip_txt = buffer_text(&chip_buf);
        assert!(chip_txt.contains("[Pasted ~3 lines]"));
        assert!(chip_txt.contains("SHELL"));

        // Submit expands paste + switches to Session.
        for ch in "echo hi".chars() {
            state.handle_key(key(KeyCode::Char(ch)), 100);
        }
        let ops = state.handle_key(key(KeyCode::Enter), 100);
        assert!(matches!(
            &ops[0],
            Op::UserPrompt { text, .. } if text.contains("line1") && text.contains("!echo hi")
        ));

        // Markdown diff + StopVetoed + many lines for scroll + Jump to latest ↓.
        state.apply_event(&mk_event(
            1,
            EventMsg::TextDelta {
                text: "```diff\n@@ -1,2 +1,2 @@\n-old\n+new\n```\n".into(),
            },
        ));
        state.apply_event(&mk_event(
            2,
            EventMsg::StopVetoed {
                gate: "tests".into(),
                reason: "run cargo test".into(),
            },
        ));
        for i in 0..40 {
            state.apply_event(&mk_event(
                3 + i,
                EventMsg::TextDelta {
                    text: format!("line {i}\n"),
                },
            ));
        }
        state.handle_key(key(KeyCode::PageUp), 100);
        assert!(state.scroll_from_bottom > 0);

        let t0 = Instant::now();
        state
            .toasts
            .push(crate::state::ToastLevel::Success, "Saved ok", t0);
        let ses_buf = render_to_buffer(&state, 100, 32);
        let ses_txt = buffer_text(&ses_buf);
        assert!(ses_txt.contains("Jump to latest ↓"));
        assert!(ses_txt.contains("┃ Saved ok ┃"));

        // Toast expires after 5000ms.
        assert!(state.tick_40ms_at(t0 + Duration::from_millis(5001)));
        assert!(state.toasts.items.is_empty());

        // Ctrl+D quits cleanly.
        let quit_ops = state.handle_key(ctrl('d'), 100);
        assert_eq!(quit_ops, vec![Op::Shutdown]);
        assert!(state.should_quit);
    }

    #[test]
    fn system_theme_uses_transparent_terminal_background() {
        assert_eq!(ThemeName::from_name("default"), ThemeName::System);
        assert_eq!(ThemeName::from_name("system"), ThemeName::System);

        let dir = TempDir::new().expect("tempdir");
        let mut cfg = test_config(dir.path().to_path_buf());
        cfg.theme_name = "default".into();
        let mut state = TuiState::new(cfg);
        assert_eq!(state.theme.name, ThemeName::System);
        assert_eq!(state.theme.bg_base, Color::Reset);

        // Home screen leaves viewport background inherited (`Color::Reset`).
        let home_buf = render_to_buffer(&state, 100, 32);
        assert_eq!(home_buf.cell((0, 0)).unwrap().bg, Color::Reset);
        assert_eq!(home_buf.cell((5, 5)).unwrap().bg, Color::Reset);

        // Session screen + modal scrim render cleanly over Color::Reset.
        state.apply_event(&mk_event(
            1,
            EventMsg::TextDelta {
                text: "Hello!".into(),
            },
        ));
        state.handle_key(ctrl('p'), 120);
        let modal_buf = render_to_buffer(&state, 120, 32);
        assert!(buffer_text(&modal_buf).contains("Command Palette"));
    }

    #[test]
    fn session_tabs_create_switch_background_stream_close_and_mouse_click() {
        use crate::state::{TabUnread, compute_tab_bar_layout};
        use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};

        let dir = TempDir::new().expect("tempdir");
        let mut state = TuiState::new(test_config(dir.path().to_path_buf()));
        assert_eq!(state.tabs.len(), 1);
        let tab1_id = state.session_id.clone();

        // Create tab 2 via Ctrl+T.
        state.handle_key(ctrl('t'), 120);
        assert_eq!(state.tabs.len(), 2);
        assert_eq!(state.active_tab, 1);
        let tab2_id = state.session_id.clone();
        assert_ne!(tab1_id, tab2_id);

        // Submit a prompt on tab 2 -> auto-titles tab 2 and transitions to Session.
        for ch in "fix parser bug".chars() {
            state.handle_key(key(KeyCode::Char(ch)), 120);
        }
        let ops = state.handle_key(key(KeyCode::Enter), 120);
        assert!(matches!(&ops[0], Op::UserPrompt { .. }));
        assert_eq!(state.tabs[1].title, "fix parser bug");

        let tab_buf = render_to_buffer(&state, 120, 32);
        let tab_line: String = (0..120)
            .map(|x| tab_buf.cell((x, 0)).unwrap().symbol())
            .collect();
        assert!(tab_line.contains("New session"), "line: {tab_line}");
        assert!(tab_line.contains("fix parser bug"), "line: {tab_line}");
        assert!(tab_line.contains(" + "), "line: {tab_line}");

        // Switch back to tab 1 via Alt+1.
        state.handle_key(KeyEvent::new(KeyCode::Char('1'), KeyModifiers::ALT), 120);
        assert_eq!(state.active_tab, 0);
        assert_eq!(state.session_id, tab1_id);

        // Background event for tab 2 updates tab 2 transcript and sets unread=Done.
        let mut bg_delta = mk_event(
            10,
            EventMsg::TextDelta {
                text: "Fixed parser".into(),
            },
        );
        bg_delta.session_id = tab2_id.clone();
        state.apply_event(&bg_delta);

        let mut bg_done = mk_event(
            11,
            EventMsg::TurnFinished {
                outcome: TurnOutcome::Completed,
                usage: TokenUsage::default(),
            },
        );
        bg_done.session_id = tab2_id.clone();
        state.apply_event(&bg_done);

        assert_eq!(state.tabs[1].unread, Some(TabUnread::Done));

        // Left-clicking tab 2 pill switches back and clears unread.
        let layout = compute_tab_bar_layout(&state, 120);
        let pill2_x = layout.pills[1].x_start + 1;
        assert!(state.handle_mouse_with_width(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: pill2_x,
                row: 0,
                modifiers: KeyModifiers::NONE,
            },
            120,
        ));
        assert_eq!(state.active_tab, 1);
        assert_eq!(state.tabs[1].unread, None);
        assert!(state.transcript.iter().any(|r| {
            matches!(r, TranscriptRow::AssistantText { text, .. } if text.contains("Fixed parser"))
        }));

        // Close tab 2 via Ctrl+W -> returns cleanly to tab 1.
        state.handle_key(ctrl('w'), 120);
        assert_eq!(state.tabs.len(), 1);
        assert_eq!(state.active_tab, 0);
        assert_eq!(state.session_id, tab1_id);
    }

    #[test]
    fn sidebar_is_borderless_and_prompts_do_not_inject_mode_directives() {
        let dir = TempDir::new().expect("tempdir");
        let mut state = TuiState::new(test_config(dir.path().to_path_buf()));

        // Prompts are sent verbatim; permission posture is enforced by the runtime,
        // not by prefixing the prompt with a directive.
        state.permission_posture = TuiPermissionPosture::Plan;
        for ch in "audit auth".chars() {
            state.handle_key(key(KeyCode::Char(ch)), 140);
        }
        let ops = state.handle_key(key(KeyCode::Enter), 140);
        assert!(matches!(
            &ops[0],
            Op::UserPrompt { text, .. } if text == "audit auth"
        ));
        assert!(matches!(
            state.transcript.first(),
            Some(TranscriptRow::UserCard {
                text,
                permission_posture: TuiPermissionPosture::Plan,
                ..
            }) if text == "audit auth"
        ));

        // Wide sidebar starts at width - 42 and has NO harsh vertical `│` border cell.
        let wide_buf = render_to_buffer(&state, 140, 40);
        let sidebar_x = 140 - 42;
        for y in 1..39 {
            let sym = wide_buf.cell((sidebar_x, y)).unwrap().symbol();
            assert_ne!(sym, "│", "unexpected harsh │ divider at ({sidebar_x}, {y})");
            assert_eq!(
                wide_buf.cell((sidebar_x, y)).unwrap().bg,
                state.theme.bg_panel
            );
        }
    }

    #[test]
    fn thinking_and_tools_collapse_expand_via_click_and_ctrl_o_with_human_labels() {
        use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};

        let dir = TempDir::new().expect("tempdir");
        let mut state = TuiState::new(test_config(dir.path().to_path_buf()));

        state.apply_event(&mk_event(
            1,
            EventMsg::ThinkingDelta {
                text: "First thought line\nSecond thought line".into(),
            },
        ));
        state.apply_event(&mk_event(
            2,
            EventMsg::ToolCallStarted {
                call_id: "c-read".into(),
                tool: "fs.read".into(),
                effect_class: "pure_read".into(),
                summary: Some("dino-game.html".into()),
                input_preview: None,
            },
        ));
        state.apply_event(&mk_event(
            3,
            EventMsg::ToolCallStarted {
                call_id: "c-edit".into(),
                tool: "fs.edit".into(),
                effect_class: "mutating".into(),
                summary: Some("src/main.rs".into()),
                input_preview: Some("@@ -1,1 +1,1 @@\n-old\n+new".into()),
            },
        ));
        state.apply_event(&mk_event(
            4,
            EventMsg::ToolCallCompleted {
                call_id: "c-edit".into(),
                tool: "fs.edit".into(),
                ok: true,
                duration_ms: 14,
                artifact_uri: None,
                output_preview: Some("updated src/main.rs".into()),
            },
        ));
        state.apply_event(&mk_event(
            5,
            EventMsg::ToolCallStarted {
                call_id: "c-shell".into(),
                tool: "shell.run".into(),
                effect_class: "process".into(),
                summary: Some("ls -la".into()),
                input_preview: Some("ls -la".into()),
            },
        ));
        state.apply_event(&mk_event(
            6,
            EventMsg::ToolCallCompleted {
                call_id: "c-shell".into(),
                tool: "shell.run".into(),
                ok: true,
                duration_ms: 9,
                artifact_uri: None,
                output_preview: Some("Cargo.toml".into()),
            },
        ));

        let buf = render_to_buffer(&state, 100, 32);
        let txt = buffer_text(&buf);
        assert!(txt.contains("Reading dino-game.html"), "txt:\n{txt}");
        assert!(txt.contains("Edited src/main.rs"), "txt:\n{txt}");
        assert!(txt.contains("Ran ls -la"), "txt:\n{txt}");
        assert!(
            !txt.contains("[pure_read]"),
            "raw effect class should be hidden when collapsed:\n{txt}"
        );
        assert!(txt.contains("- Thinking:"), "txt:\n{txt}");
        assert!(txt.contains("First thought line"), "txt:\n{txt}");

        // Find exact row of `- Thinking:` and click it to collapse.
        let find_row = |b: &Buffer, needle: &str| -> u16 {
            (0..b.area.height)
                .find(|&y| {
                    let line: String = (0..b.area.width)
                        .map(|x| b.cell((x, y)).unwrap().symbol())
                        .collect();
                    line.contains(needle)
                })
                .expect("expected needle in rendered buffer")
        };

        let click_at = |s: &mut TuiState, col: u16, row: u16| {
            let down = MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: col,
                row,
                modifiers: KeyModifiers::NONE,
            };
            let up = MouseEvent {
                kind: MouseEventKind::Up(MouseButton::Left),
                column: col,
                row,
                modifiers: KeyModifiers::NONE,
            };
            assert!(s.handle_mouse_with_size(down, 100, 32));
            assert!(s.handle_mouse_with_size(up, 100, 32));
        };

        let think_y = find_row(&buf, "- Thinking:");
        click_at(&mut state, 6, think_y);

        let collapsed_buf = render_to_buffer(&state, 100, 32);
        let collapsed_txt = buffer_text(&collapsed_buf);
        assert!(collapsed_txt.contains("+ Thought"), "txt:\n{collapsed_txt}");
        assert!(!collapsed_txt.contains("Second thought line"));

        // Click `+ Thought` to expand again.
        let thought_y = find_row(&collapsed_buf, "+ Thought");
        click_at(&mut state, 6, thought_y);
        assert!(buffer_text(&render_to_buffer(&state, 100, 32)).contains("Second thought line"));

        // Ctrl+O collapses all thinking blocks and sets default for subsequent blocks.
        state.handle_key(ctrl('o'), 100);
        assert!(state.thinking_collapsed_default);
        assert!(buffer_text(&render_to_buffer(&state, 100, 32)).contains("+ Thought"));

        // Next thinking block respects `thinking_collapsed_default == true`.
        state.apply_event(&mk_event(
            7,
            EventMsg::ThinkingDelta {
                text: "New hidden thought".into(),
            },
        ));
        let next_txt = buffer_text(&render_to_buffer(&state, 100, 32));
        assert!(next_txt.contains("+ Thought: New hidden thought"));

        // `fs.edit` auto-expands, while `fs.read` and `shell.run` start collapsed.
        assert!(txt.contains("┃ -old"), "txt:\n{txt}");
        assert!(txt.contains("┃ +new"), "txt:\n{txt}");
        assert!(txt.contains("── output ──"), "txt:\n{txt}");
        assert!(txt.contains("┃ updated src/main.rs"), "txt:\n{txt}");
        assert!(!txt.contains("[mutating]"), "txt:\n{txt}");
        assert!(!txt.contains("[process]"), "txt:\n{txt}");
        assert!(
            !txt.contains("Cargo.toml"),
            "shell.run should start collapsed:\n{txt}"
        );

        // Clicking `Ran ls -la` expands its clean tool detail drawer without raw `[process]`.
        let latest_buf = render_to_buffer(&state, 100, 32);
        let shell_y = find_row(&latest_buf, "Ran ls -la");
        click_at(&mut state, 6, shell_y);
        let expanded_tool_txt = buffer_text(&render_to_buffer(&state, 100, 32));
        assert!(
            !expanded_tool_txt.contains("[process]"),
            "txt:\n{expanded_tool_txt}"
        );
        assert!(
            expanded_tool_txt.contains("┃ ls -la"),
            "txt:\n{expanded_tool_txt}"
        );
        assert!(
            expanded_tool_txt.contains("Cargo.toml"),
            "txt:\n{expanded_tool_txt}"
        );

        // Clicking `Edited src/main.rs` collapses its auto-expanded preview drawer.
        let before_collapse_buf = render_to_buffer(&state, 100, 32);
        let edit_y = find_row(&before_collapse_buf, "Edited src/main.rs");
        click_at(&mut state, 6, edit_y);
        let collapsed_edit_txt = buffer_text(&render_to_buffer(&state, 100, 32));
        assert!(
            !collapsed_edit_txt.contains("updated src/main.rs"),
            "fs.edit should collapse on click:\n{collapsed_edit_txt}"
        );
    }

    #[test]
    fn opencode_borderless_autocomplete_scrolls_and_shows_empty_state() {
        let dir = TempDir::new().expect("tempdir");
        let mut cfg = test_config(dir.path().to_path_buf());
        cfg.runtime_info.skills = vec![("rust-audit".into(), "Audit safety".into())];
        let mut state = TuiState::new(cfg);

        // Typing `/` opens borderless full-width rail popup with >10 slash commands.
        state.handle_key(key(KeyCode::Char('/')), 100);
        let ac = state.prompt.autocomplete.as_ref().expect("popup open");
        assert!(ac.items.len() > 12);

        let buf = render_to_buffer(&state, 100, 32);
        let txt = buffer_text(&buf);
        assert!(txt.contains("┃"));
        assert!(!txt.contains('┌'), "unexpected box border in popup:\n{txt}");
        assert!(!txt.contains('┐'), "unexpected box border in popup:\n{txt}");

        // Scroll past row 10 and confirm selection viewport scrolls smoothly.
        for _ in 0..12 {
            state.handle_key(key(KeyCode::Down), 100);
        }
        let scrolled_sel = state.prompt.autocomplete.as_ref().unwrap().selected;
        assert_eq!(scrolled_sel, 12);
        let expected_label = state.prompt.autocomplete.as_ref().unwrap().items[scrolled_sel]
            .label
            .clone();
        let scrolled_txt = buffer_text(&render_to_buffer(&state, 100, 32));
        assert!(
            scrolled_txt.contains(&expected_label),
            "scrolled item `{expected_label}` missing:\n{scrolled_txt}"
        );
        assert!(!scrolled_txt.contains('┌'));

        // Wrap-around on Up from 0 -> last.
        state.prompt.autocomplete.as_mut().unwrap().selected = 0;
        let len = state.prompt.autocomplete.as_ref().unwrap().items.len();
        state.handle_key(key(KeyCode::Up), 100);
        assert_eq!(
            state.prompt.autocomplete.as_ref().unwrap().selected,
            len - 1
        );

        // Typing unmatched `/zzz` keeps popup open and shows empty-state row.
        for ch in "zzz".chars() {
            state.handle_key(key(KeyCode::Char(ch)), 100);
        }
        let empty_txt = buffer_text(&render_to_buffer(&state, 100, 32));
        assert!(
            empty_txt.contains("No matching commands"),
            "empty message missing:\n{empty_txt}"
        );

        // Clear and check `@skill:` appears in `@` completion.
        state.prompt.lines = vec![String::new()];
        state.prompt.cursor_col = 0;
        for ch in "@rust".chars() {
            state.handle_key(key(KeyCode::Char(ch)), 100);
        }
        let skill_txt = buffer_text(&render_to_buffer(&state, 100, 32));
        assert!(skill_txt.contains("@skill:rust-audit"), "txt:\n{skill_txt}");
    }

    #[test]
    fn prompt_history_slash_commands_sessions_providers_export_and_live_viewport_work() {
        let dir = TempDir::new().expect("tempdir");
        let mut cfg = test_config(dir.path().to_path_buf());
        cfg.runtime_info.skills = vec![("deploy".into(), "Deploy checks".into())];
        cfg.runtime_info.providers = vec![TuiProviderItem {
            id: "nvidia".into(),
            name: "NVIDIA NIM".into(),
            kind: "openai".into(),
            base_url: "https://integrate.api.nvidia.com/v1".into(),
            model: "nvidia/nemotron-3.5-super-vl-120b-a12b".into(),
            key_status: "set".into(),
            api_key_env: "NVIDIA_API_KEY".into(),
            custom: false,
        }];
        cfg.runtime_info.recent_sessions = vec![vikram_kernel::SessionSummary {
            session_id: "ses-past-1".into(),
            event_count: 4,
            last_ts_ms: 1_700_000_000_000,
            preview: "Previous debugging session".into(),
        }];

        let mut state = TuiState::new(cfg);

        // Submit two prompts to populate history.
        for prompt_text in ["first prompt", "second prompt"] {
            for ch in prompt_text.chars() {
                state.handle_key(key(KeyCode::Char(ch)), 120);
            }
            state.handle_key(key(KeyCode::Enter), 120);
        }
        state.handle_key(key(KeyCode::Up), 120);
        assert_eq!(state.prompt.lines[0], "second prompt");
        state.handle_key(key(KeyCode::Up), 120);
        assert_eq!(state.prompt.lines[0], "first prompt");
        state.handle_key(key(KeyCode::Down), 120);
        assert_eq!(state.prompt.lines[0], "second prompt");
        state.handle_key(key(KeyCode::Down), 120);
        assert_eq!(state.prompt.lines[0], "");

        // Test `/skills` & `/help` & `/export`.
        for cmd in ["/skills", "/help", "/export"] {
            for ch in cmd.chars() {
                state.handle_key(key(KeyCode::Char(ch)), 120);
            }
            state.handle_key(key(KeyCode::Enter), 120);
        }
        let exported = dir
            .path()
            .join(".vikram")
            .join("exports")
            .join("ses-test.md");
        assert!(
            exported.is_file(),
            "expected exported markdown at {exported:?}"
        );
        let export_md = std::fs::read_to_string(&exported).unwrap();
        assert!(export_md.contains("first prompt"));

        // `/provider` opens ProviderPicker -> Enter queues `pending_provider_switch`.
        for ch in "/provider".chars() {
            state.handle_key(key(KeyCode::Char(ch)), 120);
        }
        state.handle_key(key(KeyCode::Enter), 120);
        assert!(matches!(
            state.dialog,
            Some(DialogState::ProviderPicker { .. })
        ));
        state.handle_key(key(KeyCode::Enter), 120);
        assert_eq!(state.pending_provider_switch, Some(("nvidia".into(), None)));

        // `/sessions` opens SessionPicker -> Enter queues `pending_resume_session`.
        for ch in "/sessions".chars() {
            state.handle_key(key(KeyCode::Char(ch)), 120);
        }
        state.handle_key(key(KeyCode::Enter), 120);
        assert!(matches!(
            state.dialog,
            Some(DialogState::SessionPicker { .. })
        ));
        state.handle_key(key(KeyCode::Enter), 120);
        assert_eq!(state.pending_resume_session.as_deref(), Some("ses-past-1"));

        // LiveViewportFrame renders half-block pixels + cursor crosshair inside sidebar at width 140.
        state.live_viewport = Some(LiveViewportFrame {
            kind: LiveViewportKind::Browser,
            title: "example.com".into(),
            action: "click Login".into(),
            width: 8,
            height: 4,
            pixels: vec![[32, 128, 224]; 32],
            cursor: Some((3, 1)),
            frame_id: 1,
            image_path: None,
            source_dims: Some((8, 4)),
        });
        let vp_buf = render_to_buffer(&state, 140, 44);
        let vp_txt = buffer_text(&vp_buf);
        assert!(vp_txt.contains("Live Browser"), "vp_txt:\n{vp_txt}");
        assert!(vp_txt.contains('▀'), "half-block frame missing:\n{vp_txt}");
        assert!(vp_txt.contains('┼'), "cursor crosshair missing:\n{vp_txt}");
    }

    #[test]
    fn model_picker_connect_flow_and_provider_arg_switch_work() {
        let dir = TempDir::new().expect("tempdir");
        let mut cfg = test_config(dir.path().to_path_buf());
        cfg.runtime_info.providers = vec![
            TuiProviderItem {
                id: "nvidia".into(),
                name: "NVIDIA NIM".into(),
                kind: "openai".into(),
                base_url: "https://integrate.api.nvidia.com/v1".into(),
                model: "nvidia/test-model".into(),
                key_status: "set".into(),
                api_key_env: "NVIDIA_API_KEY".into(),
                custom: false,
            },
            TuiProviderItem {
                id: "openai".into(),
                name: "OpenAI".into(),
                kind: "openai".into(),
                base_url: "https://api.openai.com/v1".into(),
                model: "gpt-4o".into(),
                key_status: "missing".into(),
                api_key_env: "OPENAI_API_KEY".into(),
                custom: false,
            },
            TuiProviderItem {
                id: "ollama".into(),
                name: "Ollama".into(),
                kind: "openai".into(),
                base_url: "http://localhost:11434/v1".into(),
                model: String::new(),
                key_status: "local".into(),
                api_key_env: String::new(),
                custom: false,
            },
        ];
        let mut state = TuiState::new(cfg);
        let provider_label = state.provider_label.clone();

        // `/model` opens the ModelPicker and queues a live fetch for the active provider.
        for ch in "/model".chars() {
            state.handle_key(key(KeyCode::Char(ch)), 120);
        }
        state.handle_key(key(KeyCode::Enter), 120);
        assert!(matches!(
            state.dialog,
            Some(DialogState::ModelPicker { .. })
        ));
        assert_eq!(
            state.pending_model_fetch.as_deref(),
            Some(provider_label.as_str())
        );

        // Fetched models fill the picker; Enter switches provider+model.
        state.apply_model_fetch_result(Ok(vec!["alpha".into(), "beta".into()]));
        assert_eq!(state.filtered_models(), vec!["alpha", "beta"]);
        state.handle_key(key(KeyCode::Enter), 120);
        assert_eq!(
            state.pending_provider_switch,
            Some((provider_label.clone(), Some("alpha".into())))
        );

        // `/connect` opens the connect-mode picker; a missing-key provider asks for a key.
        for ch in "/connect".chars() {
            state.handle_key(key(KeyCode::Char(ch)), 120);
        }
        state.handle_key(key(KeyCode::Enter), 120);
        assert!(matches!(
            state.dialog,
            Some(DialogState::ProviderPicker { connect: true, .. })
        ));
        state.handle_key(key(KeyCode::Down), 120);
        state.handle_key(key(KeyCode::Enter), 120);
        assert!(matches!(
            state.dialog,
            Some(DialogState::ApiKeyInput { .. })
        ));
        for ch in "sk-test-123".chars() {
            state.handle_key(key(KeyCode::Char(ch)), 120);
        }
        state.handle_key(key(KeyCode::Enter), 120);
        assert_eq!(
            state.pending_provider_connect,
            Some(("openai".into(), "sk-test-123".into()))
        );

        // Esc on the key prompt returns to the connect picker.
        for ch in "/connect".chars() {
            state.handle_key(key(KeyCode::Char(ch)), 120);
        }
        state.handle_key(key(KeyCode::Enter), 120);
        state.handle_key(key(KeyCode::Down), 120);
        state.handle_key(key(KeyCode::Enter), 120);
        state.handle_key(key(KeyCode::Esc), 120);
        assert!(matches!(
            state.dialog,
            Some(DialogState::ProviderPicker { connect: true, .. })
        ));

        // A provider with no default model opens the model picker instead of failing.
        state.handle_key(key(KeyCode::Down), 120);
        state.handle_key(key(KeyCode::Enter), 120);
        assert!(matches!(
            state.dialog,
            Some(DialogState::ModelPicker { .. })
        ));
        assert_eq!(state.pending_model_fetch.as_deref(), Some("ollama"));

        // `/provider ollama` arg path does the same.
        state.dialog = None;
        state.pending_model_fetch = None;
        for ch in "/provider ollama".chars() {
            state.handle_key(key(KeyCode::Char(ch)), 120);
        }
        state.handle_key(key(KeyCode::Enter), 120);
        assert!(matches!(
            state.dialog,
            Some(DialogState::ModelPicker { .. })
        ));
        assert_eq!(state.pending_model_fetch.as_deref(), Some("ollama"));
    }

    #[test]
    fn custom_command_expand_autocomplete_and_help() {
        let dir = TempDir::new().expect("tempdir");
        let cmd_positional = TuiCustomCommand {
            name: "review".into(),
            description: "Review target file".into(),
            template: "Review $1 focus=$2 all=($ARGUMENTS)".into(),
            ..Default::default()
        };
        assert_eq!(
            cmd_positional.expand("src/lib.rs safety"),
            "Review src/lib.rs focus=safety all=(src/lib.rs safety)"
        );

        let cmd_append = TuiCustomCommand {
            name: "summarize".into(),
            description: "Summarize changes".into(),
            template: "Summarize cleanly".into(),
            ..Default::default()
        };
        assert_eq!(cmd_append.expand(""), "Summarize cleanly");
        assert_eq!(
            cmd_append.expand("crates/vikram-tui-v2"),
            "Summarize cleanly\n\ncrates/vikram-tui-v2"
        );

        let mut cfg = test_config(dir.path().to_path_buf());
        cfg.runtime_info.custom_commands = vec![cmd_positional, cmd_append];
        let mut state = TuiState::new(cfg);

        // `/` autocomplete includes custom commands.
        for ch in "/rev".chars() {
            state.handle_key(key(KeyCode::Char(ch)), 100);
        }
        let ac = state.prompt.autocomplete.as_ref().expect("autocomplete");
        assert!(
            ac.items
                .iter()
                .any(|i| i.label == "/review" && i.detail == "Review target file")
        );
        state.handle_key(key(KeyCode::Esc), 100);

        // Execute `/review src/lib.rs perf` -> submits the expanded prompt verbatim.
        state.prompt.lines = vec!["/review src/lib.rs perf".into()];
        state.prompt.cursor_col = state.prompt.lines[0].len();
        let ops = state.handle_key(key(KeyCode::Enter), 100);
        assert!(matches!(
            &ops[0],
            Op::UserPrompt { text, .. }
                if !text.contains("[Mode:")
                    && text.contains("Review src/lib.rs focus=perf all=(src/lib.rs perf)")
        ));

        // `/help` opens the searchable command palette including custom commands.
        for ch in "/help".chars() {
            state.handle_key(key(KeyCode::Char(ch)), 100);
        }
        state.handle_key(key(KeyCode::Enter), 100);
        assert!(matches!(state.dialog, Some(DialogState::ActionPalette(_))));
        let help_items = state.filtered_action_items();
        assert!(
            help_items
                .iter()
                .any(|item| { item.label == "/review" && item.detail == "Review target file" })
        );
        assert!(help_items.iter().any(|item| item.label == "/bot"));
        for ch in "review".chars() {
            state.handle_key(key(KeyCode::Char(ch)), 100);
        }
        assert!(
            state
                .filtered_action_items()
                .iter()
                .any(|item| item.label == "/review")
        );
    }

    #[test]
    fn custom_command_preserves_raw_args_switches_model_and_warns_on_unsupported_metadata() {
        let dir = TempDir::new().expect("tempdir");
        let mut cfg = test_config(dir.path().to_path_buf());
        cfg.runtime_info.custom_commands = vec![TuiCustomCommand {
            name: "review".into(),
            description: "Review".into(),
            template: "Review $ARGUMENTS!".into(),
            agent: Some("plan".into()),
            model: Some("openai/gpt-5#high".into()),
            subagent: Some(true),
        }];
        let mut state = TuiState::new(cfg);

        let ops = submit_line(&mut state, "/review   src/lib.rs  ");
        assert!(
            matches!(
                ops.as_slice(),
                [Op::UserPrompt { text, .. }] if text == "Review   src/lib.rs  !"
            ),
            "raw arguments must be preserved: {ops:?}"
        );
        assert_eq!(
            state.pending_provider_switch,
            Some(("openai".to_owned(), Some("gpt-5".to_owned())))
        );
        assert_eq!(state.pending_model_variant.as_deref(), Some("high"));
        let toasts: Vec<&str> = state
            .toasts
            .items
            .iter()
            .map(|toast| toast.message.as_str())
            .collect();
        assert!(
            toasts
                .iter()
                .any(|message| message.contains("subagent dispatch is not available")),
            "missing subagent warning: {toasts:?}"
        );
        assert!(
            toasts
                .iter()
                .any(|message| message.contains("Custom agent `plan` not found")),
            "missing unknown-agent warning: {toasts:?}"
        );
        assert!(
            toasts
                .iter()
                .any(|message| message.contains("variant `high` is not applied")),
            "missing variant warning: {toasts:?}"
        );
    }

    #[test]
    fn custom_command_resolves_agent_model_prompt_mode_and_limitations() {
        let dir = TempDir::new().expect("tempdir");
        let mut cfg = test_config(dir.path().to_path_buf());
        cfg.runtime_info.custom_commands = vec![TuiCustomCommand {
            name: "plan".into(),
            description: "Plan work".into(),
            template: "Plan $ARGUMENTS".into(),
            agent: Some("planner".into()),
            model: None,
            subagent: None,
        }];
        cfg.runtime_info.custom_agents = vec![TuiCustomAgent {
            name: "planner".into(),
            description: Some("Planner".into()),
            mode: "subagent".into(),
            model: Some("anthropic/claude#high".into()),
            prompt: Some("You are the planning agent.".into()),
            steps: Some(5),
            tools: vec![("*".into(), false), ("read".into(), true)],
            has_permission: true,
            has_temperature: true,
            has_options: true,
            hidden: false,
            source: ".vikram/agents/planner.md".into(),
        }];
        let mut state = TuiState::new(cfg);

        let ops = submit_line(&mut state, "/plan auth");
        assert!(
            matches!(
                ops.as_slice(),
                [Op::UserPrompt { text, .. }]
                    if text.contains("You are the planning agent.")
                        && text.ends_with("Plan auth")
                        && text.contains("[End custom agent instructions]")
            ),
            "agent prompt must be composed into the inline prompt: {ops:?}"
        );
        // Agent model is used when the command does not specify one.
        assert_eq!(
            state.pending_provider_switch,
            Some(("anthropic".to_owned(), Some("claude".to_owned())))
        );
        assert_eq!(state.pending_model_variant.as_deref(), Some("high"));
        let toasts: Vec<&str> = state
            .toasts
            .items
            .iter()
            .map(|toast| toast.message.as_str())
            .collect();
        assert!(
            toasts
                .iter()
                .any(|message| message.contains("subagent dispatch is not available")),
            "subagent mode must warn that TUI runs inline: {toasts:?}"
        );
        for needle in [
            "variant `high` is not applied",
            "tool toggles",
            "permissions",
            "steps",
            "sampling parameters",
            "options",
        ] {
            assert!(
                toasts.iter().any(|message| message.contains(needle)),
                "missing warning containing {needle:?}: {toasts:?}"
            );
        }

        // Command model wins over agent model and explicit `subagent: false` overrides
        // agent `mode: subagent` (OpenCode `subagent ?? mode === "subagent"`).
        let mut cfg = test_config(dir.path().to_path_buf());
        cfg.runtime_info.custom_commands = vec![TuiCustomCommand {
            name: "plan".into(),
            description: "Plan work".into(),
            template: "Plan $ARGUMENTS".into(),
            agent: Some("planner".into()),
            model: Some("openai/gpt-5".into()),
            subagent: Some(false),
        }];
        cfg.runtime_info.custom_agents = vec![TuiCustomAgent {
            name: "planner".into(),
            mode: "subagent".into(),
            model: Some("anthropic/claude#high".into()),
            prompt: None,
            source: "config.json".into(),
            ..Default::default()
        }];
        let mut state = TuiState::new(cfg);
        let ops = submit_line(&mut state, "/plan auth");
        assert!(
            matches!(ops.as_slice(), [Op::UserPrompt { text, .. }] if text == "Plan auth"),
            "{ops:?}"
        );
        assert_eq!(
            state.pending_provider_switch,
            Some(("openai".to_owned(), Some("gpt-5".to_owned())))
        );
        assert_eq!(state.pending_model_variant, None);
        let toasts: Vec<&str> = state
            .toasts
            .items
            .iter()
            .map(|toast| toast.message.as_str())
            .collect();
        assert!(
            !toasts
                .iter()
                .any(|message| message.contains("subagent dispatch")),
            "explicit subagent: false must not warn about subagent dispatch: {toasts:?}"
        );
    }

    #[test]
    fn custom_agents_slash_lists_discovered_agents() {
        let dir = TempDir::new().expect("tempdir");
        let mut cfg = test_config(dir.path().to_path_buf());
        cfg.runtime_info.custom_agents = vec![TuiCustomAgent {
            name: "reviewer".into(),
            description: Some("Review code".into()),
            mode: "all".into(),
            model: Some("openai/gpt-5#high".into()),
            prompt: None,
            hidden: false,
            source: ".vikram/agents/reviewer.md".into(),
            ..Default::default()
        }];
        let mut state = TuiState::new(cfg);
        let ops = submit_line(&mut state, "/custom-agents");
        assert!(ops.is_empty());
        assert!(matches!(state.dialog, Some(DialogState::ActionPalette(_))));
        let items = state.filtered_action_items();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].label, "reviewer");
        assert!(items[0].detail.contains("all mode"), "{}", items[0].detail);
        assert!(
            items[0].detail.contains(".vikram/agents/reviewer.md"),
            "{}",
            items[0].detail
        );
        assert!(
            items[0].detail.contains("openai/gpt-5#high"),
            "{}",
            items[0].detail
        );
    }

    #[test]
    fn slash_command_aliases_dispatch_to_canonical_commands() {
        let dir = TempDir::new().expect("tempdir");
        let mut state = TuiState::new(test_config(dir.path().to_path_buf()));

        let ops = submit_line(&mut state, "/models");
        assert!(ops.is_empty());
        assert!(matches!(
            state.dialog,
            Some(DialogState::ModelPicker { .. })
        ));
        assert_eq!(state.pending_model_fetch.as_deref(), Some("anthropic"));
        state.dialog = None;
        state.pending_model_fetch = None;

        let ops = submit_line(&mut state, "/permission plan");
        assert!(ops.is_empty());
        assert_eq!(
            state.pending_permission_switch,
            Some(TuiPermissionPosture::Plan)
        );
        state.pending_permission_switch = None;

        let ops = submit_line(&mut state, "/reasoning off");
        assert!(ops.is_empty());
        assert_eq!(state.pending_reasoning_switch, Some(TuiReasoningMode::Off));
        state.pending_reasoning_switch = None;

        let ops = submit_line(&mut state, "/agents");
        assert!(ops.is_empty());
        assert!(matches!(state.dialog, Some(DialogState::BotManager(_))));
        state.dialog = None;

        let ops = submit_line(&mut state, "/teams");
        assert!(ops.is_empty());
        assert!(matches!(state.dialog, Some(DialogState::HiveManager(_))));
        state.dialog = None;

        let ops = submit_line(&mut state, "/colors");
        assert!(ops.is_empty());
        assert!(matches!(
            state.dialog,
            Some(DialogState::ThemePicker { .. })
        ));
        state.dialog = None;

        for alias in ["/queue", "/pending"] {
            let ops = submit_line(&mut state, alias);
            assert!(ops.is_empty(), "{alias} must not emit ops");
            assert!(
                matches!(
                    state.dialog,
                    Some(DialogState::Queue {
                        mode: QueueDialogMode::List,
                        ..
                    })
                ),
                "{alias} must open the queue list panel"
            );
            state.dialog = None;
        }

        let ops = submit_line(&mut state, "/allow");
        assert!(ops.is_empty());
        assert_eq!(state.pending_approvals_op, Some(PendingApprovalsOp::List));
        state.pending_approvals_op = None;

        let ops = submit_line(&mut state, "/exit");
        assert_eq!(ops, vec![Op::Shutdown]);
        assert!(state.should_quit);
    }

    #[test]
    fn slash_commands_lists_only_custom_commands_and_help_hides_aliases() {
        let dir = TempDir::new().expect("tempdir");
        let mut cfg = test_config(dir.path().to_path_buf());
        cfg.runtime_info.custom_commands = vec![
            TuiCustomCommand {
                name: "review".into(),
                description: "Review target file".into(),
                template: "Review $ARGUMENTS".into(),
                ..Default::default()
            },
            TuiCustomCommand {
                name: "summarize".into(),
                description: String::new(),
                template: "Summarize cleanly".into(),
                ..Default::default()
            },
        ];
        let mut state = TuiState::new(cfg);

        for alias in ["/commands", "/custom"] {
            let ops = submit_line(&mut state, alias);
            assert!(ops.is_empty());
            assert!(matches!(state.dialog, Some(DialogState::ActionPalette(_))));
            let labels: Vec<String> = state
                .filtered_action_items()
                .into_iter()
                .map(|item| item.label)
                .collect();
            assert_eq!(
                labels,
                vec!["/review".to_owned(), "/summarize".to_owned()],
                "{alias} must list only configured custom commands"
            );
            state.dialog = None;
        }

        let ops = submit_line(&mut state, "/help");
        assert!(ops.is_empty());
        let labels: Vec<String> = state
            .filtered_action_items()
            .into_iter()
            .map(|item| item.label)
            .collect();
        assert!(labels.iter().any(|label| label == "/bot"));
        assert!(labels.iter().any(|label| label == "/review"));
        for alias in ["/models", "/agents", "/teams", "/?", "/allow", "/exit"] {
            assert!(
                !labels.iter().any(|label| label == alias),
                "alias {alias} must not appear in /help"
            );
        }
        state.dialog = None;

        // Slash-command autocomplete likewise only shows canonical command names.
        state.prompt.lines = vec![String::new()];
        state.prompt.cursor_row = 0;
        state.prompt.cursor_col = 0;
        state.prompt.autocomplete = None;
        state.handle_key(key(KeyCode::Char('/')), 120);
        let ac_labels: Vec<String> = state
            .prompt
            .autocomplete
            .as_ref()
            .expect("autocomplete")
            .items
            .iter()
            .map(|item| item.label.clone())
            .collect();
        assert!(ac_labels.iter().any(|label| label == "/bot"));
        assert!(
            !ac_labels
                .iter()
                .any(|label| label == "/agents" || label == "/models" || label == "/teams")
        );
    }

    #[test]
    fn retry_version_and_again_slash_commands_work() {
        let dir = TempDir::new().expect("tempdir");
        let mut state = TuiState::new(test_config(dir.path().to_path_buf()));

        let ops = submit_line(&mut state, "/retry");
        assert!(ops.is_empty());
        assert!(
            state
                .toasts
                .items
                .iter()
                .any(|toast| toast.message == "Nothing to retry yet")
        );
        assert!(
            !state
                .transcript
                .iter()
                .any(|row| matches!(row, TranscriptRow::UserCard { .. }))
        );

        let ops = submit_line(&mut state, "first prompt");
        assert!(
            matches!(ops.as_slice(), [Op::UserPrompt { text, .. }] if text == "first prompt"),
            "unexpected submit ops: {ops:?}"
        );
        let count_user_cards = |state: &TuiState| {
            state
                .transcript
                .iter()
                .filter(|row| {
                    matches!(
                        row,
                        TranscriptRow::UserCard { text, .. } if text == "first prompt"
                    )
                })
                .count()
        };
        assert_eq!(count_user_cards(&state), 1);

        let ops = submit_line(&mut state, "/again");
        assert!(
            matches!(ops.as_slice(), [Op::UserPrompt { text, .. }] if text == "first prompt"),
            "unexpected retry ops: {ops:?}"
        );
        assert_eq!(count_user_cards(&state), 2);

        let ops = submit_line(&mut state, "/version");
        assert!(ops.is_empty());
        let items = state.filtered_action_items();
        assert!(
            items
                .iter()
                .any(|item| { item.label == format!("vikram-os v{}", env!("CARGO_PKG_VERSION")) })
        );
        let workspace_label = format!("workspace: {}", state.workspace_root.display());
        assert!(
            items.iter().any(|item| item.label == workspace_label),
            "expected workspace label {workspace_label:?} in {items:?}"
        );
    }

    #[test]
    fn rich_tool_previews_diff_colors_and_new_tool_labels() {
        use crate::render::format_tool_label;
        use crate::state::ToolRowStatus;

        assert_eq!(
            format_tool_label("checkpoint.list", ToolRowStatus::Running),
            "Listing checkpoints"
        );
        assert_eq!(
            format_tool_label("checkpoint.restore", ToolRowStatus::Completed),
            "Restored checkpoint"
        );
        assert_eq!(
            format_tool_label("process.spawn", ToolRowStatus::Running),
            "Starting process"
        );
        assert_eq!(
            format_tool_label("process.read", ToolRowStatus::Completed),
            "Read process"
        );
        assert_eq!(
            format_tool_label("process.write", ToolRowStatus::Completed),
            "Wrote to process"
        );
        assert_eq!(
            format_tool_label("process.list", ToolRowStatus::Completed),
            "Listed processes"
        );
        assert_eq!(
            format_tool_label("process.kill", ToolRowStatus::Completed),
            "Stopped process"
        );
        assert_eq!(
            format_tool_label("session.search", ToolRowStatus::Running),
            "Searching sessions"
        );
        for st in [
            ToolRowStatus::Running,
            ToolRowStatus::Completed,
            ToolRowStatus::Failed,
            ToolRowStatus::Aborted,
        ] {
            let lbl = format_tool_label("subagent.spawn", st);
            assert!(
                !lbl.to_ascii_lowercase().contains("subagent"),
                "label must use Agent terminology, got: {lbl}"
            );
        }
        assert_eq!(
            format_tool_label("subagent.spawn", ToolRowStatus::Running),
            "Spawning agent"
        );
        assert_eq!(
            format_tool_label("subagent.spawn", ToolRowStatus::Completed),
            "Spawned agent"
        );

        let dir = TempDir::new().expect("tempdir");
        let mut state = TuiState::new(test_config(dir.path().to_path_buf()));
        state.apply_event(&mk_event(
            1,
            EventMsg::ToolCallStarted {
                call_id: "edit-1".into(),
                tool: "fs.write".into(),
                effect_class: "mutating".into(),
                summary: Some("src/foo.rs".into()),
                input_preview: Some("@@ -1,1 +1,1 @@\n-old_fn();\n+new_fn();".into()),
            },
        ));
        state.apply_event(&mk_event(
            2,
            EventMsg::ToolCallCompleted {
                call_id: "edit-1".into(),
                tool: "fs.write".into(),
                ok: true,
                duration_ms: 5,
                artifact_uri: None,
                output_preview: Some("wrote 24 bytes".into()),
            },
        ));

        let buf = render_to_buffer(&state, 100, 32);
        let txt = buffer_text(&buf);
        assert!(txt.contains("┃ @@ -1,1 +1,1 @@"), "txt:\n{txt}");
        assert!(txt.contains("┃ -old_fn();"), "txt:\n{txt}");
        assert!(txt.contains("┃ +new_fn();"), "txt:\n{txt}");
        assert!(txt.contains("┃ ── output ──"), "txt:\n{txt}");
        assert!(txt.contains("┃ wrote 24 bytes"), "txt:\n{txt}");

        // Verify diff colors inside preview rail.
        let find_cell_fg = |needle: &str| -> Color {
            for y in 0..buf.area.height {
                let row_str: String = (0..buf.area.width)
                    .map(|x| buf.cell((x, y)).unwrap().symbol())
                    .collect();
                if let Some(col) = row_str.find(needle) {
                    return buf.cell((col as u16, y)).unwrap().fg;
                }
            }
            panic!("missing `{needle}` in buffer");
        };
        assert_eq!(find_cell_fg("+new_fn();"), state.theme.accent);
        assert_eq!(find_cell_fg("-old_fn();"), state.theme.error);
        assert_eq!(find_cell_fg("@@ -1,1"), state.theme.info);
    }

    #[test]
    fn tab_close_button_recently_closed_stack_and_reopen() {
        use crate::state::compute_tab_bar_layout;
        use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};

        let dir = TempDir::new().expect("tempdir");
        let mut state = TuiState::new(test_config(dir.path().to_path_buf()));
        state.handle_key(ctrl('t'), 120);
        for ch in "work tab two".chars() {
            state.handle_key(key(KeyCode::Char(ch)), 120);
        }
        state.handle_key(key(KeyCode::Enter), 120);
        assert_eq!(state.tabs.len(), 2);

        let buf = render_to_buffer(&state, 120, 32);
        let tab_line: String = (0..120)
            .map(|x| buf.cell((x, 0)).unwrap().symbol())
            .collect();
        assert!(tab_line.contains('×'), "missing close glyph: {tab_line}");
        assert!(
            tab_line.contains(
                "ctrl+t new · ctrl+w close · ctrl+tab switch · ctrl+shift+t reopen · alt+1-9"
            ),
            "missing updated hint: {tab_line}"
        );

        // Click `×` on tab 2 -> closes tab 2 and pushes snapshot onto `closed_tabs`.
        let layout = compute_tab_bar_layout(&state, 120);
        let close_x = layout.pills[1].close_x_start;
        assert!(state.handle_mouse_with_width(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: close_x,
                row: 0,
                modifiers: KeyModifiers::NONE,
            },
            120,
        ));
        assert_eq!(state.tabs.len(), 1);
        assert_eq!(state.closed_tabs.len(), 1);
        assert_eq!(state.closed_tabs[0].title, "work tab two");

        // Reopen via `<leader>u` (`Ctrl+X` then `u`).
        state.handle_key(ctrl('x'), 120);
        state.handle_key(key(KeyCode::Char('u')), 120);
        assert_eq!(state.tabs.len(), 2);
        assert_eq!(state.active_tab, 1);
        assert_eq!(state.tabs[1].title, "work tab two");
        assert!(state.closed_tabs.is_empty());

        // `/reopen` when stack is empty toasts `"No recently closed tabs"`.
        for ch in "/reopen".chars() {
            state.handle_key(key(KeyCode::Char(ch)), 120);
        }
        state.handle_key(key(KeyCode::Enter), 120);
        assert!(
            state
                .toasts
                .items
                .iter()
                .any(|t| t.message == "No recently closed tabs")
        );

        // Verify `closed_tabs` cap at 25.
        for i in 0..30 {
            state.handle_key(ctrl('t'), 120);
            state.tabs[state.active_tab].title = format!("tab-{i}");
            state.close_active_tab(Instant::now());
        }
        assert_eq!(state.closed_tabs.len(), 25);
        assert_eq!(state.closed_tabs.last().unwrap().title, "tab-29");
    }

    #[test]
    fn session_tab_opencode_navigation_bindings_and_reopen_position() {
        let dir = TempDir::new().expect("tempdir");
        let mut state = TuiState::new(test_config(dir.path().to_path_buf()));
        for _ in 0..3 {
            state.handle_key(ctrl('t'), 120);
        }
        assert_eq!(state.tabs.len(), 4);
        let ids: Vec<String> = state.tabs.iter().map(|t| t.session_id.clone()).collect();

        // Ctrl+Tab / Alt+Down move next with wraparound; Ctrl+Shift+Tab / Alt+Up move previous.
        assert_eq!(state.active_tab, 3);
        state.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::CONTROL), 120);
        assert_eq!(state.active_tab, 0);
        state.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::ALT), 120);
        assert_eq!(state.active_tab, 1);
        state.handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::ALT), 120);
        assert_eq!(state.active_tab, 0);
        state.handle_key(
            KeyEvent::new(KeyCode::Tab, KeyModifiers::CONTROL | KeyModifiers::SHIFT),
            120,
        );
        assert_eq!(state.active_tab, 3);
        state.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::CONTROL), 120);
        assert_eq!(state.active_tab, 0);
        state.handle_key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::CONTROL), 120);
        assert_eq!(state.active_tab, 3);
        state.handle_key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::CONTROL), 120);
        assert_eq!(state.active_tab, 2);
        state.handle_key(
            KeyEvent::new(KeyCode::Tab, KeyModifiers::CONTROL | KeyModifiers::SHIFT),
            120,
        );
        assert_eq!(state.active_tab, 1);

        // Tab still cycles permission posture instead of switching tabs.
        state.handle_key(key(KeyCode::Tab), 120);
        assert_eq!(state.active_tab, 1);
        assert!(state.pending_permission_switch.is_some());
        state.permission_posture = TuiPermissionPosture::AcceptEdits;
        state.pending_permission_switch = None;

        // Ctrl+1..9 and leader 1..0 select tabs directly.
        state.handle_key(
            KeyEvent::new(KeyCode::Char('4'), KeyModifiers::CONTROL),
            120,
        );
        assert_eq!(state.active_tab, 3);
        state.handle_key(ctrl('x'), 120);
        state.handle_key(key(KeyCode::Char('2')), 120);
        assert_eq!(state.active_tab, 1);

        // Close a middle tab: active moves to the right neighbor, then Ctrl+Shift+T
        // restores the tab at its original index.
        state.handle_key(ctrl('w'), 120);
        assert_eq!(state.tabs.len(), 3);
        assert_eq!(state.active_tab, 1);
        assert_eq!(state.tabs[1].session_id, ids[2]);
        state.handle_key(
            KeyEvent::new(
                KeyCode::Char('T'),
                KeyModifiers::CONTROL | KeyModifiers::SHIFT,
            ),
            120,
        );
        assert_eq!(state.tabs.len(), 4);
        assert_eq!(
            state
                .tabs
                .iter()
                .map(|t| t.session_id.clone())
                .collect::<Vec<_>>(),
            ids
        );
        assert_eq!(state.active_tab, 1);
        assert_eq!(state.session_id, ids[1]);

        // With 10 tabs, Ctrl+0 and leader 0 select the tenth tab (index 9).
        for _ in 0..6 {
            state.handle_key(ctrl('t'), 120);
        }
        assert_eq!(state.tabs.len(), 10);
        let tenth = state.tabs[9].session_id.clone();
        state.handle_key(
            KeyEvent::new(KeyCode::Char('0'), KeyModifiers::CONTROL),
            120,
        );
        assert_eq!(state.active_tab, 9);
        assert_eq!(state.session_id, tenth);
        state.handle_key(ctrl('1'), 120);
        assert_eq!(state.active_tab, 0);
        state.handle_key(ctrl('x'), 120);
        state.handle_key(key(KeyCode::Char('0')), 120);
        assert_eq!(state.active_tab, 9);
        assert_eq!(state.session_id, tenth);
    }

    #[test]
    fn session_tab_unread_navigation_cycles_between_unread_tabs() {
        let dir = TempDir::new().expect("tempdir");
        let mut state = TuiState::new(test_config(dir.path().to_path_buf()));
        for _ in 0..3 {
            state.handle_key(ctrl('t'), 120);
        }
        assert_eq!(state.tabs.len(), 4);
        state.handle_key(ctrl('1'), 120);
        assert_eq!(state.active_tab, 0);

        let mark_background_done = |state: &mut TuiState, index: usize, seq: u64| {
            let mut ev = mk_event(
                seq,
                EventMsg::TurnFinished {
                    outcome: TurnOutcome::Completed,
                    usage: TokenUsage::default(),
                },
            );
            ev.session_id = state.tabs[index].session_id.clone();
            state.apply_event(&ev);
        };
        mark_background_done(&mut state, 1, 10);
        mark_background_done(&mut state, 3, 11);
        assert!(state.tabs[1].unread.is_some());
        assert!(state.tabs[3].unread.is_some());
        assert!(state.tabs[2].unread.is_none());

        // Alt+Shift+Down jumps to the next unread tab, skipping read tabs and clearing unread.
        state.handle_key(
            KeyEvent::new(KeyCode::Down, KeyModifiers::ALT | KeyModifiers::SHIFT),
            120,
        );
        assert_eq!(state.active_tab, 1);
        assert!(state.tabs[1].unread.is_none());
        state.handle_key(
            KeyEvent::new(KeyCode::Down, KeyModifiers::ALT | KeyModifiers::SHIFT),
            120,
        );
        assert_eq!(state.active_tab, 3);
        assert!(state.tabs[3].unread.is_none());

        // Alt+Shift+Up jumps to the previous unread tab.
        mark_background_done(&mut state, 1, 12);
        state.handle_key(
            KeyEvent::new(KeyCode::Up, KeyModifiers::ALT | KeyModifiers::SHIFT),
            120,
        );
        assert_eq!(state.active_tab, 1);
        assert!(state.tabs[1].unread.is_none());

        // Wraps forward from the last index back to an earlier unread tab.
        mark_background_done(&mut state, 0, 13);
        state.handle_key(
            KeyEvent::new(KeyCode::Down, KeyModifiers::ALT | KeyModifiers::SHIFT),
            120,
        );
        assert_eq!(state.active_tab, 0);
        assert!(state.tabs[0].unread.is_none());

        // With no unread tabs, unread navigation leaves the active tab unchanged.
        state.handle_key(
            KeyEvent::new(KeyCode::Down, KeyModifiers::ALT | KeyModifiers::SHIFT),
            120,
        );
        assert_eq!(state.active_tab, 0);
        state.handle_key(
            KeyEvent::new(KeyCode::Up, KeyModifiers::ALT | KeyModifiers::SHIFT),
            120,
        );
        assert_eq!(state.active_tab, 0);
    }

    fn config_with_tabs_store(workspace: PathBuf, store: PathBuf) -> TuiConfig {
        let mut cfg = test_config(workspace);
        cfg.tabs_store_path = Some(store);
        cfg
    }

    fn session_event(seq: u64, session_id: &str, msg: EventMsg) -> Event {
        Event {
            seq,
            session_id: session_id.into(),
            epoch: 1,
            ts_ms: 1_700_000_000_000 + seq,
            msg,
        }
    }

    #[test]
    fn tabs_persist_and_restore_across_launches_with_active_tab() {
        let dir = TempDir::new().expect("tempdir");
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        let store = dir.path().join("tui-tabs.json");
        let cfg = config_with_tabs_store(ws.clone(), store.clone());

        let mut state = TuiState::new(cfg.clone());
        state.open_new_tab(Instant::now());
        state.submit_user_prompt("second task".into(), Vec::new());
        state.select_tab(0);
        state.submit_user_prompt("first task".into(), Vec::new());
        state.select_tab(1);
        assert_eq!(state.tabs.len(), 2);
        let expected_sessions: Vec<String> =
            state.tabs.iter().map(|t| t.session_id.clone()).collect();
        assert_eq!(state.tabs[0].title, "first task");
        assert_eq!(state.tabs[1].title, "second task");
        assert_eq!(state.active_tab, 1);
        drop(state);

        let mut restored = TuiState::new(cfg.clone());
        assert!(restored.tabs_restored_from_store);
        assert_eq!(restored.tabs.len(), 2);
        assert_eq!(
            restored
                .tabs
                .iter()
                .map(|t| t.session_id.clone())
                .collect::<Vec<_>>(),
            expected_sessions
        );
        assert_eq!(restored.tabs[0].title, "first task");
        assert_eq!(restored.tabs[1].title, "second task");
        assert_eq!(restored.active_tab, 1);
        assert_eq!(restored.session_id, expected_sessions[1]);
        assert!(restored.transcript.is_empty());

        // Synthetic tab IDs avoid collisions with restored IDs.
        restored.open_new_tab(Instant::now());
        assert_eq!(restored.tabs.len(), 3);
        assert_eq!(
            restored
                .tabs
                .iter()
                .filter(|t| t.session_id == restored.session_id)
                .count(),
            1
        );
        assert!(restored.tabs[2].session_id.ends_with("-t3"));
    }

    #[test]
    fn tabs_are_scoped_per_workspace() {
        let dir = TempDir::new().expect("tempdir");
        let ws_a = dir.path().join("a");
        let ws_b = dir.path().join("b");
        std::fs::create_dir_all(&ws_a).unwrap();
        std::fs::create_dir_all(&ws_b).unwrap();
        let store = dir.path().join("tui-tabs.json");

        let mut a = TuiState::new(config_with_tabs_store(ws_a.clone(), store.clone()));
        a.open_new_tab(Instant::now());
        a.submit_user_prompt("alpha work".into(), Vec::new());
        let mut b = TuiState::new(config_with_tabs_store(ws_b.clone(), store.clone()));
        b.open_new_tab(Instant::now());
        b.submit_user_prompt("beta work".into(), Vec::new());
        assert_eq!(b.tabs.len(), 2);

        let raw = std::fs::read_to_string(&store).unwrap();
        let parsed: PersistedTabsFile = serde_json::from_str(&raw).unwrap();
        assert_eq!(parsed.0.len(), 2);
        assert!(parsed.0.values().any(|s| s.tabs[1].title == "alpha work"));
        assert!(parsed.0.values().any(|s| s.tabs[1].title == "beta work"));

        let a_restored = TuiState::new(config_with_tabs_store(ws_a, store.clone()));
        assert_eq!(a_restored.tabs.len(), 2);
        assert_eq!(a_restored.tabs[1].title, "alpha work");
        let b_restored = TuiState::new(config_with_tabs_store(ws_b, store));
        assert_eq!(b_restored.tabs.len(), 2);
        assert_eq!(b_restored.tabs[1].title, "beta work");
    }

    #[test]
    fn closed_tabs_are_not_persisted_across_restart() {
        let dir = TempDir::new().expect("tempdir");
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        let store = dir.path().join("tui-tabs.json");
        let cfg = config_with_tabs_store(ws.clone(), store.clone());

        let mut state = TuiState::new(cfg.clone());
        state.open_new_tab(Instant::now());
        state.submit_user_prompt("temporary work".into(), Vec::new());
        state.close_active_tab(Instant::now());
        assert_eq!(state.tabs.len(), 1);
        let saved = load_persisted_tabs(&store, &ws).expect("saved state");
        assert_eq!(saved.tabs.len(), 1);
        assert!(!saved.tabs.iter().any(|t| t.title.contains("temporary")));
        drop(state);

        let mut restarted = TuiState::new(cfg);
        assert_eq!(restarted.tabs.len(), 1);
        assert!(restarted.closed_tabs.is_empty());
        restarted.reopen_closed_tab(Instant::now());
        assert_eq!(restarted.tabs.len(), 1);
        assert!(
            restarted
                .toasts
                .items
                .iter()
                .any(|t| t.message == "No recently closed tabs")
        );
    }

    #[test]
    fn missing_or_corrupt_tab_store_falls_back_to_defaults() {
        let dir = TempDir::new().expect("tempdir");
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        let store = dir.path().join("tui-tabs.json");
        let cfg = config_with_tabs_store(ws, store.clone());

        let state = TuiState::new(cfg.clone());
        assert!(!state.tabs_restored_from_store);
        assert_eq!(state.tabs.len(), 1);
        assert_eq!(state.tabs[0].session_id, "ses-test");
        assert_eq!(state.active_tab, 0);

        std::fs::write(&store, b"{not valid json").unwrap();
        let state = TuiState::new(cfg.clone());
        assert!(!state.tabs_restored_from_store);
        assert_eq!(state.tabs.len(), 1);
        assert_eq!(state.tabs[0].session_id, "ses-test");

        std::fs::write(&store, b"[]").unwrap();
        let state = TuiState::new(cfg);
        assert!(!state.tabs_restored_from_store);
        assert_eq!(state.tabs.len(), 1);
        assert_eq!(state.tabs[0].session_id, "ses-test");
    }

    #[test]
    fn stale_session_tabs_drop_while_entity_tabs_survive() {
        let dir = TempDir::new().expect("tempdir");
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        let store = dir.path().join("tui-tabs.json");
        let cfg = config_with_tabs_store(ws.clone(), store.clone());

        save_for_cwd(
            &store,
            &ws,
            &PersistedCwdState {
                tabs: vec![
                    PersistedTab {
                        session_id: "ses-stale".into(),
                        title: "Stale".into(),
                        entity: Some(PersistedEntity::Session {
                            id: "ses-stale".into(),
                        }),
                    },
                    PersistedTab {
                        session_id: "bot-chat-qa".into(),
                        title: "QA bot".into(),
                        entity: Some(PersistedEntity::Bot { id: "qa".into() }),
                    },
                ],
                active_session_id: Some("ses-stale".into()),
            },
        )
        .unwrap();

        let mut state = TuiState::new(cfg.clone());
        assert_eq!(state.tabs.len(), 2);
        assert_eq!(state.active_tab, 0);
        let empty = HashMap::new();
        state.hydrate_tabs_from_store_events(&empty);
        assert_eq!(state.tabs.len(), 1);
        assert_eq!(state.tabs[0].session_id, "bot-chat-qa");
        assert_eq!(state.tabs[0].title, "QA bot");
        assert_eq!(state.active_tab, 0);
        assert_eq!(state.session_id, "bot-chat-qa");
        let saved = load_persisted_tabs(&store, &ws).unwrap();
        assert_eq!(saved.tabs.len(), 1);
        assert_eq!(saved.tabs[0].title, "QA bot");

        save_for_cwd(
            &store,
            &ws,
            &PersistedCwdState {
                tabs: vec![PersistedTab {
                    session_id: "ses-gone".into(),
                    title: "Gone".into(),
                    entity: Some(PersistedEntity::Session {
                        id: "ses-gone".into(),
                    }),
                }],
                active_session_id: Some("ses-gone".into()),
            },
        )
        .unwrap();
        let mut state = TuiState::new(cfg);
        assert_eq!(state.tabs.len(), 1);
        let empty = HashMap::new();
        state.hydrate_tabs_from_store_events(&empty);
        assert_eq!(state.tabs.len(), 1);
        assert_eq!(state.tabs[0].title, "New session");
        assert!(
            state.tabs[0].session_id.ends_with("-t2"),
            "sid={}",
            state.tabs[0].session_id
        );
        assert_eq!(state.active_tab, 0);
        let saved = load_persisted_tabs(&store, &ws).unwrap();
        assert_eq!(saved.tabs.len(), 1);
        assert_eq!(saved.tabs[0].title, "New session");
    }

    #[test]
    fn hydration_populates_restored_tabs_and_derives_placeholder_titles() {
        let dir = TempDir::new().expect("tempdir");
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        let store = dir.path().join("tui-tabs.json");
        let cfg = config_with_tabs_store(ws.clone(), store.clone());

        let mut state = TuiState::new(cfg.clone());
        state.open_new_tab(Instant::now());
        state.tabs[1].title = "Custom title".into();
        state.persist_tabs();
        let sid0 = state.tabs[0].session_id.clone();
        let sid1 = state.tabs[1].session_id.clone();
        drop(state);

        let mut restored = TuiState::new(cfg);
        assert!(restored.tabs_restored_from_store);
        assert_eq!(restored.active_tab, 1);
        assert_eq!(restored.tabs[0].title, "New session");
        assert_eq!(restored.tabs[1].title, "Custom title");

        let mut events_by_session = HashMap::new();
        events_by_session.insert(
            sid0.clone(),
            vec![
                session_event(
                    1,
                    &sid0,
                    EventMsg::UserPrompt {
                        text: "Fix login bug\nmore detail".into(),
                    },
                ),
                session_event(
                    2,
                    &sid0,
                    EventMsg::TextDelta {
                        text: "First tab done".into(),
                    },
                ),
            ],
        );
        events_by_session.insert(
            sid1.clone(),
            vec![
                session_event(
                    1,
                    &sid1,
                    EventMsg::UserPrompt {
                        text: "Should not rename".into(),
                    },
                ),
                session_event(
                    2,
                    &sid1,
                    EventMsg::TextDelta {
                        text: "Second tab output".into(),
                    },
                ),
            ],
        );

        restored.hydrate_tabs_from_store_events(&events_by_session);
        assert_eq!(restored.tabs.len(), 2);
        assert_eq!(restored.tabs[0].title, "Fix login bug");
        assert_eq!(restored.tabs[1].title, "Custom title");
        assert!(restored.tabs[0].transcript.iter().any(|r| matches!(
            r,
            TranscriptRow::AssistantText { text, .. } if text.contains("First tab done")
        )));
        assert!(restored.transcript.iter().any(|r| matches!(
            r,
            TranscriptRow::AssistantText { text, .. } if text.contains("Second tab output")
        )));
        assert_eq!(restored.session_id, sid1);
        let saved = load_persisted_tabs(&store, &ws).unwrap();
        assert_eq!(saved.tabs[0].title, "Fix login bug");
        assert_eq!(saved.tabs[1].title, "Custom title");
    }

    #[test]
    fn tab_persist_failure_sets_pending_notice() {
        let dir = TempDir::new().expect("tempdir");
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        let blocker = dir.path().join("blocker");
        std::fs::write(&blocker, b"x").unwrap();
        let store = blocker.join("tui-tabs.json");
        let mut state = TuiState::new(config_with_tabs_store(ws, store));
        assert!(state.pending_persist_notice.is_none());
        state.open_new_tab(Instant::now());
        let notice = state
            .pending_persist_notice
            .clone()
            .expect("persist failure notice");
        assert!(notice.contains("Failed to save tabs"), "notice={notice}");
    }

    #[tokio::test]
    async fn claude_spinner_plasma_sidebar_and_unified_hive_tab_work() {
        use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};

        let dir = TempDir::new().expect("tempdir");
        let mut cfg = test_config(dir.path().to_path_buf());
        cfg.runtime_info.bots = vec![
            ("sentinel".into(), "Security audit".into()),
            ("scribe".into(), "Docs".into()),
        ];
        cfg.runtime_info.hive_details = vec![TuiHiveInfo {
            id: "hive-alpha".into(),
            name: "alpha".into(),
            description: "Parallel refactor".into(),
            members: vec![
                ("sentinel".into(), "bot".into()),
                ("researcher".into(), "agent".into()),
            ],
            messages: vec![TuiHiveMessage {
                from_member: "sentinel".into(),
                to_member: Some("researcher".into()),
                body: "Check auth module".into(),
                ts_ms: 100,
            }],
        }];

        let mut state = TuiState::new(cfg);
        state.route = Route::Session;

        let belief_store = SharedBeliefStore::new();
        belief_store.update(|snap| {
            snap.active_sessions.insert(
                "ses-test".into(),
                SessionBelief {
                    session_id: "ses-test".into(),
                    epoch: 1,
                    state: SessionState::Running,
                    active_step: 1,
                    active_tools: vec!["fs.edit".into()],
                    summary: None,
                },
            );
            snap.active_sessions.insert(
                "subagent-coder-11223344".into(),
                SessionBelief {
                    session_id: "subagent-coder-11223344".into(),
                    epoch: 1,
                    state: SessionState::Running,
                    active_step: 1,
                    active_tools: vec!["fs.edit".into()],
                    summary: None,
                },
            );
            snap.active_sessions.insert(
                "subagent-researcher-deadbeef".into(),
                SessionBelief {
                    session_id: "subagent-researcher-deadbeef".into(),
                    epoch: 1,
                    state: SessionState::Running,
                    active_step: 2,
                    active_tools: vec![],
                    summary: None,
                },
            );
            snap.active_sessions.insert(
                "bot-sentinel-12345678".into(),
                SessionBelief {
                    session_id: "bot-sentinel-12345678".into(),
                    epoch: 1,
                    state: SessionState::Running,
                    active_step: 1,
                    active_tools: vec!["search.grep".into()],
                    summary: None,
                },
            );
        });
        state.apply_belief(&belief_store.load());

        // Claude 6-frame spinner advances on 120ms cadence (every 3 x 40ms ticks).
        let t0 = Instant::now();
        assert_eq!(
            state.current_claude_spinner(true),
            Some(CLAUDE_SPINNER_FRAMES[0])
        );
        state.tick_40ms_at(t0);
        state.tick_40ms_at(t0 + Duration::from_millis(40));
        assert_eq!(
            state.current_claude_spinner(true),
            Some(CLAUDE_SPINNER_FRAMES[0])
        );
        state.tick_40ms_at(t0 + Duration::from_millis(80));
        assert_eq!(
            state.current_claude_spinner(true),
            Some(CLAUDE_SPINNER_FRAMES[1])
        );
        assert_eq!(state.current_claude_spinner(false), None);

        let buf = render_to_buffer(&state, 140, 44);
        let txt = buffer_text(&buf);
        assert!(txt.contains("AGENTS"), "txt:\n{txt}");
        assert!(
            !render::build_sidebar_content(&state, 38)
                .iter()
                .any(|(l, _)| l.to_string().contains("vikram")),
            "main vikram session must NOT show under AGENTS:\n{txt}"
        );
        assert!(txt.contains("coder"), "txt:\n{txt}");
        assert!(txt.contains("-> coding"), "txt:\n{txt}");
        assert!(txt.contains("researcher"), "txt:\n{txt}");
        assert!(txt.contains("-> analyzing"), "txt:\n{txt}");
        assert!(txt.contains("BOTS"), "txt:\n{txt}");
        assert!(txt.contains("sentinel"), "txt:\n{txt}");
        assert!(txt.contains("-> searching"), "txt:\n{txt}");
        assert!(txt.contains("scribe"), "txt:\n{txt}");
        assert!(txt.contains("-> standby"), "txt:\n{txt}");
        assert!(txt.contains("HIVES"), "txt:\n{txt}");
        assert!(txt.contains("alpha"), "txt:\n{txt}");
        assert!(
            txt.contains("▪▪▪▪▪▪"),
            "active hive must render plasma:\n{txt}"
        );
        assert!(
            !txt.contains("2 members"),
            "Hives must NEVER show member counts:\n{txt}"
        );
        assert!(
            !txt.to_ascii_lowercase().contains("subagent"),
            "UI must not show `subagent`:\n{txt}"
        );

        // Click Hive row in sidebar -> opens unified Hive Workspace Tab (no modal!).
        let hive_row = (0..44u16)
            .find(|&y| {
                let line: String = (98..140)
                    .map(|x| buf.cell((x, y)).unwrap().symbol())
                    .collect();
                line.contains("alpha") && line.contains('▪')
            })
            .expect("hive row in sidebar");
        assert!(state.handle_mouse_with_size(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 105,
                row: hive_row,
                modifiers: KeyModifiers::NONE,
            },
            140,
            44,
        ));
        assert!(state.dialog.is_none());
        assert_eq!(
            state.active_entity,
            WorkspaceEntity::Hive {
                id: "hive-alpha".into()
            }
        );
        assert_eq!(state.session_id, "hive-chat-hive-alpha");
        assert_eq!(state.pending_hive_refresh.as_deref(), Some("hive-alpha"));

        // Render Hive workspace tab & verify header, member chips, and persisted message.
        let tab_txt = buffer_text(&render_to_buffer(&state, 140, 44));
        assert!(tab_txt.contains("Hive · alpha"), "tab:\n{tab_txt}");
        assert!(tab_txt.contains("@sentinel · bot"), "tab:\n{tab_txt}");
        assert!(tab_txt.contains("@researcher · agent"), "tab:\n{tab_txt}");
        assert!(
            tab_txt.contains("sentinel -> @researcher"),
            "tab:\n{tab_txt}"
        );
        assert!(tab_txt.contains("Check auth module"), "tab:\n{tab_txt}");

        // Type message + Enter in composer -> sets pending_hive_post AND emits Op::UserPrompt on hive-chat-hive-alpha.
        for ch in "Focus on token expiry".chars() {
            state.handle_key(key(KeyCode::Char(ch)), 140);
        }
        let ops = state.handle_key(key(KeyCode::Enter), 140);
        assert!(matches!(&ops[0], Op::UserPrompt { .. }));
        let sub = state.make_submission(ops[0].clone());
        assert_eq!(sub.session_id, "hive-chat-hive-alpha");
        assert_eq!(
            state.pending_hive_post,
            Some(("hive-alpha".into(), "Focus on token expiry".into()))
        );

        // Persist via `process_pending_hive_ops` and verify blackboard tuple + refresh.
        let store = KernelStore::open_in_memory()
            .await
            .expect("in-memory store");
        assert!(process_pending_hive_ops(&mut state, &store).await.unwrap());
        assert!(state.pending_hive_post.is_none());
        assert!(state.pending_hive_refresh.is_none());

        let tuples = store
            .query_tuples(
                "hive_msgs:hive-alpha",
                Some("hive_message"),
                vikram_kernel::now_ms(),
            )
            .await
            .unwrap();
        assert_eq!(tuples.len(), 1);
        assert_eq!(
            tuples[0].payload.get("body").and_then(|v| v.as_str()),
            Some("Focus on token expiry")
        );

        // Insert a second message with earlier ts_ms and verify `pending_hive_refresh` sorts ascending.
        let mut earlier_tuple = BlackboardTuple {
            id: "hmsg-earlier".into(),
            space: "hive_msgs:hive-alpha".into(),
            kind: "hive_message".into(),
            payload: Default::default(),
            owner: "sentinel".into(),
            expires_ms: i64::MAX as u64,
            created_ms: 50,
        };
        earlier_tuple.payload["id"] = "hmsg-earlier".into();
        earlier_tuple.payload["hive_id"] = "hive-alpha".into();
        earlier_tuple.payload["from_member"] = "sentinel".into();
        earlier_tuple.payload["to_member"] = "user".into();
        earlier_tuple.payload["body"] = "Earlier message".into();
        earlier_tuple.payload["ts_ms"] = 50u64.into();
        store.put_tuple(earlier_tuple).await.unwrap();

        state.pending_hive_refresh = Some("hive-alpha".into());
        assert!(process_pending_hive_ops(&mut state, &store).await.unwrap());
        assert_eq!(state.runtime_info.hive_details[0].messages.len(), 2);
        assert_eq!(
            state.runtime_info.hive_details[0].messages[0].body,
            "Earlier message"
        );
        assert_eq!(
            state.runtime_info.hive_details[0].messages[1].body,
            "Focus on token expiry"
        );

        // Secondary `/hives alpha` modal still works as an alias.
        for ch in "/hives alpha".chars() {
            state.handle_key(key(KeyCode::Char(ch)), 140);
        }
        state.handle_key(key(KeyCode::Enter), 140);
        assert!(matches!(state.dialog, Some(DialogState::HiveChat { .. })));
    }

    #[test]
    fn sidebar_idle_has_no_fake_activity_and_hive_plasma_hides_when_idle() {
        let dir = TempDir::new().expect("tempdir");
        let mut cfg = test_config(dir.path().to_path_buf());
        cfg.runtime_info.bot_details = vec![TuiBotInfo {
            name: "devops".into(),
            role: "Deployments".into(),
            soul: "Deploy safely".into(),
            preferred_model: Some("claude-sonnet-4".into()),
            allowed_tools: vec!["shell.run".into()],
        }];
        cfg.runtime_info.hive_details = vec![
            TuiHiveInfo {
                id: "berry".into(),
                name: "berry".into(),
                description: "Core feature hive".into(),
                members: vec![("devops".into(), "bot".into())],
                messages: Vec::new(),
            },
            TuiHiveInfo {
                id: "potatoarmy".into(),
                name: "potatoarmy".into(),
                description: "QA hive".into(),
                members: Vec::new(),
                messages: Vec::new(),
            },
        ];

        let mut state = TuiState::new(cfg);
        state.route = Route::Session;

        // Idle empty placeholder session in belief_snapshot must be ignored (no fake activity!).
        let belief_store = SharedBeliefStore::new();
        belief_store.update(|snap| {
            snap.active_sessions.insert(
                "ses-test".into(),
                SessionBelief {
                    session_id: "ses-test".into(),
                    epoch: 1,
                    state: SessionState::Idle,
                    active_step: 0,
                    active_tools: Vec::new(),
                    summary: None,
                },
            );
        });
        state.apply_belief(&belief_store.load());

        let buf = render_to_buffer(&state, 140, 44);
        let txt = buffer_text(&buf);
        assert!(
            !txt.contains("AGENTS"),
            "empty AGENTS section must stay hidden:\n{txt}"
        );
        assert!(
            !txt.contains("No active agents"),
            "idle placeholder must not render:\n{txt}"
        );
        assert!(
            !txt.contains("Awakeables"),
            "empty Awakeables section must stay hidden:\n{txt}"
        );
        assert!(
            !txt.contains("Active Tools"),
            "empty Active Tools section must stay hidden:\n{txt}"
        );
        assert!(
            !txt.contains("-> working"),
            "must not show fake working when idle:\n{txt}"
        );
        assert!(txt.contains("BOTS"));
        assert!(txt.contains("  devops"));
        assert!(txt.contains("    -> standby"));
        // Registered idle bot has NO spinner glyph before its name.
        for g in CLAUDE_SPINNER_FRAMES {
            assert!(
                !txt.contains(&format!("{g} devops")),
                "idle bot must have no spinner:\n{txt}"
            );
        }
        assert!(txt.contains("HIVES"));
        assert!(txt.contains("  berry"));
        assert!(txt.contains("  potatoarmy"));
        // Dormant Hives must hide Plasma completely and never show status or counts.
        assert!(!txt.contains('▪'), "idle hive must hide plasma:\n{txt}");
        assert!(
            !txt.contains("running"),
            "hive must never show status:\n{txt}"
        );
        assert!(
            !txt.contains("(1)"),
            "hive must never show member count:\n{txt}"
        );
        assert!(!txt.to_ascii_lowercase().contains("subagent"));

        // Now activate devops bot via EntityActivity -> spinner activates AND berry's Plasma activates!
        state.apply_event(&mk_event(
            1,
            EventMsg::EntityActivity(vikram_kernel::EntityActivityEvent {
                entity_id: "devops".into(),
                display_name: "devops".into(),
                entity_type: vikram_kernel::EntityType::Bot,
                activity: vikram_kernel::ActivityState::Deploying,
                task: Some("prod release".into()),
                timestamp_ms: 1000,
            }),
        ));

        let active_buf = render_to_buffer(&state, 140, 44);
        let active_txt = buffer_text(&active_buf);
        assert!(
            active_txt.contains("· devops"),
            "active bot shows spinner:\n{active_txt}"
        );
        assert!(
            active_txt.contains("-> deploying"),
            "active bot shows deploying:\n{active_txt}"
        );
        // Berry row has Plasma because its member devops is active; potatoarmy row has NO Plasma.
        let berry_row = (0..44u16)
            .find(|&y| {
                let row: String = (98..140)
                    .map(|x| active_buf.cell((x, y)).unwrap().symbol())
                    .collect();
                row.contains("berry")
            })
            .expect("berry row");
        let potato_row = (0..44u16)
            .find(|&y| {
                let row: String = (98..140)
                    .map(|x| active_buf.cell((x, y)).unwrap().symbol())
                    .collect();
                row.contains("potatoarmy")
            })
            .expect("potatoarmy row");
        let berry_line: String = (98..140)
            .map(|x| active_buf.cell((x, berry_row)).unwrap().symbol())
            .collect();
        let potato_line: String = (98..140)
            .map(|x| active_buf.cell((x, potato_row)).unwrap().symbol())
            .collect();
        assert!(
            berry_line.contains("▪▪▪▪▪▪"),
            "active berry must show plasma: {berry_line}"
        );
        assert!(
            !potato_line.contains('▪'),
            "idle potatoarmy must hide plasma: {potato_line}"
        );

        // Monotonicity: stale timestamp < 1000 must NOT overwrite Deploying; newer timestamp == Completed deactivates both spinner and Plasma!
        state.apply_event(&mk_event(
            2,
            EventMsg::EntityActivity(vikram_kernel::EntityActivityEvent {
                entity_id: "devops".into(),
                display_name: "devops".into(),
                entity_type: vikram_kernel::EntityType::Bot,
                activity: vikram_kernel::ActivityState::Standby,
                task: None,
                timestamp_ms: 500,
            }),
        ));
        assert_eq!(
            state.entity_activities.get("devops").unwrap().activity,
            vikram_kernel::ActivityState::Deploying
        );

        state.apply_event(&mk_event(
            3,
            EventMsg::EntityActivity(vikram_kernel::EntityActivityEvent {
                entity_id: "devops".into(),
                display_name: "devops".into(),
                entity_type: vikram_kernel::EntityType::Bot,
                activity: vikram_kernel::ActivityState::Completed,
                task: None,
                timestamp_ms: 2000,
            }),
        ));
        let done_txt = buffer_text(&render_to_buffer(&state, 140, 44));
        assert!(
            done_txt.contains("  devops"),
            "completed bot must have no spinner:\n{done_txt}"
        );
        assert!(done_txt.contains("-> completed"));
        assert!(
            !done_txt.contains('▪'),
            "completed hive must hide plasma:\n{done_txt}"
        );
    }

    #[tokio::test]
    async fn unified_workspace_tabs_dedup_hover_close_reopen_background_and_registry_events() {
        use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};

        let dir = TempDir::new().expect("tempdir");
        let mut cfg = test_config(dir.path().to_path_buf());
        cfg.runtime_info.bot_details = vec![TuiBotInfo {
            name: "coder".into(),
            role: "Rust engineer".into(),
            soul: "Write clean Rust".into(),
            preferred_model: Some("claude-sonnet-4".into()),
            allowed_tools: vec!["fs.read".into(), "fs.edit".into()],
        }];
        let mut state = TuiState::new(cfg);
        state.route = Route::Session;

        // Add active Agent via EntityActivity.
        state.apply_event(&mk_event(
            1,
            EventMsg::EntityActivity(vikram_kernel::EntityActivityEvent {
                entity_id: "agent-arch-1".into(),
                display_name: "architect".into(),
                entity_type: vikram_kernel::EntityType::Agent,
                activity: vikram_kernel::ActivityState::Planning,
                task: Some("Design tabs".into()),
                timestamp_ms: 100,
            }),
        ));

        let buf = render_to_buffer(&state, 140, 44);
        let find_sidebar_row = |needle: &str| -> u16 {
            (0..44u16)
                .find(|&y| {
                    let row: String = (98..140)
                        .map(|x| buf.cell((x, y)).unwrap().symbol())
                        .collect();
                    row.contains(needle)
                })
                .unwrap_or_else(|| panic!("missing `{needle}` in sidebar"))
        };
        let agent_row = find_sidebar_row("architect");
        let bot_row = find_sidebar_row("coder");

        // Hover sets hovered_sidebar without opening a tab.
        assert!(state.handle_mouse_with_size(
            MouseEvent {
                kind: MouseEventKind::Moved,
                column: 105,
                row: bot_row,
                modifiers: KeyModifiers::NONE,
            },
            140,
            44,
        ));
        assert_eq!(
            state.hovered_sidebar,
            Some(SidebarHitTarget::Bot {
                id: "coder".into(),
                name: "coder".into(),
            })
        );
        assert_eq!(state.tabs.len(), 1);

        // Click Agent -> opens WorkspaceEntity::Agent tab.
        assert!(state.handle_mouse_with_size(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 105,
                row: agent_row,
                modifiers: KeyModifiers::NONE,
            },
            140,
            44,
        ));
        assert_eq!(state.tabs.len(), 2);
        assert_eq!(
            state.active_entity,
            WorkspaceEntity::Agent {
                id: "agent-arch-1".into()
            }
        );
        assert_eq!(state.session_id, "agent-arch-1");
        let agent_txt = buffer_text(&render_to_buffer(&state, 140, 44));
        assert!(
            agent_txt.contains("Agent · architect"),
            "agent tab:\n{agent_txt}"
        );
        assert!(
            agent_txt.contains("Task: Design tabs"),
            "agent tab:\n{agent_txt}"
        );

        // Click Bot -> opens WorkspaceEntity::Bot tab (`bot-chat-coder`).
        assert!(state.handle_mouse_with_size(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 105,
                row: bot_row,
                modifiers: KeyModifiers::NONE,
            },
            140,
            44,
        ));
        assert_eq!(state.tabs.len(), 3);
        assert_eq!(
            state.active_entity,
            WorkspaceEntity::Bot { id: "coder".into() }
        );
        assert_eq!(state.session_id, "bot-chat-coder");
        let bot_txt = buffer_text(&render_to_buffer(&state, 140, 44));
        assert!(bot_txt.contains("Bot · coder"), "bot tab:\n{bot_txt}");
        assert!(bot_txt.contains("Rust engineer"), "bot tab:\n{bot_txt}");

        // Submit prompt in Bot tab -> emits Op::UserPrompt on `bot-chat-coder`.
        for ch in "Review lib.rs".chars() {
            state.handle_key(key(KeyCode::Char(ch)), 140);
        }
        let bot_ops = state.handle_key(key(KeyCode::Enter), 140);
        assert!(matches!(&bot_ops[0], Op::UserPrompt { .. }));
        assert_eq!(
            state.make_submission(bot_ops[0].clone()).session_id,
            "bot-chat-coder"
        );

        // Clicking Agent again switches to existing Agent tab (ZERO duplicate tabs!).
        assert!(state.handle_mouse_with_size(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 105,
                row: agent_row,
                modifiers: KeyModifiers::NONE,
            },
            140,
            44,
        ));
        assert_eq!(state.tabs.len(), 3);
        assert_eq!(
            state.active_entity,
            WorkspaceEntity::Agent {
                id: "agent-arch-1".into()
            }
        );

        // Background EventMsg for `bot-chat-coder` updates Bot tab transcript & unread!
        let mut bg_ev = mk_event(
            20,
            EventMsg::TextDelta {
                text: "Reviewed lib.rs cleanly.".into(),
            },
        );
        bg_ev.session_id = "bot-chat-coder".into();
        state.apply_event(&bg_ev);
        let mut bg_done = mk_event(
            21,
            EventMsg::TurnFinished {
                outcome: TurnOutcome::Completed,
                usage: TokenUsage::default(),
            },
        );
        bg_done.session_id = "bot-chat-coder".into();
        state.apply_event(&bg_done);
        assert!(state.tabs[2].transcript.iter().any(|r| {
            matches!(r, TranscriptRow::AssistantText { text, .. } if text.contains("Reviewed lib.rs cleanly."))
        }));
        assert_eq!(state.tabs[2].unread, Some(crate::state::TabUnread::Done));

        // Close Bot tab and reopen via sidebar click -> preserves conversation & sets pending_entity_hydrate!
        state.close_tab(2, Instant::now());
        assert_eq!(state.tabs.len(), 2);
        assert!(state.handle_mouse_with_size(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 105,
                row: bot_row,
                modifiers: KeyModifiers::NONE,
            },
            140,
            44,
        ));
        assert_eq!(state.tabs.len(), 3);
        assert_eq!(
            state.pending_entity_hydrate,
            Some(WorkspaceEntity::Bot { id: "coder".into() })
        );
        assert!(state.transcript.iter().any(|r| {
            matches!(r, TranscriptRow::AssistantText { text, .. } if text.contains("Reviewed lib.rs cleanly."))
        }));

        // RegistryChanged::Created triggers pending_registry_refresh and reloads from KernelStore.
        let store = KernelStore::open_in_memory().await.unwrap();
        let mut bot_tuple = BlackboardTuple {
            id: "bot:qa".into(),
            space: "bots".into(),
            kind: "bot_definition".into(),
            payload: Default::default(),
            owner: "qa".into(),
            expires_ms: i64::MAX as u64,
            created_ms: 10,
        };
        bot_tuple.payload["id"] = "qa".into();
        bot_tuple.payload["name"] = "qa".into();
        bot_tuple.payload["role"] = "Quality checks".into();
        bot_tuple.payload["soul_prompt"] = "Check tests".into();
        store.put_tuple(bot_tuple).await.unwrap();

        state.apply_event(&mk_event(
            30,
            EventMsg::RegistryChanged {
                entity_type: vikram_kernel::EntityType::Bot,
                entity_id: "qa".into(),
                name: "qa".into(),
                change: vikram_kernel::RegistryChangeKind::Created,
            },
        ));
        assert!(state.pending_registry_refresh);
        assert!(
            refresh_registry_from_store(&mut state, &store)
                .await
                .unwrap()
        );
        assert!(
            state
                .runtime_info
                .bot_details
                .iter()
                .any(|b| b.name == "qa")
        );

        // Safe entity deletion: RegistryChanged::Removed removes from runtime_info and marks open tab cleanly.
        state.apply_event(&mk_event(
            31,
            EventMsg::RegistryChanged {
                entity_type: vikram_kernel::EntityType::Bot,
                entity_id: "coder".into(),
                name: "coder".into(),
                change: vikram_kernel::RegistryChangeKind::Removed,
            },
        ));
        assert!(!state.runtime_info.bots.iter().any(|(n, _)| n == "coder"));
        assert!(state.active_entity_removed);
        let removed_txt = buffer_text(&render_to_buffer(&state, 140, 44));
        assert!(
            removed_txt.contains("[removed]"),
            "removed badge:\n{removed_txt}"
        );
    }

    #[test]
    fn per_bot_and_per_hive_multi_session_switching_works() {
        let dir = TempDir::new().expect("tempdir");
        let mut cfg = test_config(dir.path().to_path_buf());
        cfg.runtime_info.bot_details = vec![TuiBotInfo {
            name: "devops".into(),
            role: "Deploy".into(),
            soul: "Deploy safely".into(),
            preferred_model: None,
            allowed_tools: vec![],
        }];
        cfg.runtime_info.hive_details = vec![TuiHiveInfo {
            id: "berry".into(),
            name: "berry".into(),
            description: "Berry team".into(),
            members: vec![("devops".into(), "bot".into())],
            messages: vec![TuiHiveMessage {
                from_member: "devops".into(),
                to_member: None,
                body: "Initial berry status".into(),
                ts_ms: 100,
            }],
        }];

        let mut state = TuiState::new(cfg);
        state.route = Route::Session;

        // 1. Open `berry` Hive tab -> starts on `hive-chat-berry`.
        assert!(state.open_entity_tab(
            WorkspaceEntity::Hive { id: "berry".into() },
            "berry",
            Instant::now(),
        ));
        assert_eq!(state.session_id, "hive-chat-berry");
        assert_eq!(state.hive_msgs_space_for("berry"), "hive_msgs:berry");

        // Post in primary session.
        for ch in "Session 1 berry msg".chars() {
            state.handle_key(key(KeyCode::Char(ch)), 140);
        }
        state.handle_key(key(KeyCode::Enter), 140);
        assert!(buffer_text(&render_to_buffer(&state, 140, 44)).contains("Session 1 berry msg"));

        // Run `/new` inside `berry` -> creates `hive-chat-berry--2` on the SAME tab!
        for ch in "/new".chars() {
            state.handle_key(key(KeyCode::Char(ch)), 140);
        }
        state.handle_key(key(KeyCode::Enter), 140);
        assert_eq!(state.tabs.len(), 2);
        assert_eq!(
            state.active_entity,
            WorkspaceEntity::Hive { id: "berry".into() }
        );
        assert_eq!(state.session_id, "hive-chat-berry--2");
        assert_eq!(state.hive_msgs_space_for("berry"), "hive_msgs:berry--2");
        let s2_txt = buffer_text(&render_to_buffer(&state, 140, 44));
        assert!(s2_txt.contains("hive-chat-berry--2"), "header:\n{s2_txt}");
        assert!(!s2_txt.contains("Session 1 berry msg"));

        // Run `/sessions` -> scoped to `berry` (`hive-chat-berry`, `hive-chat-berry--2`, `+ New session`).
        for ch in "/sessions".chars() {
            state.handle_key(key(KeyCode::Char(ch)), 140);
        }
        state.handle_key(key(KeyCode::Enter), 140);
        assert!(matches!(
            state.dialog,
            Some(DialogState::SessionPicker { .. })
        ));
        let scoped = state.filtered_sessions();
        assert!(scoped.iter().any(|s| s.session_id == "hive-chat-berry"));
        assert!(scoped.iter().any(|s| s.session_id == "hive-chat-berry--2"));
        assert!(!scoped.iter().any(|s| s.session_id == "ses-test"));
        assert!(state.session_picker_has_new_option());

        // Select `hive-chat-berry` (index 0) -> switches back and restores its earlier messages!
        state.handle_key(key(KeyCode::Enter), 140);
        assert_eq!(state.session_id, "hive-chat-berry");
        let restored_txt = buffer_text(&render_to_buffer(&state, 140, 44));
        assert!(
            restored_txt.contains("Session 1 berry msg"),
            "restored:\n{restored_txt}"
        );

        // 2. Equivalent Bot multi-session test (`bot-chat-devops` <-> `bot-chat-devops--2`).
        assert!(state.open_entity_tab(
            WorkspaceEntity::Bot {
                id: "devops".into()
            },
            "devops",
            Instant::now(),
        ));
        assert_eq!(state.session_id, "bot-chat-devops");
        for ch in "First devops prompt".chars() {
            state.handle_key(key(KeyCode::Char(ch)), 140);
        }
        state.handle_key(key(KeyCode::Enter), 140);

        for ch in "/new".chars() {
            state.handle_key(key(KeyCode::Char(ch)), 140);
        }
        state.handle_key(key(KeyCode::Enter), 140);
        assert_eq!(state.session_id, "bot-chat-devops--2");
        assert!(state.transcript.is_empty());

        for ch in "/sessions".chars() {
            state.handle_key(key(KeyCode::Char(ch)), 140);
        }
        state.handle_key(key(KeyCode::Enter), 140);
        let bot_sessions = state.filtered_sessions();
        assert!(
            bot_sessions
                .iter()
                .any(|s| s.session_id == "bot-chat-devops")
        );
        assert!(
            bot_sessions
                .iter()
                .any(|s| s.session_id == "bot-chat-devops--2")
        );
        assert!(
            !bot_sessions
                .iter()
                .any(|s| s.session_id == "hive-chat-berry")
        );

        // Switch back to `bot-chat-devops`.
        state.handle_key(key(KeyCode::Enter), 140);
        assert_eq!(state.session_id, "bot-chat-devops");
        assert!(state.transcript.iter().any(|r| {
            matches!(r, TranscriptRow::UserCard { text, .. } if text == "First devops prompt")
        }));
    }

    #[tokio::test]
    async fn entity_hydration_from_kernel_store_and_reduced_motion_render_work() {
        let dir = TempDir::new().expect("tempdir");
        let mut cfg = test_config(dir.path().to_path_buf());
        cfg.runtime_info.bot_details = vec![TuiBotInfo {
            name: "qa".into(),
            role: "QA".into(),
            soul: "Check".into(),
            preferred_model: None,
            allowed_tools: vec![],
        }];
        let mut state = TuiState::new(cfg);
        state.route = Route::Session;
        state.reduced_motion = true;

        // Active bot with reduced_motion shows static `✳` across ticks.
        state.apply_event(&mk_event(
            1,
            EventMsg::EntityActivity(vikram_kernel::EntityActivityEvent {
                entity_id: "qa".into(),
                display_name: "qa".into(),
                entity_type: vikram_kernel::EntityType::Bot,
                activity: vikram_kernel::ActivityState::Working,
                task: None,
                timestamp_ms: 100,
            }),
        ));
        let buf1 = buffer_text(&render_to_buffer(&state, 140, 44));
        state.tick_40ms();
        state.tick_40ms();
        state.tick_40ms();
        let buf2 = buffer_text(&render_to_buffer(&state, 140, 44));
        assert!(buf1.contains("✳ qa"), "buf1:\n{buf1}");
        assert_eq!(buf1, buf2, "reduced_motion must remain static across ticks");

        // Store events for `bot-chat-qa`, open tab, hydrate via `process_pending_store_ops`.
        let store = KernelStore::open_in_memory().await.unwrap();
        let bus = EventBus::new(store.clone());
        bus.publish(
            "bot-chat-qa",
            1,
            EventMsg::TextDelta {
                text: "Hydrated QA summary".into(),
            },
        )
        .await
        .unwrap();

        assert!(state.open_entity_tab(
            WorkspaceEntity::Bot { id: "qa".into() },
            "qa",
            Instant::now()
        ));
        assert!(state.pending_entity_hydrate.is_some());
        assert!(process_pending_store_ops(&mut state, &store).await.unwrap());
        assert!(state.pending_entity_hydrate.is_none());
        assert!(state.transcript.iter().any(|r| {
            matches!(r, TranscriptRow::AssistantText { text, .. } if text.contains("Hydrated QA summary"))
        }));
    }

    #[test]
    fn expanded_tool_hides_effect_class_and_empty_sidebar_sections_stay_hidden() {
        use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};

        let dir = TempDir::new().expect("tempdir");
        let mut state = TuiState::new(test_config(dir.path().to_path_buf()));
        state.route = Route::Session;

        // With empty agents/bots/hives/active_tools/awakeables, none of those headers or placeholders render.
        let empty_txt = buffer_text(&render_to_buffer(&state, 140, 40));
        assert!(!empty_txt.contains("AGENTS"), "empty_txt:\n{empty_txt}");
        assert!(!empty_txt.contains("BOTS"), "empty_txt:\n{empty_txt}");
        assert!(!empty_txt.contains("HIVES"), "empty_txt:\n{empty_txt}");
        assert!(
            !empty_txt.contains("Active Tools"),
            "empty_txt:\n{empty_txt}"
        );
        assert!(!empty_txt.contains("Awakeables"), "empty_txt:\n{empty_txt}");
        assert!(!empty_txt.contains("No active agents"));
        assert!(!empty_txt.contains("No bots configured"));
        assert!(!empty_txt.contains("No hives configured"));

        // Add an agent, bot, and hive -> sections appear immediately; remove bot -> BOTS disappears.
        state.runtime_info.bots = vec![("ops".into(), "Deploy".into())];
        state.runtime_info.hives = vec![("alpha".into(), 1)];
        state.apply_event(&mk_event(
            1,
            EventMsg::EntityActivity(vikram_kernel::EntityActivityEvent {
                entity_id: "agent-1".into(),
                display_name: "planner".into(),
                entity_type: vikram_kernel::EntityType::Agent,
                activity: vikram_kernel::ActivityState::Planning,
                task: Some("Outline".into()),
                timestamp_ms: 100,
            }),
        ));
        let pop_txt = buffer_text(&render_to_buffer(&state, 140, 40));
        assert!(pop_txt.contains("AGENTS"), "pop_txt:\n{pop_txt}");
        assert!(pop_txt.contains("BOTS"), "pop_txt:\n{pop_txt}");
        assert!(pop_txt.contains("HIVES"), "pop_txt:\n{pop_txt}");

        state.apply_event(&mk_event(
            2,
            EventMsg::RegistryChanged {
                entity_type: vikram_kernel::EntityType::Bot,
                entity_id: "ops".into(),
                name: "ops".into(),
                change: vikram_kernel::RegistryChangeKind::Removed,
            },
        ));
        let removed_txt = buffer_text(&render_to_buffer(&state, 140, 40));
        assert!(!removed_txt.contains("BOTS"), "removed_txt:\n{removed_txt}");

        // Expanded tool with no input/output/artifact/error renders `┃ (no output)` without `[pure_read]`.
        state.apply_event(&mk_event(
            3,
            EventMsg::ToolCallStarted {
                call_id: "empty-tool".into(),
                tool: "fs.read".into(),
                effect_class: "pure_read".into(),
                summary: Some("README.md".into()),
                input_preview: None,
            },
        ));
        state.apply_event(&mk_event(
            4,
            EventMsg::ToolCallCompleted {
                call_id: "empty-tool".into(),
                tool: "fs.read".into(),
                ok: true,
                duration_ms: 3,
                artifact_uri: None,
                output_preview: None,
            },
        ));
        let pre_buf = render_to_buffer(&state, 100, 32);
        let tool_y = (0..pre_buf.area.height)
            .find(|&y| {
                let row: String = (0..pre_buf.area.width)
                    .map(|x| pre_buf.cell((x, y)).unwrap().symbol())
                    .collect();
                row.contains("Read README.md")
            })
            .expect("tool row");
        assert!(state.handle_mouse_with_size(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 6,
                row: tool_y,
                modifiers: KeyModifiers::NONE,
            },
            100,
            32,
        ));
        assert!(state.handle_mouse_with_size(
            MouseEvent {
                kind: MouseEventKind::Up(MouseButton::Left),
                column: 6,
                row: tool_y,
                modifiers: KeyModifiers::NONE,
            },
            100,
            32,
        ));
        let exp_txt = buffer_text(&render_to_buffer(&state, 100, 32));
        assert!(exp_txt.contains("┃ (no output)"), "exp_txt:\n{exp_txt}");
        assert!(!exp_txt.contains("[pure_read]"), "exp_txt:\n{exp_txt}");
        assert!(!exp_txt.contains("└ fs.read"), "exp_txt:\n{exp_txt}");
    }

    #[test]
    fn drag_selection_highlights_and_copies_exact_screen_text_while_click_toggles_tool() {
        use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};

        let dir = TempDir::new().expect("tempdir");
        let mut state = TuiState::new(test_config(dir.path().to_path_buf()));
        state.apply_event(&mk_event(
            1,
            EventMsg::TextDelta {
                text: "Select this exact phrase cleanly.".into(),
            },
        ));
        state.apply_event(&mk_event(
            2,
            EventMsg::ToolCallStarted {
                call_id: "c1".into(),
                tool: "fs.edit".into(),
                effect_class: "mutating".into(),
                summary: Some("lib.rs".into()),
                input_preview: Some("+let x = 42;".into()),
            },
        ));
        state.apply_event(&mk_event(
            3,
            EventMsg::ToolCallCompleted {
                call_id: "c1".into(),
                tool: "fs.edit".into(),
                ok: true,
                duration_ms: 4,
                artifact_uri: None,
                output_preview: Some("saved".into()),
            },
        ));

        let buf = render_to_buffer(&state, 100, 32);
        let find_pos = |needle: &str| -> (u16, u16) {
            for y in 0..buf.area.height {
                let row: String = (0..buf.area.width)
                    .map(|x| buf.cell((x, y)).unwrap().symbol())
                    .collect();
                if let Some(col) = row.find(needle) {
                    return (col as u16, y);
                }
            }
            panic!("missing `{needle}`");
        };

        let (x0, y0) = find_pos("exact phrase");
        let x1 = x0 + "exact phrase".len() as u16 - 1;

        // Drag across "exact phrase" -> sets selection, highlights cells, and copies on Up.
        assert!(state.handle_mouse_with_size(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: x0,
                row: y0,
                modifiers: KeyModifiers::NONE,
            },
            100,
            32,
        ));
        assert!(state.handle_mouse_with_size(
            MouseEvent {
                kind: MouseEventKind::Drag(MouseButton::Left),
                column: x1,
                row: y0,
                modifiers: KeyModifiers::NONE,
            },
            100,
            32,
        ));
        let drag_buf = render_to_buffer(&state, 100, 32);
        assert_eq!(
            drag_buf.cell((x0, y0)).unwrap().bg,
            state.theme.action_focused_bg
        );

        assert!(state.handle_mouse_with_size(
            MouseEvent {
                kind: MouseEventKind::Up(MouseButton::Left),
                column: x1,
                row: y0,
                modifiers: KeyModifiers::NONE,
            },
            100,
            32,
        ));
        assert_eq!(
            state.pending_clipboard_copy.as_deref(),
            Some("exact phrase")
        );
        assert!(
            state
                .toasts
                .items
                .iter()
                .any(|t| t.message == "Copied 12 chars to clipboard")
        );

        // Dragging inside a tool row does NOT toggle/collapse it; simple click (Down+Up at same cell) DOES toggle it.
        let (tx, ty) = find_pos("Edited lib.rs");
        assert!(state.handle_mouse_with_size(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: tx,
                row: ty,
                modifiers: KeyModifiers::NONE,
            },
            100,
            32,
        ));
        assert!(state.handle_mouse_with_size(
            MouseEvent {
                kind: MouseEventKind::Drag(MouseButton::Left),
                column: tx + 5,
                row: ty,
                modifiers: KeyModifiers::NONE,
            },
            100,
            32,
        ));
        assert!(state.handle_mouse_with_size(
            MouseEvent {
                kind: MouseEventKind::Up(MouseButton::Left),
                column: tx + 5,
                row: ty,
                modifiers: KeyModifiers::NONE,
            },
            100,
            32,
        ));
        assert!(buffer_text(&render_to_buffer(&state, 100, 32)).contains("+let x = 42;"));

        // Now simple click (Down+Up at same coordinate) collapses the tool.
        assert!(state.handle_mouse_with_size(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: tx,
                row: ty,
                modifiers: KeyModifiers::NONE,
            },
            100,
            32,
        ));
        assert!(state.handle_mouse_with_size(
            MouseEvent {
                kind: MouseEventKind::Up(MouseButton::Left),
                column: tx,
                row: ty,
                modifiers: KeyModifiers::NONE,
            },
            100,
            32,
        ));
        assert!(!buffer_text(&render_to_buffer(&state, 100, 32)).contains("+let x = 42;"));

        // Typing clears selection highlight.
        state.selection = Some(TextSelection {
            anchor: (x0, y0),
            cursor: (x1, y0),
            dragging: false,
        });
        state.handle_key(key(KeyCode::Char('a')), 100);
        assert!(state.selection.is_none());
    }

    #[test]
    fn copy_slash_command_and_mouse_capture_toggle_work() {
        let dir = TempDir::new().expect("tempdir");
        let mut state = TuiState::new(test_config(dir.path().to_path_buf()));
        state.apply_event(&mk_event(
            1,
            EventMsg::TextDelta {
                text: "Final answer payload".into(),
            },
        ));

        for ch in "/copy".chars() {
            state.handle_key(key(KeyCode::Char(ch)), 100);
        }
        state.handle_key(key(KeyCode::Enter), 100);
        assert_eq!(
            state.pending_clipboard_copy.as_deref(),
            Some("Final answer payload")
        );

        // `/copy all` includes user prompt + assistant answer.
        state.pending_clipboard_copy = None;
        state.transcript.insert(
            0,
            TranscriptRow::UserCard {
                text: "Initial question".into(),
                permission_posture: TuiPermissionPosture::AcceptEdits,
                chips: Vec::new(),
            },
        );
        for ch in "/copy all".chars() {
            state.handle_key(key(KeyCode::Char(ch)), 100);
        }
        state.handle_key(key(KeyCode::Enter), 100);
        let all_copied = state.pending_clipboard_copy.take().expect("copied all");
        assert!(all_copied.contains("Initial question"));
        assert!(all_copied.contains("Final answer payload"));

        // `Ctrl+X y` copies last response.
        state.handle_key(ctrl('x'), 100);
        state.handle_key(key(KeyCode::Char('y')), 100);
        assert_eq!(
            state.pending_clipboard_copy.as_deref(),
            Some("Final answer payload")
        );

        // `/mouse` toggles mouse capture off, and Esc (or `/mouse`) restores it.
        assert!(state.mouse_capture_enabled);
        for ch in "/mouse".chars() {
            state.handle_key(key(KeyCode::Char(ch)), 100);
        }
        state.handle_key(key(KeyCode::Enter), 100);
        assert!(!state.mouse_capture_enabled);

        state.handle_key(key(KeyCode::Esc), 100);
        assert!(state.mouse_capture_enabled);
    }

    #[test]
    fn ctrl_b_moves_running_task_to_background_and_notifies_on_completion() {
        let dir = TempDir::new().expect("tempdir");
        let mut state = TuiState::new(test_config(dir.path().to_path_buf()));

        // When idle, Ctrl+B informs user nothing is running.
        state.handle_key(ctrl('b'), 120);
        assert!(
            state
                .toasts
                .items
                .iter()
                .any(|t| t.message == "Nothing is currently running in this tab")
        );

        // Start a running prompt in tab 1.
        for ch in "build index".chars() {
            state.handle_key(key(KeyCode::Char(ch)), 120);
        }
        state.handle_key(key(KeyCode::Enter), 120);
        state.apply_event(&mk_event(1, EventMsg::TurnStarted));
        assert!(state.is_running);

        // Footer shows `ctrl+b bg` while running.
        let running_txt = buffer_text(&render_to_buffer(&state, 120, 32));
        assert!(running_txt.contains("ctrl+b bg"), "footer:\n{running_txt}");

        // Ctrl+B moves tab 1 to background and opens/activates an idle foreground tab.
        let bg_sid = state.session_id.clone();
        state.handle_key(ctrl('b'), 120);
        assert_eq!(state.tabs.len(), 2);
        assert_eq!(state.active_tab, 1);
        assert!(!state.is_running);
        assert!(state.tabs[0].is_running);
        assert!(state.tabs[0].backgrounded);
        assert!(
            state
                .toasts
                .items
                .iter()
                .any(|t| t.message.contains("to background — still running"))
        );

        // `/tasks` lists the backgrounded running task.
        for ch in "/tasks".chars() {
            state.handle_key(key(KeyCode::Char(ch)), 120);
        }
        state.handle_key(key(KeyCode::Enter), 120);
        let tasks_txt = buffer_text(&render_to_buffer(&state, 120, 32));
        assert!(tasks_txt.contains("background"), "tasks:\n{tasks_txt}");
        assert!(tasks_txt.contains("build index"), "tasks:\n{tasks_txt}");

        // Completing the backgrounded tab clears `backgrounded` and pushes completion toast.
        let mut done_ev = mk_event(
            2,
            EventMsg::TurnFinished {
                outcome: TurnOutcome::Completed,
                usage: TokenUsage::default(),
            },
        );
        done_ev.session_id = bg_sid;
        state.apply_event(&done_ev);
        assert!(!state.tabs[0].is_running);
        assert!(!state.tabs[0].backgrounded);
        assert_eq!(state.tabs[0].unread, Some(crate::state::TabUnread::Done));
        assert!(
            state
                .toasts
                .items
                .iter()
                .any(|t| t.message == "Background task 'build index' completed")
        );

        // `/bg <task>` launches a new background tab and queues `pending_bg_submission` while staying on active tab.
        let prev_active = state.active_tab;
        for ch in "/bg run clippy".chars() {
            state.handle_key(key(KeyCode::Char(ch)), 120);
        }
        state.handle_key(key(KeyCode::Enter), 120);
        assert_eq!(state.active_tab, prev_active);
        assert_eq!(state.tabs.len(), 3);
        assert!(state.tabs[2].backgrounded);
        assert!(state.tabs[2].is_running);
        let (submitted_sid, submitted_op) = state
            .pending_bg_submission
            .take()
            .expect("pending bg submission");
        assert_eq!(submitted_sid, state.tabs[2].session_id);
        assert!(matches!(
            submitted_op,
            Op::UserPrompt { ref text, .. } if text == "run clippy"
        ));
    }

    #[test]
    fn live_viewport_updated_renders_rgb_half_blocks_and_closed_clears_it() {
        let dir = TempDir::new().expect("tempdir");
        let mut state = TuiState::new(test_config(dir.path().to_path_buf()));
        state.apply_event(&mk_event(1, EventMsg::TurnStarted));

        // 4x2 frame: top row red (255,0,0), bottom row blue (0,0,255).
        let mut rgb = Vec::with_capacity(4 * 2 * 3);
        for _ in 0..4 {
            rgb.extend_from_slice(&[255, 0, 0]);
        }
        for _ in 0..4 {
            rgb.extend_from_slice(&[0, 0, 255]);
        }

        state.apply_event(&mk_event(
            2,
            EventMsg::LiveViewportUpdated {
                kind: "browser".into(),
                title: "Docs Home".into(),
                action: "Navigate https://example.com".into(),
                width: 4,
                height: 2,
                rgb,
                image_path: None,
            },
        ));

        let vp = state.live_viewport.as_ref().expect("live viewport set");
        assert_eq!(vp.kind, LiveViewportKind::Browser);
        assert_eq!(vp.title, "Docs Home");
        assert_eq!(vp.action, "Navigate https://example.com");
        assert_eq!(vp.width, 4);
        assert_eq!(vp.height, 2);
        assert_eq!(vp.pixels.len(), 8);

        let buf = render_to_buffer(&state, 140, 32);
        let txt = buffer_text(&buf);
        assert!(txt.contains("Live Browser"), "sidebar:\n{txt}");
        assert!(txt.contains("Docs Home"), "sidebar:\n{txt}");
        assert!(
            txt.contains("Navigate https://example.com"),
            "sidebar:\n{txt}"
        );

        let mut found_rgb_half_block = false;
        for y in 0..buf.area.height {
            for x in 98..buf.area.width {
                if let Some(cell) = buf.cell((x, y))
                    && cell.symbol() == "▀"
                    && cell.fg == Color::Rgb(255, 0, 0)
                    && cell.bg == Color::Rgb(0, 0, 255)
                {
                    found_rgb_half_block = true;
                }
            }
        }
        assert!(
            found_rgb_half_block,
            "expected RGB half-block cell in sidebar:\n{txt}"
        );

        // Non-"browser" kinds map to LiveViewportKind::Desktop.
        state.apply_event(&mk_event(
            3,
            EventMsg::LiveViewportUpdated {
                kind: "desktop".into(),
                title: "Desktop".into(),
                action: "Click (120, 80)".into(),
                width: 2,
                height: 2,
                rgb: vec![0, 255, 0, 0, 255, 0, 0, 255, 0, 0, 255, 0],
                image_path: None,
            },
        ));
        assert_eq!(
            state.live_viewport.as_ref().map(|v| v.kind),
            Some(LiveViewportKind::Desktop)
        );
        let desktop_txt = buffer_text(&render_to_buffer(&state, 140, 32));
        assert!(
            desktop_txt.contains("Live Desktop"),
            "sidebar:\n{desktop_txt}"
        );

        // LiveViewportClosed clears the viewport preview.
        state.apply_event(&mk_event(4, EventMsg::LiveViewportClosed));
        assert!(state.live_viewport.is_none());
        let cleared_txt = buffer_text(&render_to_buffer(&state, 140, 32));
        assert!(!cleared_txt.contains("Live Desktop"));
        assert!(!cleared_txt.contains("Live Browser"));
    }

    #[test]
    fn lsp_db_ticket_tool_labels_and_activity_mapping() {
        use crate::render::format_tool_label;
        use crate::state::ToolRowStatus;
        use vikram_kernel::{ActivityState, activity_for_tool};

        assert_eq!(
            activity_for_tool("lsp.diagnostics", "vikram"),
            ActivityState::Analyzing
        );
        assert_eq!(
            activity_for_tool("lsp.definition", "vikram"),
            ActivityState::Analyzing
        );
        assert_eq!(
            activity_for_tool("lsp.hover", "vikram"),
            ActivityState::Analyzing
        );
        assert_eq!(
            activity_for_tool("lsp.references", "vikram"),
            ActivityState::Analyzing
        );
        assert_eq!(
            activity_for_tool("db.tables", "vikram"),
            ActivityState::Reading
        );
        assert_eq!(
            activity_for_tool("db.query", "vikram"),
            ActivityState::Reading
        );
        assert_eq!(
            activity_for_tool("ticket.create", "vikram"),
            ActivityState::Planning
        );
        assert_eq!(
            activity_for_tool("ticket.list", "vikram"),
            ActivityState::Planning
        );
        assert_eq!(
            activity_for_tool("ticket.update", "vikram"),
            ActivityState::Planning
        );
        assert_eq!(
            activity_for_tool("ticket.comment", "vikram"),
            ActivityState::Planning
        );

        let expected = [
            (
                "lsp.diagnostics",
                "Checking diagnostics",
                "Checked diagnostics",
            ),
            ("lsp.definition", "Finding definition", "Found definition"),
            ("lsp.hover", "Inspecting type", "Inspected type"),
            ("lsp.references", "Finding references", "Found references"),
            ("db.tables", "Listing SQLite tables", "Listed SQLite tables"),
            ("db.query", "Querying SQLite", "Queried SQLite"),
            ("ticket.create", "Creating ticket", "Created ticket"),
            ("ticket.list", "Listing tickets", "Listed tickets"),
            ("ticket.update", "Updating ticket", "Updated ticket"),
            (
                "ticket.comment",
                "Commenting on ticket",
                "Commented on ticket",
            ),
            ("doc.read", "Reading doc", "Read doc"),
            ("media.play", "Playing media", "Played media"),
            ("media.stop", "Stopping media", "Stopped media"),
            ("media.status", "Checking media", "Checked media"),
            ("verify.run", "Verifying", "Verified"),
        ];
        for (tool, running, completed) in expected {
            assert_eq!(format_tool_label(tool, ToolRowStatus::Running), running);
            assert_eq!(format_tool_label(tool, ToolRowStatus::Completed), completed);
        }
    }

    #[tokio::test]
    async fn diff_slash_command_opens_scrolls_renders_colors_and_clean_fallback() {
        let dir = TempDir::new().expect("tempdir");
        // Initialize git repo with one committed file, then modify it.
        let run_git = |args: &[&str]| {
            std::process::Command::new("git")
                .args(args)
                .current_dir(dir.path())
                .output()
                .expect("git command")
        };
        assert!(run_git(&["init"]).status.success());
        assert!(
            run_git(&["config", "user.email", "test@example.com"])
                .status
                .success()
        );
        assert!(
            run_git(&["config", "user.name", "Test User"])
                .status
                .success()
        );
        std::fs::write(dir.path().join("hello.txt"), "line 1\nline 2\n").unwrap();
        assert!(run_git(&["add", "hello.txt"]).status.success());
        assert!(run_git(&["commit", "-m", "init"]).status.success());

        // Clean working tree renders "Working tree clean".
        let store = KernelStore::open_in_memory().await.unwrap();
        let mut state = TuiState::new(test_config(dir.path().to_path_buf()));
        for ch in "/diff".chars() {
            state.handle_key(key(KeyCode::Char(ch)), 120);
        }
        state.handle_key(key(KeyCode::Enter), 120);
        assert!(state.pending_diff_refresh);
        assert!(process_pending_store_ops(&mut state, &store).await.unwrap());
        assert!(!state.pending_diff_refresh);
        assert!(matches!(
            state.dialog,
            Some(DialogState::DiffViewer { ref lines, .. }) if lines.is_empty()
        ));
        let clean_txt = buffer_text(&render_to_buffer(&state, 100, 30));
        assert!(clean_txt.contains("Git Diff"), "modal:\n{clean_txt}");
        assert!(clean_txt.contains("esc"), "modal:\n{clean_txt}");
        assert!(
            clean_txt.contains("Working tree clean"),
            "clean diff modal:\n{clean_txt}"
        );
        state.handle_key(key(KeyCode::Esc), 120);
        assert!(state.dialog.is_none());

        // Modify file and open `/diff` again; verify color styling + scrolling.
        std::fs::write(dir.path().join("hello.txt"), "line 1\nline 2 updated\n").unwrap();
        for ch in "/diff".chars() {
            state.handle_key(key(KeyCode::Char(ch)), 120);
        }
        state.handle_key(key(KeyCode::Enter), 120);
        assert!(process_pending_store_ops(&mut state, &store).await.unwrap());

        let buf = render_to_buffer(&state, 100, 30);
        let diff_txt = buffer_text(&buf);
        assert!(diff_txt.contains("diff --git"), "diff:\n{diff_txt}");
        assert!(diff_txt.contains("@@"), "diff:\n{diff_txt}");
        assert!(diff_txt.contains("-line 2"), "diff:\n{diff_txt}");
        assert!(diff_txt.contains("+line 2 updated"), "diff:\n{diff_txt}");

        // Verify semantic diff line colors (`theme.accent`, `theme.error`, `theme.info`, BOLD `diff --git`).
        let mut saw_added = false;
        let mut saw_removed = false;
        let mut saw_hunk = false;
        let mut saw_header_bold = false;
        for y in 0..buf.area.height {
            let mut row_str = String::new();
            for x in 0..buf.area.width {
                if let Some(c) = buf.cell((x, y)) {
                    row_str.push_str(c.symbol());
                }
            }
            if let Some(pos) = row_str.find("+line 2 updated")
                && buf.cell((pos as u16, y)).unwrap().fg == state.theme.accent
            {
                saw_added = true;
            }
            if !row_str.contains("updated")
                && let Some(pos) = row_str.find("-line 2")
                && buf.cell((pos as u16, y)).unwrap().fg == state.theme.error
            {
                saw_removed = true;
            }
            if let Some(pos) = row_str.find("@@")
                && buf.cell((pos as u16, y)).unwrap().fg == state.theme.info
            {
                saw_hunk = true;
            }
            if let Some(pos) = row_str.find("diff --git")
                && buf
                    .cell((pos as u16, y))
                    .unwrap()
                    .modifier
                    .contains(ratatui::style::Modifier::BOLD)
            {
                saw_header_bold = true;
            }
        }
        assert!(saw_added, "expected + line styled with theme.accent");
        assert!(saw_removed, "expected - line styled with theme.error");
        assert!(saw_hunk, "expected @@ line styled with theme.info");
        assert!(saw_header_bold, "expected diff --git styled BOLD");

        // Scroll Down / Up / PgDn / PgUp / j / k.
        state.handle_key(key(KeyCode::Down), 100);
        if let Some(DialogState::DiffViewer { scroll, .. }) = state.dialog {
            assert_eq!(scroll, 1);
        } else {
            panic!("expected DiffViewer");
        }
        state.handle_key(key(KeyCode::Char('j')), 100);
        if let Some(DialogState::DiffViewer { scroll, .. }) = state.dialog {
            assert_eq!(scroll, 2);
        }
        state.handle_key(key(KeyCode::Char('k')), 100);
        if let Some(DialogState::DiffViewer { scroll, .. }) = state.dialog {
            assert_eq!(scroll, 1);
        }
        state.handle_key(key(KeyCode::Up), 100);
        if let Some(DialogState::DiffViewer { scroll, .. }) = state.dialog {
            assert_eq!(scroll, 0);
        }
        state.handle_key(key(KeyCode::Esc), 100);
        assert!(state.dialog.is_none());
    }

    #[tokio::test]
    async fn undo_checkpoint_picker_restores_overwritten_and_deletes_new_files() {
        let dir = TempDir::new().expect("tempdir");
        let store = KernelStore::open_in_memory().await.unwrap();
        let mut state = TuiState::new(test_config(dir.path().to_path_buf()));

        // Empty checkpoints -> friendly notice.
        for ch in "/undo".chars() {
            state.handle_key(key(KeyCode::Char(ch)), 120);
        }
        state.handle_key(key(KeyCode::Enter), 120);
        assert!(process_pending_store_ops(&mut state, &store).await.unwrap());
        assert!(state.dialog.is_none());
        assert!(state.transcript.iter().any(|r| {
            matches!(r, TranscriptRow::SystemNotice { text, .. } if text.contains("No file checkpoints recorded yet"))
        }));

        // 1) Checkpoint for an overwritten existing file (`src/app.rs`).
        let app_file = dir.path().join("src/app.rs");
        std::fs::create_dir_all(app_file.parent().unwrap()).unwrap();
        std::fs::write(&app_file, "fn current() {}\n").unwrap();
        let cas_uri = store.put_artifact(b"fn original() {}\n").await.unwrap();

        let mut ckpt_edit = BlackboardTuple {
            id: "ckpt-edit-1".into(),
            space: "checkpoints".into(),
            kind: "file_snapshot".into(),
            payload: Default::default(),
            owner: "ses-test".into(),
            expires_ms: i64::MAX as u64,
            created_ms: 1000,
        };
        ckpt_edit.payload["id"] = "ckpt-edit-1".into();
        ckpt_edit.payload["action"] = "edit".into();
        ckpt_edit.payload["path"] = "src/app.rs".into();
        ckpt_edit.payload["existed_before"] = true.into();
        ckpt_edit.payload["cas_uri"] = cas_uri.into();
        ckpt_edit.payload["byte_len"] = 17u64.into();
        ckpt_edit.payload["created_ms"] = 1000u64.into();
        store.put_tuple(ckpt_edit).await.unwrap();

        // 2) Newer checkpoint for a newly created file (`new_file.txt`, existed_before = false).
        let new_file = dir.path().join("new_file.txt");
        std::fs::write(&new_file, "brand new\n").unwrap();
        let mut ckpt_new = BlackboardTuple {
            id: "ckpt-new-2".into(),
            space: "checkpoints".into(),
            kind: "file_snapshot".into(),
            payload: Default::default(),
            owner: "ses-test".into(),
            expires_ms: i64::MAX as u64,
            created_ms: 2000,
        };
        ckpt_new.payload["id"] = "ckpt-new-2".into();
        ckpt_new.payload["action"] = "write".into();
        ckpt_new.payload["path"] = "new_file.txt".into();
        ckpt_new.payload["existed_before"] = false.into();
        ckpt_new.payload["byte_len"] = 0u64.into();
        ckpt_new.payload["created_ms"] = 2000u64.into();
        store.put_tuple(ckpt_new).await.unwrap();

        // Open `/undo` picker -> sorted newest first (`new_file.txt`, then `src/app.rs`).
        for ch in "/undo".chars() {
            state.handle_key(key(KeyCode::Char(ch)), 120);
        }
        state.handle_key(key(KeyCode::Enter), 120);
        assert!(process_pending_store_ops(&mut state, &store).await.unwrap());
        let modal_txt = buffer_text(&render_to_buffer(&state, 100, 30));
        assert!(modal_txt.contains("Restore Checkpoint"), "{modal_txt}");
        assert!(modal_txt.contains("new_file.txt"), "{modal_txt}");
        assert!(modal_txt.contains("src/app.rs"), "{modal_txt}");

        // Confirm first item (`new_file.txt` -> removed cleanly).
        state.handle_key(key(KeyCode::Enter), 120);
        assert_eq!(
            state.pending_checkpoint_restore.as_deref(),
            Some("ckpt-new-2")
        );
        assert!(process_pending_store_ops(&mut state, &store).await.unwrap());
        assert!(!new_file.exists(), "newly created file should be removed");
        assert!(
            state
                .toasts
                .items
                .iter()
                .any(|t| t.message == "Restored new_file.txt")
        );

        // Re-open `/undo`, move down to `src/app.rs`, confirm -> restored original bytes.
        for ch in "/undo".chars() {
            state.handle_key(key(KeyCode::Char(ch)), 120);
        }
        state.handle_key(key(KeyCode::Enter), 120);
        assert!(process_pending_store_ops(&mut state, &store).await.unwrap());
        state.handle_key(key(KeyCode::Down), 120);
        state.handle_key(key(KeyCode::Enter), 120);
        assert_eq!(
            state.pending_checkpoint_restore.as_deref(),
            Some("ckpt-edit-1")
        );
        assert!(process_pending_store_ops(&mut state, &store).await.unwrap());
        assert_eq!(
            std::fs::read_to_string(&app_file).unwrap(),
            "fn original() {}\n"
        );
        assert!(
            state
                .toasts
                .items
                .iter()
                .any(|t| t.message == "Restored src/app.rs")
        );

        // Safety check: reject `..` escape and `.git/config` protected subpath.
        assert!(resolve_safe_checkpoint_path(dir.path(), "../escape.txt").is_err());
        assert!(resolve_safe_checkpoint_path(dir.path(), ".git/config").is_err());
        assert!(resolve_safe_checkpoint_path(dir.path(), ".env.local").is_err());
    }

    #[tokio::test]
    async fn rewind_slash_command_autocompletes_and_opens_checkpoint_picker() {
        let dir = TempDir::new().expect("tempdir");
        let store = KernelStore::open_in_memory().await.unwrap();
        let mut state = TuiState::new(test_config(dir.path().to_path_buf()));

        // Typing `/rew` surfaces `/rewind` in prompt autocomplete.
        for ch in "/rew".chars() {
            state.handle_key(key(KeyCode::Char(ch)), 120);
        }
        let ac = state.prompt.autocomplete.as_ref().expect("autocomplete");
        assert!(
            ac.items.iter().any(|item| item.label == "/rewind"
                && item.detail == "Browse and restore pre-turn workspace checkpoints"),
            "expected `/rewind` in autocomplete: {:?}",
            ac.items
        );

        // Complete the command and submit when no checkpoints exist -> friendly notice.
        for ch in "ind".chars() {
            state.handle_key(key(KeyCode::Char(ch)), 120);
        }
        state.handle_key(key(KeyCode::Enter), 120);
        assert!(process_pending_store_ops(&mut state, &store).await.unwrap());
        assert!(state.dialog.is_none());
        assert!(state.transcript.iter().any(|r| {
            matches!(r, TranscriptRow::SystemNotice { text, .. } if text.contains("No file checkpoints recorded yet"))
        }));

        // Record a checkpoint and invoke `/rewind` -> opens `CheckpointPicker`.
        let cas_uri = store.put_artifact(b"fn before() {}\n").await.unwrap();
        let mut ckpt = BlackboardTuple {
            id: "ckpt-rewind-1".into(),
            space: "checkpoints".into(),
            kind: "file_snapshot".into(),
            payload: Default::default(),
            owner: "ses-test".into(),
            expires_ms: i64::MAX as u64,
            created_ms: 1000,
        };
        ckpt.payload["id"] = "ckpt-rewind-1".into();
        ckpt.payload["action"] = "edit".into();
        ckpt.payload["path"] = "src/lib.rs".into();
        ckpt.payload["existed_before"] = true.into();
        ckpt.payload["cas_uri"] = cas_uri.into();
        ckpt.payload["byte_len"] = 15u64.into();
        ckpt.payload["created_ms"] = 1000u64.into();
        store.put_tuple(ckpt).await.unwrap();

        for ch in "/rewind".chars() {
            state.handle_key(key(KeyCode::Char(ch)), 120);
        }
        state.handle_key(key(KeyCode::Enter), 120);
        assert!(process_pending_store_ops(&mut state, &store).await.unwrap());
        assert!(matches!(
            state.dialog,
            Some(state::DialogState::CheckpointPicker { ref items, selected: 0 })
                if items.len() == 1 && items[0].id == "ckpt-rewind-1"
        ));
    }

    #[tokio::test]
    async fn usage_and_tickets_slash_commands_query_kernel_store() {
        let dir = TempDir::new().expect("tempdir");
        let store = KernelStore::open_in_memory().await.unwrap();

        // Record TurnFinished events across two sessions.
        store
            .append_event(
                "ses-alpha",
                1,
                1000,
                &EventMsg::TurnFinished {
                    outcome: TurnOutcome::Completed,
                    usage: TokenUsage {
                        input_tokens: 1200,
                        output_tokens: 300,
                        reasoning_tokens: 0,
                        cache_read_tokens: 100,
                        cache_write_tokens: 50,
                    },
                },
            )
            .await
            .unwrap();
        store
            .append_event(
                "ses-beta",
                1,
                2000,
                &EventMsg::TurnFinished {
                    outcome: TurnOutcome::Completed,
                    usage: TokenUsage {
                        input_tokens: 800,
                        output_tokens: 200,
                        reasoning_tokens: 0,
                        cache_read_tokens: 0,
                        cache_write_tokens: 0,
                    },
                },
            )
            .await
            .unwrap();

        // Record a ticket tuple.
        let mut ticket = BlackboardTuple {
            id: "tkt-42".into(),
            space: "tickets".into(),
            kind: "ticket".into(),
            payload: Default::default(),
            owner: "planner".into(),
            expires_ms: i64::MAX as u64,
            created_ms: 5000,
        };
        ticket.payload["id"] = "tkt-42".into();
        ticket.payload["status"] = "in_progress".into();
        ticket.payload["priority"] = "high".into();
        ticket.payload["title"] = "Wire TUI v2 modals".into();
        ticket.payload["assignee"] = "coder".into();
        store.put_tuple(ticket).await.unwrap();

        let mut state = TuiState::new(test_config(dir.path().to_path_buf()));

        // Run `/usage`.
        for ch in "/usage".chars() {
            state.handle_key(key(KeyCode::Char(ch)), 120);
        }
        state.handle_key(key(KeyCode::Enter), 120);
        assert!(state.pending_usage_refresh);
        assert!(process_pending_store_ops(&mut state, &store).await.unwrap());
        assert!(!state.pending_usage_refresh);
        assert!(matches!(state.dialog, Some(DialogState::ActionPalette(_))));
        let usage_items = state.filtered_action_items();
        assert!(usage_items.iter().any(|item| {
            item.label.starts_with("Recent total")
                && item.detail.contains("in=2000")
                && item.detail.contains("out=500")
        }));
        assert!(usage_items.iter().any(|item| item.label == "ses-alpha"));
        assert!(usage_items.iter().any(|item| item.label == "ses-beta"));
        state.dialog = None;

        // Run `/tickets`.
        for ch in "/tickets".chars() {
            state.handle_key(key(KeyCode::Char(ch)), 120);
        }
        state.handle_key(key(KeyCode::Enter), 120);
        assert!(state.pending_tickets_refresh);
        assert!(process_pending_store_ops(&mut state, &store).await.unwrap());
        assert!(!state.pending_tickets_refresh);
        assert!(matches!(state.dialog, Some(DialogState::ActionPalette(_))));
        let ticket_items = state.filtered_action_items();
        assert!(ticket_items.iter().any(|item| {
            item.label.contains("tkt-42")
                && item.label.contains("Wire TUI v2 modals")
                && item.detail.contains("[in_progress] [high] @coder")
        }));
    }

    fn type_cmd(state: &mut TuiState, cmd: &str) {
        for ch in cmd.chars() {
            state.handle_key(key(KeyCode::Char(ch)), 120);
        }
        state.handle_key(key(KeyCode::Enter), 120);
    }

    fn submit_line(state: &mut TuiState, line: &str) -> Vec<Op> {
        state.prompt.autocomplete = None;
        state.prompt.lines = vec![line.to_owned()];
        state.prompt.cursor_row = 0;
        state.prompt.cursor_col = line.chars().count();
        state.handle_key(key(KeyCode::Enter), 120)
    }

    #[test]
    fn bot_and_hive_managers_and_action_palettes_work() {
        let dir = TempDir::new().expect("tempdir");
        let mut cfg = test_config(dir.path().to_path_buf());
        cfg.runtime_info.bots = vec![
            ("coder".into(), "Write code".into()),
            ("qa".into(), "Test code".into()),
        ];
        cfg.runtime_info.bot_details = vec![
            TuiBotInfo {
                name: "coder".into(),
                role: "Write code".into(),
                ..Default::default()
            },
            TuiBotInfo {
                name: "qa".into(),
                role: "Test code".into(),
                ..Default::default()
            },
        ];
        cfg.runtime_info.skills = vec![("rust-audit".into(), "Audit safety".into())];
        cfg.runtime_info.hive_details = vec![TuiHiveInfo {
            id: "hive:alpha".into(),
            name: "alpha".into(),
            description: "team".into(),
            members: vec![("m0-coder".into(), "bot · dev".into())],
            messages: Vec::new(),
        }];
        let mut state = TuiState::new(cfg);

        // `/bot` opens the manager palette; `n` starts create wizard.
        type_cmd(&mut state, "/bot");
        assert!(matches!(
            state.dialog,
            Some(DialogState::BotManager(ref m)) if m.mode == crate::state::BotManagerMode::List
        ));
        state.handle_key(key(KeyCode::Char('n')), 120);
        type_cmd(&mut state, "ops");
        type_cmd(&mut state, "Deploy");
        assert_eq!(
            state.pending_bot_save,
            Some((
                crate::TuiBotDraft {
                    name: "ops".into(),
                    role: Some("Deploy".into()),
                    ..Default::default()
                },
                None
            ))
        );
        state.pending_bot_save = None;

        // Rename selected coder -> coder2.
        state.handle_key(key(KeyCode::Char('r')), 120);
        for _ in 0..5 {
            state.handle_key(key(KeyCode::Backspace), 120);
        }
        type_cmd(&mut state, "coder2");
        assert_eq!(
            state.pending_bot_save,
            Some((
                crate::TuiBotDraft {
                    name: "coder2".into(),
                    ..Default::default()
                },
                Some("coder".into())
            ))
        );
        state.pending_bot_save = None;

        // Delete selected coder -> confirm with y.
        state.handle_key(key(KeyCode::Char('d')), 120);
        state.handle_key(key(KeyCode::Char('y')), 120);
        assert_eq!(state.pending_bot_delete.as_deref(), Some("coder"));
        state.pending_bot_delete = None;
        state.dialog = None;

        // `/hive` opens hive manager with create wizard.
        type_cmd(&mut state, "/hive");
        assert!(matches!(
            state.dialog,
            Some(DialogState::HiveManager(ref m)) if m.mode == crate::state::HiveManagerMode::List
        ));
        state.handle_key(key(KeyCode::Char('n')), 120);
        type_cmd(&mut state, "beta");
        type_cmd(&mut state, "new team");
        type_cmd(&mut state, "coder, qa");
        assert_eq!(
            state.pending_hive_save,
            Some((
                crate::TuiHiveDraft {
                    name: "beta".into(),
                    description: Some("new team".into()),
                    members: Some(vec!["coder".into(), "qa".into()]),
                },
                None
            ))
        );
        state.pending_hive_save = None;
        let buf = render_to_buffer(&state, 120, 32);
        assert!(buffer_text(&buf).contains("Collaborative Hives"));
        state.dialog = None;

        // `/skills` opens searchable palette and Enter inserts @skill.
        type_cmd(&mut state, "/skills");
        assert!(matches!(state.dialog, Some(DialogState::ActionPalette(_))));
        let items = state.filtered_action_items();
        assert!(items.iter().any(|i| i.label == "@rust-audit"));
        state.handle_key(key(KeyCode::Enter), 120);
        assert!(state.dialog.is_none());
        assert!(state.prompt.lines[0].contains("@skill:rust-audit"));
        state.prompt.lines = vec![String::new()];
        state.prompt.cursor_col = 0;

        // `/permissions` opens the seven-posture picker.
        type_cmd(&mut state, "/permissions");
        let rendered = buffer_text(&render_to_buffer(&state, 120, 32));
        assert!(rendered.contains("Select Permission Posture"), "{rendered}");
        assert!(rendered.contains("Allow list"), "{rendered}");
        let dialog = state.dialog.take().expect("permission picker");
        match dialog {
            DialogState::PermissionPicker { selected } => {
                state.dialog = Some(DialogState::PermissionPicker { selected });
            }
            other => panic!("expected PermissionPicker, got {other:?}"),
        }
        // Move down twice from `accept edit` to `auto` and confirm; queued for the host callback.
        state.handle_key(key(KeyCode::Down), 120);
        state.handle_key(key(KeyCode::Down), 120);
        state.handle_key(key(KeyCode::Enter), 120);
        assert_eq!(
            state.pending_permission_switch,
            Some(TuiPermissionPosture::Auto)
        );
        let posture = state.pending_permission_switch.take().unwrap();
        state.apply_permission_switch_result(posture, Ok(()));
        assert_eq!(state.permission_posture, TuiPermissionPosture::Auto);
        assert!(
            state
                .toasts
                .items
                .iter()
                .any(|t| t.message == "Permissions: Auto")
        );

        // `/approve-plan` in Plan posture queues AcceptEdits; outside Plan warns.
        state.permission_posture = TuiPermissionPosture::Plan;
        type_cmd(&mut state, "/approve-plan");
        assert_eq!(
            state.pending_permission_switch,
            Some(TuiPermissionPosture::AcceptEdits)
        );
        let posture = state.pending_permission_switch.take().unwrap();
        state.apply_permission_switch_result(posture, Ok(()));
        assert_eq!(state.permission_posture, TuiPermissionPosture::AcceptEdits);
        assert!(
            state
                .toasts
                .items
                .iter()
                .any(|t| t.message == "Permissions: Accept edit")
        );
        type_cmd(&mut state, "/approve-plan");
        assert!(state.pending_permission_switch.is_none());
        assert!(
            state
                .toasts
                .items
                .iter()
                .any(|t| t.message.contains("not Plan"))
        );

        // `/thinking` opens the reasoning picker; selecting Off queues a switch.
        type_cmd(&mut state, "/thinking");
        let rendered = buffer_text(&render_to_buffer(&state, 120, 32));
        assert!(rendered.contains("Select Thinking / Effort"), "{rendered}");
        assert!(rendered.contains("Turn model thinking off"), "{rendered}");
        assert!(matches!(
            state.dialog,
            Some(DialogState::ReasoningPicker { selected: 0 })
        ));
        state.handle_key(key(KeyCode::Down), 120);
        state.handle_key(key(KeyCode::Enter), 120);
        assert_eq!(state.pending_reasoning_switch, Some(TuiReasoningMode::Off));
        let mode = state.pending_reasoning_switch.take().unwrap();
        state.apply_reasoning_switch_result(mode, Ok(()));
        assert_eq!(state.reasoning_mode, TuiReasoningMode::Off);
        assert!(
            state
                .toasts
                .items
                .iter()
                .any(|t| t.message == "Thinking: Off")
        );
        type_cmd(&mut state, "/thinking high");
        assert_eq!(state.pending_reasoning_switch, Some(TuiReasoningMode::High));
        state.pending_reasoning_switch = None;

        // `/autocompact` opens action palette and Enter emits SetAutoCompact.
        type_cmd(&mut state, "/autocompact");
        let ops = state.handle_key(key(KeyCode::Enter), 120);
        assert!(matches!(
            ops.as_slice(),
            [Op::SetAutoCompact { enabled: true, .. }]
        ));
    }

    #[test]
    fn cd_slash_command_switches_workspace_and_warns_on_invalid_dir() {
        let dir = TempDir::new().expect("tempdir");
        let sub = dir.path().join("subdir");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(sub.join("inside.rs"), "fn main() {}\n").unwrap();

        let mut state = TuiState::new(test_config(dir.path().to_path_buf()));

        // Empty `/cd` prints current workspace root.
        for ch in "/cd".chars() {
            state.handle_key(key(KeyCode::Char(ch)), 120);
        }
        state.handle_key(key(KeyCode::Enter), 120);
        assert!(state.transcript.iter().any(|r| {
            matches!(
                r,
                TranscriptRow::SystemNotice { text, is_error: false }
                if text.contains(&dir.path().display().to_string())
            )
        }));

        // Valid relative `/cd subdir` updates workspace_root, prompt files, and pushes toast.
        for ch in "/cd subdir".chars() {
            state.handle_key(key(KeyCode::Char(ch)), 120);
        }
        state.handle_key(key(KeyCode::Enter), 120);
        let canon_sub = std::fs::canonicalize(&sub).unwrap();
        assert_eq!(state.workspace_root, canon_sub);
        assert!(
            state
                .prompt
                .workspace_files
                .contains(&"inside.rs".to_owned())
        );
        assert!(state.toasts.items.iter().any(|t| {
            t.level == state::ToastLevel::Success
                && t.message == format!("Workspace -> {}", canon_sub.display())
        }));

        // Invalid directory emits Warning toast and keeps workspace_root unchanged.
        for ch in "/cd nonexistent-xyz".chars() {
            state.handle_key(key(KeyCode::Char(ch)), 120);
        }
        state.handle_key(key(KeyCode::Enter), 120);
        assert_eq!(state.workspace_root, canon_sub);
        assert!(state.toasts.items.iter().any(|t| {
            t.level == state::ToastLevel::Warning && t.message.contains("Not a directory")
        }));
    }

    #[test]
    fn agents_sidebar_excludes_main_vikram_and_hides_when_only_main_exists() {
        let dir = TempDir::new().expect("tempdir");
        let mut cfg = test_config(dir.path().to_path_buf());
        cfg.session_id = "tui-main1234".into();
        let mut state = TuiState::new(cfg);

        // Normal main session turn starts & completes -> emits EntityActivity and Belief update.
        state.apply_event(&Event {
            seq: 1,
            session_id: "tui-main1234".into(),
            epoch: 1,
            ts_ms: 100,
            msg: EventMsg::TurnStarted,
        });
        state.apply_event(&Event {
            seq: 2,
            session_id: "tui-main1234".into(),
            epoch: 1,
            ts_ms: 101,
            msg: EventMsg::TextDelta {
                text: "AI explanation".into(),
            },
        });
        state.apply_event(&Event {
            seq: 3,
            session_id: "tui-main1234".into(),
            epoch: 1,
            ts_ms: 102,
            msg: EventMsg::EntityActivity(vikram_kernel::EntityActivityEvent {
                entity_id: "tui-main1234".into(),
                entity_type: vikram_kernel::EntityType::Agent,
                display_name: "vikram".into(),
                activity: vikram_kernel::ActivityState::Completed,
                task: None,
                timestamp_ms: 102,
            }),
        });
        let belief_store = SharedBeliefStore::new();
        belief_store.update(|snap| {
            snap.active_sessions.insert(
                "tui-main1234".into(),
                SessionBelief {
                    session_id: "tui-main1234".into(),
                    epoch: 1,
                    state: SessionState::Completed,
                    active_step: 1,
                    active_tools: vec![],
                    summary: None,
                },
            );
        });
        state.apply_belief(&belief_store.load());

        let only_main_buf = render_to_buffer(&state, 140, 40);
        let only_main_txt = buffer_text(&only_main_buf);
        assert!(
            !only_main_txt.contains("AGENTS"),
            "AGENTS must stay hidden when only main coordinator exists:\n{only_main_txt}"
        );
        assert!(
            !render::build_sidebar_content(&state, 38)
                .iter()
                .any(|(l, _)| l.to_string().contains("vikram")),
            "`vikram` must NOT appear under AGENTS:\n{only_main_txt}"
        );

        // Now spawn a real worker agent `subagent-planner-abcd1234`, click it to focus its tab,
        // and confirm `planner` stays visible while `vikram` stays absent.
        belief_store.update(|snap| {
            snap.active_sessions.insert(
                "subagent-planner-abcd1234".into(),
                SessionBelief {
                    session_id: "subagent-planner-abcd1234".into(),
                    epoch: 1,
                    state: SessionState::Running,
                    active_step: 1,
                    active_tools: vec![],
                    summary: Some("Designing migration".into()),
                },
            );
        });
        state.apply_belief(&belief_store.load());

        let planner_buf = render_to_buffer(&state, 140, 40);
        let planner_row = (0..40u16)
            .find(|&y| {
                let line: String = (98..140)
                    .map(|x| planner_buf.cell((x, y)).unwrap().symbol())
                    .collect();
                line.contains("planner")
            })
            .expect("planner row in sidebar");
        assert!(state.handle_mouse_with_size(
            crossterm::event::MouseEvent {
                kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
                column: 102,
                row: planner_row,
                modifiers: KeyModifiers::NONE,
            },
            140,
            40,
        ));
        assert_eq!(state.session_id, "subagent-planner-abcd1234");
        let focused_txt = buffer_text(&render_to_buffer(&state, 140, 40));
        assert!(focused_txt.contains("AGENTS"), "txt:\n{focused_txt}");
        assert!(focused_txt.contains("planner"), "txt:\n{focused_txt}");
        assert!(
            !render::build_sidebar_content(&state, 38)
                .iter()
                .any(|(l, _)| l.to_string().contains("vikram")),
            "txt:\n{focused_txt}"
        );
    }

    #[test]
    fn markdown_pipe_tables_render_box_drawn_wrapped_and_aligned() {
        let dir = TempDir::new().expect("tempdir");
        let mut state = TuiState::new(test_config(dir.path().to_path_buf()));
        state.apply_event(&mk_event(1, EventMsg::TurnStarted));
        let md = "\
Here is a comparative table:

| Attribute | Human | God (Theistic Concept) | AI |
| :--- | :--- | :---: | ---: |
| **Origin** | Biological birth; product of evolution | Eternal or divine origin | Built with `code` and data |
| **Nature** | Embodied biological organism | Spiritual / transcendent | Digital software on hardware |

And a compact summary:

| Key | Value |
| --- | --- |
| OK | 1 |
";
        state.apply_event(&mk_event(
            2,
            EventMsg::TextDelta {
                text: md.to_owned(),
            },
        ));
        state.apply_event(&mk_event(
            3,
            EventMsg::TurnFinished {
                outcome: TurnOutcome::Completed,
                usage: TokenUsage::default(),
            },
        ));

        let buf = render_to_buffer(&state, 120, 44);
        let txt = buffer_text(&buf);
        assert!(txt.contains("┌"), "missing top-left border:\n{txt}");
        assert!(txt.contains("┬"), "missing header join:\n{txt}");
        assert!(txt.contains("┐"), "missing top-right border:\n{txt}");
        assert!(txt.contains("├"), "missing header divider:\n{txt}");
        assert!(txt.contains("┼"), "missing grid cross:\n{txt}");
        assert!(txt.contains("┤"), "missing right divider:\n{txt}");
        assert!(txt.contains("└"), "missing bottom-left border:\n{txt}");
        assert!(txt.contains("┴"), "missing bottom join:\n{txt}");
        assert!(txt.contains("┘"), "missing bottom-right border:\n{txt}");
        assert!(txt.contains("Attribute"), "txt:\n{txt}");
        assert!(txt.contains("Origin"), "txt:\n{txt}");
        assert!(txt.contains("Built with code and data"), "txt:\n{txt}");
        assert!(
            !txt.contains("| :--- |"),
            "raw markdown separator must not appear verbatim:\n{txt}"
        );
    }

    #[test]
    fn live_viewport_high_res_png_image_command_and_zoom_modal_work() {
        let dir = TempDir::new().expect("tempdir");
        let img_path = dir.path().join("sample.png");
        let img_buf: image::RgbImage = image::ImageBuffer::from_fn(24, 12, |x, _| {
            if x < 12 {
                image::Rgb([220, 40, 40])
            } else {
                image::Rgb([40, 180, 240])
            }
        });
        image::DynamicImage::ImageRgb8(img_buf)
            .save(&img_path)
            .expect("save sample png");

        let mut state = TuiState::new(test_config(dir.path().to_path_buf()));
        state.apply_event(&mk_event(1, EventMsg::TurnStarted));

        // 1. LiveViewportUpdated with high-res PNG path records source_dims & encodes cleanly.
        state.apply_event(&mk_event(
            2,
            EventMsg::LiveViewportUpdated {
                kind: "desktop".into(),
                title: "Desktop Screen".into(),
                action: "screenshot".into(),
                width: 2,
                height: 2,
                rgb: vec![10, 20, 30, 10, 20, 30, 10, 20, 30, 10, 20, 30],
                image_path: Some(img_path.to_string_lossy().into_owned()),
            },
        ));
        let vp = state.live_viewport.as_ref().expect("viewport");
        assert_eq!(vp.source_dims, Some((24, 12)));
        assert_eq!(vp.kind, LiveViewportKind::Desktop);
        assert!(state.viewport_gfx.has_source(vp.frame_id));

        // Pre-encode sidebar halfblocks protocol via `ratatui-image` and render sidebar.
        let sb_rect = render::sidebar_viewport_image_rect(&state, 140, 44).expect("sb rect");
        assert!(
            state
                .viewport_gfx
                .encode_protocol_sync(
                    ViewportSlot::Sidebar,
                    vp.frame_id,
                    sb_rect.width,
                    sb_rect.height
                )
                .is_some()
        );
        let sb_txt = buffer_text(&render_to_buffer(&state, 140, 44));
        assert!(sb_txt.contains("24x12"), "sb_txt:\n{sb_txt}");
        assert!(sb_txt.contains("Ctrl+L zoom"), "sb_txt:\n{sb_txt}");

        // 2. Ctrl+L opens zoom modal; Esc closes it and marks terminal clear needed.
        state.handle_key(ctrl('l'), 140);
        assert!(matches!(
            state.dialog,
            Some(DialogState::LiveViewportModal { .. })
        ));
        let modal_rect = render::live_viewport_modal_image_rect(140, 44).expect("modal rect");
        let fid = state.live_viewport.as_ref().unwrap().frame_id;
        assert!(
            state
                .viewport_gfx
                .encode_protocol_sync(
                    ViewportSlot::Modal,
                    fid,
                    modal_rect.width,
                    modal_rect.height
                )
                .is_some()
        );
        let modal_txt = buffer_text(&render_to_buffer(&state, 140, 44));
        assert!(
            modal_txt.contains("Live Desktop — Desktop Screen"),
            "modal:\n{modal_txt}"
        );
        assert!(modal_txt.contains("p protocol"), "modal:\n{modal_txt}");
        assert!(modal_txt.contains("+/- zoom"), "modal:\n{modal_txt}");

        // `p` cycles graphics protocol inside modal.
        state.handle_key(key(KeyCode::Char('p')), 140);
        assert_eq!(state.viewport_gfx.protocol_label(), "sixel");
        assert!(state.needs_terminal_clear);

        state.handle_key(key(KeyCode::Esc), 140);
        assert!(state.dialog.is_none());
        assert!(state.needs_terminal_clear);

        // 3. `/image sample.png` loads relative image path into LiveViewportModal.
        for ch in "/image sample.png".chars() {
            state.handle_key(key(KeyCode::Char(ch)), 140);
        }
        state.handle_key(key(KeyCode::Enter), 140);
        let img_vp = state.live_viewport.as_ref().expect("image viewport");
        assert_eq!(img_vp.kind, LiveViewportKind::Image);
        assert_eq!(img_vp.source_dims, Some((24, 12)));
        assert!(matches!(
            state.dialog,
            Some(DialogState::LiveViewportModal { ref title, .. }) if title.contains("sample.png")
        ));
    }

    #[test]
    fn live_video_and_continuous_desktop_streaming_controls_work() {
        let dir = TempDir::new().expect("tempdir");
        let mut state = TuiState::new(test_config(dir.path().to_path_buf()));

        // 1. `/video demo.mp4 15` queues Video stream relative to workspace_root and opens modal.
        for ch in "/video demo.mp4 15".chars() {
            state.handle_key(key(KeyCode::Char(ch)), 140);
        }
        state.handle_key(key(KeyCode::Enter), 140);
        assert!(state.media_stream_active);
        assert!(!state.media_stream_paused);
        assert_eq!(
            state.pending_media_stream,
            Some(media_stream::MediaStreamRequest::Video {
                source: dir.path().join("demo.mp4").to_string_lossy().into_owned(),
                fps: 15,
            })
        );
        assert!(matches!(
            state.dialog,
            Some(DialogState::LiveViewportModal { ref title, .. }) if title.contains("demo.mp4")
        ));

        // 2. apply_stream_frame updates image dimensions cleanly WITHOUT forcing terminal.clear() flicker.
        state.needs_terminal_clear = false;
        let frame_img = image::DynamicImage::ImageRgb8(image::RgbImage::new(32, 18));
        state.apply_stream_frame(&media_stream::StreamFrame {
            title: "demo.mp4".into(),
            subtitle: "demo.mp4 · frame #1 · 15fps".into(),
            is_video: true,
            image: std::sync::Arc::new(frame_img),
            fps: 15,
            frame_num: 1,
        });
        assert!(!state.needs_terminal_clear);
        let vp = state.live_viewport.as_ref().expect("stream viewport");
        assert_eq!(vp.kind, LiveViewportKind::Video);
        assert_eq!(vp.source_dims, Some((32, 18)));

        // 3. Space toggles pause/resume and `PAUSED` badge renders inside modal header.
        state.handle_key(key(KeyCode::Char(' ')), 140);
        assert!(state.media_stream_paused);
        let paused_txt = buffer_text(&render_to_buffer(&state, 140, 44));
        assert!(paused_txt.contains("PAUSED"), "paused:\n{paused_txt}");
        assert!(
            paused_txt.contains("Space pause/resume"),
            "paused:\n{paused_txt}"
        );

        state.handle_key(key(KeyCode::Char(' ')), 140);
        assert!(!state.media_stream_paused);

        // 4. `s` stops the active stream and `/live screen 4` starts continuous desktop capture.
        state.handle_key(key(KeyCode::Char('s')), 140);
        assert!(!state.media_stream_active);
        assert_eq!(
            state.pending_media_stream,
            Some(media_stream::MediaStreamRequest::Stop)
        );
        state.handle_key(key(KeyCode::Esc), 140);

        for ch in "/live screen 4".chars() {
            state.handle_key(key(KeyCode::Char(ch)), 140);
        }
        state.handle_key(key(KeyCode::Enter), 140);
        assert!(state.media_stream_active);
        assert_eq!(
            state.pending_media_stream,
            Some(media_stream::MediaStreamRequest::LiveDesktop { fps: 4 })
        );
    }

    #[test]
    fn sidebar_hides_session_title_step_and_companion_lines() {
        let dir = TempDir::new().expect("tempdir");
        let mut state = TuiState::new(test_config(dir.path().to_path_buf()));
        let _ = state.submit_user_prompt("hello".into(), vec![]);
        state.apply_event(&mk_event(1, EventMsg::TurnStarted));
        state.apply_event(&mk_event(
            2,
            EventMsg::TurnFinished {
                outcome: TurnOutcome::Completed,
                usage: TokenUsage {
                    input_tokens: 1200,
                    output_tokens: 350,
                    reasoning_tokens: 0,
                    cache_read_tokens: 0,
                    cache_write_tokens: 0,
                },
            },
        ));
        let sidebar_txt = render::build_sidebar_content(&state, 38)
            .into_iter()
            .map(|(line, _)| line.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            !sidebar_txt.contains("Completed · step"),
            "sidebar must hide status/step line:\n{sidebar_txt}"
        );
        assert!(
            !sidebar_txt.contains("Companion"),
            "sidebar must hide Companion line:\n{sidebar_txt}"
        );
        assert!(
            !sidebar_txt.contains("hello"),
            "sidebar must hide session card title:\n{sidebar_txt}"
        );
        assert!(
            sidebar_txt.contains("In ") && sidebar_txt.contains("Out "),
            "sidebar must keep token stats:\n{sidebar_txt}"
        );
    }

    #[test]
    fn sidebar_shows_normalized_context_reasoning_cache_cost_and_steps() {
        let dir = TempDir::new().expect("tempdir");
        let mut cfg = test_config(dir.path().to_path_buf());
        cfg.context_window = 100_000;
        cfg.pricing.insert(
            "claude-sonnet-4".into(),
            TokenPrice {
                input_per_mtok: 3.0,
                output_per_mtok: 15.0,
                cache_read_per_mtok: Some(0.3),
                cache_write_per_mtok: Some(3.75),
            },
        );
        let mut state = TuiState::new(cfg);
        state.apply_event(&mk_event(1, EventMsg::StepStarted { step: 1 }));
        state.apply_event(&mk_event(2, EventMsg::StepStarted { step: 2 }));
        state.apply_event(&mk_event(
            3,
            EventMsg::TurnFinished {
                outcome: TurnOutcome::Completed,
                usage: TokenUsage {
                    input_tokens: 10_000,
                    output_tokens: 1_000,
                    reasoning_tokens: 2_000,
                    cache_read_tokens: 5_000,
                    cache_write_tokens: 5_000,
                },
            },
        ));
        assert_eq!(state.steps, 2);
        let sidebar_txt = render::build_sidebar_content(&state, 60)
            .into_iter()
            .map(|(line, _)| line.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            sidebar_txt.contains("Context 20.0k/100.0k (20.0%)"),
            "sidebar context line missing:\n{sidebar_txt}"
        );
        assert!(
            sidebar_txt.contains("Rsn 2.0k") && sidebar_txt.contains("Cache 25.0%"),
            "sidebar reasoning/cache line missing:\n{sidebar_txt}"
        );
        assert!(
            sidebar_txt.contains("Total 23.0k") && sidebar_txt.contains("Steps 2"),
            "sidebar total/steps line missing:\n{sidebar_txt}"
        );
        assert!(
            sidebar_txt.contains("$0.0953"),
            "sidebar priced cost missing:\n{sidebar_txt}"
        );

        let mut unpriced = TuiState::new(test_config(dir.path().to_path_buf()));
        unpriced.apply_event(&mk_event(
            1,
            EventMsg::TurnFinished {
                outcome: TurnOutcome::Completed,
                usage: TokenUsage {
                    input_tokens: 1_000,
                    output_tokens: 100,
                    reasoning_tokens: 0,
                    cache_read_tokens: 0,
                    cache_write_tokens: 0,
                },
            },
        ));
        let unpriced_txt = render::build_sidebar_content(&unpriced, 60)
            .into_iter()
            .map(|(line, _)| line.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            unpriced_txt.contains("Cost unpriced"),
            "sidebar must not invent a cost when unpriced:\n{unpriced_txt}"
        );
    }

    #[tokio::test]
    async fn usage_palette_prices_with_configured_model_and_marks_unpriced() {
        let dir = TempDir::new().expect("tempdir");
        let store = KernelStore::open_in_memory().await.unwrap();
        store
            .append_event(
                "ses-priced",
                1,
                1000,
                &EventMsg::TurnFinished {
                    outcome: TurnOutcome::Completed,
                    usage: TokenUsage {
                        input_tokens: 1_000,
                        output_tokens: 100,
                        reasoning_tokens: 100,
                        cache_read_tokens: 1_000,
                        cache_write_tokens: 0,
                    },
                },
            )
            .await
            .unwrap();

        let mut cfg = test_config(dir.path().to_path_buf());
        cfg.pricing.insert(
            "claude-sonnet-4".into(),
            TokenPrice {
                input_per_mtok: 3.0,
                output_per_mtok: 15.0,
                cache_read_per_mtok: None,
                cache_write_per_mtok: None,
            },
        );
        let mut state = TuiState::new(cfg);
        state.pending_usage_refresh = true;
        assert!(process_pending_store_ops(&mut state, &store).await.unwrap());
        let items = state.filtered_action_items();
        let active = items
            .iter()
            .find(|item| item.label == "Active session")
            .expect("active row");
        assert!(active.detail.contains("rsn=0"), "{}", active.detail);
        assert!(active.detail.contains("cache=0.0%"), "{}", active.detail);
        assert!(active.detail.contains("total=0"), "{}", active.detail);
        assert!(active.detail.contains("est=$0.0000"), "{}", active.detail);
        let recent = items
            .iter()
            .find(|item| item.label.starts_with("Recent total"))
            .expect("recent row");
        assert!(recent.detail.contains("in=1000"), "{}", recent.detail);
        assert!(recent.detail.contains("rsn=100"), "{}", recent.detail);
        assert!(recent.detail.contains("cache=50.0%"), "{}", recent.detail);
        assert!(recent.detail.contains("total=2200"), "{}", recent.detail);
        assert!(recent.detail.contains("est=$0.0090"), "{}", recent.detail);
        let row = items
            .iter()
            .find(|item| item.label == "ses-priced")
            .expect("session row");
        assert!(row.detail.contains("rsn=100"), "{}", row.detail);
        assert!(row.detail.contains("total=2200"), "{}", row.detail);
        assert!(row.detail.contains("est=$0.0090"), "{}", row.detail);

        // Switching to an unconfigured model label must report unpriced, not $0.
        state.model_label = "unknown-model".into();
        state.dialog = None;
        state.pending_usage_refresh = true;
        assert!(process_pending_store_ops(&mut state, &store).await.unwrap());
        let items = state.filtered_action_items();
        let recent = items
            .iter()
            .find(|item| item.label.starts_with("Recent total"))
            .expect("recent row");
        assert!(recent.detail.contains("est=unpriced"), "{}", recent.detail);
        store.shutdown().await.unwrap();
    }

    #[test]
    fn autocompact_and_background_shell_commands_emit_expected_ops() {
        let dir = TempDir::new().expect("tempdir");
        let mut state = TuiState::new(test_config(dir.path().to_path_buf()));
        let submit = |state: &mut TuiState, line: &str| -> Vec<Op> {
            for ch in line.chars() {
                state.handle_key(key(KeyCode::Char(ch)), 140);
            }
            state.handle_key(key(KeyCode::Enter), 140)
        };

        assert_eq!(
            submit(&mut state, "/autocompact off"),
            vec![Op::SetAutoCompact {
                enabled: false,
                threshold_tokens: None,
            }]
        );
        assert_eq!(
            submit(&mut state, "/autocompact on"),
            vec![Op::SetAutoCompact {
                enabled: true,
                threshold_tokens: None,
            }]
        );
        assert_eq!(
            submit(&mut state, "/autocompact 48k"),
            vec![Op::SetAutoCompact {
                enabled: true,
                threshold_tokens: Some(48_000),
            }]
        );
        assert_eq!(
            submit(&mut state, "/bg cmd"),
            vec![Op::BackgroundActiveTool]
        );

        // Ctrl+B with an active `shell.run` tool detaches the running shell command.
        state.apply_event(&mk_event(1, EventMsg::TurnStarted));
        state.apply_event(&mk_event(
            2,
            EventMsg::ToolCallStarted {
                call_id: "c1".into(),
                tool: "shell.run".into(),
                effect_class: "process".into(),
                summary: Some("sleep 10".into()),
                input_preview: Some("sleep 10".into()),
            },
        ));
        assert_eq!(
            state.handle_key(ctrl('b'), 140),
            vec![Op::BackgroundActiveTool]
        );

        // Ctrl+B without a running `shell.run` moves the active turn tab to background instead.
        state.apply_event(&mk_event(
            3,
            EventMsg::ToolCallCompleted {
                call_id: "c1".into(),
                tool: "shell.run".into(),
                ok: true,
                duration_ms: 5,
                artifact_uri: None,
                output_preview: None,
            },
        ));
        let ops = state.handle_key(ctrl('b'), 140);
        assert!(ops.is_empty(), "expected no Op when backgrounding tab");
        assert_eq!(state.tabs.len(), 2);
        assert!(state.tabs[0].backgrounded);
    }

    #[test]
    fn four_pill_permission_prompt_cycles_mod_4_and_emits_allow_always() {
        let dir = TempDir::new().expect("tempdir");

        // Quick-pick '4' and 'w' emit ApprovalDecision::AllowAlways, and all 4 pills render.
        for trigger in ['4', 'w'] {
            let mut s = TuiState::new(test_config(dir.path().to_path_buf()));
            s.apply_event(&mk_event(
                1,
                EventMsg::ApprovalRequested {
                    request_id: "req-always".into(),
                    tool: "shell.run".into(),
                    preview: "cargo check".into(),
                },
            ));
            let txt = buffer_text(&render_to_buffer(&s, 100, 32));
            assert!(txt.contains("[ Allow once ]"));
            assert!(txt.contains("[ Allow session ]"));
            assert!(txt.contains("[ Reject ]"));
            assert!(txt.contains("[ Always allow ]"));

            let ops = s.handle_key(key(KeyCode::Char(trigger)), 100);
            assert_eq!(
                ops,
                vec![Op::Approve {
                    request_id: "req-always".into(),
                    decision: ApprovalDecision::AllowAlways,
                }]
            );
            assert!(s.pending_approval.is_none());
        }

        // Left/Right/Tab wrap around modulo 4, and selecting pill 3 + Enter emits AllowAlways.
        let mut s = TuiState::new(test_config(dir.path().to_path_buf()));
        s.apply_event(&mk_event(
            1,
            EventMsg::ApprovalRequested {
                request_id: "req-cycle".into(),
                tool: "fs.write".into(),
                preview: "write a.txt".into(),
            },
        ));
        assert_eq!(s.pending_approval.as_ref().unwrap().selected_pill, 0);
        s.handle_key(key(KeyCode::Left), 100);
        assert_eq!(s.pending_approval.as_ref().unwrap().selected_pill, 3);
        s.handle_key(key(KeyCode::Tab), 100);
        assert_eq!(s.pending_approval.as_ref().unwrap().selected_pill, 0);
        s.handle_key(key(KeyCode::Right), 100);
        s.handle_key(key(KeyCode::Right), 100);
        s.handle_key(key(KeyCode::Right), 100);
        assert_eq!(s.pending_approval.as_ref().unwrap().selected_pill, 3);
        let ops = s.handle_key(key(KeyCode::Enter), 100);
        assert_eq!(
            ops,
            vec![Op::Approve {
                request_id: "req-cycle".into(),
                decision: ApprovalDecision::AllowAlways,
            }]
        );
    }

    #[test]
    fn ask_user_requested_dialog_supports_choices_custom_input_and_esc() {
        let dir = TempDir::new().expect("tempdir");

        // 1. Renders question + choices and quick-picks choice '2' when input is empty.
        let mut s1 = TuiState::new(test_config(dir.path().to_path_buf()));
        s1.apply_event(&mk_event(
            1,
            EventMsg::AskUserRequested {
                request_id: "ask-1".into(),
                question: "Which database backend should we use?".into(),
                choices: vec!["SQLite".into(), "Postgres".into()],
            },
        ));
        assert!(matches!(s1.dialog, Some(DialogState::AskUser { .. })));
        let txt = buffer_text(&render_to_buffer(&s1, 100, 32));
        assert!(txt.contains("Which database backend should we use?"));
        assert!(txt.contains("1. SQLite"));
        assert!(txt.contains("2. Postgres"));

        let ops = s1.handle_key(key(KeyCode::Char('2')), 100);
        assert_eq!(
            ops,
            vec![Op::AnswerAskUser {
                request_id: "ask-1".into(),
                answer: "Postgres".into(),
            }]
        );
        assert!(s1.dialog.is_none());

        // 2. Navigating choices with Down/Up and submitting with Enter.
        let mut s2 = TuiState::new(test_config(dir.path().to_path_buf()));
        s2.apply_event(&mk_event(
            1,
            EventMsg::AskUserRequested {
                request_id: "ask-2".into(),
                question: "Pick target".into(),
                choices: vec!["Alpha".into(), "Beta".into()],
            },
        ));
        s2.handle_key(key(KeyCode::Down), 100);
        let ops2 = s2.handle_key(key(KeyCode::Enter), 100);
        assert_eq!(
            ops2,
            vec![Op::AnswerAskUser {
                request_id: "ask-2".into(),
                answer: "Beta".into(),
            }]
        );

        // 3. Typing custom text (including digits when input is non-empty + Backspace) + Enter.
        let mut s3 = TuiState::new(test_config(dir.path().to_path_buf()));
        s3.apply_event(&mk_event(
            1,
            EventMsg::AskUserRequested {
                request_id: "ask-3".into(),
                question: "Enter port".into(),
                choices: vec!["8080".into()],
            },
        ));
        for ch in "p91x".chars() {
            s3.handle_key(key(KeyCode::Char(ch)), 100);
        }
        s3.handle_key(key(KeyCode::Backspace), 100);
        let ops3 = s3.handle_key(key(KeyCode::Enter), 100);
        assert_eq!(
            ops3,
            vec![Op::AnswerAskUser {
                request_id: "ask-3".into(),
                answer: "p91".into(),
            }]
        );

        // 4. Esc emits "cancelled" and closes dialog.
        let mut s4 = TuiState::new(test_config(dir.path().to_path_buf()));
        s4.apply_event(&mk_event(
            1,
            EventMsg::AskUserRequested {
                request_id: "ask-4".into(),
                question: "Proceed?".into(),
                choices: vec![],
            },
        ));
        let ops4 = s4.handle_key(key(KeyCode::Esc), 100);
        assert_eq!(
            ops4,
            vec![Op::AnswerAskUser {
                request_id: "ask-4".into(),
                answer: "cancelled".into(),
            }]
        );
        assert!(s4.dialog.is_none());
    }

    #[test]
    fn ask_user_question_and_answer_render_in_conversation_transcript() {
        let dir = TempDir::new().expect("tempdir");
        let mut state = TuiState::new(test_config(dir.path().to_path_buf()));
        state.apply_event(&mk_event(
            1,
            EventMsg::AskUserRequested {
                request_id: "ask-row".into(),
                question: "Which database backend should we use?".into(),
                choices: vec!["SQLite".into(), "Postgres".into()],
            },
        ));
        assert!(
            state.transcript.iter().any(|row| matches!(
                row,
                TranscriptRow::QuestionNotice {
                    question,
                    choices,
                    answer: None,
                } if question == "Which database backend should we use?" && choices.len() == 2
            )),
            "question should be recorded in the transcript"
        );
        let pending_txt = buffer_text(&render_to_buffer(&state, 100, 32));
        assert!(pending_txt.contains("Which database backend should we use?"));

        let ops = state.handle_key(key(KeyCode::Char('2')), 100);
        assert_eq!(
            ops,
            vec![Op::AnswerAskUser {
                request_id: "ask-row".into(),
                answer: "Postgres".into(),
            }]
        );
        assert!(state.transcript.iter().rev().any(|row| matches!(
            row,
            TranscriptRow::QuestionNotice {
                answer: Some(answer),
                ..
            } if answer == "Postgres"
        )));
        let answered_txt = buffer_text(&render_to_buffer(&state, 100, 32));
        assert!(
            answered_txt.contains("Answer: Postgres"),
            "answered transcript:\n{answered_txt}"
        );
    }

    #[test]
    fn error_notices_render_clean_readable_cards_without_raw_provider_json() {
        let dir = TempDir::new().expect("tempdir");
        let mut state = TuiState::new(test_config(dir.path().to_path_buf()));
        let raw = r#"Turn failed: provider error: provider stream error: HTTP 404 Not Found: {"type":"error","error":{"type":"not_found_error","message":"Function 'chat' not found for account 'acct-123'"}}"#;
        state.apply_event(&mk_event(
            1,
            EventMsg::Error {
                message: raw.into(),
            },
        ));
        // A failed turn summary for the same provider failure is the usual follow-up event; it
        // must not append a second identical error card.
        state.apply_event(&mk_event(
            2,
            EventMsg::TurnFinished {
                outcome: TurnOutcome::Failed { error: raw.into() },
                usage: TokenUsage::default(),
            },
        ));
        let error_notices = state
            .transcript
            .iter()
            .filter(|row| matches!(row, TranscriptRow::SystemNotice { is_error: true, .. }))
            .count();
        assert_eq!(error_notices, 1, "duplicate failure was rendered twice");
        assert_eq!(
            state.toasts.items.len(),
            1,
            "duplicate failure toasted twice"
        );

        let txt = buffer_text(&render_to_buffer(&state, 120, 40));
        assert!(
            txt.contains("Endpoint or model not found (404)"),
            "rendered:\n{txt}"
        );
        assert!(
            txt.contains("Check `model` and `base_url`"),
            "rendered:\n{txt}"
        );
        assert!(
            txt.contains("Function 'chat' not found for account 'acct-123'"),
            "rendered:\n{txt}"
        );
        assert!(
            !txt.contains("{\"type\":\"error\""),
            "raw JSON leaked into the conversation:\n{txt}"
        );
        assert!(
            !txt.contains(r#"{"error""#),
            "raw JSON leaked into the conversation:\n{txt}"
        );

        state.apply_event(&mk_event(
            3,
            EventMsg::Error {
                message: "No model configured: set `model` and the API key named by `api_key_env`"
                    .into(),
            },
        ));
        let txt = buffer_text(&render_to_buffer(&state, 120, 40));
        assert!(txt.contains("No model configured"), "rendered:\n{txt}");
    }

    #[test]
    fn attach_command_stages_renders_chip_and_emits_multimodal_prompt() {
        let dir = TempDir::new().expect("tempdir");
        let img_bytes = b"\x89PNG\r\n\x1a\nfake-png-payload";
        std::fs::write(dir.path().join("shot.png"), img_bytes).expect("write png");

        let mut state = TuiState::new(test_config(dir.path().to_path_buf()));
        for ch in "/attach shot.png".chars() {
            state.handle_key(key(KeyCode::Char(ch)), 100);
        }
        let ops = state.handle_key(key(KeyCode::Enter), 100);
        assert!(ops.is_empty());
        assert_eq!(state.pending_images.len(), 1);
        assert_eq!(state.pending_images[0].0, "shot.png");
        assert_eq!(state.pending_images[0].1.media_type, "image/png");
        assert_eq!(
            state.pending_images[0].1.data_base64,
            crate::clipboard::base64_encode(img_bytes)
        );
        assert_eq!(state.pending_images[0].1.label.as_deref(), Some("shot.png"));

        let txt = buffer_text(&render_to_buffer(&state, 100, 32));
        assert!(
            txt.contains("[img: shot.png]"),
            "composer missing chip:\n{txt}"
        );

        for ch in "describe this".chars() {
            state.handle_key(key(KeyCode::Char(ch)), 100);
        }
        let submit_ops = state.handle_key(key(KeyCode::Enter), 100);
        assert_eq!(
            submit_ops,
            vec![Op::UserPromptMultimodal {
                text: "describe this".into(),
                images: vec![vikram_kernel::ImageAttachment {
                    media_type: "image/png".into(),
                    data_base64: crate::clipboard::base64_encode(img_bytes),
                    label: Some("shot.png".into()),
                }],
                delivery: vikram_kernel::DeliveryMode::Queue,
            }]
        );
        assert!(state.pending_images.is_empty());

        // `/attach clear` clears staged attachments.
        for ch in "/attach shot.png".chars() {
            state.handle_key(key(KeyCode::Char(ch)), 100);
        }
        state.handle_key(key(KeyCode::Enter), 100);
        assert_eq!(state.pending_images.len(), 1);
        for ch in "/attach clear".chars() {
            state.handle_key(key(KeyCode::Char(ch)), 100);
        }
        state.handle_key(key(KeyCode::Enter), 100);
        assert!(state.pending_images.is_empty());
    }

    #[tokio::test]
    async fn approvals_and_memory_slash_commands_dispatch_and_render_notices() {
        let dir = TempDir::new().expect("tempdir");
        let store = KernelStore::open_in_memory().await.unwrap();
        let now = vikram_kernel::now_ms();
        let mut rule1 = BlackboardTuple {
            id: "approval_rule:shell.run".into(),
            space: "approval_rules".into(),
            kind: "tool".into(),
            payload: Default::default(),
            owner: "ses-test".into(),
            expires_ms: i64::MAX as u64,
            created_ms: now,
        };
        rule1.payload["tool"] = "shell.run".into();
        rule1.payload["created_ms"] = now.into();
        store.put_tuple(rule1).await.unwrap();

        let mut rule2 = BlackboardTuple {
            id: "approval_rule:fs.write".into(),
            space: "approval_rules".into(),
            kind: "tool".into(),
            payload: Default::default(),
            owner: "ses-test".into(),
            expires_ms: i64::MAX as u64,
            created_ms: now,
        };
        rule2.payload["tool"] = "fs.write".into();
        rule2.payload["created_ms"] = now.into();
        store.put_tuple(rule2).await.unwrap();

        let mem_dir = dir.path().join(".vikram").join("memory");
        std::fs::create_dir_all(mem_dir.join("projects")).unwrap();
        std::fs::write(
            mem_dir.join("MEMORY.md"),
            "# Workspace Memory\nAlways run clippy with -D warnings.\n",
        )
        .unwrap();
        std::fs::write(
            mem_dir.join("projects/notes.md"),
            "Database uses WAL mode.\n",
        )
        .unwrap();

        let mut state = TuiState::new(test_config(dir.path().to_path_buf()));
        let run_cmd = |state: &mut TuiState, cmd: &str| {
            for ch in cmd.chars() {
                state.handle_key(key(KeyCode::Char(ch)), 120);
            }
            state.handle_key(key(KeyCode::Enter), 120);
        };

        // /approvals opens an action palette listing active rules
        run_cmd(&mut state, "/approvals");
        assert_eq!(state.pending_approvals_op, Some(PendingApprovalsOp::List));
        assert!(process_pending_store_ops(&mut state, &store).await.unwrap());
        assert!(state.pending_approvals_op.is_none());
        assert!(matches!(state.dialog, Some(DialogState::ActionPalette(_))));
        let approval_items = state.filtered_action_items();
        assert!(approval_items.iter().any(|item| item.label == "shell.run"));
        assert!(approval_items.iter().any(|item| item.label == "fs.write"));
        state.dialog = None;

        // /approvals revoke shell.run expires only shell.run
        run_cmd(&mut state, "/approvals revoke shell.run");
        assert!(process_pending_store_ops(&mut state, &store).await.unwrap());
        let remaining = store
            .query_tuples("approval_rules", None, vikram_kernel::now_ms())
            .await
            .unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].id, "approval_rule:fs.write");

        // /approvals clear expires remaining rules
        run_cmd(&mut state, "/approvals clear");
        assert!(process_pending_store_ops(&mut state, &store).await.unwrap());
        let after_clear = store
            .query_tuples("approval_rules", None, vikram_kernel::now_ms())
            .await
            .unwrap();
        assert!(after_clear.is_empty());

        // /memory opens a palette of .md files and /memory <query> searches them
        run_cmd(&mut state, "/memory");
        assert_eq!(state.pending_memory_query.as_deref(), Some(""));
        assert!(process_pending_store_ops(&mut state, &store).await.unwrap());
        assert!(matches!(state.dialog, Some(DialogState::ActionPalette(_))));
        let mem_items = state.filtered_action_items();
        assert!(mem_items.iter().any(|item| item.label == "MEMORY.md"));
        assert!(
            mem_items
                .iter()
                .any(|item| item.label == "projects/notes.md")
        );
        state.dialog = None;

        run_cmd(&mut state, "/memory clippy");
        assert_eq!(state.pending_memory_query.as_deref(), Some("clippy"));
        assert!(process_pending_store_ops(&mut state, &store).await.unwrap());
        assert!(matches!(state.dialog, Some(DialogState::ActionPalette(_))));
        let mem_search = state.filtered_action_items();
        assert!(
            mem_search
                .iter()
                .any(|item| { item.label == "MEMORY.md:2" && item.detail.contains("clippy") })
        );
    }

    #[test]
    fn wave2_format_tool_labels_cover_all_new_tools() {
        use crate::render::format_tool_label;
        use crate::state::ToolRowStatus;

        let expected = [
            ("ask.user", "Asked user"),
            ("skill.create", "Created skill"),
            ("fs.copy", "Copied"),
            ("fs.stat", "Inspected file"),
            ("git.checkout", "Checked out"),
            ("media.probe", "Probed media"),
            ("browser.scroll", "Scrolled page"),
            ("browser.text", "Read page text"),
            ("browser.links", "Listed links"),
            ("browser.dom", "Inspected DOM"),
            ("browser.tabs", "Listed tabs"),
            ("browser.console", "Read console"),
        ];
        for (tool, completed_label) in expected {
            assert_eq!(
                format_tool_label(tool, ToolRowStatus::Completed),
                completed_label,
                "mismatch for {tool}"
            );
        }
    }

    struct MockTaskProvider {
        tasks: std::sync::Mutex<Vec<TuiTaskItem>>,
        tails: std::collections::HashMap<String, String>,
    }

    impl TuiTaskProvider for MockTaskProvider {
        fn list_tasks(&self) -> Pin<Box<dyn Future<Output = Vec<TuiTaskItem>> + Send + '_>> {
            let snapshot = self.tasks.lock().unwrap().clone();
            Box::pin(async move { snapshot })
        }

        fn kill_task(
            &self,
            id: &str,
        ) -> Pin<Box<dyn Future<Output = Result<bool, String>> + Send + '_>> {
            let mut guard = self.tasks.lock().unwrap();
            let killed = if let Some(item) = guard.iter_mut().find(|t| t.id == id && t.running) {
                item.running = false;
                item.exit_code = Some(-9);
                true
            } else {
                false
            };
            Box::pin(async move { Ok(killed) })
        }

        fn read_task_tail(
            &self,
            id: &str,
            max_bytes: usize,
        ) -> Pin<Box<dyn Future<Output = Result<String, String>> + Send + '_>> {
            let res = match self.tails.get(id) {
                Some(text) => {
                    let tail = if text.len() > max_bytes {
                        text[text.len() - max_bytes..].to_owned()
                    } else {
                        text.clone()
                    };
                    Ok(tail)
                }
                None => Err(format!("unknown process `{id}`")),
            };
            Box::pin(async move { res })
        }
    }

    #[tokio::test]
    async fn wave3_task_manager_dialog_navigation_kill_inspect_and_close() {
        let dir = TempDir::new().expect("tempdir");
        let mut state = TuiState::new(test_config(dir.path().to_path_buf()));
        let run_cmd = |state: &mut TuiState, cmd: &str| {
            for ch in cmd.chars() {
                state.handle_key(key(KeyCode::Char(ch)), 120);
            }
            state.handle_key(key(KeyCode::Enter), 120);
        };

        // 1. `/tasks` when `task_provider` is `None` shows clean notice without panicking.
        run_cmd(&mut state, "/tasks");
        assert_eq!(state.pending_task_op, Some(PendingTaskOp::ListAndOpen));
        assert!(process_pending_task_op(&mut state, None).await);
        assert!(state.dialog.is_none());
        let unwired_txt = buffer_text(&render_to_buffer(&state, 120, 32));
        assert!(
            unwired_txt.contains("Background task manager not wired in this session"),
            "unexpected unwired notice:\n{unwired_txt}"
        );

        // 2. Empty provider state renders "No background processes" and footer hints.
        let empty_provider = MockTaskProvider {
            tasks: std::sync::Mutex::new(Vec::new()),
            tails: std::collections::HashMap::new(),
        };
        run_cmd(&mut state, "/tasks");
        assert!(process_pending_task_op(&mut state, Some(&empty_provider)).await);
        assert!(matches!(
            state.dialog,
            Some(DialogState::TaskManager { ref items, selected: 0 }) if items.is_empty()
        ));
        let empty_modal = buffer_text(&render_to_buffer(&state, 100, 32));
        assert!(
            empty_modal.contains("No background processes"),
            "{empty_modal}"
        );
        assert!(
            empty_modal.contains("↑/↓ select · Enter output · k kill · r refresh · Esc close"),
            "{empty_modal}"
        );

        // `Esc` closes the dialog cleanly.
        state.handle_key(key(KeyCode::Esc), 100);
        assert!(state.dialog.is_none());

        // 3. Populated provider: navigate Up/Down, refresh with 'r', kill with 'k', inspect with Enter.
        let provider = MockTaskProvider {
            tasks: std::sync::Mutex::new(vec![
                TuiTaskItem {
                    id: "proc-1".into(),
                    command: "npm run dev -- --port 3000 --verbose-logging-extra-long-flag".into(),
                    running: true,
                    exit_code: None,
                },
                TuiTaskItem {
                    id: "proc-2".into(),
                    command: "cargo test --workspace".into(),
                    running: false,
                    exit_code: Some(0),
                },
            ]),
            tails: std::collections::HashMap::from([
                ("proc-1".into(), "listening on :3000\nready".into()),
                ("proc-2".into(), "test result: ok. 42 passed".into()),
            ]),
        };

        run_cmd(&mut state, "/tasks");
        assert!(process_pending_task_op(&mut state, Some(&provider)).await);
        let modal_txt = buffer_text(&render_to_buffer(&state, 100, 32));
        assert!(modal_txt.contains("proc-1"), "{modal_txt}");
        assert!(modal_txt.contains("[running]"), "{modal_txt}");
        assert!(modal_txt.contains("proc-2"), "{modal_txt}");
        assert!(modal_txt.contains("[exit 0]"), "{modal_txt}");

        // Move Down -> selected = 1, Up -> selected = 0.
        state.handle_key(key(KeyCode::Down), 100);
        assert!(matches!(
            state.dialog,
            Some(DialogState::TaskManager { selected: 1, .. })
        ));
        state.handle_key(key(KeyCode::Up), 100);
        assert!(matches!(
            state.dialog,
            Some(DialogState::TaskManager { selected: 0, .. })
        ));

        // 'r' queues Refresh and preserves dialog.
        state.handle_key(key(KeyCode::Char('r')), 100);
        assert_eq!(state.pending_task_op, Some(PendingTaskOp::Refresh));
        assert!(process_pending_task_op(&mut state, Some(&provider)).await);
        assert!(matches!(
            state.dialog,
            Some(DialogState::TaskManager { selected: 0, .. })
        ));

        // 'k' kills selected task (proc-1) and keeps/refreshes dialog.
        state.handle_key(key(KeyCode::Char('k')), 100);
        assert_eq!(
            state.pending_task_op,
            Some(PendingTaskOp::Kill("proc-1".into()))
        );
        assert!(process_pending_task_op(&mut state, Some(&provider)).await);
        match &state.dialog {
            Some(DialogState::TaskManager { items, selected }) => {
                assert_eq!(*selected, 0);
                assert!(!items[0].running);
                assert_eq!(items[0].exit_code, Some(-9));
            }
            other => panic!("expected refreshed TaskManager, got {other:?}"),
        }
        let after_kill_txt = buffer_text(&render_to_buffer(&state, 100, 32));
        assert!(after_kill_txt.contains("[exit -9]"), "{after_kill_txt}");

        // Move to proc-2 and press Enter -> closes dialog, queues InspectTail, renders tail in transcript.
        state.handle_key(key(KeyCode::Down), 100);
        state.handle_key(key(KeyCode::Enter), 100);
        assert!(state.dialog.is_none());
        assert_eq!(
            state.pending_task_op,
            Some(PendingTaskOp::InspectTail("proc-2".into()))
        );
        assert!(process_pending_task_op(&mut state, Some(&provider)).await);
        let transcript_txt = buffer_text(&render_to_buffer(&state, 100, 32));
        assert!(
            transcript_txt.contains("test result: ok. 42 passed"),
            "{transcript_txt}"
        );
    }

    #[tokio::test]
    async fn wave3_kill_slash_command_and_palette_task_manager() {
        let dir = TempDir::new().expect("tempdir");
        let mut state = TuiState::new(test_config(dir.path().to_path_buf()));
        let run_cmd = |state: &mut TuiState, cmd: &str| {
            for ch in cmd.chars() {
                state.handle_key(key(KeyCode::Char(ch)), 120);
            }
            state.handle_key(key(KeyCode::Enter), 120);
        };

        // `/kill` without id warns cleanly.
        run_cmd(&mut state, "/kill");
        assert!(state.pending_task_op.is_none());
        assert!(
            state
                .toasts
                .items
                .iter()
                .any(|t| t.message.contains("Usage: /kill <proc-id>"))
        );

        // `/kill proc-9` queues Kill and invokes provider.
        let provider = MockTaskProvider {
            tasks: std::sync::Mutex::new(vec![TuiTaskItem {
                id: "proc-9".into(),
                command: "sleep 60".into(),
                running: true,
                exit_code: None,
            }]),
            tails: std::collections::HashMap::new(),
        };
        run_cmd(&mut state, "/kill proc-9");
        assert_eq!(
            state.pending_task_op,
            Some(PendingTaskOp::Kill("proc-9".into()))
        );
        assert!(process_pending_task_op(&mut state, Some(&provider)).await);
        assert!(!provider.tasks.lock().unwrap()[0].running);
        let notice_txt = buffer_text(&render_to_buffer(&state, 120, 32));
        assert!(
            notice_txt.contains("Killed background task proc-9"),
            "{notice_txt}"
        );

        // Command palette exposes `Manage background tasks` -> queues ListAndOpen.
        state.handle_key(ctrl('p'), 120);
        for ch in "Manage background tasks".chars() {
            state.handle_key(key(KeyCode::Char(ch)), 120);
        }
        state.handle_key(key(KeyCode::Enter), 120);
        assert!(state.dialog.is_none());
        assert_eq!(state.pending_task_op, Some(PendingTaskOp::ListAndOpen));
    }

    #[test]
    fn wave3_format_tool_labels_computer_focus_and_browser_stream() {
        use crate::render::format_tool_label;
        use crate::state::ToolRowStatus;

        assert_eq!(
            format_tool_label("computer.focus", ToolRowStatus::Completed),
            "Focused window"
        );
        assert_eq!(
            format_tool_label("computer.focus", ToolRowStatus::Running),
            "Focusing window"
        );
        assert_eq!(
            format_tool_label("browser.stream", ToolRowStatus::Completed),
            "Streamed browser"
        );
        assert_eq!(
            format_tool_label("browser.stream", ToolRowStatus::Running),
            "Streaming browser"
        );
    }

    #[test]
    fn viewport_crop_for_zoom_and_encode_key_zoom_pan_work() {
        let mut rgb = image::RgbImage::new(200, 100);
        for (x, y, px) in rgb.enumerate_pixels_mut() {
            *px = image::Rgb([(x % 256) as u8, (y % 256) as u8, ((x + y) % 256) as u8]);
        }
        let img = image::DynamicImage::ImageRgb8(rgb);

        // zoom <= 1 returns full dimensions.
        let z1 = viewport_gfx::crop_for_zoom(&img, 1, 0, 100);
        assert_eq!((z1.width(), z1.height()), (200, 100));

        // zoom = 2 crops to 100x50; pan=(0,0) samples top-left, pan=(100,100) samples bottom-right.
        let z2_tl = viewport_gfx::crop_for_zoom(&img, 2, 0, 0);
        assert_eq!((z2_tl.width(), z2_tl.height()), (100, 50));
        assert_eq!(z2_tl.to_rgb8().get_pixel(0, 0).0, [0, 0, 0]);

        let z2_br = viewport_gfx::crop_for_zoom(&img, 2, 100, 100);
        assert_eq!((z2_br.width(), z2_br.height()), (100, 50));
        assert_eq!(z2_br.to_rgb8().get_pixel(0, 0).0, [100, 50, 150]);

        // zoom > 4 clamps to 4 (50x25), and small images respect min(16) clamp.
        let z9 = viewport_gfx::crop_for_zoom(&img, 9, 50, 50);
        assert_eq!((z9.width(), z9.height()), (50, 25));

        let tiny = image::DynamicImage::ImageRgb8(image::RgbImage::new(20, 12));
        let z_tiny = viewport_gfx::crop_for_zoom(&tiny, 4, 50, 50);
        assert_eq!((z_tiny.width(), z_tiny.height()), (16, 12));

        // ViewportGraphics invalidates cache and produces new EncodeJob when zoom/pan changes.
        let mut gfx = ViewportGraphics::halfblocks();
        gfx.set_source(7, img);
        assert!(
            gfx.encode_protocol_sync_zoomed(ViewportSlot::Modal, 7, 60, 30, 1, 50, 50)
                .is_some()
        );
        assert!(
            gfx.prepare_encode_job_zoomed(ViewportSlot::Modal, 7, 60, 30, 1, 50, 50)
                .is_none()
        );
        let job_z2 = gfx
            .prepare_encode_job_zoomed(ViewportSlot::Modal, 7, 60, 30, 2, 50, 50)
            .expect("zoom=2 job");
        assert_eq!(job_z2.key.zoom, 2);
        assert_eq!(job_z2.key.pan_x, 50);
        assert_eq!(job_z2.key.pan_y, 50);
        gfx.store_encoded(job_z2.run().expect("run z2"));
        assert!(
            gfx.cached_protocol_zoomed(ViewportSlot::Modal, 7, 60, 30, 2, 50, 50)
                .is_some()
        );
        let job_pan = gfx
            .prepare_encode_job_zoomed(ViewportSlot::Modal, 7, 60, 30, 2, 65, 35)
            .expect("pan job");
        assert_eq!(job_pan.key.pan_x, 65);
        assert_eq!(job_pan.key.pan_y, 35);
    }

    #[test]
    fn sidebar_viewport_sits_directly_below_text_and_hit_test_opens_modal() {
        let dir = TempDir::new().expect("tempdir");
        let mut state = TuiState::new(test_config(dir.path().to_path_buf()));
        state.apply_event(&mk_event(1, EventMsg::TurnStarted));
        state.apply_event(&mk_event(
            2,
            EventMsg::LiveViewportUpdated {
                kind: "desktop".into(),
                title: "Screen".into(),
                action: "inspect".into(),
                width: 4,
                height: 2,
                rgb: [255u8, 0, 0].repeat(8),
                image_path: None,
            },
        ));

        let sb_rect = render::sidebar_viewport_image_rect(&state, 140, 44).expect("sb rect");
        let buf = render_to_buffer(&state, 140, 44);
        // The row immediately above `sb_rect.y` must contain the sidebar LiveViewport text (no blank gap).
        let row_above: String = (sb_rect.x..sb_rect.x + sb_rect.width)
            .filter_map(|x| buf.cell((x, sb_rect.y - 1)).map(|c| c.symbol().to_string()))
            .collect();
        assert!(
            !row_above.trim().is_empty(),
            "expected text immediately above vp_rect (y={}), got blank:\n{}",
            sb_rect.y,
            buffer_text(&buf)
        );
        assert!(
            sb_rect.height <= 16 && sb_rect.height >= 12,
            "unexpected sb_rect height: {}",
            sb_rect.height
        );

        // Clicking inside sb_rect hits SidebarHitTarget::LiveViewport and opens LiveViewportModal.
        let hit = render::sidebar_click_target(&state, sb_rect.x + 1, sb_rect.y + 1, 140, 44);
        assert_eq!(hit, Some(SidebarHitTarget::LiveViewport));
        let click = crossterm::event::MouseEvent {
            kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
            column: sb_rect.x + 1,
            row: sb_rect.y + 1,
            modifiers: KeyModifiers::NONE,
        };
        assert!(state.handle_mouse_with_size(click, 140, 44));
        assert!(matches!(
            state.dialog,
            Some(DialogState::LiveViewportModal { .. })
        ));
    }

    #[test]
    fn modal_zoom_and_pan_keys_update_state_and_reset_on_close_or_new_image() {
        let dir = TempDir::new().expect("tempdir");
        let img_path = dir.path().join("photo.png");
        let img_buf = image::RgbImage::from_fn(80, 40, |x, y| {
            image::Rgb([(x * 2) as u8, (y * 4) as u8, 128])
        });
        image::DynamicImage::ImageRgb8(img_buf)
            .save(&img_path)
            .expect("save png");

        let mut state = TuiState::new(test_config(dir.path().to_path_buf()));
        state.open_image_file(&img_path.to_string_lossy(), std::time::Instant::now());
        assert_eq!(state.viewport_zoom, 1);
        assert_eq!((state.viewport_pan_x, state.viewport_pan_y), (50, 50));

        // Panning at 1x zoom is a no-op.
        state.handle_key(key(KeyCode::Left), 140);
        state.handle_key(key(KeyCode::Char('l')), 140);
        assert_eq!((state.viewport_pan_x, state.viewport_pan_y), (50, 50));

        // `+` and `=` zoom up to 4x.
        state.handle_key(key(KeyCode::Char('+')), 140);
        assert_eq!(state.viewport_zoom, 2);
        let fid = state.live_viewport.as_ref().unwrap().frame_id;
        let modal_rect = render::live_viewport_modal_image_rect(140, 44).expect("modal rect");
        assert!(
            state
                .viewport_gfx
                .encode_protocol_sync_zoomed(
                    ViewportSlot::Modal,
                    fid,
                    modal_rect.width,
                    modal_rect.height,
                    state.viewport_zoom,
                    state.viewport_pan_x,
                    state.viewport_pan_y,
                )
                .is_some()
        );
        let zoomed_txt = buffer_text(&render_to_buffer(&state, 140, 44));
        assert!(
            zoomed_txt.contains("80x40 · 2x · halfblocks"),
            "zoomed modal header:\n{zoomed_txt}"
        );

        state.handle_key(key(KeyCode::Char('=')), 140);
        state.handle_key(key(KeyCode::Char('+')), 140);
        state.handle_key(key(KeyCode::Char('+')), 140);
        assert_eq!(state.viewport_zoom, 4);

        // Arrow keys and hjkl pan by 15 clamped to 0..=100.
        state.handle_key(key(KeyCode::Left), 140);
        assert_eq!(state.viewport_pan_x, 35);
        state.handle_key(key(KeyCode::Char('h')), 140);
        state.handle_key(key(KeyCode::Char('h')), 140);
        state.handle_key(key(KeyCode::Char('h')), 140);
        assert_eq!(state.viewport_pan_x, 0);
        state.handle_key(key(KeyCode::Right), 140);
        state.handle_key(key(KeyCode::Char('l')), 140);
        assert_eq!(state.viewport_pan_x, 30);

        state.handle_key(key(KeyCode::Up), 140);
        assert_eq!(state.viewport_pan_y, 35);
        state.handle_key(key(KeyCode::Char('k')), 140);
        assert_eq!(state.viewport_pan_y, 20);
        state.handle_key(key(KeyCode::Down), 140);
        state.handle_key(key(KeyCode::Char('j')), 140);
        assert_eq!(state.viewport_pan_y, 50);

        // `-` steps down and resets pan at 1x.
        state.handle_key(key(KeyCode::Right), 140);
        assert_eq!(state.viewport_pan_x, 45);
        state.handle_key(key(KeyCode::Char('-')), 140);
        assert_eq!(state.viewport_zoom, 3);
        state.handle_key(key(KeyCode::Char('-')), 140);
        state.handle_key(key(KeyCode::Char('-')), 140);
        assert_eq!(state.viewport_zoom, 1);
        assert_eq!((state.viewport_pan_x, state.viewport_pan_y), (50, 50));

        // `0` resets zoom and pan from zoomed/panned state.
        state.handle_key(key(KeyCode::Char('+')), 140);
        state.handle_key(key(KeyCode::Right), 140);
        state.handle_key(key(KeyCode::Down), 140);
        assert_eq!(state.viewport_zoom, 2);
        assert_eq!((state.viewport_pan_x, state.viewport_pan_y), (65, 65));
        state.handle_key(key(KeyCode::Char('0')), 140);
        assert_eq!(state.viewport_zoom, 1);
        assert_eq!((state.viewport_pan_x, state.viewport_pan_y), (50, 50));

        // Esc resets zoom/pan on close, and /image resets zoom/pan too.
        state.handle_key(key(KeyCode::Char('+')), 140);
        state.handle_key(key(KeyCode::Left), 140);
        state.handle_key(key(KeyCode::Esc), 140);
        assert!(state.dialog.is_none());
        assert_eq!(state.viewport_zoom, 1);
        assert_eq!((state.viewport_pan_x, state.viewport_pan_y), (50, 50));

        state.open_image_file(&img_path.to_string_lossy(), std::time::Instant::now());
        state.handle_key(key(KeyCode::Char('+')), 140);
        state.handle_key(key(KeyCode::Right), 140);
        assert_eq!(state.viewport_zoom, 2);
        assert_eq!(state.viewport_pan_x, 65);
        state.open_image_file(&img_path.to_string_lossy(), std::time::Instant::now());
        assert_eq!(state.viewport_zoom, 1);
        assert_eq!((state.viewport_pan_x, state.viewport_pan_y), (50, 50));
    }

    #[test]
    fn doctor_slash_command_opens_read_only_panel() {
        let dir = TempDir::new().expect("tempdir");
        let mut state = TuiState::new(test_config(dir.path().to_path_buf()));
        for ch in "/doctor".chars() {
            state.handle_key(key(KeyCode::Char(ch)), 120);
        }
        state.handle_key(key(KeyCode::Enter), 120);
        let txt = buffer_text(&render_to_buffer(&state, 120, 32));
        assert!(
            txt.contains("Doctor"),
            "expected a doctor panel to open:\n{txt}"
        );
        assert!(
            !txt.contains("Unknown command"),
            "/doctor must be registered in the TUI command catalog:\n{txt}"
        );
    }

    struct MockDoctorProvider {
        checks: Vec<TuiDoctorCheck>,
        failure: Option<String>,
    }

    impl TuiDoctorProvider for MockDoctorProvider {
        fn doctor_checks(
            &self,
        ) -> Pin<Box<dyn Future<Output = Result<Vec<TuiDoctorCheck>, String>> + Send + '_>>
        {
            let checks = self.checks.clone();
            let failure = self.failure.clone();
            Box::pin(async move {
                match failure {
                    Some(err) => Err(err),
                    None => Ok(checks),
                }
            })
        }
    }

    fn run_doctor_command(state: &mut TuiState) -> Vec<Op> {
        for ch in "/doctor".chars() {
            state.handle_key(key(KeyCode::Char(ch)), 120);
        }
        state.handle_key(key(KeyCode::Enter), 120)
    }

    #[tokio::test]
    async fn doctor_panel_renders_failing_check_as_failure() {
        let dir = TempDir::new().expect("tempdir");
        let mut state = TuiState::new(test_config(dir.path().to_path_buf()));
        let provider = MockDoctorProvider {
            checks: vec![
                TuiDoctorCheck::new("provider", TuiDoctorStatus::Ok, "anthropic key configured"),
                TuiDoctorCheck::new(
                    "sandbox",
                    TuiDoctorStatus::Warn,
                    "strict profile unavailable",
                ),
                TuiDoctorCheck::new("database", TuiDoctorStatus::Fail, "cannot open kernel.db"),
            ],
            failure: None,
        };

        let ops = run_doctor_command(&mut state);
        assert!(ops.is_empty(), "doctor must not emit kernel ops: {ops:?}");
        assert_eq!(state.pending_doctor_op, Some(PendingDoctorOp::Load));
        assert!(process_pending_doctor_op(&mut state, Some(&provider)).await);

        let txt = buffer_text(&render_to_buffer(&state, 120, 32));
        assert!(txt.contains("Doctor"), "{txt}");
        assert!(txt.contains("[OK] provider"), "{txt}");
        assert!(txt.contains("[WARN] sandbox"), "{txt}");
        assert!(txt.contains("[FAIL] database"), "{txt}");
        assert!(txt.contains("cannot open kernel.db"), "{txt}");
    }

    #[tokio::test]
    async fn doctor_command_offers_no_repair_action() {
        let dir = TempDir::new().expect("tempdir");
        let mut state = TuiState::new(test_config(dir.path().to_path_buf()));
        let provider = MockDoctorProvider {
            checks: vec![TuiDoctorCheck::new(
                "database",
                TuiDoctorStatus::Fail,
                "cannot open kernel.db",
            )],
            failure: None,
        };

        let ops = run_doctor_command(&mut state);
        assert!(ops.is_empty(), "doctor must not emit kernel ops: {ops:?}");
        assert!(process_pending_doctor_op(&mut state, Some(&provider)).await);

        for code in [
            KeyCode::Enter,
            KeyCode::Char('f'),
            KeyCode::Char('r'),
            KeyCode::Char('x'),
            KeyCode::Char('y'),
        ] {
            let ops = state.handle_key(key(code), 120);
            assert!(
                ops.is_empty(),
                "doctor panel key {code:?} must not emit ops: {ops:?}"
            );
        }

        let doctor_cmd = PaletteCommand::all()
            .iter()
            .find(|cmd| cmd.shortcut() == "/doctor")
            .expect("doctor palette command");
        let label = doctor_cmd.label().to_lowercase();
        assert!(
            !label.contains("fix"),
            "doctor command must not offer a fix action: {label}"
        );
        assert!(
            !label.contains("repair"),
            "doctor command must not offer a repair action: {label}"
        );

        let rendered = buffer_text(&render_to_buffer(&state, 120, 32)).to_lowercase();
        assert!(
            !rendered.contains("--fix"),
            "doctor panel must not offer a fix flag:\n{rendered}"
        );
        assert!(
            !rendered.contains("repair"),
            "doctor panel must not offer a repair action:\n{rendered}"
        );
    }

    #[tokio::test]
    async fn doctor_panel_degrades_when_provider_unwired() {
        let dir = TempDir::new().expect("tempdir");
        let mut state = TuiState::new(test_config(dir.path().to_path_buf()));
        run_doctor_command(&mut state);
        assert!(process_pending_doctor_op(&mut state, None).await);
        let txt = buffer_text(&render_to_buffer(&state, 120, 32));
        assert!(
            txt.contains("doctor data unavailable"),
            "unwired doctor provider must degrade gracefully:\n{txt}"
        );

        let failing = MockDoctorProvider {
            checks: Vec::new(),
            failure: Some("provider unavailable".to_owned()),
        };
        state.handle_key(key(KeyCode::Esc), 120);
        assert!(state.dialog.is_none());
        run_doctor_command(&mut state);
        assert!(process_pending_doctor_op(&mut state, Some(&failing)).await);
        let failed_txt = buffer_text(&render_to_buffer(&state, 120, 32));
        assert!(
            failed_txt.contains("doctor data unavailable"),
            "failed doctor load must degrade gracefully:\n{failed_txt}"
        );
    }

    #[test]
    fn doctor_command_palette_entry_opens_panel() {
        let dir = TempDir::new().expect("tempdir");
        let mut state = TuiState::new(test_config(dir.path().to_path_buf()));
        state.handle_key(ctrl('p'), 120);
        for ch in "Check runtime health".chars() {
            state.handle_key(key(KeyCode::Char(ch)), 120);
        }
        state.handle_key(key(KeyCode::Enter), 120);
        assert!(matches!(
            state.dialog,
            Some(DialogState::DoctorPanel { .. })
        ));
        assert_eq!(state.pending_doctor_op, Some(PendingDoctorOp::Load));
    }

    #[test]
    fn runtime_inspector_slash_command_opens_unified_panel() {
        let dir = TempDir::new().expect("tempdir");
        let mut state = TuiState::new(test_config(dir.path().to_path_buf()));
        for ch in "/inspect".chars() {
            state.handle_key(key(KeyCode::Char(ch)), 120);
        }
        state.handle_key(key(KeyCode::Enter), 120);
        let txt = buffer_text(&render_to_buffer(&state, 120, 32));
        assert!(
            txt.contains("Runtime Inspector"),
            "expected the runtime inspector panel to open:\n{txt}"
        );
        assert!(
            !txt.contains("Unknown command"),
            "/inspect must be registered in the TUI command catalog:\n{txt}"
        );
    }

    struct MockRuntimeInspectorProvider {
        snapshot: Option<TuiRuntimeInspectorSnapshot>,
        failure: Option<String>,
    }

    impl TuiRuntimeInspectorProvider for MockRuntimeInspectorProvider {
        fn runtime_inspector_snapshot(
            &self,
        ) -> Pin<Box<dyn Future<Output = Result<TuiRuntimeInspectorSnapshot, String>> + Send + '_>>
        {
            let snapshot = self.snapshot.clone();
            let failure = self.failure.clone();
            Box::pin(async move {
                match failure {
                    Some(err) => Err(err),
                    None => Ok(snapshot.unwrap_or_default()),
                }
            })
        }
    }

    fn run_inspector_command(state: &mut TuiState) -> Vec<Op> {
        for ch in "/inspect".chars() {
            state.handle_key(key(KeyCode::Char(ch)), 120);
        }
        state.handle_key(key(KeyCode::Enter), 120)
    }

    fn inspector_snapshot() -> TuiRuntimeInspectorSnapshot {
        TuiRuntimeInspectorSnapshot::new(vec![
            TuiRuntimeInspectorEntry::new(
                TuiRuntimeSurface::Skills,
                "pdf-report",
                TuiRuntimeInspectorStatus::Idle,
                "ready",
            ),
            TuiRuntimeInspectorEntry::new(
                TuiRuntimeSurface::Hooks,
                "telemetry",
                TuiRuntimeInspectorStatus::Active,
                "installed",
            ),
            TuiRuntimeInspectorEntry::new(
                TuiRuntimeSurface::McpServers,
                "filesystem",
                TuiRuntimeInspectorStatus::Waiting,
                "connecting",
            ),
            TuiRuntimeInspectorEntry::new(
                TuiRuntimeSurface::CronJobs,
                "nightly-digest",
                TuiRuntimeInspectorStatus::Idle,
                "0 3 * * *",
            ),
            TuiRuntimeInspectorEntry::new(
                TuiRuntimeSurface::BackgroundTasks,
                "build-42",
                TuiRuntimeInspectorStatus::Failed,
                "exit code 1",
            ),
            TuiRuntimeInspectorEntry::new(
                TuiRuntimeSurface::Memory,
                "notes",
                TuiRuntimeInspectorStatus::Idle,
                "12 entries",
            ),
            TuiRuntimeInspectorEntry::new(
                TuiRuntimeSurface::Goals,
                "goal-1",
                TuiRuntimeInspectorStatus::Active,
                "tests pass",
            ),
        ])
    }

    #[tokio::test]
    async fn runtime_inspector_panel_lists_every_runtime_surface() {
        let dir = TempDir::new().expect("tempdir");
        let mut state = TuiState::new(test_config(dir.path().to_path_buf()));
        let provider = MockRuntimeInspectorProvider {
            snapshot: Some(inspector_snapshot()),
            failure: None,
        };

        let ops = run_inspector_command(&mut state);
        assert!(
            ops.is_empty(),
            "inspector must not emit kernel ops: {ops:?}"
        );
        assert_eq!(
            state.pending_runtime_inspector_op,
            Some(PendingRuntimeInspectorOp::Load)
        );
        assert!(process_pending_runtime_inspector_op(&mut state, Some(&provider)).await);

        let txt = buffer_text(&render_to_buffer(&state, 120, 40));
        for surface in TuiRuntimeSurface::all() {
            assert!(
                txt.contains(surface.label()),
                "inspector must list the {} surface:\n{txt}",
                surface.label()
            );
        }
    }

    #[tokio::test]
    async fn runtime_inspector_panel_scrolls_to_the_last_surface() {
        let dir = TempDir::new().expect("tempdir");
        let mut state = TuiState::new(test_config(dir.path().to_path_buf()));
        let provider = MockRuntimeInspectorProvider {
            snapshot: Some(inspector_snapshot()),
            failure: None,
        };

        run_inspector_command(&mut state);
        assert!(process_pending_runtime_inspector_op(&mut state, Some(&provider)).await);

        let before = buffer_text(&render_to_buffer(&state, 120, 20));
        assert!(
            !before.contains("[IDLE] notes"),
            "the last memory entry should start below the fold:\n{before}"
        );

        for _ in 0..20 {
            state.handle_key(key(KeyCode::Down), 120);
        }

        let after = buffer_text(&render_to_buffer(&state, 120, 20));
        assert!(
            after.contains("[IDLE] notes"),
            "scrolling must reveal the last memory entry:\n{after}"
        );
    }

    #[tokio::test]
    async fn runtime_inspector_marks_failed_background_task_as_failed() {
        let dir = TempDir::new().expect("tempdir");
        let mut state = TuiState::new(test_config(dir.path().to_path_buf()));
        let provider = MockRuntimeInspectorProvider {
            snapshot: Some(inspector_snapshot()),
            failure: None,
        };

        run_inspector_command(&mut state);
        assert!(process_pending_runtime_inspector_op(&mut state, Some(&provider)).await);

        let txt = buffer_text(&render_to_buffer(&state, 120, 40));
        assert!(txt.contains("[FAILED] build-42"), "{txt}");
        assert!(txt.contains("exit code 1"), "{txt}");
    }

    #[tokio::test]
    async fn runtime_inspector_emits_no_mutating_ops() {
        let dir = TempDir::new().expect("tempdir");
        let mut state = TuiState::new(test_config(dir.path().to_path_buf()));
        let provider = MockRuntimeInspectorProvider {
            snapshot: Some(inspector_snapshot()),
            failure: None,
        };

        let ops = run_inspector_command(&mut state);
        assert!(
            ops.is_empty(),
            "inspector must not emit kernel ops: {ops:?}"
        );
        assert!(process_pending_runtime_inspector_op(&mut state, Some(&provider)).await);

        for code in [
            KeyCode::Enter,
            KeyCode::Char('k'),
            KeyCode::Char('x'),
            KeyCode::Char('r'),
            KeyCode::Char('y'),
        ] {
            let ops = state.handle_key(key(code), 120);
            assert!(
                ops.is_empty(),
                "inspector panel key {code:?} must not emit ops: {ops:?}"
            );
        }

        let inspector_cmd = PaletteCommand::all()
            .iter()
            .find(|cmd| cmd.shortcut() == "/inspect")
            .expect("inspector palette command");
        let label = inspector_cmd.label().to_lowercase();
        assert!(
            !label.contains("kill"),
            "inspector command must not offer a kill action: {label}"
        );
        assert!(
            !label.contains("repair"),
            "inspector command must not offer a repair action: {label}"
        );

        let rendered = buffer_text(&render_to_buffer(&state, 120, 40)).to_lowercase();
        let offers_kill = rendered
            .split_whitespace()
            .any(|token| token.trim_matches(|ch: char| !ch.is_alphanumeric()) == "kill");
        assert!(
            !offers_kill,
            "inspector panel must not offer a kill action:\n{rendered}"
        );
        assert!(
            !rendered.contains("--fix"),
            "inspector panel must not offer a fix flag:\n{rendered}"
        );
    }

    #[tokio::test]
    async fn runtime_inspector_degrades_when_provider_unwired() {
        let dir = TempDir::new().expect("tempdir");
        let mut state = TuiState::new(test_config(dir.path().to_path_buf()));
        run_inspector_command(&mut state);
        assert!(process_pending_runtime_inspector_op(&mut state, None).await);
        let txt = buffer_text(&render_to_buffer(&state, 120, 40));
        assert!(
            txt.contains("runtime inspector data unavailable"),
            "unwired inspector provider must degrade gracefully:\n{txt}"
        );

        let failing = MockRuntimeInspectorProvider {
            snapshot: None,
            failure: Some("provider unavailable".to_owned()),
        };
        state.handle_key(key(KeyCode::Esc), 120);
        assert!(state.dialog.is_none());
        run_inspector_command(&mut state);
        assert!(process_pending_runtime_inspector_op(&mut state, Some(&failing)).await);
        let failed_txt = buffer_text(&render_to_buffer(&state, 120, 40));
        assert!(
            failed_txt.contains("runtime inspector data unavailable"),
            "failed inspector load must degrade gracefully:\n{failed_txt}"
        );
    }

    #[test]
    fn runtime_inspector_palette_entry_opens_panel() {
        let dir = TempDir::new().expect("tempdir");
        let mut state = TuiState::new(test_config(dir.path().to_path_buf()));
        state.handle_key(ctrl('p'), 120);
        for ch in "Inspect runtime surfaces".chars() {
            state.handle_key(key(KeyCode::Char(ch)), 120);
        }
        state.handle_key(key(KeyCode::Enter), 120);
        assert!(matches!(
            state.dialog,
            Some(DialogState::RuntimeInspector { .. })
        ));
        assert_eq!(
            state.pending_runtime_inspector_op,
            Some(PendingRuntimeInspectorOp::Load)
        );
    }

    #[test]
    fn select_supported_image_mime_handles_priority_and_aliases() {
        use crate::clipboard::select_supported_image_mime;

        assert_eq!(
            select_supported_image_mime("TIMESTAMP\nTARGETS\ntext/plain\nimage/png\nimage/jpeg"),
            Some(("image/png", "png"))
        );
        assert_eq!(
            select_supported_image_mime("image/jpeg\nimage/webp"),
            Some(("image/jpeg", "jpg"))
        );
        assert_eq!(
            select_supported_image_mime("image/jpg"),
            Some(("image/jpeg", "jpg"))
        );
        assert_eq!(
            select_supported_image_mime("image/webp"),
            Some(("image/webp", "webp"))
        );
        assert_eq!(
            select_supported_image_mime("image/gif"),
            Some(("image/gif", "gif"))
        );
        assert_eq!(select_supported_image_mime("text/plain\nUTF8_STRING"), None);
    }

    #[test]
    fn parse_dropped_paths_handles_uris_quotes_escapes_and_multi() {
        assert_eq!(
            parse_dropped_paths("file:///tmp/My%20Shot%20%F0%9F%A6%80.png"),
            vec![PathBuf::from("/tmp/My Shot 🦀.png")]
        );
        assert_eq!(
            parse_dropped_paths("file://localhost/tmp/a%20b.png\r\nfile:///tmp/c.rs"),
            vec![PathBuf::from("/tmp/a b.png"), PathBuf::from("/tmp/c.rs")]
        );
        assert_eq!(
            parse_dropped_paths("'/tmp/single space.png' \"/tmp/double space.rs\""),
            vec![
                PathBuf::from("/tmp/single space.png"),
                PathBuf::from("/tmp/double space.rs")
            ]
        );
        assert_eq!(
            parse_dropped_paths("/tmp/My\\ Shot.png /tmp/plain.rs"),
            vec![
                PathBuf::from("/tmp/My Shot.png"),
                PathBuf::from("/tmp/plain.rs")
            ]
        );
        assert!(parse_dropped_paths("   \n\t  ").is_empty());
    }

    #[test]
    fn handle_paste_stages_dropped_image_mentions_file_and_falls_back_for_text() {
        let dir = TempDir::new().expect("tempdir");
        let img_path = dir.path().join("shot.png");
        let rs_path = dir.path().join("src").join("main.rs");
        std::fs::create_dir_all(rs_path.parent().unwrap()).expect("mkdir");
        std::fs::write(&img_path, b"\x89PNG\r\n\x1a\nfake").expect("write png");
        std::fs::write(&rs_path, "fn main() {}\n").expect("write rs");

        let mut state = TuiState::new(test_config(dir.path().to_path_buf()));
        let uri_payload = format!("file://{} {}", img_path.display(), "src/main.rs");
        state.handle_paste(&uri_payload);

        assert_eq!(state.pending_images.len(), 1);
        assert_eq!(state.pending_images[0].0, "shot.png");
        assert_eq!(state.pending_images[0].1.media_type, "image/png");
        assert_eq!(state.prompt.lines, vec!["@src/main.rs ".to_string()]);

        // Non-file text falls through to normal text paste.
        state.handle_paste("hello world");
        assert_eq!(
            state.prompt.lines,
            vec!["@src/main.rs hello world".to_string()]
        );
    }

    #[test]
    fn paste_clipboard_content_prefers_image_then_text_else_empty_toast() {
        let dir = TempDir::new().expect("tempdir");
        let mut state = TuiState::new(test_config(dir.path().to_path_buf()));

        state.paste_clipboard_content(
            Some(ClipboardImage {
                media_type: "image/png".to_owned(),
                extension: "png".to_owned(),
                bytes: vec![1, 2, 3, 4],
            }),
            Some("ignored text".to_owned()),
        );
        assert_eq!(state.pending_images.len(), 1);
        assert_eq!(state.pending_images[0].0, "clipboard-1.png");
        assert!(state.prompt.is_empty());

        state.paste_clipboard_content(None, Some("pasted text".to_owned()));
        assert_eq!(state.prompt.lines, vec!["pasted text".to_string()]);

        state.paste_clipboard_content(None, None);
        assert!(
            state
                .toasts
                .items
                .iter()
                .any(|t| t.message == "Clipboard is empty")
        );
    }

    #[test]
    fn backspace_removes_image_chip_when_empty_and_attach_remove_works() {
        let dir = TempDir::new().expect("tempdir");
        let img1 = dir.path().join("one.png");
        let img2 = dir.path().join("two.jpg");
        std::fs::write(&img1, b"pngbytes").expect("write one");
        std::fs::write(&img2, b"jpgbytes").expect("write two");

        let mut state = TuiState::new(test_config(dir.path().to_path_buf()));
        state.handle_paste(&format!("{} {}", img1.display(), img2.display()));
        assert_eq!(state.pending_images.len(), 2);

        // `/attach remove 1` removes the first attachment (`one.png`).
        for ch in "/attach remove 1".chars() {
            state.handle_key(key(KeyCode::Char(ch)), 100);
        }
        state.handle_key(key(KeyCode::Enter), 100);
        assert_eq!(state.pending_images.len(), 1);
        assert_eq!(state.pending_images[0].0, "two.jpg");

        // Backspace on empty non-shell composer pops the remaining attachment (`two.jpg`).
        assert!(state.prompt.is_empty());
        state.handle_key(key(KeyCode::Backspace), 100);
        assert!(state.pending_images.is_empty());
        assert!(
            state
                .toasts
                .items
                .iter()
                .any(|t| t.message == "Removed attachment: two.jpg")
        );
    }

    #[test]
    fn readline_editing_and_word_navigation_respect_utf8_boundaries() {
        let dir = TempDir::new().expect("tempdir");
        let mut state = TuiState::new(test_config(dir.path().to_path_buf()));
        let alt = |code: KeyCode| KeyEvent::new(code, KeyModifiers::ALT);

        state.handle_paste("héllo 🦀 world");
        // Move to start (`Ctrl+A`), then right one word (`Alt+Right`) -> after "héllo".
        state.handle_key(ctrl('a'), 100);
        assert_eq!(state.prompt.cursor_col, 0);
        state.handle_key(alt(KeyCode::Right), 100);
        assert_eq!(state.prompt.cursor_col, 5);

        // Move to end (`Ctrl+E`), then left one word (`Alt+Left`) -> start of "world".
        state.handle_key(ctrl('e'), 100);
        assert_eq!(state.prompt.cursor_col, "héllo 🦀 world".chars().count());
        state.handle_key(alt(KeyCode::Left), 100);
        assert_eq!(state.prompt.cursor_col, "héllo 🦀 ".chars().count());

        // `Ctrl+K` kills to end of line ("world").
        state.handle_key(ctrl('k'), 100);
        assert_eq!(state.prompt.lines, vec!["héllo 🦀 ".to_string()]);

        // `Alt+Backspace` deletes " 🦀 " ->Wait: skips " 🦀 ", deletes "héllo".
        // Let's test on "alpha beta" for clear word-back + Ctrl+U checks.
        state.handle_key(ctrl('u'), 100);
        assert_eq!(state.prompt.lines, vec![String::new()]);
        state.handle_paste("alpha beta");
        state.handle_key(alt(KeyCode::Backspace), 100);
        assert_eq!(state.prompt.lines, vec!["alpha ".to_string()]);
        state.handle_key(ctrl('u'), 100);
        assert_eq!(state.prompt.lines, vec![String::new()]);
    }

    #[test]
    fn copy_slash_command_and_palette_copy_last_assistant_response() {
        let dir = TempDir::new().expect("tempdir");
        let mut state = TuiState::new(test_config(dir.path().to_path_buf()));
        state.apply_event(&mk_event(
            1,
            EventMsg::TextDelta {
                text: "First reply".into(),
            },
        ));
        state.transcript.push(state::TranscriptRow::AssistantText {
            text: "Latest reply".into(),
            model: String::new(),
            finished: true,
        });

        for ch in "/copy".chars() {
            state.handle_key(key(KeyCode::Char(ch)), 100);
        }
        state.handle_key(key(KeyCode::Enter), 100);
        assert_eq!(
            state.pending_clipboard_copy.as_deref(),
            Some("Latest reply")
        );
    }

    #[test]
    fn modal_mouse_wheel_scrolls_modal_without_scrolling_background_transcript() {
        use crossterm::event::{MouseEvent, MouseEventKind};

        let dir = TempDir::new().expect("tempdir");
        let mut state = TuiState::new(test_config(dir.path().to_path_buf()));
        state.scroll_from_bottom = 4;

        let scroll_down = MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: 20,
            row: 10,
            modifiers: KeyModifiers::NONE,
        };
        let scroll_up = MouseEvent {
            kind: MouseEventKind::ScrollUp,
            column: 20,
            row: 10,
            modifiers: KeyModifiers::NONE,
        };

        // CommandPalette open: wheel moves selection, background scroll stays 4.
        state.handle_key(ctrl('p'), 120);
        assert!(state.handle_mouse_with_size(scroll_down, 120, 40));
        assert_eq!(state.scroll_from_bottom, 4);
        assert!(matches!(
            state.dialog,
            Some(DialogState::CommandPalette { selected: 1, .. })
        ));
        assert!(state.handle_mouse_with_size(scroll_up, 120, 40));
        assert_eq!(state.scroll_from_bottom, 4);
        assert!(matches!(
            state.dialog,
            Some(DialogState::CommandPalette { selected: 0, .. })
        ));

        // DiffViewer open: wheel scrolls diff lines without touching background scroll.
        state.dialog = Some(DialogState::DiffViewer {
            title: "Git diff".to_owned(),
            lines: (0..20).map(|i| format!("+line {i}")).collect(),
            scroll: 0,
        });
        assert!(state.handle_mouse_with_size(scroll_down, 120, 40));
        assert_eq!(state.scroll_from_bottom, 4);
        assert!(matches!(
            state.dialog,
            Some(DialogState::DiffViewer { scroll: 3, .. })
        ));
        assert!(state.handle_mouse_with_size(scroll_up, 120, 40));
        assert_eq!(state.scroll_from_bottom, 4);
        assert!(matches!(
            state.dialog,
            Some(DialogState::DiffViewer { scroll: 0, .. })
        ));
    }

    #[tokio::test]
    async fn dream_slash_command_autocompletes_and_dispatches_cleanly() {
        let dir = TempDir::new().expect("tempdir");
        let mem_dir = dir.path().join(".vikram").join("memory");
        std::fs::create_dir_all(mem_dir.join("skills").join("cargo-check")).unwrap();
        std::fs::write(
            mem_dir.join("MEMORY.md"),
            "# Memory\nConsolidated fact 1\nConsolidated fact 2\n",
        )
        .unwrap();
        std::fs::write(
            mem_dir.join("skills").join("cargo-check").join("SKILL.md"),
            "# cargo-check\n",
        )
        .unwrap();

        let mut state = TuiState::new(test_config(dir.path().to_path_buf()));

        // Typing `/dre` surfaces `/dream` in prompt autocomplete.
        for ch in "/dre".chars() {
            state.handle_key(key(KeyCode::Char(ch)), 120);
        }
        let ac = state.prompt.autocomplete.as_ref().expect("autocomplete");
        assert!(
            ac.items.iter().any(|item| item.label == "/dream"
                && item.detail
                    == "Inspect sleep-time memory consolidation and compiled skills status"),
            "expected `/dream` in autocomplete: {:?}",
            ac.items
        );

        // Complete `/dream` and dispatch without a store attached -> clean system notice.
        for ch in "am".chars() {
            state.handle_key(key(KeyCode::Char(ch)), 120);
        }
        state.handle_key(key(KeyCode::Enter), 120);
        assert!(state.pending_dream_refresh);
        assert!(state.transcript.iter().any(|row| {
            matches!(
                row,
                TranscriptRow::SystemNotice { text, is_error: false }
                    if text.contains("Dreamer consolidation status:")
                        && text.contains("MEMORY.md (3 lines)")
                        && text.contains("1 compiled skill(s): cargo-check")
            )
        }));

        // Processing pending store ops with a KernelStore opens the status palette cleanly.
        let store = KernelStore::open_in_memory().await.unwrap();
        assert!(process_pending_store_ops(&mut state, &store).await.unwrap());
        assert!(!state.pending_dream_refresh);
        assert!(matches!(state.dialog, Some(DialogState::ActionPalette(_))));
        let items = state.filtered_action_items();
        assert!(items.iter().any(|item| item.label == "Recorded episodes"));
        assert!(
            items
                .iter()
                .any(|item| item.label == "Consolidated memory" && item.detail.contains("3 lines"))
        );
        assert!(
            items
                .iter()
                .any(|item| item.label == "cargo-check" && item.detail.contains("compiled skill"))
        );
    }

    #[test]
    fn home_status_bar_shows_version_without_belief_counts() {
        let dir = TempDir::new().expect("tempdir");
        let state = TuiState::new(test_config(dir.path().to_path_buf()));
        let buf = render_to_buffer(&state, 80, 24);
        let txt = buffer_text(&buf);
        assert!(txt.contains("vikram v"), "txt:\n{txt}");
        assert!(!txt.contains("awakeables"), "txt:\n{txt}");
        assert!(!txt.contains("0 sessions"), "txt:\n{txt}");
    }

    #[test]
    fn tab_bar_overflow_keeps_active_tab_and_plus_visible() {
        use crate::state::compute_tab_bar_layout;
        use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};

        let dir = TempDir::new().expect("tempdir");
        let mut state = TuiState::new(test_config(dir.path().to_path_buf()));
        let titles = [
            "first session",
            "second session",
            "third session",
            "fourth session",
            "fifth session",
            "sixth session",
        ];
        state.tabs[0].title = titles[0].to_string();
        for title in &titles[1..] {
            state.handle_key(ctrl('t'), 80);
            state.tabs[state.active_tab].title = (*title).to_string();
        }
        assert_eq!(state.tabs.len(), 6);
        assert_eq!(state.active_tab, 5);

        let click = |column: u16| MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column,
            row: 0,
            modifiers: KeyModifiers::NONE,
        };

        let layout = compute_tab_bar_layout(&state, 80);
        assert!(
            layout.pills.iter().any(|p| p.tab_index == 5),
            "active tab must stay visible: {layout:?}"
        );
        assert!(layout.overflow_before > 0, "layout: {layout:?}");
        assert_eq!(layout.overflow_after, 0);
        assert!(layout.before_x_start.is_some());
        let px0 = layout.plus_x_start.expect("plus button");
        let px1 = layout.plus_x_end.expect("plus button");
        assert!(px1 <= 80, "plus must fit inside 80 cols: {layout:?}");

        let buf = render_to_buffer(&state, 80, 24);
        let tab_line: String = (0..80)
            .map(|x| buf.cell((x, 0)).unwrap().symbol())
            .collect();
        assert!(
            tab_line.contains(&format!("‹{}", layout.overflow_before)),
            "tab line: {tab_line}"
        );
        assert!(tab_line.contains('+'), "tab line: {tab_line}");

        // Clicking + at 80 cols creates a visible active tab; + remains reachable.
        assert!(state.handle_mouse_with_width(click(px0), 80));
        assert_eq!(state.tabs.len(), 7);
        let layout = compute_tab_bar_layout(&state, 80);
        assert!(
            layout.pills.iter().any(|p| p.tab_index == 6),
            "new active tab must stay visible: {layout:?}"
        );
        assert!(layout.plus_x_start.is_some());

        // Selecting the first tab shifts the window to show it with an after marker.
        state.select_tab(0);
        let layout = compute_tab_bar_layout(&state, 80);
        assert!(
            layout.pills.iter().any(|p| p.tab_index == 0),
            "first tab must stay visible: {layout:?}"
        );
        assert!(layout.overflow_after > 0, "layout: {layout:?}");
        let ax0 = layout.after_x_start.expect("after overflow marker");
        let buf = render_to_buffer(&state, 80, 24);
        let tab_line: String = (0..80)
            .map(|x| buf.cell((x, 0)).unwrap().symbol())
            .collect();
        assert!(
            tab_line.contains(&format!("{}›", layout.overflow_after)),
            "tab line: {tab_line}"
        );

        // Clicking the after marker selects the first hidden tab after the window.
        let next_hidden = layout.pills.last().expect("visible pill").tab_index + 1;
        assert!(state.handle_mouse_with_width(click(ax0), 80));
        assert_eq!(state.active_tab, next_hidden);
    }

    #[test]
    fn ctrl_c_and_d_in_permission_prompt_reject_without_quitting() {
        let dir = TempDir::new().expect("tempdir");
        let mut state = TuiState::new(test_config(dir.path().to_path_buf()));
        state.apply_event(&mk_event(
            1,
            EventMsg::ApprovalRequested {
                request_id: "req-ctrl-c".into(),
                tool: "shell.exec".into(),
                preview: "rm -rf /tmp/x".into(),
            },
        ));

        let ops = state.handle_key(ctrl('c'), 100);
        assert!(ops.is_empty());
        assert!(!state.should_quit);
        let perm = state
            .pending_approval
            .as_ref()
            .expect("permission still open");
        assert_eq!(perm.selected_pill, 2);
        assert_eq!(perm.reject_reason.as_deref(), Some(""));

        for ch in "unsafe".chars() {
            state.handle_key(key(KeyCode::Char(ch)), 100);
        }
        assert_eq!(
            state
                .pending_approval
                .as_ref()
                .unwrap()
                .reject_reason
                .as_deref(),
            Some("unsafe")
        );
        assert!(state.handle_key(ctrl('c'), 100).is_empty());
        assert_eq!(
            state
                .pending_approval
                .as_ref()
                .unwrap()
                .reject_reason
                .as_deref(),
            Some("")
        );
        assert!(!state.should_quit);

        assert!(state.handle_key(ctrl('c'), 100).is_empty());
        let perm = state
            .pending_approval
            .as_ref()
            .expect("permission still open");
        assert!(perm.reject_reason.is_none());
        assert_eq!(perm.selected_pill, 2);
        assert!(!state.should_quit);
    }

    #[test]
    fn ctrl_d_in_permission_prompt_opens_reject_flow_and_reject_input_closes() {
        let dir = TempDir::new().expect("tempdir");
        let mut state = TuiState::new(test_config(dir.path().to_path_buf()));
        state.apply_event(&mk_event(
            2,
            EventMsg::ApprovalRequested {
                request_id: "req-ctrl-d".into(),
                tool: "fs.write".into(),
                preview: "write a.txt".into(),
            },
        ));

        assert!(state.handle_key(ctrl('d'), 100).is_empty());
        assert!(!state.should_quit);
        let perm = state
            .pending_approval
            .as_ref()
            .expect("permission still open");
        assert_eq!(perm.selected_pill, 2);
        assert_eq!(perm.reject_reason.as_deref(), Some(""));

        assert!(state.handle_key(ctrl('d'), 100).is_empty());
        assert!(!state.should_quit);
        let perm = state
            .pending_approval
            .as_ref()
            .expect("permission still open");
        assert!(perm.reject_reason.is_none());
        assert_eq!(perm.selected_pill, 2);
    }

    #[test]
    fn ctrl_c_clears_non_empty_composer_without_quitting() {
        let dir = TempDir::new().expect("tempdir");
        let mut state = TuiState::new(test_config(dir.path().to_path_buf()));
        state.handle_key(key(KeyCode::Char('!')), 100);
        for ch in "echo hi".chars() {
            state.handle_key(key(KeyCode::Char(ch)), 100);
        }
        assert!(state.prompt.shell_mode);
        assert_eq!(state.prompt.lines, vec!["echo hi".to_string()]);

        let ops = state.handle_key(ctrl('c'), 100);
        assert!(ops.is_empty());
        assert!(!state.should_quit);
        assert!(state.prompt.is_empty());
        assert_eq!(state.prompt.lines, vec![String::new()]);
        assert_eq!(state.prompt.cursor_row, 0);
        assert_eq!(state.prompt.cursor_col, 0);
        assert!(!state.prompt.shell_mode);
    }

    #[test]
    fn ctrl_d_deletes_in_non_empty_composer_without_quitting() {
        let dir = TempDir::new().expect("tempdir");
        let mut state = TuiState::new(test_config(dir.path().to_path_buf()));
        for ch in "abc".chars() {
            state.handle_key(key(KeyCode::Char(ch)), 100);
        }

        assert!(state.handle_key(ctrl('d'), 100).is_empty());
        assert!(!state.should_quit);
        assert_eq!(state.prompt.lines, vec!["abc".to_string()]);

        state.handle_key(ctrl('a'), 100);
        assert!(state.handle_key(ctrl('d'), 100).is_empty());
        assert!(!state.should_quit);
        assert_eq!(state.prompt.lines, vec!["bc".to_string()]);
    }

    #[test]
    fn ctrl_c_quits_from_empty_composer() {
        let dir = TempDir::new().expect("tempdir");
        let mut state = TuiState::new(test_config(dir.path().to_path_buf()));
        let ops = state.handle_key(ctrl('c'), 100);
        assert_eq!(ops, vec![Op::Shutdown]);
        assert!(state.should_quit);
    }

    #[test]
    fn ctrl_c_and_d_close_open_dialog_without_quitting() {
        let dir = TempDir::new().expect("tempdir");
        let mut state = TuiState::new(test_config(dir.path().to_path_buf()));

        state.handle_key(ctrl('p'), 100);
        assert!(state.dialog.is_some());
        let ops = state.handle_key(ctrl('c'), 100);
        assert!(ops.is_empty());
        assert!(!state.should_quit);
        assert!(state.dialog.is_none());

        state.handle_key(ctrl('p'), 100);
        assert!(state.dialog.is_some());
        let ops = state.handle_key(ctrl('d'), 100);
        assert!(ops.is_empty());
        assert!(!state.should_quit);
        assert!(state.dialog.is_none());
    }

    #[test]
    fn ctrl_c_dismisses_autocomplete_without_quitting_or_clearing_prompt() {
        let dir = TempDir::new().expect("tempdir");
        let mut state = TuiState::new(test_config(dir.path().to_path_buf()));
        state.handle_key(key(KeyCode::Char('/')), 100);
        assert!(state.prompt.autocomplete.is_some());

        let ops = state.handle_key(ctrl('c'), 100);
        assert!(ops.is_empty());
        assert!(!state.should_quit);
        assert!(state.prompt.autocomplete.is_none());
        assert_eq!(state.prompt.lines, vec!["/".to_string()]);
    }
}
