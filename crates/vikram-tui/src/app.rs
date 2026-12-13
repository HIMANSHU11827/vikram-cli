//! UI application state.
//!
//! This is a view model, not a runtime. It never executes tools, never owns a session's durable
//! state, and never cancels work by being dropped. Input produces [`UiCommand`]s that the host
//! applies to the runtime; runtime observations arrive as [`RuntimeEvent`]s and are folded in here.

use crate::editor::Editor;
use ratatui::style::Color;
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use vikram_contracts::TokenMeter;
use vikram_contracts::{
    ApprovalId, Block, BotId, Message, PermissionMode, Role, SessionId, ToolCallId, TurnId,
};
use vikram_runtime::types::{
    ApprovalPrompt, BackgroundTask, BotSnapshot, BotState, ContextMeter, HiveRosterSnapshot,
    Metrics, NoticeLevel, PlanView, RuntimeEvent, RuntimeStatus, SessionSnapshot, StateSnapshot,
    TaskState, TurnOutcome, TurnState, WorkerSnapshot, now_ms,
};

#[derive(Clone, Debug)]
pub struct Suggestion {
    pub text: String,
    pub description: String,
    pub category: String,
}

#[derive(Clone, Debug, Default)]
pub struct SuggestionPopup {
    pub items: Vec<Suggestion>,
    pub selected: usize,
}

#[derive(Clone, Debug)]
pub struct TabHit {
    pub session: SessionId,
    /// The row the tabs were drawn on. A click names a row as well as a column, or every press in
    /// the left-hand columns would be read as a tab press.
    pub row: u16,
    pub tab_x_start: u16,
    pub tab_x_end: u16,
    pub close_x_start: u16,
    pub close_x_end: u16,
}

/// Which thinking block a fold belongs to: its message and the index of the block inside it.
/// A stream that has not been committed to a message yet gets [`STREAMING_THOUGHT`].
pub type ThoughtKey = (usize, usize);
pub const STREAMING_THOUGHT: ThoughtKey = (usize::MAX, 0);
/// Where a turn's own work is folded away. No message index can reach this marker, so a turn header
/// and a thinking block never collide inside one fold map.
pub(crate) const TURN_HEADERS: usize = usize::MAX - 3;

/// The header line of a thinking block, as it was drawn. The draw writes it and the mouse reads it,
/// so a click names the block it landed on instead of guessing at the geometry.
#[derive(Clone, Copy, Debug)]
pub struct ThoughtHit {
    pub row: u16,
    pub x_start: u16,
    pub x_end: u16,
    pub key: ThoughtKey,
    /// A tool call folds its own payload; a thinking block folds its prose. Both share the key
    /// space, so the click has to say which map the fold belongs in.
    pub tool: bool,
}

/// A drag across the transcript. Screen coordinates, not transcript lines: the anchor names the
/// cell the press landed on, so a selection survives the transcript scrolling under it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Selection {
    pub anchor: (u16, u16),
    pub cursor: (u16, u16),
}

impl Selection {
    pub fn new(anchor: (u16, u16)) -> Self {
        Self {
            anchor,
            cursor: anchor,
        }
    }

    /// Anchor and cursor in drawing order, so a drag up-left reads the same as one down-right.
    pub fn ordered(&self) -> ((u16, u16), (u16, u16)) {
        let (a, c) = (self.anchor, self.cursor);
        if (a.1, a.0) <= (c.1, c.0) {
            (a, c)
        } else {
            (c, a)
        }
    }

    /// A press that never moved. It selects nothing, so it must not clobber the clipboard.
    pub fn is_click(&self) -> bool {
        self.anchor == self.cursor
    }

    /// The columns highlighted on `row`, or `None` when the row is outside the drag.
    pub fn span(&self, row: u16) -> Option<(u16, u16)> {
        let ((sx, sy), (ex, ey)) = self.ordered();
        if row < sy || row > ey {
            return None;
        }
        let start = if row == sy { sx } else { 0 };
        let end = if row == ey { ex } else { u16::MAX };
        Some((start, end))
    }
}

pub const THINKING_FRAMES: [&str; 6] = ["·", "✢", "✳", "✶", "✻", "✽"];
pub const THINKING_FRAMES_ASCII: [&str; 6] = [".", "*", "+", "x", "o", "O"];
pub const PLASMA_FRAMES: [&str; 7] = [
    "░▒▓█▓▒░",
    "▒▓█▓▒░▒",
    "▓█▓▒░▒▓",
    "█▓▒░▒▓█",
    "▓▒░▒▓█▓",
    "▒░▒▓█▓▒",
    "░▒▓█▓▒░",
];
pub const PLASMA_FRAMES_ASCII: [&str; 4] = [".:-=-:.", ":-=-:.-", "-=-:.-:", "=-:.-:-"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Focus {
    Input,
    Conversation,
    Bots,
}

/// Where Enter sends the draft: `Queue` waits for the running turn to finish, `Steer` injects it
/// at the next safe point. Tab flips between them; the input box title shows the armed mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SendMode {
    Queue,
    Steer,
}

impl SendMode {
    pub fn other(self) -> Self {
        match self {
            Self::Queue => Self::Steer,
            Self::Steer => Self::Queue,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Queue => "queue",
            Self::Steer => "steer",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActivityKind {
    Tool,
    Notice,
    Error,
    Agent,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Activity {
    pub kind: ActivityKind,
    pub text: String,
    pub call: Option<ToolCallId>,
    /// `None` while a tool is still running.
    pub ok: Option<bool>,
    /// Whether the activity's full content is expanded in the transcript.
    pub expanded: bool,
}

/// Appended to an error row once the provider recovers, so the transcript keeps the failure
/// and says, on the row itself, that it is no longer current.
pub(crate) const RECOVERED_SUFFIX: &str = " — recovered";

impl Activity {
    /// Whether this row is an error a later provider recovery superseded. Error rows are
    /// created with `ok: Some(false)`; recovery flips the verdict rather than rewriting the
    /// row, so the row stays an `Error` in the transcript's history.
    pub fn recovered(&self) -> bool {
        self.kind == ActivityKind::Error && self.ok == Some(true)
    }
}

/// The runtime's provider-reconnected notice, as text. The event carries no structured
/// marker — `Notice { level, text }` only — so the prefix and suffix it is built with are
/// the match.
pub(crate) fn is_provider_recovery_notice(text: &str) -> bool {
    text.starts_with("provider connected for `") && text.ends_with("; turns can start now")
}

/// What a tool was asked and what it answered. Kept beside the activity row rather than inside it:
/// the row is the label, this is the receipts, and a call that never reports keeps an empty one.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Payload {
    /// The registered tool name, which decides how the row draws itself.
    pub name: String,
    pub resource: String,
    pub arguments: String,
    pub content: String,
    pub cwd: String,
    pub duration_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Streaming {
    pub turn: TurnId,
    pub text: String,
}

/// An `ask_user` question the runtime is blocked on. The view holds the text buffer; the host
/// drains the finished answer through [`App::take_answers`] and hands it to the runtime.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingQuestion {
    pub request_id: String,
    pub question: String,
    pub choices: Vec<String>,
    pub input: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Notice {
    pub level: NoticeLevel,
    pub text: String,
    pub at_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InspectorKind {
    Background,
    Mcp,
    Plugins,
    SubAgents,
    Context,
    Model,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Overlay {
    /// `scroll` is how many lines sit above the top of the panel; the render clamps it.
    Help {
        scroll: usize,
    },
    Approvals {
        scroll: usize,
    },
    Inspector {
        kind: InspectorKind,
        scroll: usize,
    },
    AddBot {
        selected: usize,
    },
    RenameSession {
        /// The session this rename targets — resolved when the panel opened, not at Enter,
        /// so a session switch in between cannot redirect the rename.
        session: SessionId,
        editor: Editor,
    },
    Autocomplete {
        candidates: Vec<String>,
        selected: usize,
    },
    /// The skills the workspace carries. `scroll` is how many lines are above the top of the
    /// panel: the list is longer than any screen, so without it the footer never draws.
    Skills {
        scroll: usize,
    },
    /// The searchable chooser that a `/` command opens instead of printing a list.
    Picker(crate::widgets::Picker),
    /// A panel of what the runtime already knows. Read-only on purpose: there is no choice to make,
    /// and offering options that do nothing would be worse than showing none.
    Info {
        title: String,
        lines: Vec<String>,
        scroll: usize,
    },
    /// A panel that asks before something irreversible happens. `yes` is the command the host
    /// executes if the operator answers Enter.
    Confirm {
        title: String,
        lines: Vec<String>,
        yes: Box<UiCommand>,
        scroll: usize,
    },
    /// A one-line field for the values a chooser cannot express: a model id the endpoint does not
    /// list, a rule to save. Enter commits it; Esc leaves everything as it was.
    Prompt {
        title: String,
        hint: String,
        editor: Editor,
        action: PromptAction,
    },
    /// Reverse (Ctrl+R) search over previously submitted input lines. `query` filters by substring;
    /// `selected` is an index into the filtered match list.
    HistorySearch {
        query: String,
        selected: usize,
        scroll: usize,
    },
}

impl Overlay {
    /// The scroll offset of a panel that draws a scrolling body. Panels with their own navigation
    /// (pickers, prompts, the spawn list) have none and answer `None`.
    pub fn scroll_offset(&self) -> Option<usize> {
        match self {
            Overlay::Help { scroll }
            | Overlay::Approvals { scroll }
            | Overlay::Skills { scroll }
            | Overlay::Info { scroll, .. }
            | Overlay::Confirm { scroll, .. }
            | Overlay::HistorySearch { scroll, .. } => Some(*scroll),
            Overlay::Inspector { scroll, .. } => Some(*scroll),
            _ => None,
        }
    }

    /// The mutable slot behind [`Overlay::scroll_offset`], so a clamped render can write the
    /// largest offset that still fills the panel back for the next keypress.
    pub fn scroll_offset_mut(&mut self) -> Option<&mut usize> {
        match self {
            Overlay::Help { scroll }
            | Overlay::Approvals { scroll }
            | Overlay::Skills { scroll }
            | Overlay::Info { scroll, .. }
            | Overlay::Confirm { scroll, .. }
            | Overlay::HistorySearch { scroll, .. } => Some(scroll),
            Overlay::Inspector { scroll, .. } => Some(scroll),
            _ => None,
        }
    }
}

/// What a text panel's Enter means. A closed set, so a prompt can never submit something the host
/// has no path for.
#[derive(Clone, Debug, PartialEq)]
pub enum PromptAction {
    /// The typed text is a model id; the host applies it with the same call the picker uses.
    SetModel,
    /// The typed text is a base URL for an endpoint no preset names.
    SetEndpoint,
    /// The typed text is the secret for `env`; the host writes it to `$VIKRAM_HOME/.env`.
    SetApiKey { env: String },
    /// The typed text is an allow-list rule to save.
    AddAllowRule,
    /// The typed text is "name: description" for a new skill.
    CreateSkill,
    /// The typed text is a path to a skill directory to import.
    ImportSkill,
    /// The typed text is the name of the roster to create.
    CreateHiveRoster,
    /// The typed text rewrites one pending steer/queue message.
    EditPending { session: SessionId, target: String },
    /// The typed text is the new name for the bot named by `bot`.
    RenameBot { bot: BotId },
    /// The typed text is the tag the bot named by `bot` wears. Empty means it wears none.
    SetBotTag { bot: BotId },
    /// The typed text is the standing instructions the bot named by `bot` carries. Empty clears them.
    SetBotSoul { bot: BotId },
    /// The typed text is "name: role: description" for a new bot profile.
    CreateBot,
    /// The typed text is the new name for the skill named by `skill`.
    RenameSkill { skill: String },
    /// The typed text is a path to a plugin directory to install.
    InstallPlugin,
    /// The typed text is "key: value" to remember under the global scope.
    SaveMemory,
}

impl PromptAction {
    /// The panel this prompt writes into, when the typed text becomes a row in a list.
    ///
    /// A prompt that creates something used to close and leave only a notice, so the new row was
    /// invisible until the operator reopened the panel and wondered whether it had worked. Reopening
    /// the owning list is what makes a create feel finished.
    pub fn owner_panel(&self) -> Option<crate::widgets::PickerKind> {
        use crate::widgets::PickerKind;
        match self {
            PromptAction::CreateBot
            | PromptAction::RenameBot { .. }
            | PromptAction::SetBotTag { .. }
            | PromptAction::SetBotSoul { .. } => Some(PickerKind::Bot),
            PromptAction::CreateHiveRoster => Some(PickerKind::HiveRoster),
            PromptAction::AddAllowRule => Some(PickerKind::Permissions),
            PromptAction::CreateSkill
            | PromptAction::ImportSkill
            | PromptAction::RenameSkill { .. } => Some(PickerKind::Skill),
            PromptAction::InstallPlugin => Some(PickerKind::Plugins),
            PromptAction::SaveMemory => Some(PickerKind::Memory),
            PromptAction::EditPending { .. } => Some(PickerKind::Pending),
            // These configure the process itself; there is no list holding the result.
            PromptAction::SetModel | PromptAction::SetEndpoint | PromptAction::SetApiKey { .. } => {
                None
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BotAction {
    Pause,
    Resume,
    Stop,
}

/// A mouse hit on the Bots panel: one agent row, or one of the action chips under the list. The
/// panel drew it, so the panel knows what it means; the click loop only has to carry it back.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BotClick {
    Row(usize),
    Spawn,
    NewBot,
    Rename,
    Tag,
    Soul,
    NewChat,
    Pause,
    Resume,
    Stop,
    Remove,
    Mode,
}

#[derive(Clone, Debug, PartialEq)]
pub enum UiCommand {
    Submit {
        session: SessionId,
        text: String,
    },
    Queue {
        session: SessionId,
        text: String,
    },
    /// Inject into the running turn now instead of waiting in the queue.
    Steer {
        session: SessionId,
        text: String,
    },
    /// Rewrite a pending steer/queue message chosen in the pending picker.
    EditPending {
        session: SessionId,
        target: String,
        text: String,
    },
    /// Create a bot profile from "name: role: description".
    CreateBot {
        name: String,
        role: String,
        description: String,
    },
    RenameBot {
        bot: BotId,
        name: String,
    },
    /// Give a bot its tag, or take the tag away with an empty one. Nothing is defaulted: a bot
    /// wears only the word the operator typed.
    SetBotRole {
        bot: BotId,
        role: String,
    },
    /// Replace the standing instructions a bot carries. An empty string clears them.
    SetBotSoul {
        bot: BotId,
        soul: String,
    },
    DeleteBot {
        bot: BotId,
    },
    RenameSkill {
        skill: String,
        new_name: String,
    },
    InstallPlugin {
        path: String,
    },
    SaveMemory {
        key: String,
        value: String,
    },
    UninstallPlugin {
        id: String,
    },
    RunShell {
        session: SessionId,
        command: String,
    },
    SlashCommand {
        session: SessionId,
        command: String,
        args: String,
    },
    /// Point this process at another endpoint, keeping the key variable and dialect already set.
    SetEndpoint {
        base_url: String,
    },
    /// Store the key for `env` in `$VIKRAM_HOME/.env` and bring the provider up with it.
    SetApiKey {
        env: String,
        key: String,
    },
    Cancel {
        session: SessionId,
    },
    NewSession,
    SwitchSession {
        session: SessionId,
    },
    /// Open the conversation a bot owns — the live tab, the newest chat it already worked in, or a
    /// fresh one named after it. Pressing a bot's row means "talk to it", never "answer a prompt".
    OpenBotChat {
        bot: BotId,
    },
    /// Start a fresh conversation with a bot. The conversation it already had is left alone, so a
    /// stale or badly-started chat is never the only door in.
    NewBotChat {
        bot: BotId,
    },
    RenameSession {
        session: SessionId,
        title: String,
    },
    CloseSession {
        session: SessionId,
    },
    /// Drop an empty starter session the runtime bootstrapped for a launch that is landing
    /// elsewhere. Housekeeping, not an operator decision: it is never announced.
    DiscardSession {
        session: SessionId,
    },
    /// The operator confirmed closing a session that still had queued or steering messages; skips
    /// the pending-count check [`UiCommand::CloseSession`] performs first.
    CloseSessionConfirmed {
        session: SessionId,
    },
    AnswerApproval {
        approval: ApprovalId,
        allow: bool,
        persist: bool,
    },
    /// Drop a pending `ask_user` question on the runtime side; the turn it blocked resolves as
    /// cancelled rather than waiting forever.
    DismissQuestion {
        request_id: String,
    },
    BotControl {
        bot: BotId,
        action: BotAction,
    },
    /// The operator used a verb on a row. The kind and verb together say what to do — a model to
    /// switch to, a session to close, an MCP server to flip — so the host acts instead of the
    /// interface guessing which of several meanings was meant.
    Act {
        kind: crate::widgets::PickerKind,
        verb: crate::widgets::Verb,
        value: String,
        session: SessionId,
    },
    /// Open one of the runtime-backed choosers. The panel is built where the runtime handle is,
    /// so a click can ask for it without carrying that handle through the view layer.
    OpenPicker {
        kind: crate::widgets::PickerKind,
    },
    /// Forget one saved allow-list rule, by its index in the list the operator was shown.
    Unallow {
        index: usize,
    },
    /// Delete a skill (moves to trash).
    DeleteSkill {
        name: String,
    },
    /// Create a skill from "name: description" text.
    CreateSkill {
        session: SessionId,
        text: String,
    },
    /// Import a skill from a directory path.
    ImportSkill {
        session: SessionId,
        path: String,
    },
    /// Create a roster by name from the `/roster` panel, which is the only place the roster can grow.
    CreateHiveRoster {
        name: String,
    },
    /// Save one allow-list rule the operator typed, bypassing the removed /allow command.
    AllowRule {
        session: SessionId,
        rule: String,
    },
    /// Stop a background task by id, which is what the tasks panel shows.
    StopTask {
        id: String,
    },
    /// Empty this conversation's transcript in the view.
    Clear {
        session: SessionId,
    },
    /// Read the stored transcript, including messages a context fold removed from the model window.
    ShowHistory {
        session: SessionId,
    },
    /// Forget one remembered key: the memory panel's second verb.
    ForgetMemory {
        scope: String,
        key: String,
    },
    /// Record one utterance with the local voice engine and type its transcript into the prompt.
    /// The host owns the microphone, so this is an intent, not an action.
    VoiceDictate,
    /// Enter or leave hands-free voice mode: the host keeps the microphone open, sends each
    /// transcript as a turn, and speaks the reply. The view only shows that the mode is on.
    VoiceToggle,
    /// Show the desktop companion, or take the one on screen away. The host owns the process.
    ToggleCompanion,
    /// The companion was started (`on: true`) or stopped or failed to start (`on: false`) by an
    /// action in this interface. The host brings its voice worker in line with that: a companion
    /// that is on screen claims a voice session if none is running, and a companion that is gone
    /// stops the session only when the companion itself started it — a `/voice` session the
    /// operator turned on themselves is never this command's to stop.
    CompanionVoiceSync {
        on: bool,
    },
    /// Repaint the terminal from scratch. The interface cannot clear a screen it does not own, so
    /// it asks the host; the transcript itself is untouched, only the pixels are redrawn.
    Redraw,
    Quit,
}

/// Rebuild the tool rows and their receipts from a persisted transcript.
///
/// The live path gets these from `ToolStarted`/`ToolFinished` events, which are not stored. The
/// journal does store the calls and their results, so the rows can be reconstructed: one row per
/// call, answered with the result when one exists, still running when it does not.
fn replay_activity(messages: &[Message]) -> (Vec<Activity>, HashMap<ToolCallId, Payload>) {
    let mut activity: Vec<Activity> = Vec::new();
    let mut payloads: HashMap<ToolCallId, Payload> = HashMap::new();
    let mut names: HashMap<ToolCallId, String> = HashMap::new();

    for message in messages {
        for block in &message.blocks {
            match block {
                Block::ToolCall { call } => {
                    let summary = argument_summary(&call.arguments);
                    names.insert(call.id.clone(), call.name.clone());
                    payloads.insert(
                        call.id.clone(),
                        Payload {
                            name: call.name.clone(),
                            resource: summary.clone(),
                            arguments: call.arguments.to_string(),
                            content: String::new(),
                            cwd: String::new(),
                            duration_ms: 0,
                        },
                    );
                    activity.push(Activity {
                        kind: ActivityKind::Tool,
                        text: if summary.is_empty() {
                            call.name.clone()
                        } else {
                            format!("{} · {}", call.name, summary)
                        },
                        call: Some(call.id.clone()),
                        ok: None,
                        expanded: false,
                    });
                }
                Block::ToolResult {
                    call, content, ok, ..
                } => {
                    if let Some(payload) = payloads.get_mut(call) {
                        payload.content = content.clone();
                    }
                    if let Some(row) = activity
                        .iter_mut()
                        .rev()
                        .find(|row| row.call.as_ref() == Some(call))
                    {
                        row.ok = Some(*ok);
                        if row.text.is_empty() {
                            row.text = names.get(call).cloned().unwrap_or_default();
                        }
                    }
                }
                Block::Text { .. } | Block::Reasoning { .. } | Block::Image { .. } => {}
            }
        }
    }

    (activity, payloads)
}

/// The most useful single field of a call's arguments, for the row label.
fn argument_summary(args: &serde_json::Value) -> String {
    for key in ["path", "resource", "query", "url", "pattern", "command"] {
        if let Some(value) = args.get(key).and_then(|value| value.as_str()) {
            return format!("{key}={value}");
        }
    }
    String::new()
}

#[derive(Clone, Debug)]
pub struct SessionView {
    pub id: SessionId,
    pub title: String,
    pub cwd: PathBuf,
    pub model: Option<String>,
    pub messages: Vec<Message>,
    pub streaming: Option<Streaming>,
    pub streaming_thought: Option<String>,
    /// What the session is doing right now. Never how its last turn went — see `outcome`.
    pub turn: TurnState,
    /// How the session's last turn ended, from the runtime. `None` until one has finished.
    pub outcome: Option<TurnOutcome>,
    pub tokens: TokenMeter,
    pub created_ms: u64,
    pub updated_ms: u64,
    /// `generic`, `auto` or `manual` — how this session got its name.
    pub title_source: String,
    pub bot: Option<BotId>,
    /// What the agent says it is doing, as the runtime last published it. `None` until the session
    /// writes a plan, which is what keeps a session that never planned drawing exactly as before.
    pub plan: Option<PlanView>,
    pub editor: Editor,
    pub scroll: usize,
    pub follow: bool,
    pub queued: usize,
    /// Every follow-up waiting behind the running turn, in the order it will run.
    pub queue: Vec<String>,
    /// A steer instruction is pending pickup by the running turn.
    pub steer_text: Option<String>,
    /// The newest queued follow-up, previewed by the input box title.
    pub queue_text: Option<String>,
    /// Where Enter sends this session's draft while a turn runs. Per-session, not per-app: arming
    /// steer on one tab must not silently retarget another conversation's Enter.
    pub send_mode: SendMode,
    pub activity: Vec<Activity>,
    pub selected_activity: Option<usize>,
    pub expanded_thought: bool,
    /// Folds the operator set by clicking a header, keyed by block. `expanded_thought` stays the
    /// default, so `Ctrl+T` still folds or unfolds every block at once.
    pub thought_folds: HashMap<ThoughtKey, bool>,
    /// Tool rows carry their payload hidden. Unlike thinking, a tool row starts closed and a
    /// click opens exactly the one that was clicked.
    pub tool_folds: HashMap<ThoughtKey, bool>,
    /// The tool rows the fold-everything chord collapsed. A second press puts exactly these back
    /// open; `None` means no chord is pending and the next press folds instead of restoring.
    pub tool_folds_saved: Option<Vec<ThoughtKey>>,
    /// The activity rows the same chord closed, by position. These are rows without a call id,
    /// such as an `fs.edit` diff, whose expansion lives on the activity rather than in the map.
    pub tool_activity_folds_saved: Option<Vec<usize>>,
    /// Receipts for the calls the activity rows name, keyed by call.
    pub payloads: HashMap<ToolCallId, Payload>,
    /// When the turn on screen started, so the header can count while it works. `None` means no
    /// turn is being timed, which is not the same as a turn that took no time.
    pub turn_started_ms: Option<u64>,
    /// How long the last finished turn took. Kept after the turn ends, because the header says so.
    pub turn_elapsed_ms: u64,
    /// How long each finished turn took, keyed by the last message it wrote. A transcript scrolls
    /// back through several turns, so a receipt has to belong to its own turn instead of to the
    /// session's latest one.
    pub turn_times: std::collections::HashMap<usize, u64>,
    pub unread: usize,
}

/// The body of the last closed fenced code block in `text`, with the fence lines and the language
/// tag dropped. The tag names how to read the block, not part of the code, so a paste into an
/// editor lands without a stray `rust` first line. An unclosed fence is not a block and is ignored.
pub(crate) fn last_fenced_block(text: &str) -> Option<String> {
    fn marker(trimmed: &str) -> Option<&'static str> {
        if trimmed.starts_with("```") {
            Some("```")
        } else if trimmed.starts_with("~~~") {
            Some("~~~")
        } else {
            None
        }
    }

    let mut fence: Option<(&'static str, Vec<&str>)> = None;
    let mut last: Option<String> = None;
    for row in text.lines() {
        let trimmed = row.trim();
        match fence.as_mut() {
            Some((marker_text, body)) => {
                if trimmed.starts_with(*marker_text) {
                    let code = body.join("\n");
                    if !code.trim().is_empty() {
                        last = Some(code);
                    }
                    fence = None;
                } else {
                    body.push(row);
                }
            }
            None => {
                if let Some(marker_text) = marker(trimmed) {
                    fence = Some((marker_text, Vec::new()));
                }
            }
        }
    }
    last
}

impl SessionView {
    pub fn from_snapshot(snapshot: SessionSnapshot) -> Self {
        // The transcript survives a restart, so the rows that describe how it was produced must
        // too: a reloaded session used to show the messages with every tool call missing.
        let (activity, payloads) = replay_activity(&snapshot.messages);
        Self {
            id: snapshot.id,
            title: snapshot.title,
            cwd: snapshot.cwd,
            model: snapshot.model,
            messages: snapshot.messages,
            streaming: None,
            streaming_thought: None,
            turn: snapshot.turn,
            outcome: snapshot.outcome,
            tokens: snapshot.tokens,
            created_ms: snapshot.created_ms,
            updated_ms: snapshot.updated_ms,
            title_source: snapshot.title_source,
            bot: snapshot.bot,
            plan: None,
            editor: Editor::new(),
            scroll: 0,
            follow: true,
            queued: snapshot.queued,
            queue: snapshot.queue,
            steer_text: snapshot.steer_text,
            queue_text: snapshot.queue_text,
            send_mode: SendMode::Steer,
            activity,
            selected_activity: None,
            expanded_thought: false,
            thought_folds: HashMap::new(),
            tool_folds: HashMap::new(),
            tool_folds_saved: None,
            tool_activity_folds_saved: None,
            payloads,
            turn_started_ms: None,
            turn_elapsed_ms: 0,
            turn_times: snapshot.turn_times.into_iter().collect(),
            unread: 0,
        }
    }

    /// Whether one thinking block is open. A block the operator clicked answers for itself; every
    /// other block follows the session-wide default.
    pub fn thought_expanded(&self, key: ThoughtKey) -> bool {
        self.thought_folds
            .get(&key)
            .copied()
            .unwrap_or(self.expanded_thought)
    }

    /// Flip one block, leaving the others where they were. A turn header answers "hide this turn"
    /// and a thinking block answers "open this thought", so the flip is inverted between them; the
    /// row's first half says which question the key belongs to.
    pub fn toggle_thought(&mut self, key: ThoughtKey) {
        let next = if key.0 == TURN_HEADERS {
            !self.turn_folded(key)
        } else {
            !self.thought_expanded(key)
        };
        self.thought_folds.insert(key, next);
    }

    /// Whether one turn's work is folded away. A header starts open: the session-wide thinking
    /// default is about the thinking rows, not about the turn they sit in.
    pub fn turn_folded(&self, key: ThoughtKey) -> bool {
        self.turn_fold(key).unwrap_or(true)
    }

    /// What the operator decided about this turn, if he decided anything. `None` means nobody has
    /// touched it, which is the state the header needs so it can pick its own default.
    pub fn turn_fold(&self, key: ThoughtKey) -> Option<bool> {
        self.thought_folds.get(&key).copied()
    }

    /// Whether one tool row shows its payload. There is no session-wide default: a payload is
    /// noise until someone asks for it.
    pub fn tool_expanded(&self, key: ThoughtKey) -> bool {
        self.tool_folds.get(&key).copied().unwrap_or(false)
    }

    pub fn toggle_tool(&mut self, key: ThoughtKey) {
        let next = !self.tool_expanded(key);
        self.tool_folds.insert(key, next);
    }

    /// Fold every open tool row at once, remembering which ones were open. Pressing again puts
    /// exactly that set back; rows toggled while folded keep the state the operator gave them.
    /// Returns `true` when the rows are now folded.
    pub fn toggle_all_tools(&mut self) -> bool {
        match self.tool_folds_saved.take() {
            Some(saved) => {
                for key in saved {
                    self.tool_folds.insert(key, true);
                }
                for index in self.tool_activity_folds_saved.take().unwrap_or_default() {
                    if let Some(activity) = self.activity.get_mut(index) {
                        activity.expanded = true;
                    }
                }
                false
            }
            None => {
                let saved: Vec<ThoughtKey> = self
                    .tool_folds
                    .iter()
                    .filter_map(|(key, open)| open.then_some(*key))
                    .collect();
                self.tool_folds.clear();
                let activity_saved: Vec<usize> = self
                    .activity
                    .iter()
                    .enumerate()
                    .filter_map(|(index, activity)| activity.expanded.then_some(index))
                    .collect();
                for index in &activity_saved {
                    self.activity[*index].expanded = false;
                }
                self.tool_folds_saved = Some(saved);
                self.tool_activity_folds_saved = Some(activity_saved);
                true
            }
        }
    }

    /// The receipts for one row, if the runtime reported any.
    pub fn payload(&self, call: Option<&ToolCallId>) -> Option<&Payload> {
        call.and_then(|call| self.payloads.get(call))
    }

    pub fn is_busy(&self) -> bool {
        matches!(
            self.turn,
            TurnState::Streaming | TurnState::Tooling | TurnState::WaitingApproval
        )
    }

    /// Append an activity entry, keeping the transcript glance bounded.
    pub fn push_activity(&mut self, activity: Activity) {
        self.activity.push(activity);
        const CAP: usize = 64;
        if self.activity.len() > CAP {
            let drop = self.activity.len() - CAP;
            self.activity.drain(0..drop);
            // Tool and section folds are keyed by activity position, so they slide with the
            // drain — otherwise a folded row re-binds to a different call. A section key packs
            // `position * 8 + index`, so it slides by `drop * 8`; every other key space is
            // untouched.
            self.tool_folds = std::mem::take(&mut self.tool_folds)
                .into_iter()
                .filter_map(|((kind, second), open)| {
                    let shifted = if kind == crate::widgets::conversation::ACTIVITY_TOOL {
                        second.checked_sub(drop)
                    } else if kind == crate::widgets::payload::ACTIVITY_SECTION {
                        second.checked_sub(drop.saturating_mul(8))
                    } else {
                        Some(second)
                    };
                    shifted.map(|second| ((kind, second), open))
                })
                .filter(|((kind, second), _)| {
                    *kind != crate::widgets::conversation::ACTIVITY_TOOL
                        || *second < self.activity.len()
                })
                .collect();
            if let Some(saved) = &mut self.tool_activity_folds_saved {
                *saved = saved
                    .iter()
                    .filter_map(|index| index.checked_sub(drop))
                    .filter(|index| *index < self.activity.len())
                    .collect();
            }
            if let Some(sel) = self.selected_activity {
                if sel < drop {
                    self.selected_activity = None;
                } else {
                    let new = sel - drop;
                    if new < self.activity.len() {
                        self.selected_activity = Some(new);
                    } else {
                        self.selected_activity = None;
                    }
                }
            }
        }
    }

    /// Mark the most recent unresolved error row recovered: its verdict flips and its text
    /// gains the recovered marker, in place. The row is never deleted — the failure happened,
    /// and the transcript keeps it as history that no longer stands. Returns whether a row
    /// was marked.
    pub fn mark_latest_unresolved_error_recovered(&mut self) -> bool {
        let Some(activity) =
            self.activity.iter_mut().rev().find(|activity| {
                activity.kind == ActivityKind::Error && activity.ok == Some(false)
            })
        else {
            return false;
        };
        activity.ok = Some(true);
        if !activity.text.ends_with(RECOVERED_SUFFIX) {
            activity.text.push_str(RECOVERED_SUFFIX);
        }
        true
    }

    /// Whether a turn is in flight, which is what the header's clock and spinner read.
    pub fn working(&self) -> bool {
        matches!(
            self.turn,
            TurnState::Streaming | TurnState::Tooling | TurnState::WaitingApproval
        )
    }

    /// Whether anything is visibly in flight. The turn state and the live buffers can disagree for
    /// a moment — text arrives before the state catches up — and the header has to read what is on
    /// screen, not the lagging field, or a working turn renders as an idle one.
    pub fn busy(&self) -> bool {
        self.working() || self.streaming.is_some() || self.streaming_thought.is_some()
    }

    /// Start timing a turn if one is not already being timed. Idempotent: a turn reports itself
    /// many times and must be timed once.
    pub fn mark_working(&mut self) {
        if self.turn_started_ms.is_none() {
            self.turn_started_ms = Some(now_ms());
        }
    }

    /// Content arrived. Follow it only when the reader is already at the bottom: a delta that
    /// dragged the viewport back down made it impossible to read anything above the stream, and
    /// the turn had not finished — the reader was pushed off the line they were on every 60 ms.
    pub fn arrived(&mut self) {
        if self.scroll == 0 {
            self.follow = true;
        }
    }

    /// Stop the clock and keep the duration. A turn that never started is left alone rather than
    /// credited with a duration it did not have.
    pub fn mark_settled(&mut self) {
        if let Some(started) = self.turn_started_ms.take() {
            self.turn_elapsed_ms = now_ms().saturating_sub(started);
            // Pin the duration to the message this turn ended with, so the receipt stays on the
            // turn it belongs to once the next turn starts. Only when the transcript's last
            // message is the assistant's — a turn that ended without one (failed, cancelled,
            // tool-only) must not overwrite the previous turn's receipt.
            if let Some(index) = self
                .messages
                .len()
                .checked_sub(1)
                .filter(|&i| self.messages[i].role == Role::Assistant)
            {
                self.turn_times.insert(index, self.turn_elapsed_ms);
            }
        }
    }

    /// How long the turn that ended at `index` took, if it was timed.
    pub fn turn_time(&self, index: usize) -> Option<u64> {
        self.turn_times.get(&index).copied()
    }

    /// The turn on screen's own duration in milliseconds, live while it works and final once it is
    /// done. The header's clock reads tenths, so the seconds figure would round it to a still row.
    pub fn turn_elapsed_ms_live(&self) -> u64 {
        match self.turn_started_ms {
            Some(started) => now_ms().saturating_sub(started),
            None => self.turn_elapsed_ms,
        }
    }

    /// Seconds the turn on screen has run, live while it works and final once it is done.
    pub fn turn_seconds(&self) -> u64 {
        match self.turn_started_ms {
            Some(started) => now_ms().saturating_sub(started) / 1000,
            None => self.turn_elapsed_ms / 1000,
        }
    }

    /// Drop everything the transcript drew — messages, activity rows, folds, receipts, the live
    /// stream — back to the state an empty session shows. Runtime-owned state (queue, turn,
    /// tokens, the draft) is left alone: the next snapshot restores whatever the store still
    /// holds, which is what "cleared this view" means.
    pub fn clear_transcript(&mut self) {
        self.messages.clear();
        self.activity.clear();
        self.payloads.clear();
        self.streaming = None;
        self.streaming_thought = None;
        self.selected_activity = None;
        self.expanded_thought = false;
        self.thought_folds.clear();
        self.tool_folds.clear();
        self.tool_folds_saved = None;
        self.tool_activity_folds_saved = None;
        self.turn_started_ms = None;
        self.turn_elapsed_ms = 0;
        self.turn_times.clear();
        self.scroll = 0;
        self.follow = true;
        self.unread = 0;
    }

    pub fn apply_snapshot(&mut self, snapshot: SessionSnapshot) {
        let was_working = self.working();
        // Fold keys and turn receipts are message-indexed. A pure append keeps every existing
        // index valid, so folds and "Worked · Ns" receipts survive queueing a message; only a
        // rewrite that shifts indices — compaction, resync — invalidates them.
        let append_only = snapshot.messages.len() >= self.messages.len()
            && self
                .messages
                .iter()
                .zip(snapshot.messages.iter())
                .all(|(old, new)| old == new);
        self.title = snapshot.title;
        self.cwd = snapshot.cwd;
        self.model = snapshot.model;
        self.messages = snapshot.messages;
        if !append_only {
            self.thought_folds.clear();
            self.tool_folds.clear();
            self.tool_folds_saved = None;
            self.tool_activity_folds_saved = None;
            self.turn_times.clear();
            self.selected_activity = None;
        }
        self.turn = snapshot.turn;
        self.tokens = snapshot.tokens;
        self.updated_ms = snapshot.updated_ms;
        self.title_source = snapshot.title_source;
        self.bot = snapshot.bot;
        self.queued = snapshot.queued;
        self.queue = snapshot.queue;
        self.steer_text = snapshot.steer_text;
        self.queue_text = snapshot.queue_text;
        // The turn state is the only authority on whether work is happening. Reading it after the
        // copy makes both transitions fire exactly once: `mark_working` is a no-op when a start is
        // already recorded, and `mark_settled` is a no-op when nothing is being timed.
        let _ = was_working;
        if self.working() {
            self.mark_working();
        } else {
            self.mark_settled();
        }
    }
}

/// Which of the answers the approvals panel highlights when it opens: `Deny`, at index 1 of
/// [`crate::widgets::APPROVAL_ACTIONS`].
///
/// Deny-first is the whole point: the panel opens by itself when a request arrives, so the answer
/// under the cursor is the one an `Enter` already in flight will give. Approving must cost a
/// deliberate move, never a keystroke the operator was typing for someone else.
pub const APPROVAL_ACTION_DENY: usize = 1;

/// Where a live voice partial sits inside a draft, in chars over the joined editor text.
///
/// `start` is the end of what the operator had typed when the utterance began; `pad` is the
/// single separator space (0 or 1) inserted after it so rollback can restore the typed prefix
/// byte-for-byte. `text` is the last partial injected. Once `blocked` is set — the draft no
/// longer holds exactly prefix + pad + `text` at its tail, or the operator edited the draft by
/// hand in between — no further partial touches the draft until the next utterance replaces
/// this span: a spoken guess never clobbers typed words.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PartialSpan {
    pub start: usize,
    pub pad: usize,
    pub text: String,
    pub blocked: bool,
}

fn partial_matches(chars: &[char], span: &PartialSpan) -> bool {
    let text_len = span.text.chars().count();
    if chars.len() != span.start + span.pad + text_len {
        return false;
    }
    if span.pad > 0 && chars.get(span.start) != Some(&' ') {
        return false;
    }
    chars[span.start + span.pad..]
        .iter()
        .zip(span.text.chars())
        .all(|(draft, span)| *draft == span)
}

/// Fold one live partial into `draft`. Pure so the replacement rules are testable without a
/// microphone. A `None` span anchors at the end of the typed prefix (with a separating space
/// the prefix lacks); a matching span is replaced in place; a span the operator has since
/// edited, or one already `blocked`, returns the draft untouched and stays blocked. An empty
/// partial text changes nothing.
pub fn apply_partial(draft: &str, span: Option<&PartialSpan>, text: &str) -> (String, PartialSpan) {
    let text = text.trim();
    let chars: Vec<char> = draft.chars().collect();
    match span {
        Some(existing) if existing.blocked => (draft.to_owned(), existing.clone()),
        Some(existing) => {
            if text.is_empty() || !partial_matches(&chars, existing) {
                let mut next = existing.clone();
                if !text.is_empty() {
                    // Edited since the last partial (typed in between, submitted, restored
                    // from history): stop injecting for the rest of this utterance.
                    next.blocked = true;
                }
                return (draft.to_owned(), next);
            }
            let mut out: String = chars[..existing.start + existing.pad].iter().collect();
            out.push_str(text);
            (
                out,
                PartialSpan {
                    start: existing.start,
                    pad: existing.pad,
                    text: text.to_owned(),
                    blocked: false,
                },
            )
        }
        None => {
            let needs_pad = chars.last().is_some_and(|c| !c.is_whitespace());
            let pad = usize::from(needs_pad);
            let mut out = draft.to_owned();
            if needs_pad {
                out.push(' ');
            }
            out.push_str(text);
            (
                out,
                PartialSpan {
                    start: chars.len(),
                    pad,
                    text: text.to_owned(),
                    blocked: false,
                },
            )
        }
    }
}

/// Replace the partial region of `draft` with the final transcript. Returns the new draft and
/// whether the span was consumed into it. A blocked or edited-since draft is returned
/// untouched (`false`): the caller submits the final text as its own message and leaves the
/// operator's typed text in the box.
pub fn finalize_partial(draft: &str, span: &PartialSpan, final_text: &str) -> (String, bool) {
    let chars: Vec<char> = draft.chars().collect();
    if span.blocked || !partial_matches(&chars, span) {
        return (draft.to_owned(), false);
    }
    let mut out: String = chars[..span.start].iter().collect();
    if span.pad > 0 {
        out.push(' ');
    }
    out.push_str(final_text.trim());
    (out, true)
}

/// Remove the partial region, restoring exactly the typed prefix. Returns the draft unchanged
/// when the span is blocked or the operator edited in between.
pub fn rollback_partial(draft: &str, span: &PartialSpan) -> String {
    let chars: Vec<char> = draft.chars().collect();
    if span.blocked || !partial_matches(&chars, span) {
        return draft.to_owned();
    }
    chars[..span.start].iter().collect()
}

#[derive(Debug)]
pub struct App {
    pub sessions: Vec<SessionView>,
    pub active: usize,
    pub bots: Vec<BotSnapshot>,
    pub rosters: Vec<HiveRosterSnapshot>,
    pub selected_bot: Option<BotId>,
    pub tasks: Vec<BackgroundTask>,
    /// Delegated workers the runtime reports, including any restored from the last run.
    pub workers: Vec<WorkerSnapshot>,
    pub approvals: Vec<ApprovalPrompt>,
    pub status: RuntimeStatus,
    pub metrics: Metrics,
    /// The last request one session actually sent, priced part by part, and which session it was.
    pub context_detail: Option<(SessionId, ContextMeter)>,
    pub notices: VecDeque<Notice>,
    pub overlay: Option<Overlay>,
    pub focus: Focus,
    /// The `Ctrl+X` leader is armed: the next Enter queues instead of steering/sending.
    pub queue_leader: bool,
    pub ascii: bool,
    /// The operator's window colour, when the config names one.
    pub theme_bg: Option<Color>,
    /// The operator's accent colour, when the config names one.
    pub theme_accent: Option<Color>,
    /// Text typed before the first session exists; flushed into the session the TUI creates.
    pub pending_input: String,
    /// The active theme, resolved from the configured preset and per-colour overrides.
    pub theme: Option<crate::theme::Theme>,
    /// Operator layout preferences.
    pub layout: crate::layout::LayoutPrefs,
    pub tick: u64,
    pub show_bots: bool,
    pub should_quit: bool,
    /// Hands-free voice mode is on: kept by the host, shown here so the bar says so.
    pub voice_mode: bool,
    /// A live voice partial currently injected into one session's draft, keyed by that
    /// session. Cleared when the utterance finalizes, rolls back, or the mode stops.
    pub(crate) voice_partial: Option<(SessionId, PartialSpan)>,
    /// The assistant's standing state (`awake`, `dozing`, `asleep`) when the daemon reports one.
    /// The host owns it — the interface never infers it, because only the daemon knows.
    pub presence: Option<String>,
    /// The presence session this launch resolved to (docs/always-on.md §4.1), when presence
    /// routing is on and the store resolved one. `None` means "no routing": the launch keeps
    /// its ordinary sessions. Resolved once in [`App::new`]; see [`crate::presence`].
    pub presence_session: Option<SessionId>,
    /// Presence routing fires once, on the first snapshot: the runtime's boot sessions are
    /// known by then and no operator pick can have happened yet, so anything chosen later —
    /// `/sessions`, a bot chat, a new tab — is a later command and wins by construction.
    presence_routed: bool,
    /// Hit regions for session tabs and their close buttons, recomputed each draw.
    pub tab_hits: Vec<TabHit>,
    /// X range (start, end) of the "+ New" control, if rendered.
    /// The `+ New` control: its row, then the column range it spans.
    pub new_session_x: Option<(u16, u16, u16)>,
    /// Live `/`, `@`, `!` suggestion popup.
    pub suggestions: Option<SuggestionPopup>,
    /// Workspace root reported by the runtime; used to resolve `@` paths.
    pub workspace_root: PathBuf,
    /// The approval posture the runtime reported, so the status bar labels what it is running under.
    pub mode: PermissionMode,
    pub approval_selection: usize,
    /// Which of the three answers the approval panel has highlighted: allow once, deny, keep.
    pub approval_action: usize,
    pub bot_selection: usize,
    /// The question the runtime is currently blocked on, if any.
    pub pending_question: Option<PendingQuestion>,
    /// An answer already handed to the runtime, held until `UserAnswerResolved` confirms it. If
    /// the host reports the answer was refused, the prompt comes back with the typed text intact.
    pub in_flight_question: Option<PendingQuestion>,
    /// Answers typed here and not yet handed to the runtime, as `(request_id, answer)`.
    pub pending_answers: Vec<(String, String)>,
    pub commands: Vec<UiCommand>,
    /// Custom command files the runtime discovered, as `(name, description)`. Refreshed with each
    /// runtime snapshot by the host; the input handlers only read it.
    pub custom_commands: Vec<(String, String)>,
    /// The endpoint's own model list, as last reported. Empty until a listing arrives; `models_error`
    /// is what an endpoint that refused looks like, so an empty picker never means "no models".
    pub models: Vec<String>,
    pub models_error: Option<String>,
    pub models_loading: bool,
    /// The agent chosen in the agent panel, waiting for the verb panel to say what to do with it.
    /// Two panels, one subject: the second panel cannot be answered without the first.
    pub pending_bot: Option<BotId>,
    /// Where each picker row was drawn, as `(y, visible position)`, and the panel's x range. The
    /// draw writes it and the mouse reads it, which is the only way a click can name a row.
    pub picker_rows: Vec<(u16, usize)>,
    /// Suggestion-popup rows as drawn: `(y, x_start, x_end, item_index)`. A press on one accepts
    /// that suggestion, the same thing Tab does for the highlighted row.
    pub suggestion_rows: Vec<(u16, u16, u16, usize)>,
    pub picker_x: Option<(u16, u16)>,
    /// Where each footer button of the open chooser was drawn, as `(y, x_start, x_end, verb)`.
    pub picker_verbs: Vec<(u16, u16, u16, crate::widgets::Verb)>,
    /// Where each pressable row or button of the open panel was drawn, as
    /// `(y, x_start, x_end, target)`.
    pub overlay_clicks: Vec<(u16, u16, u16, crate::widgets::OverlayClick)>,
    /// Rows and chips the Bots panel drew last frame, in screen coordinates. Cleared and refilled
    /// on every draw, so a hit can never outlive the pixels that showed it.
    pub bot_hits: Vec<(u16, u16, u16, BotClick)>,
    /// Where the bots pane and the transcript were drawn this frame, so a press inside one can
    /// hand it the keyboard. Without these the pane's documented keys were unreachable: nothing
    /// ever set `Focus::Bots` or `Focus::Conversation`.
    pub bots_rect: Option<(u16, u16, u16, u16)>,
    pub conversation_rect: Option<(u16, u16, u16, u16)>,
    /// The rectangle the open panel occupies, as `(x, y, width, height)`. A press outside a
    /// read-only panel dismisses it, which is what every dialog on a desktop does.
    pub overlay_rect: Option<(u16, u16, u16, u16)>,
    /// Where each thinking block's header was drawn, recomputed each draw. Cleared with the rest of
    /// the hit regions so a stale row can never fold the wrong block.
    pub thought_hits: Vec<ThoughtHit>,
    /// The drag in progress, if any. Screen coordinates, so it survives scrolling underneath.
    pub selection: Option<Selection>,
    /// The last drawn frame as plain text, one string per row. A drag copies from this, because the
    /// cells on screen are exactly what the operator pointed at.
    pub screen: Vec<String>,
    /// For each captured row, the `(char start, char end)` of the grapheme covering every display
    /// column. A wide glyph or a combining mark makes chars and columns disagree, and a drag names
    /// columns, so `selection_text` slices through this map. Rows filled by hand (tests) leave it
    /// empty and the slice falls back to one char per column.
    pub screen_cells: Vec<Vec<(u32, u32)>>,
    /// Text a copy produced, waiting for the host to hand it to the system clipboard.
    pub clipboard: Option<String>,
    /// Rendered Markdown bodies, so a redraw of a transcript that did not change parses nothing.
    /// It lives beside the conversation state because it is a view of it, not data of its own.
    pub(crate) conversation_cache: crate::widgets::conversation::ConversationCache,
}

impl App {
    pub fn new(ascii: bool) -> Self {
        Self {
            sessions: Vec::new(),
            active: 0,
            bots: Vec::new(),
            rosters: Vec::new(),
            selected_bot: None,
            tasks: Vec::new(),
            workers: Vec::new(),
            approvals: Vec::new(),
            status: RuntimeStatus::Initializing,
            metrics: Metrics::default(),
            context_detail: None,
            notices: VecDeque::new(),
            overlay: None,
            focus: Focus::Input,
            queue_leader: false,
            ascii,
            theme_bg: None,
            theme_accent: None,
            pending_input: String::new(),
            theme: None,
            layout: crate::layout::LayoutPrefs::default(),
            tick: 0,
            show_bots: true,
            should_quit: false,
            voice_mode: false,
            voice_partial: None,
            presence: None,
            presence_session: crate::presence::for_launch(),
            presence_routed: false,
            tab_hits: Vec::new(),
            new_session_x: None,
            suggestions: None,
            workspace_root: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            mode: PermissionMode::default(),
            approval_selection: 0,
            approval_action: APPROVAL_ACTION_DENY,
            bot_selection: 0,
            pending_question: None,
            in_flight_question: None,
            pending_answers: Vec::new(),
            commands: Vec::new(),
            custom_commands: Vec::new(),
            models: Vec::new(),
            models_error: None,
            models_loading: false,
            pending_bot: None,
            picker_rows: Vec::new(),
            suggestion_rows: Vec::new(),
            picker_x: None,
            picker_verbs: Vec::new(),
            overlay_clicks: Vec::new(),
            bot_hits: Vec::new(),
            bots_rect: None,
            conversation_rect: None,
            overlay_rect: None,
            thought_hits: Vec::new(),
            selection: None,
            screen: Vec::new(),
            screen_cells: Vec::new(),
            clipboard: None,
            conversation_cache: crate::widgets::conversation::ConversationCache::default(),
        }
    }

    /// Remember the frame that was just drawn. The host calls this right after drawing, so a drag
    /// copies the cells the operator actually sees rather than a re-render that may have moved.
    pub fn capture_screen(&mut self, buffer: &ratatui::buffer::Buffer) {
        let area = buffer.area;
        self.screen.clear();
        self.screen_cells.clear();
        self.screen.reserve(area.height as usize);
        self.screen_cells.reserve(area.height as usize);
        for y in area.y..area.y.saturating_add(area.height) {
            let mut row = String::with_capacity(area.width as usize);
            let mut cells = Vec::with_capacity(area.width as usize);
            let mut chars = 0usize;
            for x in area.x..area.x.saturating_add(area.width) {
                let symbol = buffer[(x, y)].symbol();
                if symbol.is_empty() {
                    // The trailing cell of a wide glyph carries no text; it covers the same
                    // chars as the column before it.
                    let span = cells.last().copied().unwrap_or((0, 0));
                    cells.push(span);
                } else {
                    let start = chars;
                    chars += symbol.chars().count();
                    cells.push((start as u32, chars as u32));
                    row.push_str(symbol);
                }
            }
            self.screen.push(row);
            self.screen_cells.push(cells);
        }
    }

    /// The selected cells as text, with trailing blanks trimmed and a blank row dropped at each end
    /// of a multi-row drag. `None` when nothing is selected or the drag covers only spaces.
    pub fn selection_text(&self) -> Option<String> {
        let selection = self.selection?;
        if selection.is_click() {
            return None;
        }
        let ((_, sy), (_, ey)) = selection.ordered();
        let mut rows: Vec<String> = Vec::new();
        for y in sy..=ey {
            let Some((start, end)) = selection.span(y) else {
                continue;
            };
            let Some(line) = self.screen.get(y as usize) else {
                continue;
            };
            // `start`/`end` are display columns while `line` is chars: a wide glyph or a
            // combining mark makes the two counts disagree, so slice through the capture's
            // column map when there is one. A hand-filled screen has none and keeps char
            // indexing, which is exact for the ASCII rows the tests use.
            let (start, end) = match self.screen_cells.get(y as usize) {
                Some(cells) if !cells.is_empty() => {
                    let last = cells.len() - 1;
                    let s = (start as usize).min(last);
                    let e = (end as usize).min(last);
                    (cells[s].0 as usize, cells[e].1 as usize)
                }
                _ => {
                    let len = line.chars().count();
                    let s = (start as usize).min(len);
                    let e = (end as usize).saturating_add(1).min(len);
                    (s, e)
                }
            };
            if start >= end {
                continue;
            }
            let slice: String = line.chars().skip(start).take(end - start).collect();
            rows.push(slice.trim_end().to_string());
        }
        let text = rows.join("\n");
        if text.trim().is_empty() {
            None
        } else {
            Some(text)
        }
    }

    /// Ask the host to copy the selection. The interface also hands the text to the system clipboard
    /// directly when one is reachable, so a copy works even without the host's clipboard helpers.
    pub fn copy_selection(&mut self) {
        if let Some(text) = self.selection_text() {
            let chars = text.chars().count();
            self.clipboard = Some(text.clone());
            crate::clipboard::copy(&text);
            self.push_notice(NoticeLevel::Info, format!("copied {chars} chars"));
        }
    }

    /// Copy the last assistant message in the displayed session to the clipboard. Returns `true` when
    /// there was something to copy.
    pub fn copy_last_assistant_message(&mut self) -> bool {
        let text = self
            .display_session()
            .and_then(|session| {
                session
                    .messages
                    .iter()
                    .rev()
                    .find(|message| message.role == vikram_contracts::Role::Assistant)
                    .map(vikram_contracts::Message::text_body)
            })
            .unwrap_or_default();
        if text.trim().is_empty() {
            self.push_notice(
                vikram_runtime::types::NoticeLevel::Info,
                "no assistant message to copy",
            );
            return false;
        }
        let chars = text.chars().count();
        self.clipboard = Some(text.clone());
        crate::clipboard::copy(&text);
        self.push_notice(
            vikram_runtime::types::NoticeLevel::Info,
            format!("copied {chars} chars"),
        );
        true
    }

    /// Copy the last fenced code block of the most recent assistant reply. Returns `true` when a
    /// block was found and handed to the clipboard.
    pub fn copy_last_code_block(&mut self) -> bool {
        let code = self
            .display_session()
            .and_then(|session| {
                session
                    .messages
                    .iter()
                    .rev()
                    .find(|message| message.role == Role::Assistant)
            })
            .and_then(|message| {
                message.blocks.iter().rev().find_map(|block| match block {
                    Block::Text { text, .. } => last_fenced_block(text),
                    _ => None,
                })
            });
        match code {
            Some(code) if !code.trim().is_empty() => {
                let chars = code.chars().count();
                self.clipboard = Some(code.clone());
                crate::clipboard::copy(&code);
                self.push_notice(NoticeLevel::Info, format!("copied {chars} chars of code"));
                true
            }
            _ => {
                self.push_notice(
                    NoticeLevel::Info,
                    "no fenced code block in the last assistant reply",
                );
                false
            }
        }
    }

    /// Read the system clipboard and fold its text into the view, mirroring `handle_paste`. Returns
    /// `true` when clipboard text was available.
    pub fn paste_from_clipboard(&mut self) -> bool {
        let Some(text) = crate::clipboard::paste() else {
            return false;
        };
        crate::input::handle_paste(self, &text)
    }

    /// Show one live voice partial in the displayed session's draft. Never submits and never
    /// touches a draft the operator edited since the partial landed (see [`apply_partial`]:
    /// injection stops for the rest of the utterance once typed text diverges). Returns
    /// whether a session draft was addressed, so the host can fall back to a notice when
    /// there is nowhere to show it. The editor has no styled spans, so the partial is plain
    /// text at the end of the draft with the cursor moved there by `set_text`.
    pub fn apply_voice_partial(&mut self, text: &str) -> bool {
        if text.trim().is_empty() {
            return false;
        }
        let Some(session_id) = self.display_session().map(|view| view.id.clone()) else {
            return false;
        };
        // A partial belongs to the session it started in; showing it in the session the
        // operator switched to mid-utterance would anchor it after unrelated typed text.
        if let Some((owner, span)) = &self.voice_partial
            && *owner != session_id
        {
            let mut span = span.clone();
            span.blocked = true;
            self.voice_partial = Some((owner.clone(), span));
            return false;
        }
        let owned = self
            .voice_partial
            .as_ref()
            .filter(|(owner, _)| *owner == session_id)
            .map(|(_, span)| span.clone());
        let Some(view) = self.display_session_mut() else {
            return false;
        };
        let (next, span) = apply_partial(&view.editor.text(), owned.as_ref(), text);
        if next != view.editor.text() {
            view.editor.set_text(&next);
        }
        self.voice_partial = Some((session_id, span));
        true
    }

    /// The operator edited the draft by hand: stop injecting partials until the next
    /// utterance. [`apply_partial`]'s tail check would catch most edits on the next partial;
    /// this makes the stop immediate and independent of how the edit landed.
    pub fn mark_voice_partial_blocked(&mut self) {
        if let Some((_, span)) = &mut self.voice_partial {
            span.blocked = true;
        }
    }

    /// End an utterance on its authoritative text and return what the host should submit.
    /// When the span was consumed, that is the whole finalized draft (typed prefix plus the
    /// final transcript) and the editor is cleared as a manual submit clears it. When the
    /// operator typed in between, the draft is left exactly as they left it and only the
    /// final spoken text is returned. A span owned by a session other than the displayed one
    /// is rolled back there and never merged into this session's submission.
    pub fn finish_voice_partial(&mut self, final_text: &str) -> String {
        let final_text = final_text.trim().to_owned();
        let Some((owner, span)) = self.voice_partial.take() else {
            return final_text;
        };
        let displayed = self.display_session().map(|view| view.id.clone());
        let Some(view) = self.sessions.iter_mut().find(|view| view.id == owner) else {
            return final_text;
        };
        if displayed.as_ref() != Some(&owner) {
            let restored = rollback_partial(&view.editor.text(), &span);
            view.editor.set_text(&restored);
            return final_text;
        }
        let (next, consumed) = finalize_partial(&view.editor.text(), &span, &final_text);
        if consumed {
            let submission = next.trim().to_owned();
            view.editor.clear();
            if submission.is_empty() {
                final_text
            } else {
                submission
            }
        } else {
            final_text
        }
    }

    /// Drop a live partial without a final transcript (empty take, failure, mode stopped):
    /// the draft returns to the typed prefix it had when the utterance began. A draft the
    /// operator edited in between is left alone.
    pub fn cancel_voice_partial(&mut self) {
        let Some((owner, span)) = self.voice_partial.take() else {
            return;
        };
        if let Some(view) = self.sessions.iter_mut().find(|view| view.id == owner) {
            let restored = rollback_partial(&view.editor.text(), &span);
            if restored != view.editor.text() {
                view.editor.set_text(&restored);
            }
        }
    }

    pub fn take_clipboard(&mut self) -> Option<String> {
        self.clipboard.take()
    }

    /// The same hit, saying whether it belongs to a tool row or a thinking block.
    pub fn fold_at(&self, x: u16, y: u16) -> Option<(ThoughtKey, bool)> {
        self.thought_hits
            .iter()
            .find(|hit| hit.row == y && x >= hit.x_start && x <= hit.x_end)
            .map(|hit| (hit.key, hit.tool))
    }

    /// Open the one-line field. The editor starts empty; the hint says what Enter will do, because a
    /// text box that does not say what it commits is a trap.
    pub fn open_prompt(
        &mut self,
        title: impl Into<String>,
        hint: impl Into<String>,
        action: PromptAction,
    ) {
        self.open_prompt_with(title, hint, "", action);
    }

    /// The same prompt, opened with the current value already in the field.
    ///
    /// Editing a list — a bot's tags — needs the list on screen. A blank field would make every
    /// edit a retype of everything the bot already wore, and an empty submit a silent wipe.
    pub fn open_prompt_with(
        &mut self,
        title: impl Into<String>,
        hint: impl Into<String>,
        initial: &str,
        action: PromptAction,
    ) {
        self.overlay = Some(Overlay::Prompt {
            title: title.into(),
            hint: hint.into(),
            editor: Editor::from_text(initial),
            action,
        });
    }

    /// Show a chooser. One overlay at a time: opening a panel replaces whatever was open, because
    /// two menus competing for the same keys is how an interface loses an instruction.
    pub fn open_picker(&mut self, picker: crate::widgets::Picker) {
        self.overlay = Some(Overlay::Picker(picker));
    }

    /// Whether a press outside the open panel should dismiss it. Read-only panels close on an
    /// outside press; anything with a pending answer keeps it, so a stray click cannot commit or
    /// discard an edit.
    pub fn dismissable_from_outside(&self) -> bool {
        matches!(
            self.overlay,
            Some(
                Overlay::Help { .. }
                    | Overlay::Info { .. }
                    | Overlay::Inspector { .. }
                    | Overlay::Skills { .. },
            )
        )
    }

    pub fn open_info(&mut self, title: impl Into<String>, lines: Vec<String>) {
        self.overlay = Some(Overlay::Info {
            title: title.into(),
            lines,
            scroll: 0,
        });
    }

    pub fn open_confirm(&mut self, title: impl Into<String>, lines: Vec<String>, yes: UiCommand) {
        self.overlay = Some(Overlay::Confirm {
            title: title.into(),
            lines,
            yes: Box::new(yes),
            scroll: 0,
        });
    }

    /// The model chooser, built from every configured provider's listing and the model this
    /// session is on. A tagged entry (`vikram_runtime::providers::decode_listed_model`)
    /// shows its model id with the provider it belongs to beside it, and carries the whole
    /// switch — endpoint, key variable and model — as its value. A provider whose listing
    /// failed is a row of its own saying so, with no value to choose. While the listing is
    /// in flight the rows are absent and the note says so, which is the difference between
    /// "still reading" and "this endpoint serves nothing".
    pub fn model_picker(&self) -> crate::widgets::Picker {
        let current = self
            .display_session()
            .and_then(|session| session.model.clone());
        let active_provider = self.metrics.provider.clone();
        let items: Vec<crate::widgets::PickerItem> = self
            .models
            .iter()
            .map(|name| {
                if let Some(listed) = vikram_runtime::providers::decode_listed_model(name) {
                    if let Some(error) = listed.error.as_deref() {
                        return crate::widgets::PickerItem::new(
                            listed.provider_name.clone(),
                            format!("models unavailable · {error}"),
                            String::new(),
                        )
                        .with_keywords(format!("{} unavailable {}", listed.provider_name, error));
                    }
                    let in_force = current.as_deref() == Some(listed.model.as_str())
                        && active_provider
                            .as_deref()
                            .is_none_or(|active| active == listed.provider_name);
                    let item = crate::widgets::PickerItem::new(
                        listed.model.clone(),
                        listed.provider_name.clone(),
                        name.clone(),
                    )
                    .with_keywords(format!("{} {}", listed.provider_name, listed.model));
                    return if in_force { item.as_current() } else { item };
                }
                let item =
                    crate::widgets::PickerItem::new(name.clone(), String::new(), name.clone());
                if current.as_deref() == Some(name.as_str()) {
                    item.as_current()
                } else {
                    item
                }
            })
            .collect();
        let mut picker =
            crate::widgets::Picker::new(crate::widgets::PickerKind::Model, "Model", items);
        // Open on the model in force. Landing on row one of four hundred is a list; landing on the
        // current row is a chooser that answers "which model am I on?" without a keystroke.
        // A tagged row's value is the switch string, so the cursor is seated by label (and
        // provider, when the metrics name one) rather than by value.
        if let Some(model) = current.as_deref() {
            let seated = picker.items.iter().position(|item| {
                item.value == model
                    || (item.label == model
                        && active_provider
                            .as_deref()
                            .is_none_or(|active| item.detail == active))
            });
            match seated {
                Some(position) => picker.selected = position,
                None => {
                    picker.select_value(model);
                }
            }
        }
        match (&self.models_error, self.models_loading, current) {
            (Some(error), _, _) => picker.with_note(error.clone()),
            (None, true, _) => picker.with_note("reading the endpoint's model list…"),
            (None, false, Some(model)) => picker.with_note(format!("now on {model}")),
            (None, false, None) => picker.with_note("no model is set for this session yet"),
        }
    }

    pub fn active_session(&self) -> Option<&SessionView> {
        self.sessions.get(self.active)
    }

    /// The session currently shown in the conversation pane: an agent's dedicated session when one
    /// is selected, otherwise the active session. Selecting an agent never changes `active`.
    pub fn display_session(&self) -> Option<&SessionView> {
        if let Some(agent) = self.selected_agent_snapshot()
            && let Some(id) = &agent.session
            && let Some(view) = self.sessions.iter().find(|s| &s.id == id)
        {
            return Some(view);
        }
        self.active_session()
    }

    /// The mutable view of the session shown in the conversation pane. Operator-facing paths —
    /// the composer, scroll offsets, activity folds, copy — must land here, because the transcript
    /// on screen is `display_session`, not necessarily the tab-active one.
    pub fn display_session_mut(&mut self) -> Option<&mut SessionView> {
        let id = self.display_session()?.id.clone();
        self.sessions.iter_mut().find(|s| s.id == id)
    }

    pub fn active_session_mut(&mut self) -> Option<&mut SessionView> {
        self.sessions.get_mut(self.active)
    }

    pub fn session_index(&self, id: &SessionId) -> Option<usize> {
        self.sessions.iter().position(|s| s.id == *id)
    }

    pub fn take_commands(&mut self) -> Vec<UiCommand> {
        std::mem::take(&mut self.commands)
    }

    /// Hand the runtime every answer typed since the last drain, as `(request_id, answer)`.
    /// The host calls `RuntimeHandle::answer_question` for each pair.
    pub fn take_answers(&mut self) -> Vec<(String, String)> {
        std::mem::take(&mut self.pending_answers)
    }

    /// Accept the typed text as the answer to the pending question. The prompt is freed for the
    /// keyboard at once, but the question is held in `in_flight_question` until the runtime
    /// confirms with `UserAnswerResolved` — a refused answer re-presents the prompt through
    /// [`App::answer_rejected`] instead of stranding a blocked turn.
    pub fn submit_answer(&mut self, answer: String) -> bool {
        let Some(mut pending) = self.pending_question.take() else {
            return false;
        };
        pending.input = answer.clone();
        let request_id = pending.request_id.clone();
        self.in_flight_question = Some(pending);
        self.pending_answers.push((request_id, answer));
        true
    }

    /// The host could not deliver an answer (the question was already gone). Put the prompt back
    /// with the typed text still in the field so the operator can edit and resend, rather than
    /// leaving the turn blocked with nothing on screen.
    pub fn answer_rejected(&mut self, request_id: &str) {
        if self
            .in_flight_question
            .as_ref()
            .is_some_and(|pending| pending.request_id == request_id)
        {
            self.pending_question = self.in_flight_question.take();
            self.push_notice(
                NoticeLevel::Warn,
                "the answer was not accepted — the question is still open",
            );
        }
    }

    /// Abandon a pending question. The runtime is told through [`UiCommand::DismissQuestion`] so
    /// the waiting turn resolves as cancelled instead of blocking on an answer nobody will give.
    pub fn dismiss_question(&mut self) -> bool {
        let Some(pending) = self.pending_question.take() else {
            return false;
        };
        self.commands.push(UiCommand::DismissQuestion {
            request_id: pending.request_id,
        });
        true
    }

    /// Whether keyboard input belongs to the question prompt rather than the draft.
    pub fn awaiting_answer(&self) -> bool {
        self.pending_question.is_some()
    }

    pub fn push_notice(&mut self, level: NoticeLevel, text: impl Into<String>) {
        self.notices.push_back(Notice {
            level,
            text: text.into(),
            at_ms: now_ms(),
        });
        while self.notices.len() > 50 {
            self.notices.pop_front();
        }
    }

    /// How long a notice stays on screen before the row goes back to the conversation.
    pub const NOTICE_TTL_MS: u64 = 8_000;

    /// The newest notice still worth showing. `None` once it has aged out, which is what lets the
    /// layout hand the row back instead of pinning the last message there for the rest of the run.
    /// An error keeps the row three times longer: it is the only record of why something failed.
    pub fn live_notice(&self) -> Option<&Notice> {
        let notice = self.notices.back()?;
        let ttl = if matches!(notice.level, NoticeLevel::Error) {
            Self::NOTICE_TTL_MS * 3
        } else {
            Self::NOTICE_TTL_MS
        };
        (now_ms().saturating_sub(notice.at_ms) < ttl).then_some(notice)
    }

    pub fn session_by_id_mut(&mut self, id: &SessionId) -> Option<&mut SessionView> {
        self.sessions.iter_mut().find(|s| s.id == *id)
    }

    fn session_by_id(&mut self, id: &SessionId) -> Option<&mut SessionView> {
        self.sessions.iter_mut().find(|s| s.id == *id)
    }

    /// Replace the custom-command list with what the runtime last discovered. The host calls this
    /// beside each snapshot; input handlers never touch the filesystem.
    pub fn set_custom_commands(&mut self, commands: Vec<(String, String)>) {
        self.custom_commands = commands;
    }

    pub fn sync_snapshot(&mut self, snapshot: StateSnapshot) {
        self.status = snapshot.status;
        self.metrics = snapshot.metrics;
        self.bots = snapshot.bots;
        self.rosters = snapshot.rosters;
        self.workspace_root = snapshot.workspace_root;
        self.mode = snapshot.mode;
        self.tasks = snapshot.tasks;
        self.workers = snapshot.workers;
        self.approvals = snapshot.approvals;

        let live: Vec<SessionId> = snapshot.sessions.iter().map(|r| r.id.clone()).collect();
        // A launch that will land on presence does not want the empty starter session the
        // runtime bootstrapped beside it: drawing both is what made one launch show two tabs.
        // The row is closed for good rather than merely hidden, so the next launch does not
        // restore it again.
        let launch_target = (!self.presence_routed)
            .then(|| self.presence_session.clone())
            .flatten();
        for row in snapshot.sessions {
            let disposable = launch_target
                .as_ref()
                .is_some_and(|target| target != &row.id)
                && row.messages.is_empty()
                && vikram_runtime::titling::is_placeholder(&row.title);
            if disposable {
                let session = row.id.clone();
                let already_queued = self.commands.iter().any(|command| {
                    matches!(command, UiCommand::DiscardSession { session: queued } if queued == &session)
                });
                if !already_queued {
                    self.commands.push(UiCommand::DiscardSession { session });
                }
                continue;
            }
            match self.session_index(&row.id) {
                Some(index) => self.sessions[index].apply_snapshot(row),
                None => self.sessions.push(SessionView::from_snapshot(row)),
            }
        }
        // A view whose session disappeared is dropped, unless work is still running against it;
        // the runtime reports the close once that work finishes.
        self.sessions
            .retain(|s| live.contains(&s.id) || s.is_busy());
        self.active = self.active.min(self.sessions.len().saturating_sub(1));
        self.route_presence();
    }

    /// Land "talk to Vikram" on the presence session the first time sessions sync after
    /// launch. A `None` resolution — presence off, no store, any error — leaves this a no-op,
    /// so a store problem degrades to the ordinary fresh-session behaviour rather than an
    /// error the operator has to read past.
    fn route_presence(&mut self) {
        if self.presence_routed {
            return;
        }
        self.presence_routed = true;
        let Some(id) = self.presence_session.clone() else {
            return;
        };
        // Already the conversation on screen — nothing to move.
        if self.display_session().is_some_and(|view| view.id == id) {
            return;
        }
        match self.session_index(&id) {
            Some(index) => {
                self.active = index;
                self.selection = None;
                if let Some(view) = self.sessions.get_mut(index) {
                    view.unread = 0;
                }
            }
            // Not live yet: the same instruction `/sessions` issues, so the host opens the
            // recorded row and selects it exactly like an operator pick.
            None => self.commands.push(UiCommand::SwitchSession { session: id }),
        }
    }

    pub fn upsert_session(&mut self, snapshot: SessionSnapshot) {
        match self.session_index(&snapshot.id) {
            Some(index) => self.sessions[index].apply_snapshot(snapshot),
            None => {
                self.sessions.push(SessionView::from_snapshot(snapshot));
                // A background/bot/hive session appearing must not yank the operator's tab —
                // only the very first session takes focus.
                if self.sessions.len() == 1 {
                    self.active = 0;
                }
            }
        }
    }

    pub fn remove_session(&mut self, id: &SessionId) {
        if let Some(index) = self.session_index(id) {
            self.sessions.remove(index);
            // The tab that moves into this slot is a different transcript, so a drag highlight
            // built from the old one stops naming anything on screen.
            self.selection = None;
            self.active = self.active.min(self.sessions.len().saturating_sub(1));
        }
    }

    pub fn on_event(&mut self, event: RuntimeEvent) {
        match event {
            RuntimeEvent::Status(status) => self.status = status,
            RuntimeEvent::Metrics(metrics) => self.metrics = metrics,
            RuntimeEvent::SessionCreated(snapshot) | RuntimeEvent::SessionUpdated(snapshot) => {
                self.upsert_session(snapshot)
            }
            RuntimeEvent::SessionClosed(id) => self.remove_session(&id),
            RuntimeEvent::UserMessage {
                session,
                turn: _,
                text,
            } => {
                let active_id = self.active_session().map(|s| s.id.clone());
                if let Some(view) = self.session_by_id(&session) {
                    view.messages.push(Message::user(text));
                    // A request is the moment the clock starts, even before the first token.
                    view.mark_working();
                    view.follow = true;
                    if active_id.as_ref() != Some(&session) {
                        view.unread += 1;
                    }
                }
            }
            RuntimeEvent::StreamStarted { session, turn } => {
                if let Some(view) = self.session_by_id(&session) {
                    view.streaming = Some(Streaming {
                        turn,
                        text: String::new(),
                    });
                    view.turn = TurnState::Streaming;
                    view.mark_working();
                    view.arrived();
                }
            }
            RuntimeEvent::StreamDelta {
                session,
                turn,
                text,
            } => {
                if let Some(view) = self.session_by_id(&session) {
                    match &mut view.streaming {
                        Some(stream) if stream.turn == turn => stream.text.push_str(&text),
                        _ => {
                            view.streaming = Some(Streaming {
                                turn,
                                text: text.clone(),
                            })
                        }
                    }
                    // A delta is the fallback start: if no start event reached this view, the
                    // clock still begins with the first word rather than with nothing.
                    view.mark_working();
                    view.arrived();
                }
            }
            RuntimeEvent::StreamThinkingDelta {
                session,
                turn: _,
                text,
            } => {
                if let Some(view) = self.session_by_id(&session) {
                    match &mut view.streaming_thought {
                        Some(buf) => buf.push_str(&text),
                        None => view.streaming_thought = Some(text),
                    }
                    view.mark_working();
                    view.arrived();
                }
            }
            // The vetoed answer will not be delivered, so the words already drawn for this turn
            // must go with it. Keeping them is what made a re-asked answer read as one reply
            // written twice.
            RuntimeEvent::StreamReset { session, turn } => {
                if let Some(view) = self.session_by_id(&session)
                    && view
                        .streaming
                        .as_ref()
                        .is_some_and(|stream| stream.turn == turn)
                {
                    view.streaming = None;
                    view.streaming_thought = None;
                }
            }
            RuntimeEvent::MessageCommitted { session, message } => {
                let active_id = self.active_session().map(|s| s.id.clone());
                if let Some(view) = self.session_by_id(&session) {
                    if message.role == vikram_contracts::Role::Assistant {
                        view.streaming = None;
                        // The reasoning for the round just committed with it. Leaving the buffer
                        // alone made the next round append to words already on screen, so the live
                        // row repeated the committed one and grew across the turn.
                        view.streaming_thought = None;
                    }
                    view.messages.push(message);
                    view.arrived();
                    if active_id.as_ref() != Some(&session) {
                        view.unread += 1;
                    }
                }
            }
            RuntimeEvent::ToolStarted {
                session,
                call,
                name,
                summary,
                resource,
                arguments,
                cwd,
            } => {
                if let Some(view) = self.session_by_id(&session) {
                    view.turn = TurnState::Tooling;
                    view.mark_working();
                    view.payloads.insert(
                        call.clone(),
                        Payload {
                            name: name.clone(),
                            resource,
                            arguments,
                            content: String::new(),
                            cwd,
                            duration_ms: 0,
                        },
                    );
                    // A call that asks for approval announces itself twice. It is one piece of work
                    // and gets one row: the second announcement only sharpens its label.
                    match view
                        .activity
                        .iter_mut()
                        .rev()
                        .find(|a| a.call.as_ref() == Some(&call))
                    {
                        Some(activity) => activity.text = format!("{name} · {summary}"),
                        None => view.push_activity(Activity {
                            kind: ActivityKind::Tool,
                            text: format!("{name} · {summary}"),
                            call: Some(call),
                            ok: None,
                            expanded: false,
                        }),
                    }
                }
            }
            RuntimeEvent::ToolFinished {
                session,
                call,
                name,
                ok,
                summary,
                content,
                resource,
                arguments,
                cwd,
                duration_ms,
            } => {
                if let Some(view) = self.session_by_id(&session) {
                    view.payloads.insert(
                        call.clone(),
                        Payload {
                            name: name.clone(),
                            resource,
                            arguments,
                            content,
                            cwd,
                            duration_ms,
                        },
                    );
                    let existing = view
                        .activity
                        .iter_mut()
                        .rev()
                        .find(|a| a.call.as_ref() == Some(&call));
                    match existing {
                        Some(activity) => {
                            activity.ok = Some(ok);
                            activity.text = format!("{name} · {summary}");
                        }
                        None => view.push_activity(Activity {
                            kind: ActivityKind::Tool,
                            text: format!("{name} · {summary}"),
                            call: Some(call),
                            ok: Some(ok),
                            expanded: false,
                        }),
                    }
                }
            }
            RuntimeEvent::TurnFinished {
                session,
                turn: _,
                state,
                outcome,
            } => {
                if let Some(view) = self.session_by_id(&session) {
                    view.turn = state;
                    view.outcome = Some(outcome);
                    view.streaming = None;
                    view.streaming_thought = None;
                    view.follow = true;
                    view.mark_settled();
                }
            }
            RuntimeEvent::BotChanged(agent) => {
                match self
                    .bots
                    .iter_mut()
                    .find(|a| a.profile.id == agent.profile.id)
                {
                    Some(existing) => *existing = agent,
                    None => self.bots.push(agent),
                }
            }
            RuntimeEvent::AgentRemoved(id) => {
                self.bots.retain(|a| a.profile.id != id);
                if self.selected_bot.as_ref() == Some(&id) {
                    self.selected_bot = None;
                    self.selection = None;
                }
            }
            RuntimeEvent::TaskChanged(task) => {
                match self.tasks.iter_mut().find(|t| t.id == task.id) {
                    Some(existing) => *existing = task,
                    None => self.tasks.push(task),
                }
            }
            RuntimeEvent::ApprovalRequested(prompt) => {
                self.approvals.push(prompt);
                // Do not clobber an overlay the operator is mid-edit in — the approval is
                // still listed; the Approvals panel opens on the next request or keypress.
                if self.overlay.is_none() {
                    self.overlay = Some(Overlay::Approvals { scroll: 0 });
                    self.approval_selection = 0;
                    // Deny is the answer under the cursor: a request that arrives while the
                    // operator is typing must not be approved by the Enter they were sending.
                    self.approval_action = APPROVAL_ACTION_DENY;
                }
            }
            RuntimeEvent::ApprovalResolved { approval, allowed } => {
                self.approvals.retain(|a| a.approval != approval);
                let level = if allowed {
                    NoticeLevel::Info
                } else {
                    NoticeLevel::Warn
                };
                self.push_notice(
                    level,
                    if allowed {
                        "Approval granted"
                    } else {
                        "Approval denied"
                    },
                );
            }
            RuntimeEvent::McpChanged {
                configured,
                connected,
                tools: _,
            } => {
                self.metrics.mcp_configured = configured;
                self.metrics.mcp_connected = connected;
            }
            RuntimeEvent::PluginsChanged { installed, loaded } => {
                self.metrics.plugins_installed = installed;
                self.metrics.plugins_loaded = loaded;
            }
            RuntimeEvent::SkillsChanged { discovered, loaded } => {
                self.metrics.skills_discovered = discovered;
                self.metrics.skills_loaded = loaded;
            }
            RuntimeEvent::ContextCompacted {
                session,
                folded,
                before_tokens,
                after_tokens,
                ..
            } => {
                // A fold the operator cannot see is a fold they will not trust the answer after.
                if self.display_session().map(|s| s.id.clone()).as_ref() == Some(&session) {
                    self.push_notice(
                        NoticeLevel::Info,
                        format!(
                            "context folded: {folded} messages into a summary, {before_tokens} -> {after_tokens} tokens"
                        ),
                    );
                }
            }
            RuntimeEvent::ContextMetered { session, meter } => {
                self.context_detail = Some((session, meter));
            }
            RuntimeEvent::ContextPruned {
                session,
                replaced,
                saved_tokens,
            } => {
                if self.display_session().map(|s| s.id.clone()).as_ref() == Some(&session) {
                    self.push_notice(
                        NoticeLevel::Info,
                        format!("context pruned: {replaced} tool output(s) digested, {saved_tokens} tokens"),
                    );
                }
            }
            RuntimeEvent::ModelsListed { models, error } => {
                self.models_loading = false;
                // A refused or unreachable read must not erase a list that was already read: the
                // rows stay, and the error is reported beside them. Only a successful read replaces
                // the list, so a flaky network cannot empty a panel the operator was using.
                if error.is_none() {
                    self.models = models;
                }
                self.models_error = error;
                // A chooser that was opened while the listing was in flight is filled here, once.
                // It is the only place the two halves meet, which is why "still reading" cannot
                // be mistaken for "this endpoint serves nothing".
                let showing_models = matches!(
                    &self.overlay,
                    Some(Overlay::Picker(picker))
                        if picker.kind == crate::widgets::PickerKind::Model
                );
                if showing_models {
                    let query = match &self.overlay {
                        Some(Overlay::Picker(picker)) => picker.query.clone(),
                        _ => String::new(),
                    };
                    let mut picker = self.model_picker();
                    // Whatever the operator typed survives the listing arriving; the cursor is
                    // re-seated only when there is no filter, because a filter has its own order.
                    if !query.is_empty() {
                        picker.type_str(&query);
                    }
                    self.overlay = Some(Overlay::Picker(picker));
                }
            }
            RuntimeEvent::PlanUpdated { session, plan } => {
                let changed = match self.session_by_id(&session) {
                    Some(view) => {
                        let changed = view.plan.as_ref() != Some(&plan);
                        view.plan = Some(plan.clone());
                        changed
                    }
                    None => false,
                };
                // The strip already shows the plan, so a notice is only worth a row when the list
                // moved. A re-send of the same steps would otherwise push the operator's last
                // message off the notice line for nothing.
                if changed && !plan.steps.is_empty() {
                    let text = match plan.current() {
                        Some(step) => format!("plan: {}/{} {step}", plan.done(), plan.steps.len()),
                        None => format!("plan: {}/{} done", plan.done(), plan.steps.len()),
                    };
                    self.push_notice(NoticeLevel::Info, text);
                }
            }
            RuntimeEvent::Notice { level, text } => {
                // Info is a note for the transcript, the way OpenCode keeps session-start notes in
                // the conversation. Only warnings and errors earn a toast above the composer.
                if matches!(level, vikram_runtime::types::NoticeLevel::Info) {
                    if let Some(view) = self.active_session_mut() {
                        // A provider that just reconnected supersedes the failure that sent
                        // the operator to switch models: dim that row on the spot, in place,
                        // rather than leaving a red error looking current above a transcript
                        // whose turns work again.
                        if is_provider_recovery_notice(&text) {
                            view.mark_latest_unresolved_error_recovered();
                        }
                        view.push_activity(Activity {
                            kind: ActivityKind::Notice,
                            text,
                            call: None,
                            ok: None,
                            expanded: false,
                        });
                    }
                } else {
                    self.push_notice(level, text);
                }
            }
            RuntimeEvent::ModeChanged { mode, .. } => {
                self.mode = mode;
                self.push_notice(
                    NoticeLevel::Info,
                    format!("permission method: {}", mode.label()),
                )
            }
            RuntimeEvent::Error { text } => {
                // One error, one place. A live session gets it in the transcript — red, wrapped,
                // scrollable, and next to the turn that failed — the way OpenCode shows it. The
                // toast is kept only for the rare error with no session to land in.
                let placed = match self.active_session_mut() {
                    Some(view) => {
                        view.push_activity(Activity {
                            kind: ActivityKind::Error,
                            text: text.clone(),
                            call: None,
                            ok: Some(false),
                            expanded: false,
                        });
                        true
                    }
                    None => false,
                };
                if !placed {
                    self.push_notice(NoticeLevel::Error, text);
                }
            }
            RuntimeEvent::Shutdown => {
                self.should_quit = true;
            }
            RuntimeEvent::Activity(activity) => {
                // The event names its session, so the row lands in that transcript whether or not
                // it is the one on screen — delegated work is otherwise invisible to the parent.
                let agent = activity.bot.as_ref().and_then(|id| {
                    self.bots
                        .iter()
                        .find(|bot| &bot.profile.id == id)
                        .map(|bot| bot.profile.name.clone())
                });
                if let Some(view) = self.session_by_id(&activity.session) {
                    let kind = match activity.kind {
                        vikram_runtime::types::ActivityKind::Delegated
                        | vikram_runtime::types::ActivityKind::Skill
                        | vikram_runtime::types::ActivityKind::Mcp
                        | vikram_runtime::types::ActivityKind::Plugin => ActivityKind::Agent,
                        _ => ActivityKind::Notice,
                    };
                    let mut text = format!("{} · {}", activity.kind.label(), activity.summary);
                    if let Some(name) = agent {
                        text = format!("{name} — {text}");
                    }
                    view.push_activity(Activity {
                        kind,
                        text,
                        call: activity.call,
                        ok: Some(activity.ok),
                        expanded: false,
                    });
                }
            }
            RuntimeEvent::UserQuestion {
                question,
                choices,
                request_id,
                ..
            } => {
                let mut text = format!("Question: {question}");
                if !choices.is_empty() {
                    text.push_str(&format!("\nChoices: {}", choices.join(", ")));
                }
                self.push_notice(NoticeLevel::Info, text);
                // The turn is blocked until this is answered, so the prompt takes the keyboard.
                self.pending_question = Some(PendingQuestion {
                    request_id,
                    question,
                    choices,
                    input: String::new(),
                });
                self.focus = Focus::Input;
            }
            RuntimeEvent::UserAnswerResolved { request_id, answer } => {
                if self
                    .pending_question
                    .as_ref()
                    .is_some_and(|pending| pending.request_id == request_id)
                {
                    self.pending_question = None;
                }
                if self
                    .in_flight_question
                    .as_ref()
                    .is_some_and(|pending| pending.request_id == request_id)
                {
                    self.in_flight_question = None;
                }
                self.push_notice(NoticeLevel::Info, format!("Answered: {answer}"));
            }
            RuntimeEvent::HiveRosterChanged(roster) => {
                match self.rosters.iter_mut().find(|t| t.id == roster.id) {
                    Some(existing) => *existing = roster,
                    None => self.rosters.push(roster),
                }
            }
            RuntimeEvent::TeamRemoved(id) => {
                self.rosters.retain(|t| t.id != id);
            }
        }
    }

    pub fn thinking_frame(&self) -> &'static str {
        let frames = if self.ascii {
            &THINKING_FRAMES_ASCII
        } else {
            &THINKING_FRAMES
        };
        frames[(self.tick as usize / 2) % frames.len()]
    }

    /// The bot marker. It turns through `✢ ✳ ✶ ✻ ✽` — the same glyphs the operator already reads as
    /// "working" elsewhere — and skips the leading `·` that `thinking_frame` starts on. A bot's
    /// marker is its state, so a dot that sits still on an agent that is thinking reads as idle.
    pub fn bot_frame(&self) -> &'static str {
        let frames: &[&str] = if self.ascii {
            &THINKING_FRAMES_ASCII[1..]
        } else {
            &THINKING_FRAMES[1..]
        };
        frames[(self.tick as usize / 2) % frames.len()]
    }

    /// The bot mark at rest — the same identity glyph the turning frames start from. Only a bot that
    /// is working may turn: if an idle bot also moved, motion would stop meaning "something is
    /// happening" and the panel would look busy while nothing ran.
    pub fn bot_mark(&self) -> &'static str {
        if self.ascii {
            THINKING_FRAMES_ASCII[1]
        } else {
            THINKING_FRAMES[1]
        }
    }

    pub fn plasma_frame(&self) -> &'static str {
        let frames: &[&str] = if self.ascii {
            &PLASMA_FRAMES_ASCII
        } else {
            &PLASMA_FRAMES
        };
        frames[(self.tick as usize / 2) % frames.len()]
    }

    /// Delegated workers, one row each. A restored worker is listed before anything resumes it, so
    /// the operator can see what the last run left unfinished instead of guessing.
    pub fn worker_lines(&self) -> Vec<String> {
        if self.workers.is_empty() {
            return vec!["no delegated workers".to_owned()];
        }
        let mut lines = vec![format!("{} delegated worker(s)", self.workers.len())];
        for worker in &self.workers {
            let mut row = format!("{}  {}  {}", worker.id, worker.status, worker.objective);
            if worker.attempts > 1 {
                row.push_str(&format!("  attempt {}", worker.attempts));
            }
            if worker.notes_waiting > 0 {
                row.push_str(&format!("  {} note(s) waiting", worker.notes_waiting));
            }
            if let Some(artifact) = worker.artifact.as_deref() {
                row.push_str(&format!("  -> {artifact}"));
            }
            lines.push(row);
        }
        lines
    }

    pub fn active_task_count(&self) -> usize {
        self.tasks
            .iter()
            .filter(|t| t.state == TaskState::Running)
            .count()
    }

    pub fn active_agent_count(&self) -> usize {
        self.bots.iter().filter(|a| a.state.is_active()).count()
    }

    pub fn selected_agent_snapshot(&self) -> Option<&BotSnapshot> {
        self.selected_bot
            .as_ref()
            .and_then(|id| self.bots.iter().find(|a| a.profile.id == *id))
    }

    /// The state a bot reports, in the operator's words.
    ///
    /// It comes from the bot's own state and nothing else. The old version fell back to the
    /// session's thinking flag for every state it did not name, so an idle bot announced "Thinking"
    /// long after it had finished, and `Stopped` was reported as `Paused`.
    pub fn agent_state_label(&self, state: BotState) -> &'static str {
        match state {
            BotState::Idle => "Idle",
            BotState::Running => "Working",
            BotState::Thinking => "Thinking",
            BotState::Waiting => "Waiting",
            BotState::Completed => "Finished",
            BotState::Failed => "Failed",
            BotState::Paused => "Paused",
            BotState::Stopped => "Stopped",
        }
    }

    pub fn cycle_session(&mut self, forward: bool) {
        if self.sessions.is_empty() {
            return;
        }
        let len = self.sessions.len();
        self.active = if forward {
            (self.active + 1) % len
        } else {
            (self.active + len - 1) % len
        };
        if let Some(session) = self.sessions.get_mut(self.active) {
            session.unread = 0;
        }
        // `display_session` prefers the selected bot's session — leaving it set would pin the
        // transcript to the bot while the tab strip highlights the newly cycled session.
        self.selected_bot = None;
        self.selection = None;
        self.focus = Focus::Input;
    }

    /// One page of transcript: the conversation viewport less a margin, so a page turn always
    /// overlaps what was on screen and the operator keeps their bearings. Falls back to a fixed
    /// page before the first draw has measured the pane.
    pub fn page_lines(&self) -> usize {
        self.conversation_rect
            .map(|(_, _, _, height)| (height as usize).saturating_sub(2).max(1))
            .unwrap_or(10)
    }

    pub fn scroll_up(&mut self, lines: usize) {
        // The highlight names screen cells. Once the transcript moves under it those cells are
        // different words, so the selection is dropped rather than copied by mistake.
        self.selection = None;
        if let Some(view) = self.display_session_mut() {
            view.scroll = view.scroll.saturating_add(lines);
            view.follow = false;
        }
    }

    pub fn scroll_down(&mut self, lines: usize) {
        self.selection = None;
        if let Some(view) = self.display_session_mut() {
            view.scroll = view.scroll.saturating_sub(lines);
            if view.scroll == 0 {
                view.follow = true;
            }
        }
    }

    pub fn scroll_to_top(&mut self) {
        // The transcript's height is only known while it draws, so the app cannot name the last
        // row exactly. `usize::MAX` is the overshoot the render clamps to the oldest row, the same
        // way the scrollable panels ask for the bottom with `usize::MAX` and clamp at draw time.
        self.selection = None;
        if let Some(view) = self.display_session_mut() {
            view.scroll = usize::MAX;
            view.follow = false;
        }
    }

    pub fn scroll_to_bottom(&mut self) {
        self.selection = None;
        if let Some(view) = self.display_session_mut() {
            view.scroll = 0;
            view.follow = true;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vikram_runtime::types::{PlanStepView, SessionSnapshot};

    #[test]
    fn the_hud_lists_a_restored_worker() {
        let mut app = App::new(true);
        assert_eq!(app.worker_lines(), vec!["no delegated workers".to_owned()]);

        app.workers = vec![WorkerSnapshot {
            id: "worker-7".into(),
            session: "sess-9".into(),
            parent: "sess-1".into(),
            status: "partial".into(),
            attempts: 2,
            objective: "port the exporter to the new schema".into(),
            artifact: None,
            notes_waiting: 1,
        }];

        let lines = app.worker_lines();
        assert_eq!(lines[0], "1 delegated worker(s)");
        assert!(lines[1].contains("worker-7"), "the row names the worker");
        assert!(lines[1].contains("partial"), "the row carries its state");
        assert!(lines[1].contains("attempt 2"), "a retried worker says so");
        assert!(lines[1].contains("1 note(s) waiting"));
    }

    #[test]
    fn a_session_error_lands_in_the_transcript_and_not_in_a_toast() {
        let mut app = App::new(false);
        app.sessions
            .push(SessionView::from_snapshot(SessionSnapshot {
                id: SessionId::generate(),
                title: "Session".into(),
                cwd: "/work".into(),
                model: None,
                messages: Vec::new(),
                turn: vikram_runtime::types::TurnState::Idle,
                outcome: None,
                tokens: Default::default(),
                created_ms: 0,
                updated_ms: 0,
                bot: None,
                queued: 0,
                queue: Vec::new(),
                steer_text: None,
                queue_text: None,
                project_id: None,
                status: "active".into(),
                title_source: "generic".into(),
                title_status: "pending".into(),
                turn_times: Vec::new(),
            }));

        app.on_event(RuntimeEvent::Error {
            text: "provider rejected the request: rate limited".into(),
        });

        assert!(
            app.live_notice().is_none(),
            "the transcript owns the error; a toast on top of it is the same message twice"
        );
        assert!(
            app.sessions[0]
                .activity
                .iter()
                .any(|activity| activity.kind == ActivityKind::Error),
            "the error is written where the failed turn is"
        );
    }

    #[test]
    fn a_provider_recovery_notice_marks_the_latest_error_recovered() {
        let (mut app, _id) = app_with_one_idle_session();
        app.on_event(RuntimeEvent::Error {
            text: "provider rejected the request: out of credit".into(),
        });
        app.on_event(RuntimeEvent::Notice {
            level: NoticeLevel::Info,
            text: "provider connected for `muse-ember-1.1-free`; turns can start now".into(),
        });

        let activity = &app.sessions[0].activity;
        let error = activity
            .iter()
            .find(|activity| activity.kind == ActivityKind::Error)
            .expect("the error row is still in the transcript");
        assert!(
            error.recovered(),
            "the recovery supersedes the error: {error:?}"
        );
        assert_eq!(error.ok, Some(true));
        assert!(
            error.text.starts_with("provider rejected the request"),
            "the original failure stays readable: {}",
            error.text
        );
        assert!(
            error.text.ends_with(" — recovered"),
            "the row says it no longer stands: {}",
            error.text
        );
        assert!(
            activity.iter().any(|activity| {
                activity.kind == ActivityKind::Notice
                    && activity.text.contains("provider connected for")
            }),
            "the recovery note itself still lands in the transcript"
        );
        assert!(
            app.live_notice().is_none(),
            "an info recovery is not a toast"
        );
    }

    #[test]
    fn recovery_marks_only_the_most_recent_unresolved_error() {
        let mut session = SessionView::from_snapshot(SessionSnapshot {
            id: SessionId::generate(),
            title: "Session".into(),
            cwd: "/work".into(),
            model: None,
            messages: Vec::new(),
            turn: vikram_runtime::types::TurnState::Idle,
            outcome: None,
            tokens: Default::default(),
            created_ms: 0,
            updated_ms: 0,
            bot: None,
            queued: 0,
            queue: Vec::new(),
            steer_text: None,
            queue_text: None,
            project_id: None,
            status: "active".into(),
            title_source: "generic".into(),
            title_status: "pending".into(),
            turn_times: Vec::new(),
        });
        for text in ["first failure", "second failure"] {
            session.push_activity(Activity {
                kind: ActivityKind::Error,
                text: text.into(),
                call: None,
                ok: Some(false),
                expanded: false,
            });
        }

        assert!(session.mark_latest_unresolved_error_recovered());
        assert_eq!(
            session.activity[0].ok,
            Some(false),
            "the older error is untouched"
        );
        assert!(!session.activity[0].recovered());
        assert_eq!(session.activity[0].text, "first failure");
        assert!(session.activity[1].recovered());
        assert_eq!(session.activity[1].text, "second failure — recovered");

        assert!(session.mark_latest_unresolved_error_recovered());
        assert!(session.activity[0].recovered());
        assert_eq!(
            session.activity[1].text, "second failure — recovered",
            "a second recovery never appends the marker twice"
        );
        assert!(!session.mark_latest_unresolved_error_recovered());
    }

    #[test]
    fn an_ordinary_info_notice_leaves_a_live_error_alone() {
        let (mut app, _id) = app_with_one_idle_session();
        app.on_event(RuntimeEvent::Error {
            text: "provider unreachable".into(),
        });
        app.on_event(RuntimeEvent::Notice {
            level: NoticeLevel::Info,
            text: "context folded: 4 messages into a summary".into(),
        });

        let error = app.sessions[0]
            .activity
            .iter()
            .find(|activity| activity.kind == ActivityKind::Error)
            .expect("the error row");
        assert_eq!(error.ok, Some(false), "no recovery was announced");
        assert!(!error.recovered());
        assert_eq!(error.text, "provider unreachable");
    }

    #[test]
    fn a_recovery_notice_with_no_error_marks_nothing() {
        let (mut app, _id) = app_with_one_idle_session();
        app.on_event(RuntimeEvent::Notice {
            level: NoticeLevel::Info,
            text: "provider connected for `some-model`; turns can start now".into(),
        });

        assert!(
            app.sessions[0]
                .activity
                .iter()
                .all(|activity| activity.kind != ActivityKind::Error),
            "nothing to recover, and nothing invented"
        );
        assert!(
            app.sessions[0]
                .activity
                .iter()
                .any(|activity| activity.kind == ActivityKind::Notice),
            "the recovery note still lands in the transcript"
        );
    }

    #[test]
    fn turn_finished_failed_clears_the_working_clock() {
        let (mut app, id) = app_with_one_idle_session();
        let turn = TurnId::generate();
        app.on_event(RuntimeEvent::StreamStarted {
            session: id.clone(),
            turn: turn.clone(),
        });
        assert!(app.sessions[0].busy(), "the turn is in flight");
        assert!(
            app.sessions[0].turn_started_ms.is_some(),
            "the clock is running"
        );

        app.on_event(RuntimeEvent::Error {
            text: "provider rejected the request: out of credit".into(),
        });
        app.on_event(RuntimeEvent::TurnFinished {
            session: id,
            turn,
            state: TurnState::Idle,
            outcome: TurnOutcome::Failed,
        });

        let view = &app.sessions[0];
        assert!(
            !view.busy(),
            "no live buffers or states remain after the finish"
        );
        assert!(
            view.turn_started_ms.is_none(),
            "the Working clock is stopped"
        );
        assert_eq!(view.outcome, Some(TurnOutcome::Failed));
    }

    fn app_with_one_idle_session() -> (App, SessionId) {
        let mut app = App::new(false);
        let id = SessionId::generate();
        app.sessions
            .push(SessionView::from_snapshot(SessionSnapshot {
                id: id.clone(),
                title: "Session".into(),
                cwd: "/work".into(),
                model: None,
                messages: Vec::new(),
                turn: vikram_runtime::types::TurnState::Idle,
                outcome: None,
                tokens: Default::default(),
                created_ms: 0,
                updated_ms: 0,
                bot: None,
                queued: 0,
                queue: Vec::new(),
                steer_text: None,
                queue_text: None,
                project_id: None,
                status: "active".into(),
                title_source: "generic".into(),
                title_status: "pending".into(),
                turn_times: Vec::new(),
            }));
        (app, id)
    }

    /// Reasoning is streamed into a live buffer and then committed into the assistant message as a
    /// `Reasoning` block. The committed block is what the transcript draws; the live buffer has
    /// done its job, and keeping it draws the same thoughts twice and then mixes the next round's
    /// reasoning into them.
    #[test]
    fn a_committed_thought_is_not_drawn_again_as_the_live_one() {
        let (mut app, id) = app_with_one_idle_session();
        let turn = TurnId::generate();
        app.on_event(RuntimeEvent::StreamThinkingDelta {
            session: id.clone(),
            turn: turn.clone(),
            text: "first round thoughts".into(),
        });
        app.on_event(RuntimeEvent::MessageCommitted {
            session: id.clone(),
            message: Message {
                role: Role::Assistant,
                blocks: vec![Block::Reasoning {
                    text: "first round thoughts".into(),
                    trust: vikram_contracts::Trust::Model,
                    signature: None,
                }],
            },
        });

        let view = app.session_by_id(&id).expect("the session stays");
        assert!(
            view.streaming_thought.is_none(),
            "the committed block already owns these words"
        );

        app.on_event(RuntimeEvent::StreamThinkingDelta {
            session: id.clone(),
            turn,
            text: "second round thoughts".into(),
        });
        let view = app.session_by_id(&id).expect("the session stays");
        assert_eq!(
            view.streaming_thought.as_deref(),
            Some("second round thoughts"),
            "the next round starts clean instead of appending to committed words"
        );
    }

    #[test]
    fn a_stream_reset_drops_the_answer_already_drawn_for_that_turn() {
        let (mut app, id) = app_with_one_idle_session();
        let turn = TurnId::generate();
        app.on_event(RuntimeEvent::StreamDelta {
            session: id.clone(),
            turn: turn.clone(),
            text: "a vetoed first draft".into(),
        });
        app.on_event(RuntimeEvent::StreamThinkingDelta {
            session: id.clone(),
            turn: turn.clone(),
            text: "first thoughts".into(),
        });
        assert!(
            app.session_by_id(&id)
                .and_then(|view| view.streaming.as_ref())
                .is_some_and(|stream| stream.text.contains("vetoed")),
            "the delta starts the live answer"
        );

        app.on_event(RuntimeEvent::StreamReset {
            session: id.clone(),
            turn,
        });

        let view = app.session_by_id(&id).expect("the session stays");
        assert!(
            view.streaming.is_none(),
            "a withdrawn answer must not sit in front of the replacement"
        );
        assert!(
            view.streaming_thought.is_none(),
            "its reasoning goes with it"
        );
    }

    #[test]
    fn an_arriving_approval_highlights_deny_so_enter_cannot_approve_it() {
        let mut app = App::new(false);
        app.on_event(RuntimeEvent::ApprovalRequested(ApprovalPrompt {
            approval: ApprovalId::generate(),
            session: SessionId::generate(),
            verb: "shell.run".to_owned(),
            resource: "rm -rf build".to_owned(),
            reason: "destructive".to_owned(),
            amendment: None,
            preview: None,
        }));
        assert!(
            matches!(app.overlay, Some(Overlay::Approvals { .. })),
            "the panel opens by itself"
        );
        assert_eq!(
            app.approval_action, APPROVAL_ACTION_DENY,
            "deny-first: the highlighted answer must be the one that refuses"
        );
        assert_eq!(
            crate::widgets::APPROVAL_ACTIONS[APPROVAL_ACTION_DENY],
            "Deny",
            "the constant and the button list must not drift apart"
        );
    }

    #[test]
    fn a_reloaded_transcript_rebuilds_its_tool_rows() {
        let call =
            vikram_contracts::ToolCall::new("fs.read", serde_json::json!({"path": "Cargo.toml"}));
        let id = call.id.clone();
        let messages = vec![
            Message {
                role: Role::Assistant,
                blocks: vec![Block::ToolCall { call }],
            },
            Message {
                role: Role::Tool,
                blocks: vec![Block::ToolResult {
                    call: id.clone(),
                    content: "name = vikram".into(),
                    trust: vikram_contracts::Trust::External,
                    ok: true,
                }],
            },
        ];

        let (rows, payloads) = replay_activity(&messages);
        assert_eq!(rows.len(), 1, "one call means one row");
        assert_eq!(rows[0].ok, Some(true));
        assert_eq!(rows[0].text, "fs.read · path=Cargo.toml");
        let payload = payloads.get(&id).expect("the receipt lives beside the row");
        assert_eq!(payload.content, "name = vikram");
        assert_eq!(payload.arguments, r#"{"path":"Cargo.toml"}"#);
    }

    #[test]
    fn a_call_without_a_result_is_still_marked_running() {
        let call = vikram_contracts::ToolCall::new("fs.write", serde_json::json!({"path": "x"}));
        let (rows, _) = replay_activity(&[Message {
            role: Role::Assistant,
            blocks: vec![Block::ToolCall { call }],
        }]);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].ok, None, "no result means the call never reported");
    }

    fn plan_view(steps: &[(&str, &str)]) -> PlanView {
        PlanView {
            steps: steps
                .iter()
                .map(|(title, status)| PlanStepView {
                    title: (*title).to_owned(),
                    status: (*status).to_owned(),
                })
                .collect(),
        }
    }

    #[test]
    fn a_plan_event_is_kept_and_announced() {
        let mut app = app_on(None);
        let session = app.sessions[0].id.clone();
        let plan = plan_view(&[
            ("read the failing test", "done"),
            ("fix it", "in_progress"),
            ("run the suite", "pending"),
        ]);

        app.on_event(RuntimeEvent::PlanUpdated {
            session,
            plan: plan.clone(),
        });

        assert_eq!(
            app.sessions[0].plan.as_ref(),
            Some(&plan),
            "the plan is kept for the strip to draw"
        );
        assert_eq!(app.notices.len(), 1, "a new plan is announced");
        assert_eq!(app.notices[0].text, "plan: 1/3 fix it");
    }

    #[test]
    fn a_plan_sent_twice_is_announced_once() {
        let mut app = app_on(None);
        let session = app.sessions[0].id.clone();
        let plan = plan_view(&[("fix it", "in_progress"), ("run the suite", "pending")]);

        app.on_event(RuntimeEvent::PlanUpdated {
            session: session.clone(),
            plan: plan.clone(),
        });
        app.on_event(RuntimeEvent::PlanUpdated { session, plan });

        assert_eq!(
            app.notices.len(),
            1,
            "an unchanged plan must not spend a second notice"
        );
    }

    #[test]
    fn an_empty_plan_is_stored_without_a_notice() {
        let mut app = app_on(None);
        let session = app.sessions[0].id.clone();
        app.on_event(RuntimeEvent::PlanUpdated {
            session,
            plan: PlanView { steps: Vec::new() },
        });
        assert!(app.sessions[0].plan.is_some(), "the strip is told to go");
        assert!(app.notices.is_empty(), "there is no step to announce");
    }

    fn app_on(model: Option<&str>) -> App {
        let mut app = App::new(false);
        app.sessions
            .push(SessionView::from_snapshot(SessionSnapshot {
                id: SessionId::generate(),
                title: "one".to_owned(),
                cwd: "/work".into(),
                model: model.map(str::to_owned),
                messages: Vec::new(),
                turn: TurnState::Idle,
                outcome: None,
                tokens: Default::default(),
                created_ms: 0,
                updated_ms: 0,
                bot: None,
                queued: 0,
                queue: Vec::new(),
                steer_text: None,
                queue_text: None,
                project_id: None,
                status: "active".to_owned(),
                title_source: "generic".to_owned(),
                title_status: "pending".to_owned(),
                turn_times: Vec::new(),
            }));
        app
    }

    #[test]
    fn a_model_panel_that_is_waiting_says_so_and_is_filled_when_the_listing_lands() {
        let mut app = app_on(Some("qwen3-coder"));
        app.models_loading = true;
        app.open_picker(app.model_picker());
        let waiting = app.model_picker();
        assert!(waiting.items.is_empty());
        assert!(
            waiting.note.as_deref().unwrap().contains("reading"),
            "an unanswered endpoint must not look like an empty one: {:?}",
            waiting.note
        );

        app.on_event(RuntimeEvent::ModelsListed {
            models: vec!["gpt-5.2".to_owned(), "qwen3-coder".to_owned()],
            error: None,
        });

        let Some(Overlay::Picker(picker)) = app.overlay.as_ref() else {
            panic!("the panel that was open has to be the one that is filled");
        };
        assert_eq!(picker.items.len(), 2);
        assert!(
            picker
                .items
                .iter()
                .find(|item| item.value == "qwen3-coder")
                .is_some_and(|item| item.current),
            "the model in force is marked, not guessed"
        );
        assert!(!app.models_loading);
    }

    #[test]
    fn an_endpoint_that_refuses_is_reported_as_the_reason_rather_than_as_no_models() {
        let mut app = app_on(None);
        app.models_loading = true;
        app.on_event(RuntimeEvent::ModelsListed {
            models: Vec::new(),
            error: Some("connection refused".to_owned()),
        });
        let picker = app.model_picker();
        assert!(picker.items.is_empty());
        assert_eq!(picker.note.as_deref(), Some("connection refused"));
        assert!(!app.models_loading);
    }

    #[test]
    fn a_failed_read_keeps_the_list_it_already_had() {
        let mut app = app_on(Some("qwen3-coder"));
        app.on_event(RuntimeEvent::ModelsListed {
            models: vec!["gpt-5.2".to_owned(), "qwen3-coder".to_owned()],
            error: None,
        });
        app.on_event(RuntimeEvent::ModelsListed {
            models: Vec::new(),
            error: Some("could not reach https://openrouter.ai/api/v1/models".to_owned()),
        });
        assert_eq!(
            app.models,
            vec!["gpt-5.2".to_owned(), "qwen3-coder".to_owned()],
            "a flaky read must not erase a list the operator was already choosing from"
        );
        assert_eq!(
            app.models_error.as_deref(),
            Some("could not reach https://openrouter.ai/api/v1/models")
        );
    }

    #[test]
    fn the_model_panel_groups_models_by_provider_and_marks_a_failed_listing() {
        use vikram_runtime::config::ConfiguredProvider;
        let provider = |name: &str, base_url: &str, env: &str| ConfiguredProvider {
            name: name.to_owned(),
            provider: "openai".to_owned(),
            base_url: base_url.to_owned(),
            api_key_env: env.to_owned(),
            model: String::new(),
            context_window: None,
        };
        let opencode = provider(
            "OpenCode Go",
            "https://opencode.ai/inference/go/openai/v1",
            "OPENCODE_API_KEY",
        );
        let nvidia = provider(
            "NVIDIA NIM",
            "https://integrate.api.nvidia.com/v1",
            "NVIDIA_API_KEY",
        );
        let mut app = app_on(Some("glm-5.3-flash"));
        app.metrics.provider = Some("OpenCode Go".to_owned());
        app.models = vec![
            vikram_runtime::providers::encode_listed_model(&opencode, "glm-5.3-flash"),
            vikram_runtime::providers::encode_listed_model(&opencode, "kimi-k3"),
            vikram_runtime::providers::encode_listed_model(&nvidia, "glm-5.3-flash"),
            vikram_runtime::providers::encode_listing_error(&nvidia, "connection refused"),
        ];
        let picker = app.model_picker();

        assert_eq!(picker.items.len(), 4);
        assert_eq!(picker.items[0].label, "glm-5.3-flash");
        assert_eq!(
            picker.items[0].detail, "OpenCode Go",
            "the source provider is on the row"
        );
        assert_eq!(picker.items[2].detail, "NVIDIA NIM");
        assert!(
            picker.items[2].value != picker.items[0].value,
            "the same model id on two providers is two different choices"
        );
        assert!(picker.items[0].current, "the row in force is marked");
        assert!(
            !picker.items[2].current,
            "the same-named model on the other provider is not the one in force"
        );
        assert_eq!(
            picker.selected_item().map(|item| item.detail.as_str()),
            Some("OpenCode Go"),
            "the panel opens on the model in force, provider included"
        );

        let failed = &picker.items[3];
        assert_eq!(failed.label, "NVIDIA NIM");
        assert!(
            failed.detail.contains("connection refused"),
            "{}",
            failed.detail
        );
        assert!(
            failed.value.is_empty(),
            "a failed listing offers nothing to choose"
        );

        // Filtering by provider name finds that provider's models (and its failure row).
        let mut filtered = picker;
        filtered.type_str("nvidia");
        let visible: Vec<&str> = filtered
            .visible()
            .iter()
            .map(|index| filtered.items[*index].label.as_str())
            .collect();
        assert_eq!(visible, vec!["glm-5.3-flash", "NVIDIA NIM"], "{visible:?}");
    }

    #[test]
    fn the_model_panel_opens_on_the_model_in_force() {
        let mut app = app_on(Some("qwen3-coder"));
        app.on_event(RuntimeEvent::ModelsListed {
            models: vec!["gpt-5.2".to_owned(), "qwen3-coder".to_owned()],
            error: None,
        });
        app.open_picker(app.model_picker());
        let Some(Overlay::Picker(picker)) = app.overlay.as_ref() else {
            panic!("the model panel has to be open");
        };
        assert_eq!(
            picker.selected_item().map(|item| item.value.as_str()),
            Some("qwen3-coder"),
            "opening /model has to answer which model is in use"
        );
    }

    #[test]
    fn a_listing_that_arrives_when_no_panel_is_open_changes_nothing_visible() {
        let mut app = app_on(Some("qwen3-coder"));
        app.on_event(RuntimeEvent::ModelsListed {
            models: vec!["gpt-5.2".to_owned()],
            error: None,
        });
        assert!(app.overlay.is_none());
        assert_eq!(app.models, vec!["gpt-5.2".to_owned()]);
    }

    #[test]
    fn copying_the_last_assistant_message_puts_its_text_on_the_clipboard() {
        let mut app = app_on(None);
        app.sessions[0].messages.push(Message::text(
            Role::Assistant,
            "the answer is 42",
            vikram_contracts::Trust::Model,
        ));
        assert!(app.copy_last_assistant_message());
        assert_eq!(app.take_clipboard().as_deref(), Some("the answer is 42"));
    }

    #[test]
    fn copying_the_last_assistant_message_does_nothing_when_there_is_none() {
        let mut app = app_on(None);
        assert!(!app.copy_last_assistant_message());
        assert!(app.take_clipboard().is_none());
    }

    #[test]
    fn the_last_fenced_block_is_extracted_without_its_fence_or_language_tag() {
        let text = "before\n```rust\nlet x = 1;\nlet y = 2;\n```\nafter";
        assert_eq!(
            last_fenced_block(text).as_deref(),
            Some("let x = 1;\nlet y = 2;"),
            "the language tag is metadata, not code, so it is dropped"
        );
        assert_eq!(
            last_fenced_block("plain prose with `inline code`").as_deref(),
            None,
            "without a fence there is no block to copy"
        );
        let two = "```\nfirst\n```\ntext\n~~~sh\necho second\n~~~";
        assert_eq!(
            last_fenced_block(two).as_deref(),
            Some("echo second"),
            "the newest block wins, whichever fence it uses"
        );
    }

    #[test]
    fn copying_the_last_code_block_reads_only_the_newest_assistant_reply() {
        let mut app = app_on(None);
        app.sessions[0].messages.push(Message::text(
            Role::Assistant,
            "old\n```\nstale\n```",
            vikram_contracts::Trust::Model,
        ));
        app.sessions[0].messages.push(Message::text(
            Role::Assistant,
            "new\n```py\nprint(1)\n```",
            vikram_contracts::Trust::Model,
        ));
        assert!(app.copy_last_code_block());
        assert_eq!(app.take_clipboard().as_deref(), Some("print(1)"));
    }

    #[test]
    fn copying_the_last_code_block_says_so_when_there_is_no_fence() {
        let mut app = app_on(None);
        app.sessions[0].messages.push(Message::text(
            Role::Assistant,
            "just words",
            vikram_contracts::Trust::Model,
        ));
        assert!(!app.copy_last_code_block());
        assert!(app.take_clipboard().is_none());
    }

    #[test]
    fn voice_partials_show_in_the_draft_and_finalize_as_one_submission() {
        let (mut app, _id) = app_with_one_idle_session();
        app.display_session_mut()
            .unwrap()
            .editor
            .insert_str("note:");
        assert!(app.apply_voice_partial("helo"));
        assert!(app.apply_voice_partial("hello vikram"));
        assert_eq!(
            app.display_session().unwrap().editor.text(),
            "note: hello vikram"
        );
        assert_eq!(
            app.finish_voice_partial("hello, vikram"),
            "note: hello, vikram"
        );
        assert!(app.voice_partial.is_none());
        assert!(
            app.display_session().unwrap().editor.is_empty(),
            "the consumed draft is cleared like a manual submit"
        );
    }

    #[test]
    fn voice_partials_typed_over_submit_only_the_spoken_text() {
        let (mut app, _) = app_with_one_idle_session();
        assert!(app.apply_voice_partial("hello"));
        app.display_session_mut().unwrap().editor.insert_str("!");
        app.mark_voice_partial_blocked();
        assert!(app.apply_voice_partial("hello vikram"));
        assert_eq!(
            app.display_session().unwrap().editor.text(),
            "hello!",
            "no partial lands after the operator typed"
        );
        assert_eq!(app.finish_voice_partial("hello vikram"), "hello vikram");
        assert_eq!(
            app.display_session().unwrap().editor.text(),
            "hello!",
            "the typed draft is left for the operator to submit by hand"
        );
    }

    #[test]
    fn cancelling_a_voice_partial_restores_the_typed_prefix() {
        let (mut app, _) = app_with_one_idle_session();
        app.display_session_mut()
            .unwrap()
            .editor
            .insert_str("draft");
        assert!(app.apply_voice_partial("spoken guess"));
        app.cancel_voice_partial();
        assert_eq!(app.display_session().unwrap().editor.text(), "draft");
        assert!(app.voice_partial.is_none());
    }
}

#[cfg(test)]
mod selection_and_folds {
    use super::*;

    fn app_with_rows(rows: &[&str]) -> App {
        let mut app = App::new(false);
        app.screen = rows.iter().map(|row| (*row).to_owned()).collect();
        app
    }

    #[test]
    fn a_drag_copies_the_cells_it_covered_and_nothing_else() {
        let mut app = app_with_rows(&["hello world", "second line here"]);
        app.selection = Some(Selection {
            anchor: (6, 0),
            cursor: (3, 1),
        });
        assert_eq!(app.selection_text().as_deref(), Some("world\nseco"));
    }

    #[test]
    fn a_drag_upwards_reads_the_same_as_the_same_drag_downwards() {
        let up = Selection {
            anchor: (6, 0),
            cursor: (3, 1),
        };
        let down = Selection {
            anchor: (3, 1),
            cursor: (6, 0),
        };
        assert_eq!(up.ordered(), down.ordered());
        let mut app = app_with_rows(&["hello world", "second line here"]);
        app.selection = Some(up);
        let one = app.selection_text();
        app.selection = Some(down);
        assert_eq!(one, app.selection_text());
    }

    #[test]
    fn a_press_that_never_moved_copies_nothing() {
        let mut app = app_with_rows(&["hello"]);
        app.selection = Some(Selection::new((2, 0)));
        assert!(app.selection_text().is_none());
        app.copy_selection();
        assert!(app.take_clipboard().is_none());
    }

    #[test]
    fn a_scroll_drops_the_selection_because_the_rows_under_it_moved() {
        let drag = Selection {
            anchor: (0, 0),
            cursor: (4, 0),
        };
        for scroll in [
            App::scroll_up as fn(&mut App, usize),
            App::scroll_down as fn(&mut App, usize),
        ] {
            let mut app = app_with_rows(&["hello world"]);
            app.selection = Some(drag);
            scroll(&mut app, 1);
            assert!(
                app.selection.is_none(),
                "after scrolling, the highlighted cells name different words"
            );
        }

        let mut app = app_with_rows(&["hello world"]);
        app.selection = Some(drag);
        app.scroll_to_bottom();
        assert!(app.selection.is_none());
    }

    #[test]
    fn a_clicked_header_folds_only_its_own_block() {
        let mut app = App::new(false);
        app.thought_hits = vec![
            ThoughtHit {
                row: 4,
                x_start: 0,
                x_end: 8,
                key: (0, 0),
                tool: false,
            },
            ThoughtHit {
                row: 9,
                x_start: 0,
                x_end: 8,
                key: (2, 1),
                tool: true,
            },
        ];
        assert_eq!(app.fold_at(3, 4), Some(((0, 0), false)));
        assert_eq!(app.fold_at(3, 7), None, "the row beyond the label is text");
        assert_eq!(
            app.fold_at(3, 9),
            Some(((2, 1), true)),
            "a tool row knows it is a tool"
        );

        let mut session = SessionView::from_snapshot(SessionSnapshot {
            id: SessionId::generate(),
            title: "s".to_owned(),
            cwd: PathBuf::from("/"),
            model: None,
            messages: Vec::new(),
            turn: TurnState::Idle,
            outcome: None,
            tokens: Default::default(),
            created_ms: 0,
            updated_ms: 0,
            bot: None,
            queued: 0,
            queue: Vec::new(),
            steer_text: None,
            queue_text: None,
            project_id: None,
            status: "active".to_owned(),
            title_source: "generic".to_owned(),
            title_status: "pending".to_owned(),
            turn_times: Vec::new(),
        });
        session.toggle_thought((0, 0));
        assert!(session.thought_expanded((0, 0)));
        assert!(
            !session.thought_expanded((2, 1)),
            "the other block is untouched"
        );
    }

    fn snapshot(messages: Vec<Message>) -> SessionSnapshot {
        SessionSnapshot {
            id: SessionId::generate(),
            title: "s".to_owned(),
            cwd: PathBuf::from("/"),
            model: None,
            messages,
            turn: TurnState::Idle,
            outcome: None,
            tokens: Default::default(),
            created_ms: 0,
            updated_ms: 0,
            bot: None,
            queued: 0,
            queue: Vec::new(),
            steer_text: None,
            queue_text: None,
            project_id: None,
            status: "active".to_owned(),
            title_source: "generic".to_owned(),
            title_status: "pending".to_owned(),
            turn_times: Vec::new(),
        }
    }

    fn user(text: &str) -> Message {
        Message::user(text)
    }

    #[test]
    fn a_snapshot_that_only_appends_keeps_folds_and_turn_receipts() {
        let mut session = SessionView::from_snapshot(snapshot(vec![user("one")]));
        session.thought_folds.insert((0, 0), true);
        session.turn_times.insert(0, 4_200);

        let mut snap = snapshot(vec![user("one"), user("two")]);
        snap.id = session.id.clone();
        session.apply_snapshot(snap);

        assert_eq!(session.messages.len(), 2);
        assert_eq!(
            session.thought_folds.get(&(0, 0)),
            Some(&true),
            "an append shifts no index, so the fold still names its block"
        );
        assert_eq!(session.turn_times.get(&0), Some(&4_200));
    }

    #[test]
    fn a_snapshot_that_rewrites_the_transcript_clears_index_keyed_state() {
        let mut session = SessionView::from_snapshot(snapshot(vec![user("one"), user("two")]));
        session.thought_folds.insert((1, 0), true);
        session.turn_times.insert(1, 9_000);

        // Compaction: fewer messages, different content — every index now names something else.
        let mut snap = snapshot(vec![user("summary")]);
        snap.id = session.id.clone();
        session.apply_snapshot(snap);

        assert!(session.thought_folds.is_empty());
        assert!(session.turn_times.is_empty());
    }

    #[test]
    fn an_identical_snapshot_keeps_folds_too() {
        let mut session = SessionView::from_snapshot(snapshot(vec![user("one")]));
        session.thought_folds.insert((0, 0), false);
        let mut snap = snapshot(vec![user("one")]);
        snap.id = session.id.clone();
        session.apply_snapshot(snap);
        assert_eq!(session.thought_folds.get(&(0, 0)), Some(&false));
    }

    #[test]
    fn the_tool_fold_chord_collapses_every_open_row_and_the_next_press_restores_them() {
        let mut session = SessionView::from_snapshot(snapshot(Vec::new()));
        session.tool_folds.insert((0, 1), true);
        session.tool_folds.insert((0, 2), true);
        session.tool_folds.insert((0, 3), false);
        session.activity.push(Activity {
            kind: ActivityKind::Tool,
            text: "fs.edit".to_owned(),
            call: None,
            ok: Some(true),
            expanded: true,
        });
        session.activity.push(Activity {
            kind: ActivityKind::Tool,
            text: "fs.edit other".to_owned(),
            call: None,
            ok: Some(true),
            expanded: false,
        });

        assert!(session.toggle_all_tools(), "the first press folds");
        assert!(
            !session.tool_expanded((0, 1)) && !session.tool_expanded((0, 2)),
            "every open row is closed"
        );
        assert!(
            !session.tool_expanded((0, 3)),
            "a row that was already closed stays closed"
        );
        assert!(
            !session.activity[0].expanded && !session.activity[1].expanded,
            "activity rows without a call id fold too"
        );

        assert!(!session.toggle_all_tools(), "the second press restores");
        assert!(session.tool_expanded((0, 1)));
        assert!(session.tool_expanded((0, 2)));
        assert!(
            !session.tool_expanded((0, 3)),
            "only the expanded set comes back"
        );
        assert!(
            session.activity[0].expanded,
            "the activity row that was open comes back"
        );
        assert!(
            !session.activity[1].expanded,
            "an activity row that was closed stays closed"
        );
    }

    #[test]
    fn draining_the_activity_cap_slides_tool_folds_with_their_rows() {
        let mut session = SessionView::from_snapshot(snapshot(Vec::new()));
        for i in 0..70 {
            session.push_activity(Activity {
                kind: ActivityKind::Tool,
                text: format!("call {i}"),
                call: None,
                ok: Some(true),
                expanded: false,
            });
        }
        assert_eq!(session.activity.len(), 64);
        assert_eq!(
            session.activity[0].text, "call 6",
            "six rows already drained"
        );
        // The last retained row is `call 69` at position 63.
        session
            .tool_folds
            .insert((crate::widgets::conversation::ACTIVITY_TOOL, 63), true);
        session.push_activity(Activity {
            kind: ActivityKind::Tool,
            text: "call 70".to_owned(),
            call: None,
            ok: Some(true),
            expanded: false,
        });
        // One more drain: `call 69` moved from position 63 to 62, and its fold moved with it.
        assert_eq!(session.activity[62].text, "call 69");
        assert_eq!(
            session
                .tool_folds
                .get(&(crate::widgets::conversation::ACTIVITY_TOOL, 62)),
            Some(&true),
            "the fold followed its row instead of re-binding to call 68"
        );
        assert!(
            !session
                .tool_folds
                .contains_key(&(crate::widgets::conversation::ACTIVITY_TOOL, 63)),
            "no fold is left pointing past the row it named"
        );
        // A section fold packs `position * 8 + index`; it slides by the same drain.
        session.tool_folds.insert(
            (crate::widgets::payload::ACTIVITY_SECTION, 62 * 8 + 2),
            true,
        );
        session.push_activity(Activity {
            kind: ActivityKind::Tool,
            text: "call 71".to_owned(),
            call: None,
            ok: Some(true),
            expanded: false,
        });
        assert_eq!(
            session
                .tool_folds
                .get(&(crate::widgets::payload::ACTIVITY_SECTION, 61 * 8 + 2)),
            Some(&true),
            "the nested fold followed its row too"
        );
        // A fold on a drained position is gone, not remapped onto a live row.
        session
            .tool_folds
            .insert((crate::widgets::payload::ACTIVITY_SECTION, 3), true);
        session.push_activity(Activity {
            kind: ActivityKind::Tool,
            text: "call 72".to_owned(),
            call: None,
            ok: Some(true),
            expanded: false,
        });
        assert!(
            !session
                .tool_folds
                .contains_key(&(crate::widgets::payload::ACTIVITY_SECTION, 3)),
            "a section fold on a drained row must not survive onto another call"
        );
    }

    #[test]
    fn clear_transcript_empties_the_view_but_keeps_the_session() {
        let mut session = SessionView::from_snapshot(snapshot(vec![user("one")]));
        session.push_activity(Activity {
            kind: ActivityKind::Tool,
            text: "call".to_owned(),
            call: None,
            ok: Some(true),
            expanded: false,
        });
        session.thought_folds.insert((0, 0), true);
        session.turn_times.insert(0, 1_000);
        session.streaming = Some(Streaming {
            turn: TurnId::generate(),
            text: "partial".to_owned(),
        });
        let id = session.id.clone();
        session.clear_transcript();

        assert!(session.messages.is_empty());
        assert!(session.activity.is_empty());
        assert!(session.payloads.is_empty());
        assert!(session.streaming.is_none());
        assert!(session.thought_folds.is_empty());
        assert!(session.tool_folds.is_empty());
        assert!(session.turn_times.is_empty());
        assert!(session.follow);
        assert_eq!(session.id, id, "clearing a view is not closing the session");
    }

    fn state_snapshot(sessions: Vec<SessionSnapshot>) -> StateSnapshot {
        StateSnapshot {
            status: RuntimeStatus::Initializing,
            metrics: Metrics::default(),
            sessions,
            bots: Vec::new(),
            rosters: Vec::new(),
            tasks: Vec::new(),
            workers: Vec::new(),
            approvals: Vec::new(),
            skills: Vec::new(),
            workspace_root: PathBuf::from("."),
            mode: PermissionMode::default(),
        }
    }

    #[test]
    fn the_presence_session_is_the_tab_a_fresh_launch_lands_on() {
        let mut app = App::new(false);
        let mut other = snapshot(vec![user("one")]);
        let mut presence = snapshot(vec![user("two")]);
        presence.title = "Presence".to_owned();
        let presence_id = presence.id.clone();
        other.id = SessionId::generate();
        app.presence_session = Some(presence_id.clone());

        app.sync_snapshot(state_snapshot(vec![other, presence]));

        assert_eq!(app.active_session().map(|s| &s.id), Some(&presence_id));
        assert!(
            app.take_commands().is_empty(),
            "a live session needs no open"
        );
    }

    #[test]
    fn a_presence_launch_discards_the_empty_starter_tab_beside_it() {
        let mut app = App::new(false);
        let mut starter = snapshot(Vec::new());
        starter.title = "New Session".to_owned();
        let starter_id = starter.id.clone();
        let mut presence = snapshot(vec![user("hello")]);
        presence.title = "Presence".to_owned();
        let presence_id = presence.id.clone();
        app.presence_session = Some(presence_id.clone());

        app.sync_snapshot(state_snapshot(vec![starter, presence]));

        assert_eq!(app.active_session().map(|s| &s.id), Some(&presence_id));
        assert_eq!(
            app.sessions.len(),
            1,
            "an unused starter is not a second tab beside the presence conversation"
        );
        assert_eq!(
            app.take_commands(),
            vec![UiCommand::DiscardSession {
                session: starter_id
            }],
            "and its row is closed so the next launch does not restore it"
        );
    }

    #[test]
    fn without_presence_an_empty_starter_still_opens() {
        let mut app = App::new(false);
        app.presence_session = None;
        let mut starter = snapshot(Vec::new());
        starter.title = "New Session".to_owned();
        app.sync_snapshot(state_snapshot(vec![starter]));

        assert_eq!(app.sessions.len(), 1);
        assert!(app.take_commands().is_empty());
    }

    #[test]
    fn a_presence_session_that_is_not_live_is_opened_like_a_pick() {
        let mut app = App::new(false);
        let presence_id = SessionId::generate();
        app.presence_session = Some(presence_id.clone());
        app.sync_snapshot(state_snapshot(vec![snapshot(vec![user("one")])]));

        assert_eq!(
            app.take_commands(),
            vec![UiCommand::SwitchSession {
                session: presence_id.clone()
            }],
            "the host loads the recorded row and selects it, same as /sessions"
        );

        // Routing fired once: a later resync must not re-issue the open.
        app.sync_snapshot(state_snapshot(Vec::new()));
        assert!(app.take_commands().is_empty());
    }

    #[test]
    fn an_explicit_pick_after_routing_is_never_overridden() {
        let mut app = App::new(false);
        let first = snapshot(vec![user("one")]);
        let mut second = snapshot(vec![user("two")]);
        let presence_id = first.id.clone();
        app.presence_session = Some(presence_id.clone());
        app.sync_snapshot(state_snapshot(vec![first.clone(), second.clone()]));
        assert_eq!(app.active_session().map(|s| &s.id), Some(&presence_id));

        // What the host's `select` does for /sessions, a bot chat or Ctrl+N.
        second.id = SessionId::generate();
        app.active = 1;
        app.sync_snapshot(state_snapshot(vec![first, second]));

        assert_eq!(
            app.active, 1,
            "the operator's pick survives later snapshots"
        );
        assert!(app.take_commands().is_empty());
    }

    #[test]
    fn no_presence_resolution_leaves_the_launch_alone() {
        let mut app = App::new(false);
        app.presence_session = None;
        app.sync_snapshot(state_snapshot(vec![snapshot(vec![user("one")])]));

        assert_eq!(app.active, 0);
        assert!(app.take_commands().is_empty());
    }

    #[test]
    fn a_fresh_app_has_no_custom_commands_and_an_empty_list_changes_nothing() {
        let mut app = App::new(false);
        assert!(app.custom_commands.is_empty());

        app.set_custom_commands(Vec::new());
        assert!(app.custom_commands.is_empty());

        app.set_custom_commands(vec![("deploy".to_owned(), "ship it".to_owned())]);
        assert_eq!(
            app.custom_commands,
            vec![("deploy".to_owned(), "ship it".to_owned())]
        );
    }

    #[test]
    fn a_partial_lands_after_the_typed_prefix_and_replaces_in_place() {
        let (draft, span) = apply_partial("note:", None, "hello");
        assert_eq!(draft, "note: hello");
        assert_eq!((span.start, span.pad), (5, 1));
        let (draft, span) = apply_partial(&draft, Some(&span), "hello vikram");
        assert_eq!(draft, "note: hello vikram");
        assert_eq!(span.text, "hello vikram");
        assert!(!span.blocked);
        // No separator is invented after trailing whitespace, or into an empty draft.
        let (draft, span) = apply_partial("note: ", None, "hello");
        assert_eq!(draft, "note: hello");
        assert_eq!(span.pad, 0);
        let (draft, span) = apply_partial("", None, "hello");
        assert_eq!(draft, "hello");
        assert_eq!(span.pad, 0);
        // An empty partial never erases what is already shown.
        let (draft, _) = apply_partial("hello", Some(&span), "  ");
        assert_eq!(draft, "hello");
    }

    #[test]
    fn a_partial_never_clobbers_text_typed_in_between() {
        let (draft, span) = apply_partial("hi", None, "hello");
        assert_eq!(draft, "hi hello");
        // Typed after the partial, before the next one: injection stops, draft untouched.
        let (next, span) = apply_partial("hi hello!", Some(&span), "hello vikram");
        assert_eq!(next, "hi hello!");
        assert!(span.blocked);
        // Still stopped on the partial after that, until the utterance ends.
        let (next, span) = apply_partial(&next, Some(&span), "hello vikram again");
        assert_eq!(next, "hi hello!");
        assert!(span.blocked);
        // An edit inside the prefix also diverges from the tail check.
        let (_, span) = apply_partial("hi", None, "hello");
        let (next, span) = apply_partial("bye hello", Some(&span), "hello vikram");
        assert_eq!(next, "bye hello");
        assert!(span.blocked);
    }

    #[test]
    fn finalizing_consumes_the_span_or_leaves_the_typed_draft_alone() {
        let (draft, span) = apply_partial("note:", None, "helo");
        let (next, consumed) = finalize_partial(&draft, &span, "hello vikram");
        assert!(consumed);
        assert_eq!(next, "note: hello vikram");
        // Rollback restores the typed prefix exactly, separator included.
        assert_eq!(rollback_partial(&draft, &span), "note:");

        let (draft, span) = apply_partial("hi", None, "hello");
        let typed = format!("{draft}!");
        let (next, consumed) = finalize_partial(&typed, &span, "hello vikram");
        assert!(!consumed);
        assert_eq!(
            next, typed,
            "the operator's text survives the final transcript"
        );
        assert_eq!(rollback_partial(&typed, &span), typed);
    }
}
