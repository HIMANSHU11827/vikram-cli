//! Application state machine, transcript rows, prompt composer, and event/belief reducers.

use crate::clipboard::ClipboardImage;
use crate::keymap::{ESC_INTERRUPT_TIMEOUT, KeyAction, KeyContext, LEADER_TIMEOUT, map_key_event};
use crate::media_stream::{MediaStreamRequest, StreamFrame};
use crate::render::SidebarHitTarget;
use crate::spinner::ClaudeSpinner;
use crate::tab_store::{self, PersistedCwdState, PersistedEntity, PersistedTab};
use crate::theme::{ThemeName, ThemePalette};
use crate::viewport_gfx::ViewportGraphics;
use crossterm::event::{KeyEvent, MouseButton, MouseEvent, MouseEventKind};
use ignore::WalkBuilder;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use unicode_width::UnicodeWidthStr;
use vikram_kernel::{
    ApprovalDecision, BeliefSnapshot, CommandModelSelection, DeliveryMode, EntityActivityEvent,
    EntityType, Event, EventMsg, Op, RegistryChangeKind, Submission, TokenPrice, TokenUsage,
    TurnOutcome,
};

/// Braille spinner frames cycled at 80ms (every 2x 40ms tick).
pub const SPINNER_FRAMES: [char; 10] = ['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];

/// Claude-style starburst spinner frames cycled at 80ms while active.
pub const STARBURST_FRAMES: &[&str] = &["·", "✢", "✳", "∗", "✻", "✽", "✻", "∗", "✳", "✢"];

/// Knight Rider scanner cell count.
pub const SCANNER_CELLS: usize = 8;

/// Toast lifetime (5000ms).
pub const TOAST_DURATION: Duration = Duration::from_millis(5000);

/// High-level screen route.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Route {
    #[default]
    Home,
    Session,
}

/// Permission posture mirrored from `vikram_loop::PermissionPosture`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TuiPermissionPosture {
    Ask,
    #[default]
    AcceptEdits,
    Plan,
    Auto,
    Unattended,
    Bypass,
    AllowList,
}

impl TuiPermissionPosture {
    pub const ALL: [Self; 7] = [
        Self::Ask,
        Self::AcceptEdits,
        Self::Plan,
        Self::Auto,
        Self::Unattended,
        Self::Bypass,
        Self::AllowList,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ask => "ask",
            Self::AcceptEdits => "accept edit",
            Self::Plan => "plan",
            Self::Auto => "auto",
            Self::Unattended => "unattended",
            Self::Bypass => "bypass",
            Self::AllowList => "allow list",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Ask => "Ask",
            Self::AcceptEdits => "Accept edit",
            Self::Plan => "Plan",
            Self::Auto => "Auto",
            Self::Unattended => "Unattended",
            Self::Bypass => "Bypass",
            Self::AllowList => "Allow list",
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            Self::Ask => "Reads run; writes, shell and delegation ask first",
            Self::AcceptEdits => "Writes run; shell and delegation ask first (default)",
            Self::Plan => "Read-only; mutations are refused",
            Self::Auto => "Everything runs except destructive commands, which ask",
            Self::Unattended => "Anything that would prompt is refused instead",
            Self::Bypass => "All prompts approved; hardline commands are still refused",
            Self::AllowList => "Only saved allow-list rules run; everything else asks",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        let folded: String = name
            .trim()
            .to_ascii_lowercase()
            .chars()
            .map(|c| if c == '-' || c == '_' { ' ' } else { c })
            .collect();
        match folded
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .as_str()
        {
            "ask" => Some(Self::Ask),
            "accept edit" | "acceptedits" => Some(Self::AcceptEdits),
            "plan" => Some(Self::Plan),
            "auto" => Some(Self::Auto),
            "unattended" => Some(Self::Unattended),
            "bypass" | "yolo" => Some(Self::Bypass),
            "allow list" | "allowlist" => Some(Self::AllowList),
            _ => None,
        }
    }
}

/// Thinking / reasoning effort choice mirrored from `vikram_loop::ReasoningMode`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TuiReasoningMode {
    #[default]
    Default,
    Off,
    Low,
    Medium,
    High,
    Max,
}

impl TuiReasoningMode {
    pub const ALL: [Self; 6] = [
        Self::Default,
        Self::Off,
        Self::Low,
        Self::Medium,
        Self::High,
        Self::Max,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Off => "off",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Max => "max",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Default => "Model default",
            Self::Off => "Off",
            Self::Low => "Low",
            Self::Medium => "Medium",
            Self::High => "High",
            Self::Max => "Max",
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            Self::Default => "Use the model/provider default",
            Self::Off => "Turn model thinking off",
            Self::Low => "Light reasoning effort",
            Self::Medium => "Balanced reasoning effort",
            Self::High => "Deep reasoning effort",
            Self::Max => "Maximum reasoning effort the model supports",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        let folded: String = name
            .trim()
            .to_ascii_lowercase()
            .chars()
            .map(|c| if c == '-' || c == '_' { ' ' } else { c })
            .collect();
        match folded
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .as_str()
        {
            "default" | "auto" | "model default" => Some(Self::Default),
            "off" | "none" | "disabled" | "false" => Some(Self::Off),
            "on" | "enabled" | "true" => Some(Self::Medium),
            "low" | "minimal" => Some(Self::Low),
            "medium" | "med" => Some(Self::Medium),
            "high" => Some(Self::High),
            "max" | "maximum" | "xhigh" => Some(Self::Max),
            _ => None,
        }
    }
}

/// Lifecycle state for an inline tool execution row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolRowStatus {
    Running,
    Completed,
    Failed,
    Aborted,
}

/// A single entry in the session conversation transcript.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TranscriptRow {
    UserCard {
        text: String,
        permission_posture: TuiPermissionPosture,
        chips: Vec<String>,
    },
    AssistantText {
        text: String,
        model: String,
        finished: bool,
    },
    ThinkingBlock {
        text: String,
        collapsed: bool,
        finished: bool,
    },
    InlineTool {
        call_id: String,
        tool: String,
        effect_class: String,
        summary: Option<String>,
        input_preview: Option<String>,
        output_preview: Option<String>,
        status: ToolRowStatus,
        duration_ms: Option<u64>,
        artifact_uri: Option<String>,
        expanded: bool,
        error: Option<String>,
    },
    CompactionDivider {
        node_id: String,
        folded_messages: usize,
        saved_chars: usize,
    },
    StopGateNotice {
        gate: String,
        reason: String,
    },
    QuestionNotice {
        question: String,
        choices: Vec<String>,
        answer: Option<String>,
    },
    SystemNotice {
        text: String,
        is_error: bool,
    },
}

/// Kind of live visual viewport attached to the TUI sidebar (Browser CDP, Desktop GUI, Image, or Video).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LiveViewportKind {
    Browser,
    Desktop,
    Image,
    Video,
}

impl LiveViewportKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Browser => "Browser",
            Self::Desktop => "Desktop",
            Self::Image => "Image",
            Self::Video => "Video",
        }
    }
}

/// Live RGB frame preview displayed inside the right sidebar while automating a browser, desktop GUI, or image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveViewportFrame {
    pub kind: LiveViewportKind,
    pub title: String,
    pub action: String,
    pub width: usize,
    pub height: usize,
    pub pixels: Vec<[u8; 3]>,
    pub cursor: Option<(usize, usize)>,
    pub frame_id: u64,
    pub image_path: Option<String>,
    pub source_dims: Option<(u32, u32)>,
}

/// Type of active floating autocomplete popup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AutocompleteKind {
    File,
    Command,
}

/// One candidate row inside [`AutocompletePopup`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutocompleteItem {
    pub label: String,
    pub detail: String,
    pub insert_text: String,
}

/// Floating `@file` or `/command` completion popup anchored above the composer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutocompletePopup {
    pub kind: AutocompleteKind,
    pub query: String,
    pub trigger_row: usize,
    pub trigger_col: usize,
    pub items: Vec<AutocompleteItem>,
    pub selected: usize,
}

#[derive(Debug, Clone, Copy)]
struct SlashCommandSpec {
    name: &'static str,
    aliases: &'static [&'static str],
    detail: &'static str,
}

const SLASH_COMMANDS: &[SlashCommandSpec] = &[
    SlashCommandSpec {
        name: "/help",
        aliases: &["/?"],
        detail: "Show keybinds and slash commands",
    },
    SlashCommandSpec {
        name: "/provider",
        aliases: &[],
        detail: "Switch or inspect active LLM provider",
    },
    SlashCommandSpec {
        name: "/connect",
        aliases: &[],
        detail: "Connect an API-key, custom, or local provider",
    },
    SlashCommandSpec {
        name: "/model",
        aliases: &["/models"],
        detail: "Show or switch active model (/model <id>)",
    },
    SlashCommandSpec {
        name: "/sessions",
        aliases: &["/resume", "/switch"],
        detail: "Resume a past session from SQLite",
    },
    SlashCommandSpec {
        name: "/skills",
        aliases: &[],
        detail: "List discovered SKILL.md skills",
    },
    SlashCommandSpec {
        name: "/plugins",
        aliases: &[],
        detail: "List verified signed Wasm plugins",
    },
    SlashCommandSpec {
        name: "/mcp",
        aliases: &[],
        detail: "Show configured MCP servers & tool counts",
    },
    SlashCommandSpec {
        name: "/cron",
        aliases: &["/schedule"],
        detail: "Show scheduled cron & heartbeat jobs",
    },
    SlashCommandSpec {
        name: "/bot",
        aliases: &["/bots", "/agents", "/agent"],
        detail: "Open bot manager (list, create, rename, chat, delete)",
    },
    SlashCommandSpec {
        name: "/hive",
        aliases: &["/hives", "/team", "/teams"],
        detail: "Open hive manager (list, create, rename, chat, delete)",
    },
    SlashCommandSpec {
        name: "/compact",
        aliases: &["/summarise", "/summarize"],
        detail: "Compact context now",
    },
    SlashCommandSpec {
        name: "/autocompact",
        aliases: &[],
        detail: "Toggle or set auto-compaction (/autocompact [on|off|<tokens>])",
    },
    SlashCommandSpec {
        name: "/retry",
        aliases: &["/again"],
        detail: "Resend the last user message",
    },
    SlashCommandSpec {
        name: "/commands",
        aliases: &["/custom"],
        detail: "List custom commands from .vikram/commands",
    },
    SlashCommandSpec {
        name: "/custom-agents",
        aliases: &["/custom_agents"],
        detail: "List discovered custom agents (markdown + config)",
    },
    SlashCommandSpec {
        name: "/export",
        aliases: &["/save"],
        detail: "Export current transcript to Markdown",
    },
    SlashCommandSpec {
        name: "/diff",
        aliases: &[],
        detail: "Inspect git diff in workspace",
    },
    SlashCommandSpec {
        name: "/live",
        aliases: &[],
        detail: "Zoom live viewport (/live [screen|stop])",
    },
    SlashCommandSpec {
        name: "/image",
        aliases: &["/view"],
        detail: "View an image file in high resolution (/image <path>)",
    },
    SlashCommandSpec {
        name: "/attach",
        aliases: &[],
        detail: "Attach an image to the next prompt (/attach <path> | remove <n> | clear)",
    },
    SlashCommandSpec {
        name: "/video",
        aliases: &["/play"],
        detail: "Play video or live stream in TUI (/video <path|url> [fps])",
    },
    SlashCommandSpec {
        name: "/undo",
        aliases: &[],
        detail: "Restore a pre-mutation file checkpoint",
    },
    SlashCommandSpec {
        name: "/rewind",
        aliases: &[],
        detail: "Browse and restore pre-turn workspace checkpoints",
    },
    SlashCommandSpec {
        name: "/usage",
        aliases: &[],
        detail: "Show token usage & cost summary",
    },
    SlashCommandSpec {
        name: "/tickets",
        aliases: &[],
        detail: "List tickets from shared blackboard",
    },
    SlashCommandSpec {
        name: "/memory",
        aliases: &[],
        detail: "Inspect or search persistent memory (/memory [query])",
    },
    SlashCommandSpec {
        name: "/dream",
        aliases: &[],
        detail: "Inspect sleep-time memory consolidation and compiled skills status",
    },
    SlashCommandSpec {
        name: "/approvals",
        aliases: &["/allow"],
        detail: "List or revoke permanent tool approvals (/approvals [clear|revoke <tool>])",
    },
    SlashCommandSpec {
        name: "/cd",
        aliases: &[],
        detail: "Switch active workspace directory (/cd <path>)",
    },
    SlashCommandSpec {
        name: "/copy",
        aliases: &["/copy-last", "/copylast"],
        detail: "Copy last response or transcript (/copy [all])",
    },
    SlashCommandSpec {
        name: "/paste",
        aliases: &[],
        detail: "Paste image or text from clipboard",
    },
    SlashCommandSpec {
        name: "/mouse",
        aliases: &[],
        detail: "Toggle mouse capture for native terminal select",
    },
    SlashCommandSpec {
        name: "/bg",
        aliases: &[],
        detail: "Move running task to background (/bg [task|list])",
    },
    SlashCommandSpec {
        name: "/tasks",
        aliases: &[],
        detail: "Manage running & background processes",
    },
    SlashCommandSpec {
        name: "/queue",
        aliases: &["/pending"],
        detail: "Manage queued steer/queue messages",
    },
    SlashCommandSpec {
        name: "/doctor",
        aliases: &[],
        detail: "Show read-only runtime health checks",
    },
    SlashCommandSpec {
        name: "/inspect",
        aliases: &[],
        detail: "Show the unified read-only runtime inspector",
    },
    SlashCommandSpec {
        name: "/kill",
        aliases: &[],
        detail: "Kill a background process (/kill <proc-id>)",
    },
    SlashCommandSpec {
        name: "/theme",
        aliases: &["/colours", "/colors"],
        detail: "Open theme picker",
    },
    SlashCommandSpec {
        name: "/permissions",
        aliases: &["/permission"],
        detail: "Select permission posture (ask, accept edit, plan, auto, unattended, bypass, allow list)",
    },
    SlashCommandSpec {
        name: "/approve-plan",
        aliases: &["/approve_plan"],
        detail: "Approve the plan and switch to accept-edit mode",
    },
    SlashCommandSpec {
        name: "/sidebar",
        aliases: &[],
        detail: "Toggle right sidebar",
    },
    SlashCommandSpec {
        name: "/status",
        aliases: &[],
        detail: "Show session & belief status",
    },
    SlashCommandSpec {
        name: "/version",
        aliases: &[],
        detail: "Show VIKRAM-OS version and workspace",
    },
    SlashCommandSpec {
        name: "/clear",
        aliases: &[],
        detail: "Clear current transcript view",
    },
    SlashCommandSpec {
        name: "/thinking",
        aliases: &["/reasoning"],
        detail: "Choose thinking on/off and reasoning effort",
    },
    SlashCommandSpec {
        name: "/new",
        aliases: &[],
        detail: "Open new session tab",
    },
    SlashCommandSpec {
        name: "/close",
        aliases: &[],
        detail: "Close current session tab",
    },
    SlashCommandSpec {
        name: "/reopen",
        aliases: &[],
        detail: "Reopen last closed session tab",
    },
    SlashCommandSpec {
        name: "/tabs",
        aliases: &[],
        detail: "Cycle to next session tab",
    },
    SlashCommandSpec {
        name: "/quit",
        aliases: &["/exit"],
        detail: "Exit Vikram TUI",
    },
];

fn resolve_slash_command(word: &str) -> Option<&'static SlashCommandSpec> {
    let word = word.trim();
    if !word.starts_with('/') {
        return None;
    }
    SLASH_COMMANDS.iter().find(|spec| {
        spec.name.eq_ignore_ascii_case(word)
            || spec
                .aliases
                .iter()
                .any(|alias| alias.eq_ignore_ascii_case(word))
    })
}

fn find_tui_custom_agent<'a>(
    agents: &'a [crate::TuiCustomAgent],
    name: &str,
) -> Option<&'a crate::TuiCustomAgent> {
    agents.iter().find(|agent| agent.name == name)
}

fn parse_tui_agent_model(agent: &crate::TuiCustomAgent) -> Option<CommandModelSelection> {
    agent
        .model
        .as_deref()
        .and_then(CommandModelSelection::parse_short)
}

/// Prepends a custom agent prompt to the expanded command text. The TUI has no
/// per-turn system-message op, so the agent instructions are carried inline with an
/// explicit delimiter matching the CLI chat composition.
fn compose_tui_agent_prompt(expanded: &str, agent: Option<&crate::TuiCustomAgent>) -> String {
    let Some(prompt) = agent
        .and_then(|agent| agent.prompt.as_deref())
        .map(str::trim)
        .filter(|prompt| !prompt.is_empty())
    else {
        return expanded.to_owned();
    };
    let name = agent.map(|agent| agent.name.as_str()).unwrap_or("agent");
    format!(
        "[Custom agent `{name}` instructions — prepended because Vikram has no per-turn system-prompt switch]\n{prompt}\n[End custom agent instructions]\n\n{expanded}"
    )
}

fn tui_agent_inline_limitations(agent: &crate::TuiCustomAgent) -> Vec<String> {
    let mut warnings = Vec::new();
    if !agent.tools.is_empty() {
        warnings.push(format!(
            "Custom agent `{}` defines tool toggles; inline TUI execution does not enforce per-agent tool allow/deny maps",
            agent.name
        ));
    }
    if agent.has_permission {
        warnings.push(format!(
            "Custom agent `{}` defines permissions; inline TUI execution does not enforce per-agent permission rules",
            agent.name
        ));
    }
    if agent.steps.is_some() {
        warnings.push(format!(
            "Custom agent `{}` defines steps; inline TUI turns do not apply a per-turn step budget (steps apply to subagent dispatch only)",
            agent.name
        ));
    }
    if agent.has_temperature {
        warnings.push(format!(
            "Custom agent `{}` defines sampling parameters; inline TUI execution does not apply per-agent temperature/top_p",
            agent.name
        ));
    }
    if agent.has_options {
        warnings.push(format!(
            "Custom agent `{}` defines options; inline TUI execution does not apply per-agent provider options",
            agent.name
        ));
    }
    warnings
}

/// Multiline prompt composer state with pasted-content chips and `@`/`/` autocomplete.
#[derive(Debug, Clone)]
pub struct PromptState {
    pub lines: Vec<String>,
    pub cursor_row: usize,
    pub cursor_col: usize,
    pub pasted_chips: Vec<(String, String)>,
    pub shell_mode: bool,
    pub autocomplete: Option<AutocompletePopup>,
    pub workspace_files: Vec<String>,
    pub skills: Vec<(String, String)>,
    pub custom_commands: Vec<crate::TuiCustomCommand>,
    pub history: Vec<String>,
    pub history_cursor: Option<usize>,
}

impl PromptState {
    /// Create a fresh composer indexed against `workspace_root`.
    pub fn new(workspace_root: &Path) -> Self {
        Self::new_with_skills(workspace_root, Vec::new())
    }

    /// Create a fresh composer indexed against `workspace_root` with discovered skills for `@`.
    pub fn new_with_skills(workspace_root: &Path, skills: Vec<(String, String)>) -> Self {
        Self {
            lines: vec![String::new()],
            cursor_row: 0,
            cursor_col: 0,
            pasted_chips: Vec::new(),
            shell_mode: false,
            autocomplete: None,
            workspace_files: collect_workspace_files(workspace_root, 2000),
            skills,
            custom_commands: Vec::new(),
            history: Vec::new(),
            history_cursor: None,
        }
    }

    /// Recall the previous sent prompt from history.
    pub fn history_up(&mut self) {
        if self.history.is_empty() {
            return;
        }
        let next_idx = match self.history_cursor {
            Some(idx) => idx.saturating_sub(1),
            None => self.history.len() - 1,
        };
        self.history_cursor = Some(next_idx);
        let text = self.history[next_idx].clone();
        self.set_text(&text);
    }

    /// Recall the next sent prompt from history, or clear when past the newest entry.
    pub fn history_down(&mut self) {
        let Some(idx) = self.history_cursor else {
            return;
        };
        if idx + 1 >= self.history.len() {
            self.history_cursor = None;
            self.set_text("");
        } else {
            let next_idx = idx + 1;
            self.history_cursor = Some(next_idx);
            let text = self.history[next_idx].clone();
            self.set_text(&text);
        }
    }

    fn set_text(&mut self, text: &str) {
        self.lines = text.split('\n').map(str::to_owned).collect();
        if self.lines.is_empty() {
            self.lines.push(String::new());
        }
        self.cursor_row = self.lines.len() - 1;
        self.cursor_col = self.lines[self.cursor_row].chars().count();
        self.autocomplete = None;
    }

    /// Re-index workspace files under `workspace_root` (useful when files are added).
    pub fn reload_workspace_files(&mut self, workspace_root: &Path) {
        self.workspace_files = collect_workspace_files(workspace_root, 2000);
    }

    /// Update the composer's workspace root and refresh indexed files & autocomplete.
    pub fn set_workspace_root(&mut self, workspace_root: &Path) {
        self.reload_workspace_files(workspace_root);
        self.refresh_autocomplete();
    }

    /// Returns true if no text and no pasted chips are buffered.
    pub fn is_empty(&self) -> bool {
        self.lines.len() == 1 && self.lines[0].is_empty() && self.pasted_chips.is_empty()
    }

    /// Returns true when composer contains a single line.
    pub fn is_single_line(&self) -> bool {
        self.lines.len() == 1
    }

    /// Reset the composer input buffer (prompt text, chips, cursor, shell mode).
    pub fn clear(&mut self) {
        self.lines = vec![String::new()];
        self.cursor_row = 0;
        self.cursor_col = 0;
        self.pasted_chips.clear();
        self.shell_mode = false;
        self.autocomplete = None;
        self.history_cursor = None;
    }

    /// Insert a string at the cursor position without leaving the autocomplete popup open.
    pub fn insert_text_str(&mut self, text: &str) {
        for c in text.chars() {
            if c == '\n' {
                self.insert_newline();
            } else {
                self.insert_char(c);
            }
        }
        self.autocomplete = None;
    }

    /// Insert a single character at the cursor position.
    pub fn insert_char(&mut self, c: char) {
        let line = &mut self.lines[self.cursor_row];
        let byte_idx = char_to_byte_idx(line, self.cursor_col);
        line.insert(byte_idx, c);
        self.cursor_col += 1;
        self.refresh_autocomplete();
    }

    /// Split the current line at cursor into a new line.
    pub fn insert_newline(&mut self) {
        let line = &mut self.lines[self.cursor_row];
        let byte_idx = char_to_byte_idx(line, self.cursor_col);
        let tail = line.split_off(byte_idx);
        self.cursor_row += 1;
        self.cursor_col = 0;
        self.lines.insert(self.cursor_row, tail);
        self.autocomplete = None;
    }

    /// Delete one character before the cursor, joining lines at column 0.
    pub fn backspace(&mut self) {
        if self.cursor_col > 0 {
            let line = &mut self.lines[self.cursor_row];
            let end_byte = char_to_byte_idx(line, self.cursor_col);
            let start_byte = char_to_byte_idx(line, self.cursor_col - 1);
            line.replace_range(start_byte..end_byte, "");
            self.cursor_col -= 1;
            self.refresh_autocomplete();
        } else if self.cursor_row > 0 {
            let removed = self.lines.remove(self.cursor_row);
            self.cursor_row -= 1;
            let prev_len = self.lines[self.cursor_row].chars().count();
            self.lines[self.cursor_row].push_str(&removed);
            self.cursor_col = prev_len;
            self.refresh_autocomplete();
        } else if !self.pasted_chips.is_empty() && self.lines[0].is_empty() {
            self.pasted_chips.pop();
        }
    }

    /// Delete the character under the cursor.
    pub fn delete(&mut self) {
        let line_chars = self.lines[self.cursor_row].chars().count();
        if self.cursor_col < line_chars {
            let line = &mut self.lines[self.cursor_row];
            let start_byte = char_to_byte_idx(line, self.cursor_col);
            let end_byte = char_to_byte_idx(line, self.cursor_col + 1);
            line.replace_range(start_byte..end_byte, "");
            self.refresh_autocomplete();
        } else if self.cursor_row + 1 < self.lines.len() {
            let next = self.lines.remove(self.cursor_row + 1);
            self.lines[self.cursor_row].push_str(&next);
            self.refresh_autocomplete();
        }
    }

    pub fn move_left(&mut self) {
        if self.cursor_col > 0 {
            self.cursor_col -= 1;
        } else if self.cursor_row > 0 {
            self.cursor_row -= 1;
            self.cursor_col = self.lines[self.cursor_row].chars().count();
        }
        self.refresh_autocomplete();
    }

    pub fn move_right(&mut self) {
        let len = self.lines[self.cursor_row].chars().count();
        if self.cursor_col < len {
            self.cursor_col += 1;
        } else if self.cursor_row + 1 < self.lines.len() {
            self.cursor_row += 1;
            self.cursor_col = 0;
        }
        self.refresh_autocomplete();
    }

    pub fn move_up(&mut self) {
        if self.cursor_row > 0 {
            self.cursor_row -= 1;
            let len = self.lines[self.cursor_row].chars().count();
            self.cursor_col = self.cursor_col.min(len);
        }
    }

    pub fn move_down(&mut self) {
        if self.cursor_row + 1 < self.lines.len() {
            self.cursor_row += 1;
            let len = self.lines[self.cursor_row].chars().count();
            self.cursor_col = self.cursor_col.min(len);
        }
    }

    pub fn move_home(&mut self) {
        self.cursor_col = 0;
        self.refresh_autocomplete();
    }

    pub fn move_end(&mut self) {
        self.cursor_col = self.lines[self.cursor_row].chars().count();
        self.refresh_autocomplete();
    }

    /// Delete from the start of the current line up to the cursor (`Ctrl+U`).
    pub fn kill_to_line_start(&mut self) {
        if self.cursor_col > 0 {
            let line = &mut self.lines[self.cursor_row];
            let byte_idx = char_to_byte_idx(line, self.cursor_col);
            line.drain(..byte_idx);
            self.cursor_col = 0;
            self.refresh_autocomplete();
        }
    }

    /// Delete from the cursor to the end of the current line (`Ctrl+K`).
    pub fn kill_to_line_end(&mut self) {
        let line = &mut self.lines[self.cursor_row];
        let byte_idx = char_to_byte_idx(line, self.cursor_col);
        if byte_idx < line.len() {
            line.truncate(byte_idx);
            self.refresh_autocomplete();
        }
    }

    /// Delete one word backward from the cursor, joining lines at column 0 (`Alt+Backspace`).
    pub fn delete_word_back(&mut self) {
        if self.cursor_col > 0 {
            let line = &mut self.lines[self.cursor_row];
            let new_col = word_left_col(line, self.cursor_col);
            let start_byte = char_to_byte_idx(line, new_col);
            let end_byte = char_to_byte_idx(line, self.cursor_col);
            line.replace_range(start_byte..end_byte, "");
            self.cursor_col = new_col;
            self.refresh_autocomplete();
        } else if self.cursor_row > 0 {
            let removed = self.lines.remove(self.cursor_row);
            self.cursor_row -= 1;
            let prev_len = self.lines[self.cursor_row].chars().count();
            self.lines[self.cursor_row].push_str(&removed);
            self.cursor_col = prev_len;
            self.refresh_autocomplete();
        }
    }

    /// Move cursor one word left (`Alt+Left`).
    pub fn move_word_left(&mut self) {
        if self.cursor_col > 0 {
            self.cursor_col = word_left_col(&self.lines[self.cursor_row], self.cursor_col);
        } else if self.cursor_row > 0 {
            self.cursor_row -= 1;
            self.cursor_col = self.lines[self.cursor_row].chars().count();
        }
        self.refresh_autocomplete();
    }

    /// Move cursor one word right (`Alt+Right`).
    pub fn move_word_right(&mut self) {
        let len = self.lines[self.cursor_row].chars().count();
        if self.cursor_col < len {
            self.cursor_col = word_right_col(&self.lines[self.cursor_row], self.cursor_col);
        } else if self.cursor_row + 1 < self.lines.len() {
            self.cursor_row += 1;
            self.cursor_col = 0;
        }
        self.refresh_autocomplete();
    }

    /// Handle bracketed paste: large or multi-line pastes become a `[Pasted ~N lines]` chip.
    pub fn handle_paste(&mut self, text: &str) {
        let normalized = text.replace("\r\n", "\n");
        let line_count = normalized.lines().count().max(1);
        if line_count > 2 || normalized.contains('\n') || normalized.chars().count() > 200 {
            let label = format!("[Pasted ~{line_count} lines]");
            self.pasted_chips.push((label, normalized));
        } else {
            for ch in normalized.chars() {
                self.insert_char(ch);
            }
        }
    }

    /// Recompute `@file` or `/command` autocomplete candidates for the current cursor.
    pub fn refresh_autocomplete(&mut self) {
        let line = &self.lines[self.cursor_row];
        let before_cursor: String = line.chars().take(self.cursor_col).collect();

        // `/command` only on line 0 when starting with `/` and not in shell mode.
        if self.cursor_row == 0
            && !self.shell_mode
            && before_cursor.starts_with('/')
            && !before_cursor.contains(char::is_whitespace)
        {
            let query = &before_cursor[1..];
            let mut scored: Vec<(i32, AutocompleteItem)> = SLASH_COMMANDS
                .iter()
                .filter_map(|cmd| {
                    let target = &cmd.name[1..];
                    fuzzy_score(query, target).map(|score| {
                        (
                            score,
                            AutocompleteItem {
                                label: cmd.name.to_string(),
                                detail: cmd.detail.to_string(),
                                insert_text: cmd.name.to_string(),
                            },
                        )
                    })
                })
                .collect();
            for custom in &self.custom_commands {
                let clean = custom.name.trim_start_matches('/');
                if clean.is_empty() {
                    continue;
                }
                let slash_name = format!("/{clean}");
                if scored.iter().any(|(_, item)| item.label == slash_name) {
                    continue;
                }
                if let Some(score) = fuzzy_score(query, clean) {
                    let detail = if custom.description.trim().is_empty() {
                        "custom command".to_string()
                    } else {
                        custom.description.clone()
                    };
                    scored.push((
                        score,
                        AutocompleteItem {
                            label: slash_name.clone(),
                            detail,
                            insert_text: slash_name,
                        },
                    ));
                }
            }
            scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.label.cmp(&b.1.label)));
            let items: Vec<AutocompleteItem> = scored.into_iter().map(|(_, i)| i).collect();
            self.autocomplete = Some(AutocompletePopup {
                kind: AutocompleteKind::Command,
                query: query.to_string(),
                trigger_row: 0,
                trigger_col: 0,
                items,
                selected: 0,
            });
            return;
        }

        // `@file` and `@skill:` trigger: look backward for `@` bounded by start-of-line or whitespace.
        let chars: Vec<char> = before_cursor.chars().collect();
        let mut at_idx = None;
        for idx in (0..chars.len()).rev() {
            let ch = chars[idx];
            if ch.is_whitespace() {
                break;
            }
            if ch == '@' {
                if idx == 0 || chars[idx - 1].is_whitespace() {
                    at_idx = Some(idx);
                }
                break;
            }
        }

        if let Some(trigger_col) = at_idx {
            let query: String = chars[trigger_col + 1..].iter().collect();
            let mut scored: Vec<(i32, AutocompleteItem)> = self
                .workspace_files
                .iter()
                .filter_map(|path| {
                    fuzzy_score(&query, path).map(|score| {
                        (
                            score,
                            AutocompleteItem {
                                label: format!("@{path}"),
                                detail: "file".to_string(),
                                insert_text: format!("@{path} "),
                            },
                        )
                    })
                })
                .collect();
            for (skill_name, desc) in &self.skills {
                let target = format!("skill:{skill_name}");
                if let Some(score) =
                    fuzzy_score(&query, &target).or_else(|| fuzzy_score(&query, skill_name))
                {
                    let detail = if desc.trim().is_empty() {
                        "skill".to_string()
                    } else {
                        format!("skill · {}", desc.trim())
                    };
                    scored.push((
                        score + 5,
                        AutocompleteItem {
                            label: format!("@skill:{skill_name}"),
                            detail,
                            insert_text: format!("@skill:{skill_name} "),
                        },
                    ));
                }
            }
            scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.label.cmp(&b.1.label)));
            scored.truncate(12);
            let items: Vec<AutocompleteItem> = scored.into_iter().map(|(_, i)| i).collect();
            self.autocomplete = Some(AutocompletePopup {
                kind: AutocompleteKind::File,
                query,
                trigger_row: self.cursor_row,
                trigger_col,
                items,
                selected: 0,
            });
            return;
        }

        self.autocomplete = None;
    }

    /// Insert the currently selected autocomplete item into the composer.
    pub fn accept_autocomplete(&mut self) -> Option<AutocompleteKind> {
        let has_item = self
            .autocomplete
            .as_ref()
            .and_then(|p| p.items.get(p.selected))
            .is_some();
        if !has_item {
            return None;
        }
        let popup = self.autocomplete.take()?;
        let item = popup.items.get(popup.selected)?.clone();
        let line = &mut self.lines[popup.trigger_row];
        let start_byte = char_to_byte_idx(line, popup.trigger_col);
        let end_byte = char_to_byte_idx(line, self.cursor_col);
        line.replace_range(start_byte..end_byte, &item.insert_text);
        self.cursor_row = popup.trigger_row;
        self.cursor_col = popup.trigger_col + item.insert_text.chars().count();
        Some(popup.kind)
    }

    /// Clear composer and return `(combined_text, chip_labels)`.
    pub fn take_submission(&mut self) -> Option<(String, Vec<String>)> {
        if self.is_empty() {
            return None;
        }
        let raw_text = self.lines.join("\n");
        let trimmed = raw_text.trim();
        let mut parts = Vec::new();
        let mut chip_labels = Vec::new();
        for (label, content) in self.pasted_chips.drain(..) {
            chip_labels.push(label);
            parts.push(content);
        }
        if !trimmed.is_empty() {
            let body = if self.shell_mode {
                format!("!{trimmed}")
            } else {
                trimmed.to_string()
            };
            if self.history.last().map(String::as_str) != Some(body.as_str()) {
                self.history.push(body.clone());
                if self.history.len() > 200 {
                    self.history.remove(0);
                }
            }
            self.history_cursor = None;
            parts.push(body);
        } else {
            self.history_cursor = None;
        }
        self.lines = vec![String::new()];
        self.cursor_row = 0;
        self.cursor_col = 0;
        self.shell_mode = false;
        self.autocomplete = None;

        if parts.is_empty() {
            None
        } else {
            Some((parts.join("\n\n"), chip_labels))
        }
    }
}

/// Inline approval prompt replacing the composer on `EventMsg::ApprovalRequested`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InlinePermissionState {
    pub request_id: String,
    pub tool: String,
    pub preview: String,
    /// `0` = Allow once, `1` = Allow session, `2` = Reject, `3` = Always allow.
    pub selected_pill: usize,
    /// When `Some`, user is typing a rejection reason before submitting `Deny`.
    pub reject_reason: Option<String>,
}

/// Queued `/approvals` store operation executed in the main event loop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PendingApprovalsOp {
    List,
    Clear,
    Revoke(String),
}

/// Summary row for a background process managed by the `/tasks` dialog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TuiTaskItem {
    pub id: String,
    pub command: String,
    pub running: bool,
    pub exit_code: Option<i32>,
}

/// Queued background process operation executed by `TuiTaskProvider` in the main event loop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PendingTaskOp {
    ListAndOpen,
    Refresh,
    Kill(String),
    InspectTail(String),
}

/// Queued read-only doctor load executed by `TuiDoctorProvider` in the main event loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PendingDoctorOp {
    Load,
}

/// Queued read-only inspector load executed by `TuiRuntimeInspectorProvider` in the main event loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PendingRuntimeInspectorOp {
    Load,
}

/// Message shown in the doctor panel when no check results are available yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DoctorPanelNote {
    Loading,
    Unavailable(String),
}

/// Message shown in the inspector panel when no runtime snapshot is available yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RuntimeInspectorNote {
    Loading,
    Unavailable(String),
}

/// Recorded pre-mutation file snapshot entry displayed in the `/undo` checkpoint picker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TuiCheckpointItem {
    pub id: String,
    pub action: String,
    pub path: String,
    pub byte_len: u64,
    pub existed_before: bool,
    pub cas_uri: Option<String>,
    pub created_ms: u64,
}

/// Queue panel input mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueueDialogMode {
    List,
    Add,
    Edit,
}

/// Action performed when confirming a row in [`ActionPalette`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PaletteAction {
    Close,
    InsertPrompt(String),
    ShowNotice(String),
    RevokeApproval(String),
    SetAutoCompact {
        enabled: bool,
        threshold_tokens: Option<usize>,
    },
}

/// One selectable row inside [`ActionPalette`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActionPaletteItem {
    pub label: String,
    pub detail: String,
    pub action: PaletteAction,
}

/// Generic searchable action palette used by list/inspect slash commands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActionPalette {
    pub title: String,
    pub hint: String,
    pub items: Vec<ActionPaletteItem>,
    pub selected: usize,
    pub query: String,
    pub filterable: bool,
    pub empty: String,
}

/// Input wizard stage for the `/bot` manager palette.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BotManagerMode {
    List,
    CreateName,
    CreateRole,
    Rename,
    EditRole,
    ConfirmDelete,
}

/// Interactive `/bot` manager palette state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BotManagerState {
    pub selected: usize,
    pub mode: BotManagerMode,
    pub input: String,
    pub target: Option<String>,
    pub draft_name: Option<String>,
    pub error: Option<String>,
}

/// Input wizard stage for the `/hive` manager palette.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HiveManagerMode {
    List,
    CreateName,
    CreateDescription,
    CreateMembers,
    Rename,
    EditDescription,
    ConfirmDelete,
}

/// Interactive `/hive` manager palette state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HiveManagerState {
    pub selected: usize,
    pub mode: HiveManagerMode,
    pub input: String,
    pub target_id: Option<String>,
    pub target_name: Option<String>,
    pub draft_name: Option<String>,
    pub draft_description: String,
    pub error: Option<String>,
}

/// Centered modal selection dialog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DialogState {
    ActionPalette(ActionPalette),
    BotManager(BotManagerState),
    HiveManager(HiveManagerState),
    CommandPalette {
        query: String,
        selected: usize,
    },
    ThemePicker {
        selected: usize,
    },
    PermissionPicker {
        selected: usize,
    },
    ReasoningPicker {
        selected: usize,
    },
    SessionPicker {
        query: String,
        selected: usize,
    },
    ProviderPicker {
        query: String,
        selected: usize,
        /// `true` for `/connect` (collect API keys), `false` for `/provider` switching.
        connect: bool,
    },
    ModelPicker {
        /// Provider whose models are listed; used as the switch target on Enter.
        provider_id: String,
        query: String,
        selected: usize,
        models: Vec<String>,
        /// `Some` while the model list is loading or when the fetch failed.
        note: Option<String>,
    },
    ApiKeyInput {
        provider_id: String,
        provider_name: String,
        env_name: String,
        input: String,
        error: Option<String>,
        /// Connect picker state to restore on Esc.
        back_query: String,
        back_selected: usize,
    },
    DiffViewer {
        title: String,
        lines: Vec<String>,
        scroll: usize,
    },
    LiveViewportModal {
        title: String,
        subtitle: String,
        image_path: Option<String>,
    },
    CheckpointPicker {
        items: Vec<TuiCheckpointItem>,
        selected: usize,
    },
    HiveChat {
        hive_id: String,
        hive_name: String,
        description: String,
        members: Vec<(String, String)>,
        messages: Vec<crate::TuiHiveMessage>,
        input: String,
        scroll: usize,
    },
    AskUser {
        request_id: String,
        question: String,
        choices: Vec<String>,
        selected: usize,
        input: String,
    },
    TaskManager {
        items: Vec<TuiTaskItem>,
        selected: usize,
    },
    DoctorPanel {
        checks: Vec<crate::TuiDoctorCheck>,
        note: Option<DoctorPanelNote>,
        scroll: usize,
    },
    RuntimeInspector {
        entries: Vec<crate::TuiRuntimeInspectorEntry>,
        note: Option<RuntimeInspectorNote>,
        scroll: usize,
    },
    Queue {
        selected: usize,
        mode: QueueDialogMode,
        input: String,
    },
}

/// Command palette action descriptor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaletteCommand {
    BotsManager,
    HivesManager,
    SkillsList,
    PluginsList,
    McpList,
    CronList,
    Compact,
    ThemePicker,
    PermissionPicker,
    ReasoningPicker,
    SessionPicker,
    ProviderPicker,
    DiffViewer,
    LiveViewport,
    CheckpointPicker,
    UsageSummary,
    TicketsList,
    MemoryInspect,
    ApprovalsList,
    TaskManager,
    DoctorPanel,
    RuntimeInspector,
    ToggleSidebar,
    ToggleThinking,
    CopyLastResponse,
    PasteClipboard,
    MoveToBackground,
    ExportTranscript,
    ModelInfo,
    NewSession,
    CloseTab,
    ReopenTab,
    NextTab,
    PrevTab,
    Quit,
}

impl PaletteCommand {
    pub fn all() -> &'static [PaletteCommand] {
        &[
            PaletteCommand::BotsManager,
            PaletteCommand::HivesManager,
            PaletteCommand::SkillsList,
            PaletteCommand::PluginsList,
            PaletteCommand::McpList,
            PaletteCommand::CronList,
            PaletteCommand::Compact,
            PaletteCommand::ThemePicker,
            PaletteCommand::PermissionPicker,
            PaletteCommand::ReasoningPicker,
            PaletteCommand::SessionPicker,
            PaletteCommand::ProviderPicker,
            PaletteCommand::DiffViewer,
            PaletteCommand::LiveViewport,
            PaletteCommand::CheckpointPicker,
            PaletteCommand::UsageSummary,
            PaletteCommand::TicketsList,
            PaletteCommand::MemoryInspect,
            PaletteCommand::ApprovalsList,
            PaletteCommand::TaskManager,
            PaletteCommand::DoctorPanel,
            PaletteCommand::RuntimeInspector,
            PaletteCommand::ToggleSidebar,
            PaletteCommand::ToggleThinking,
            PaletteCommand::CopyLastResponse,
            PaletteCommand::PasteClipboard,
            PaletteCommand::MoveToBackground,
            PaletteCommand::ExportTranscript,
            PaletteCommand::ModelInfo,
            PaletteCommand::NewSession,
            PaletteCommand::CloseTab,
            PaletteCommand::ReopenTab,
            PaletteCommand::NextTab,
            PaletteCommand::PrevTab,
            PaletteCommand::Quit,
        ]
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::BotsManager => "Manage specialist bots",
            Self::HivesManager => "Manage collaborative hives",
            Self::SkillsList => "Browse skills",
            Self::PluginsList => "Browse verified plugins",
            Self::McpList => "Inspect MCP servers",
            Self::CronList => "Inspect cron jobs",
            Self::Compact => "Compact context",
            Self::ThemePicker => "Switch theme",
            Self::PermissionPicker => "Switch permission posture",
            Self::ReasoningPicker => "Choose thinking / effort",
            Self::SessionPicker => "Resume past session",
            Self::ProviderPicker => "Switch provider / model",
            Self::DiffViewer => "View workspace git diff",
            Self::LiveViewport => "Zoom live viewport / image viewer",
            Self::CheckpointPicker => "Restore file checkpoint",
            Self::UsageSummary => "Show token usage summary",
            Self::TicketsList => "List workspace tickets",
            Self::MemoryInspect => "Inspect workspace memory",
            Self::ApprovalsList => "List permanent tool approvals",
            Self::TaskManager => "Manage background tasks",
            Self::DoctorPanel => "Check runtime health",
            Self::RuntimeInspector => "Inspect runtime surfaces",
            Self::ToggleSidebar => "Toggle sidebar",
            Self::ToggleThinking => "Toggle thinking blocks",
            Self::CopyLastResponse => "Copy last response",
            Self::PasteClipboard => "Paste from clipboard",
            Self::MoveToBackground => "Move running task to background",
            Self::ExportTranscript => "Export transcript to Markdown",
            Self::ModelInfo => "Show model & provider info",
            Self::NewSession => "New session tab",
            Self::CloseTab => "Close current tab",
            Self::ReopenTab => "Reopen closed tab",
            Self::NextTab => "Next session tab",
            Self::PrevTab => "Previous session tab",
            Self::Quit => "Quit",
        }
    }

    pub fn shortcut(self) -> &'static str {
        match self {
            Self::BotsManager => "/bot",
            Self::HivesManager => "/hive",
            Self::SkillsList => "/skills",
            Self::PluginsList => "/plugins",
            Self::McpList => "/mcp",
            Self::CronList => "/cron",
            Self::Compact => "<leader>c",
            Self::ThemePicker => "<leader>t",
            Self::PermissionPicker => "/permissions",
            Self::ReasoningPicker => "/thinking",
            Self::SessionPicker => "<leader>s",
            Self::ProviderPicker => "<leader>p",
            Self::DiffViewer => "/diff",
            Self::LiveViewport => "ctrl+l",
            Self::CheckpointPicker => "/undo",
            Self::UsageSummary => "/usage",
            Self::TicketsList => "/tickets",
            Self::MemoryInspect => "/memory",
            Self::ApprovalsList => "/approvals",
            Self::TaskManager => "/tasks",
            Self::DoctorPanel => "/doctor",
            Self::RuntimeInspector => "/inspect",
            Self::ToggleSidebar => "<leader>b",
            Self::ToggleThinking => "ctrl+o",
            Self::CopyLastResponse => "<leader>y",
            Self::PasteClipboard => "ctrl+v",
            Self::MoveToBackground => "ctrl+b",
            Self::ExportTranscript => "/export",
            Self::ModelInfo => "<leader>m",
            Self::NewSession => "ctrl+t",
            Self::CloseTab => "ctrl+w,<leader>w",
            Self::ReopenTab => "ctrl+shift+t,<leader>u",
            Self::NextTab => "ctrl+tab,alt+down,alt+]",
            Self::PrevTab => "ctrl+shift+tab,alt+up,alt+[",
            Self::Quit => "<leader>q",
        }
    }
}

/// Unread completion status for an inactive session tab.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TabUnread {
    Done,
    Error,
}

/// Unified target entity represented by a workspace tab.
#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum WorkspaceEntity {
    Session { id: String },
    Agent { id: String },
    Bot { id: String },
    Hive { id: String },
}

impl WorkspaceEntity {
    /// Canonical initial `KernelStore` session identifier for this workspace entity.
    pub fn session_id(&self) -> String {
        match self {
            Self::Session { id } | Self::Agent { id } => id.clone(),
            Self::Bot { id } => format!("bot-chat-{id}"),
            Self::Hive { id } => format!("hive-chat-{id}"),
        }
    }

    /// Returns `true` when this entity supports multiple sub-sessions via `/new` and `/sessions`.
    pub fn is_bot_or_hive(&self) -> bool {
        matches!(self, Self::Bot { .. } | Self::Hive { .. })
    }

    /// Returns `true` if `sid` belongs to this Bot or Hive entity (`<base>` or `<base>--<n>`).
    pub fn matches_session_id(&self, sid: &str) -> bool {
        match self {
            Self::Bot { .. } | Self::Hive { .. } => {
                let base = self.session_id();
                sid == base || sid.starts_with(&format!("{base}--"))
            }
            Self::Session { id } | Self::Agent { id } => sid == id,
        }
    }

    /// Blackboard message space (`hive_msgs:<id>` or `hive_msgs:<id>--<n>`) for Hive sessions.
    pub fn hive_msgs_space(&self, session_id: &str) -> Option<String> {
        let Self::Hive { id } = self else {
            return None;
        };
        let base = self.session_id();
        if let Some(suffix) = session_id.strip_prefix(&format!("{base}--"))
            && !suffix.is_empty()
        {
            return Some(format!("hive_msgs:{id}--{suffix}"));
        }
        Some(format!("hive_msgs:{id}"))
    }
}

/// Cached per-session transcript state for switching between sessions inside a Bot/Hive tab.
#[derive(Debug, Clone, Default)]
pub struct EntitySessionCache {
    pub transcript: Vec<TranscriptRow>,
    pub usage: TokenUsage,
    pub last_hydrated_seq: u64,
    pub active_step: u32,
    pub steps: u32,
}

/// Isolated state for one session tab in the OpenCode v2 tab strip.
#[derive(Debug, Clone)]
pub struct SessionTabState {
    pub entity: WorkspaceEntity,
    pub session_id: String,
    pub title: String,
    pub route: Route,
    pub transcript: Vec<TranscriptRow>,
    pub pending_approval: Option<InlinePermissionState>,
    pub usage: TokenUsage,
    pub is_running: bool,
    pub active_step: u32,
    /// Total `StepStarted` events observed across this tab's session lifetime.
    pub steps: u32,
    pub scroll_from_bottom: usize,
    pub current_epoch: u64,
    pub unread: Option<TabUnread>,
    pub entity_removed: bool,
    pub last_hydrated_seq: u64,
    pub backgrounded: bool,
    pub queued_messages: Vec<String>,
}

/// Snapshot of a closed tab kept on the recently-closed stack for `/reopen`.
pub type TabSnapshot = SessionTabState;

/// Computed screen coordinates and display text for a tab pill.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TabPillLayout {
    pub x_start: u16,
    pub x_end: u16,
    pub close_x_start: u16,
    pub close_x_end: u16,
    pub tab_index: usize,
    pub indicator: String,
    pub title: String,
}

/// Computed layout for the top session tab bar (shared between render & mouse hit testing).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TabBarLayout {
    pub pills: Vec<TabPillLayout>,
    pub plus_x_start: Option<u16>,
    pub plus_x_end: Option<u16>,
    pub overflow_before: usize,
    pub overflow_after: usize,
    pub before_x_start: Option<u16>,
    pub before_x_end: Option<u16>,
    pub after_x_start: Option<u16>,
    pub after_x_end: Option<u16>,
}

const TAB_BAR_GAP: usize = 1;
const TAB_BAR_PLUS_WIDTH: usize = 3;
const TAB_TITLE_MIN_WIDTH: usize = 6;
const TAB_TITLE_MAX_WIDTH: usize = 22;

fn tab_indicator(state: &TuiState, idx: usize, tab: &SessionTabState) -> String {
    let is_active = idx == state.active_tab;
    let is_running = if is_active {
        state.is_running
    } else {
        tab.is_running
    };
    let has_approval = if is_active {
        state.pending_approval.is_some()
    } else {
        tab.pending_approval.is_some()
    };
    let unread = if is_active { None } else { tab.unread };
    if has_approval {
        "!".to_string()
    } else if is_running {
        ClaudeSpinner::frame_for_tick(state.tick_count, true, state.reduced_motion)
            .unwrap_or("✳")
            .to_string()
    } else if unread.is_some() {
        "•".to_string()
    } else {
        match &tab.entity {
            WorkspaceEntity::Session { .. } => (idx + 1).to_string(),
            WorkspaceEntity::Agent { .. } => "◇".to_string(),
            WorkspaceEntity::Bot { .. } => "⚙".to_string(),
            WorkspaceEntity::Hive { .. } => "⬡".to_string(),
        }
    }
}

fn tab_pill_width(indicator: &str, title: &str) -> usize {
    1 + indicator.width() + 1 + title.width() + 2 + 1
}

fn overflow_marker_width(hidden: usize) -> usize {
    hidden.to_string().len() + 1
}

struct TabBarWindow {
    start: usize,
    end: usize,
    title_width: usize,
    with_plus: bool,
}

fn tab_bar_window_width(state: &TuiState, indicators: &[String], window: &TabBarWindow) -> usize {
    let total_tabs = state.tabs.len();
    let mut elements = 0usize;
    let mut widths = 0usize;
    if window.start > 0 {
        elements += 1;
        widths += overflow_marker_width(window.start);
    }
    for idx in window.start..window.end {
        let title = truncate_tab_title(&state.tabs[idx].title, window.title_width);
        elements += 1;
        widths += tab_pill_width(&indicators[idx], &title);
    }
    if window.end < total_tabs {
        elements += 1;
        widths += overflow_marker_width(total_tabs - window.end);
    }
    if window.with_plus {
        elements += 1;
        widths += TAB_BAR_PLUS_WIDTH;
    }
    if elements == 0 {
        return 0;
    }
    1 + widths + TAB_BAR_GAP * (elements - 1)
}

fn window_fits(
    state: &TuiState,
    indicators: &[String],
    window: &TabBarWindow,
    total_width: usize,
) -> bool {
    tab_bar_window_width(state, indicators, window) <= total_width
}

/// Computes pixel-exact pill geometry for the top tab bar given `total_width`.
///
/// Follows OpenCode's adaptive tab strip: when not all tabs fit, the visible
/// window always contains the active tab, hidden tabs on either side are
/// represented by `‹N` / `N›` markers, and the ` + ` button stays reachable.
pub fn compute_tab_bar_layout(state: &TuiState, total_width: u16) -> TabBarLayout {
    let total_tabs = state.tabs.len();
    let width_limit = total_width as usize;
    let indicators: Vec<String> = state
        .tabs
        .iter()
        .enumerate()
        .map(|(idx, tab)| tab_indicator(state, idx, tab))
        .collect();

    let plus_fits = width_limit > TAB_BAR_PLUS_WIDTH;
    let mut chosen: Option<TabBarWindow> = None;

    if total_tabs > 0 {
        for title_width in (TAB_TITLE_MIN_WIDTH..=TAB_TITLE_MAX_WIDTH).rev() {
            let candidate = TabBarWindow {
                start: 0,
                end: total_tabs,
                title_width,
                with_plus: plus_fits,
            };
            if window_fits(state, &indicators, &candidate, width_limit) {
                chosen = Some(candidate);
                break;
            }
        }
    }

    if chosen.is_none() && total_tabs > 0 {
        let active = state.active_tab.min(total_tabs - 1);
        'outer: for visible in (1..=total_tabs).rev() {
            let min_start = active.saturating_sub(visible - 1);
            let max_start = active.min(total_tabs - visible);
            let mut starts: Vec<usize> = (min_start..=max_start).collect();
            starts.sort_by_key(|&start| {
                let center = start + (visible - 1) / 2;
                (center.abs_diff(active), start)
            });
            for start in starts {
                let mut candidate = TabBarWindow {
                    start,
                    end: start + visible,
                    title_width: TAB_TITLE_MIN_WIDTH,
                    with_plus: plus_fits,
                };
                if !window_fits(state, &indicators, &candidate, width_limit) {
                    continue;
                }
                for title_width in (TAB_TITLE_MIN_WIDTH + 1)..=TAB_TITLE_MAX_WIDTH {
                    let wider = TabBarWindow {
                        title_width,
                        ..candidate
                    };
                    if !window_fits(state, &indicators, &wider, width_limit) {
                        break;
                    }
                    candidate = wider;
                }
                chosen = Some(candidate);
                break 'outer;
            }
        }
    }

    let Some(window) = chosen else {
        if total_tabs == 0 {
            let (plus_x_start, plus_x_end) = if plus_fits {
                (Some(1), Some(1 + TAB_BAR_PLUS_WIDTH as u16))
            } else {
                (None, None)
            };
            return TabBarLayout {
                pills: Vec::new(),
                plus_x_start,
                plus_x_end,
                overflow_before: 0,
                overflow_after: 0,
                before_x_start: None,
                before_x_end: None,
                after_x_start: None,
                after_x_end: None,
            };
        }
        let active = state.active_tab.min(total_tabs - 1);
        return build_tab_bar_layout(
            state,
            &indicators,
            TabBarWindow {
                start: active,
                end: active + 1,
                title_width: 1,
                with_plus: false,
            },
        );
    };

    build_tab_bar_layout(state, &indicators, window)
}

fn build_tab_bar_layout(
    state: &TuiState,
    indicators: &[String],
    window: TabBarWindow,
) -> TabBarLayout {
    let total_tabs = state.tabs.len();
    let mut pills = Vec::new();
    let mut x = 1usize;

    let mut place = |width: usize| -> (usize, usize) {
        let start = x;
        let end = x + width;
        x = end + TAB_BAR_GAP;
        (start, end)
    };

    let mut before_x_start = None;
    let mut before_x_end = None;
    if window.start > 0 {
        let (s, e) = place(overflow_marker_width(window.start));
        before_x_start = Some(s as u16);
        before_x_end = Some(e as u16);
    }

    for idx in window.start..window.end {
        let title = truncate_tab_title(&state.tabs[idx].title, window.title_width);
        let pill_w = tab_pill_width(&indicators[idx], &title);
        let (start, end) = place(pill_w);
        pills.push(TabPillLayout {
            x_start: start as u16,
            x_end: end as u16,
            close_x_start: (end.saturating_sub(2)) as u16,
            close_x_end: end as u16,
            tab_index: idx,
            indicator: indicators[idx].clone(),
            title,
        });
    }

    let mut after_x_start = None;
    let mut after_x_end = None;
    let overflow_after = total_tabs.saturating_sub(window.end);
    if overflow_after > 0 {
        let (s, e) = place(overflow_marker_width(overflow_after));
        after_x_start = Some(s as u16);
        after_x_end = Some(e as u16);
    }

    let (plus_x_start, plus_x_end) = if window.with_plus {
        let (s, e) = place(TAB_BAR_PLUS_WIDTH);
        (Some(s as u16), Some(e as u16))
    } else {
        (None, None)
    };

    TabBarLayout {
        pills,
        plus_x_start,
        plus_x_end,
        overflow_before: window.start,
        overflow_after,
        before_x_start,
        before_x_end,
        after_x_start,
        after_x_end,
    }
}

fn truncate_tab_title(s: &str, max_width: usize) -> String {
    if max_width == 0 {
        return String::new();
    }
    if s.width() <= max_width {
        return s.to_string();
    }
    let mut out = String::new();
    let mut w = 0usize;
    let budget = max_width.saturating_sub(1);
    for ch in s.chars() {
        let cw = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
        if w + cw > budget {
            break;
        }
        out.push(ch);
        w += cw;
    }
    out.push('…');
    out
}

fn derive_tab_title(prompt: &str) -> String {
    let first_line = prompt
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("Session");
    truncate_tab_title(first_line, 24)
}

fn workspace_entity_to_persisted(entity: &WorkspaceEntity) -> PersistedEntity {
    match entity {
        WorkspaceEntity::Session { id } => PersistedEntity::Session { id: id.clone() },
        WorkspaceEntity::Agent { id } => PersistedEntity::Agent { id: id.clone() },
        WorkspaceEntity::Bot { id } => PersistedEntity::Bot { id: id.clone() },
        WorkspaceEntity::Hive { id } => PersistedEntity::Hive { id: id.clone() },
    }
}

fn workspace_entity_from_persisted(entity: PersistedEntity) -> WorkspaceEntity {
    match entity {
        PersistedEntity::Session { id } => WorkspaceEntity::Session { id },
        PersistedEntity::Agent { id } => WorkspaceEntity::Agent { id },
        PersistedEntity::Bot { id } => WorkspaceEntity::Bot { id },
        PersistedEntity::Hive { id } => WorkspaceEntity::Hive { id },
    }
}

/// Severity level for top-right toast notifications.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToastLevel {
    Info,
    Success,
    Warning,
    Error,
}

/// Transient toast notification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Toast {
    pub message: String,
    pub level: ToastLevel,
    pub expires_at: Instant,
}

/// FIFO queue of active toasts with automatic expiration.
#[derive(Debug, Clone, Default)]
pub struct ToastQueue {
    pub items: VecDeque<Toast>,
}

impl ToastQueue {
    /// Enqueue a toast expiring after [`TOAST_DURATION`], keeping at most 3 items.
    pub fn push(&mut self, level: ToastLevel, message: impl Into<String>, now: Instant) {
        if self.items.len() >= 3 {
            self.items.pop_front();
        }
        self.items.push_back(Toast {
            message: message.into(),
            level,
            expires_at: now + TOAST_DURATION,
        });
    }

    /// Drop expired toasts; returns `true` if any toast was removed.
    pub fn prune_expired(&mut self, now: Instant) -> bool {
        let before = self.items.len();
        self.items.retain(|t| t.expires_at > now);
        self.items.len() != before
    }
}

/// Terminal-cell drag selection bounds (`(column, row)`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TextSelection {
    pub anchor: (u16, u16),
    pub cursor: (u16, u16),
    pub dragging: bool,
}

/// Complete OpenCode v2 TUI state.
#[derive(Debug, Clone)]
pub struct TuiState {
    pub session_id: String,
    pub workspace_root: PathBuf,
    pub git_branch: Option<String>,
    pub model_label: String,
    pub provider_label: String,
    pub theme: ThemePalette,
    pub route: Route,
    pub permission_posture: TuiPermissionPosture,
    pub reasoning_mode: TuiReasoningMode,
    pub transcript: Vec<TranscriptRow>,
    pub prompt: PromptState,
    pub pending_approval: Option<InlinePermissionState>,
    pub dialog: Option<DialogState>,
    pub toasts: ToastQueue,
    pub belief_snapshot: BeliefSnapshot,
    pub belief_version: u64,
    pub usage: TokenUsage,
    pub is_running: bool,
    pub queued_messages: Vec<String>,
    pub active_step: u32,
    /// Total `StepStarted` events observed across the active session lifetime.
    pub steps: u32,
    /// Per-model token prices loaded from `config.json` (`pricing` map).
    pub pricing: HashMap<String, TokenPrice>,
    /// Context window size in tokens from `config.json` (default 200,000).
    pub context_window: u64,
    pub sidebar_override: Option<bool>,
    pub scroll_from_bottom: usize,
    pub tick_count: u64,
    pub scanner_phase: usize,
    pub scanner_dir_forward: bool,
    pub spinner_frame: usize,
    pub leader_until: Option<Instant>,
    pub esc_interrupt_armed_until: Option<Instant>,
    pub should_quit: bool,
    pub current_epoch: u64,
    pub next_sub_seq: u64,
    pub tabs: Vec<SessionTabState>,
    pub active_tab: usize,
    pub closed_tabs: Vec<TabSnapshot>,
    closed_tab_positions: Vec<usize>,
    next_tab_id: u64,
    base_session_id: String,
    pub tabs_store_path: Option<PathBuf>,
    pub tabs_restored_from_store: bool,
    pub pending_persist_notice: Option<String>,
    pub thinking_collapsed_default: bool,
    pub last_viewport_width: u16,
    pub last_viewport_height: u16,
    pub runtime_info: crate::TuiRuntimeInfo,
    pub live_viewport: Option<LiveViewportFrame>,
    pub viewport_gfx: ViewportGraphics,
    pub viewport_zoom: u8,
    pub viewport_pan_x: u8,
    pub viewport_pan_y: u8,
    pub next_viewport_frame_id: u64,
    pub needs_terminal_clear: bool,
    pub pending_external_open: Option<String>,
    pub pending_media_stream: Option<MediaStreamRequest>,
    pub media_stream_active: bool,
    pub media_stream_paused: bool,
    pub pending_resume_session: Option<String>,
    pub pending_provider_switch: Option<(String, Option<String>)>,
    /// Reasoning variant parsed from a custom command/agent model (`provider/model#variant`).
    /// Preserved for diagnostics; the runtime has no per-request variant wiring and does not apply it.
    pub pending_model_variant: Option<String>,
    pub pending_provider_connect: Option<(String, String)>,
    /// Provider id whose `/model` list should be (re)fetched on the next loop tick.
    pub pending_model_fetch: Option<String>,
    pub pending_permission_switch: Option<TuiPermissionPosture>,
    pub pending_reasoning_switch: Option<TuiReasoningMode>,
    pub pending_hive_refresh: Option<String>,
    pub pending_hive_post: Option<(String, String)>,
    pub active_entity: WorkspaceEntity,
    pub active_entity_removed: bool,
    pub entity_activities: HashMap<String, EntityActivityEvent>,
    pub hovered_sidebar: Option<SidebarHitTarget>,
    pub reduced_motion: bool,
    pub pending_entity_hydrate: Option<WorkspaceEntity>,
    pub pending_registry_refresh: bool,
    pub last_hydrated_seq: u64,
    pub entity_session_cache: HashMap<String, EntitySessionCache>,
    pub hive_session_messages: HashMap<String, Vec<crate::TuiHiveMessage>>,
    pub selection: Option<TextSelection>,
    pub pending_clipboard_copy: Option<String>,
    pub mouse_capture_enabled: bool,
    pub pending_bg_submission: Option<(String, Op)>,
    pub pending_diff_refresh: bool,
    pub pending_checkpoints_refresh: bool,
    pub pending_checkpoint_restore: Option<String>,
    pub pending_usage_refresh: bool,
    pub pending_tickets_refresh: bool,
    pub pending_dream_refresh: bool,
    pub pending_images: Vec<(String, vikram_kernel::ImageAttachment)>,
    pub pending_approvals_op: Option<PendingApprovalsOp>,
    pub pending_task_op: Option<PendingTaskOp>,
    pub pending_doctor_op: Option<PendingDoctorOp>,
    pub pending_runtime_inspector_op: Option<PendingRuntimeInspectorOp>,
    pub pending_memory_query: Option<String>,
    pub pending_bot_save: Option<(crate::TuiBotDraft, Option<String>)>,
    pub pending_bot_delete: Option<String>,
    pub pending_hive_save: Option<(crate::TuiHiveDraft, Option<String>)>,
    pub pending_hive_delete: Option<String>,
    pending_mouse_ops: Vec<Op>,
}

impl TuiState {
    /// Construct initial state from [`crate::TuiConfig`].
    pub fn new(config: crate::TuiConfig) -> Self {
        let theme = ThemeName::from_name(&config.theme_name).palette();
        let git_branch = detect_git_branch(&config.workspace_root);
        let mut prompt = PromptState::new_with_skills(
            &config.workspace_root,
            config.runtime_info.skills.clone(),
        );
        prompt.custom_commands = config.runtime_info.custom_commands.clone();
        let initial_entity = WorkspaceEntity::Session {
            id: config.session_id.clone(),
        };
        let initial_tab = SessionTabState {
            entity: initial_entity.clone(),
            session_id: config.session_id.clone(),
            title: "New session".to_string(),
            route: Route::Home,
            transcript: Vec::new(),
            pending_approval: None,
            usage: TokenUsage::default(),
            is_running: false,
            active_step: 0,
            steps: 0,
            scroll_from_bottom: 0,
            current_epoch: 1,
            unread: None,
            entity_removed: false,
            last_hydrated_seq: 0,
            backgrounded: false,
            queued_messages: Vec::new(),
        };
        let mut state = Self {
            session_id: config.session_id.clone(),
            workspace_root: config.workspace_root,
            git_branch,
            model_label: config.model_label,
            provider_label: config.provider_label,
            theme,
            route: Route::Home,
            permission_posture: config.permission_posture,
            reasoning_mode: config.reasoning_mode,
            transcript: Vec::new(),
            prompt,
            pending_approval: None,
            dialog: None,
            toasts: ToastQueue::default(),
            belief_snapshot: BeliefSnapshot::default(),
            belief_version: 0,
            usage: TokenUsage::default(),
            is_running: false,
            queued_messages: Vec::new(),
            active_step: 0,
            steps: 0,
            pricing: config.pricing,
            context_window: config.context_window.max(1),
            sidebar_override: None,
            scroll_from_bottom: 0,
            tick_count: 0,
            scanner_phase: 0,
            scanner_dir_forward: true,
            spinner_frame: 0,
            leader_until: None,
            esc_interrupt_armed_until: None,
            should_quit: false,
            current_epoch: 1,
            next_sub_seq: 1,
            tabs: vec![initial_tab],
            active_tab: 0,
            closed_tabs: Vec::new(),
            closed_tab_positions: Vec::new(),
            next_tab_id: 2,
            base_session_id: config.session_id,
            tabs_store_path: config.tabs_store_path,
            tabs_restored_from_store: false,
            pending_persist_notice: None,
            thinking_collapsed_default: false,
            last_viewport_width: 100,
            last_viewport_height: 32,
            runtime_info: config.runtime_info,
            live_viewport: None,
            viewport_gfx: ViewportGraphics::halfblocks(),
            viewport_zoom: 1,
            viewport_pan_x: 50,
            viewport_pan_y: 50,
            next_viewport_frame_id: 1,
            needs_terminal_clear: false,
            pending_external_open: None,
            pending_media_stream: None,
            media_stream_active: false,
            media_stream_paused: false,
            pending_resume_session: None,
            pending_provider_switch: None,
            pending_model_variant: None,
            pending_provider_connect: None,
            pending_model_fetch: None,
            pending_permission_switch: None,
            pending_reasoning_switch: None,
            pending_hive_refresh: None,
            pending_hive_post: None,
            active_entity: initial_entity,
            active_entity_removed: false,
            entity_activities: HashMap::new(),
            hovered_sidebar: None,
            reduced_motion: false,
            pending_entity_hydrate: None,
            pending_registry_refresh: false,
            last_hydrated_seq: 0,
            entity_session_cache: HashMap::new(),
            hive_session_messages: HashMap::new(),
            selection: None,
            pending_clipboard_copy: None,
            mouse_capture_enabled: true,
            pending_bg_submission: None,
            pending_diff_refresh: false,
            pending_checkpoints_refresh: false,
            pending_checkpoint_restore: None,
            pending_usage_refresh: false,
            pending_tickets_refresh: false,
            pending_dream_refresh: false,
            pending_images: Vec::new(),
            pending_approvals_op: None,
            pending_task_op: None,
            pending_doctor_op: None,
            pending_runtime_inspector_op: None,
            pending_memory_query: None,
            pending_bot_save: None,
            pending_bot_delete: None,
            pending_hive_save: None,
            pending_hive_delete: None,
            pending_mouse_ops: Vec::new(),
        };
        state.restore_tabs_from_store();
        state
    }

    fn save_active_tab(&mut self) {
        if let Some(tab) = self.tabs.get_mut(self.active_tab) {
            tab.entity = self.active_entity.clone();
            tab.session_id = self.session_id.clone();
            tab.route = self.route;
            tab.transcript = self.transcript.clone();
            tab.pending_approval = self.pending_approval.clone();
            tab.usage = self.usage;
            tab.is_running = self.is_running;
            tab.active_step = self.active_step;
            tab.steps = self.steps;
            tab.scroll_from_bottom = self.scroll_from_bottom;
            tab.current_epoch = self.current_epoch;
            tab.unread = None;
            tab.entity_removed = self.active_entity_removed;
            tab.last_hydrated_seq = self.last_hydrated_seq;
            tab.queued_messages = self.queued_messages.clone();
        }
    }

    fn load_active_tab(&mut self) {
        self.selection = None;
        if let Some(tab) = self.tabs.get_mut(self.active_tab) {
            tab.unread = None;
            tab.backgrounded = false;
            self.active_entity = tab.entity.clone();
            self.session_id = tab.session_id.clone();
            self.route = tab.route;
            self.transcript = tab.transcript.clone();
            self.pending_approval = tab.pending_approval.clone();
            self.usage = tab.usage;
            self.is_running = tab.is_running;
            self.active_step = tab.active_step;
            self.steps = tab.steps;
            self.scroll_from_bottom = tab.scroll_from_bottom;
            self.current_epoch = tab.current_epoch;
            self.active_entity_removed = tab.entity_removed;
            self.last_hydrated_seq = tab.last_hydrated_seq;
            self.queued_messages = tab.queued_messages.clone();
        }
    }

    fn restore_tabs_from_store(&mut self) {
        let Some(path) = self.tabs_store_path.clone() else {
            return;
        };
        let Some(persisted) = tab_store::load_for_cwd(&path, &self.workspace_root) else {
            return;
        };

        let mut restored = Vec::new();
        let mut seen_sessions = HashSet::new();
        let mut seen_entities = HashSet::new();
        for saved in persisted.tabs {
            if saved.session_id.trim().is_empty() {
                continue;
            }
            let entity = saved
                .entity
                .map(workspace_entity_from_persisted)
                .unwrap_or_else(|| WorkspaceEntity::Session {
                    id: saved.session_id.clone(),
                });
            if !seen_sessions.insert(saved.session_id.clone()) {
                continue;
            }
            if !seen_entities.insert(entity.clone()) {
                continue;
            }
            let title = if saved.title.trim().is_empty() {
                "New session".to_string()
            } else {
                saved.title
            };
            restored.push(SessionTabState {
                entity,
                session_id: saved.session_id,
                title,
                route: Route::Session,
                transcript: Vec::new(),
                pending_approval: None,
                usage: TokenUsage::default(),
                is_running: false,
                active_step: 0,
                steps: 0,
                scroll_from_bottom: 0,
                current_epoch: 1,
                unread: None,
                entity_removed: false,
                last_hydrated_seq: 0,
                backgrounded: false,
                queued_messages: Vec::new(),
            });
        }
        if restored.is_empty() {
            return;
        }

        let active_index = persisted
            .active_session_id
            .as_deref()
            .and_then(|sid| restored.iter().position(|tab| tab.session_id == sid))
            .unwrap_or(0);

        // Keep synthetic tab IDs collision-free with restored tabs.
        let prefix = format!("{}-t", self.base_session_id);
        let mut max_id = 1u64;
        for tab in &restored {
            if let Some(rest) = tab.session_id.strip_prefix(&prefix)
                && let Ok(n) = rest.parse::<u64>()
            {
                max_id = max_id.max(n);
            }
        }
        self.next_tab_id = max_id.saturating_add(1).max(2);

        self.tabs = restored;
        self.active_tab = active_index;
        self.tabs_restored_from_store = true;
        self.load_active_tab();
    }

    /// Persist open tabs and the active tab for this workspace.
    pub fn persist_tabs(&mut self) {
        let Some(path) = self.tabs_store_path.clone() else {
            return;
        };
        self.save_active_tab();
        let tabs = self
            .tabs
            .iter()
            .map(|tab| PersistedTab {
                session_id: tab.session_id.clone(),
                title: tab.title.clone(),
                entity: Some(workspace_entity_to_persisted(&tab.entity)),
            })
            .collect();
        let active_session_id = self
            .tabs
            .get(self.active_tab)
            .map(|tab| tab.session_id.clone());
        let state = PersistedCwdState {
            tabs,
            active_session_id,
        };
        if let Err(err) = tab_store::save_for_cwd(&path, &self.workspace_root, &state) {
            self.pending_persist_notice = Some(format!("Failed to save tabs: {err}"));
        }
    }

    /// Hydrate all open tabs from durable store events.
    ///
    /// When tabs were restored from disk, session tabs whose session no longer
    /// exists (no journal events) are dropped while entity workspace tabs and
    /// tabs with history are kept. Falls back to a fresh tab if nothing survives.
    pub fn hydrate_tabs_from_store_events(
        &mut self,
        events_by_session: &HashMap<String, Vec<Event>>,
    ) {
        let mut changed = false;
        if self.tabs_restored_from_store && !self.tabs.is_empty() {
            let old_active = self.active_tab.min(self.tabs.len() - 1);
            let old_tabs = std::mem::take(&mut self.tabs);
            let old_len = old_tabs.len();
            let mut survivors = Vec::with_capacity(old_len);
            let mut old_to_new: Vec<Option<usize>> = vec![None; old_len];
            for (old_idx, tab) in old_tabs.into_iter().enumerate() {
                let keep = match &tab.entity {
                    WorkspaceEntity::Session { .. } => events_by_session
                        .get(&tab.session_id)
                        .is_some_and(|events| !events.is_empty()),
                    WorkspaceEntity::Agent { .. }
                    | WorkspaceEntity::Bot { .. }
                    | WorkspaceEntity::Hive { .. } => true,
                };
                if keep {
                    old_to_new[old_idx] = Some(survivors.len());
                    survivors.push(tab);
                } else {
                    changed = true;
                }
            }
            if survivors.is_empty() {
                self.tabs = vec![self.fresh_tab()];
                self.active_tab = 0;
            } else {
                let active = old_to_new[old_active].unwrap_or_else(|| {
                    let mut best = 0usize;
                    let mut best_dist = usize::MAX;
                    for (old_idx, new_idx) in old_to_new.iter().enumerate() {
                        if let Some(new_idx) = *new_idx {
                            let dist = old_idx.abs_diff(old_active);
                            if dist < best_dist {
                                best_dist = dist;
                                best = new_idx;
                            }
                        }
                    }
                    best
                });
                self.tabs = survivors;
                self.active_tab = active.min(self.tabs.len() - 1);
            }
            self.tabs_restored_from_store = false;
            self.load_active_tab();
        }

        for idx in 0..self.tabs.len() {
            let entity = self.tabs[idx].entity.clone();
            let sid = self.tabs[idx].session_id.clone();
            let Some(events) = events_by_session.get(&sid) else {
                continue;
            };
            if events.is_empty() {
                continue;
            }
            let title = self.tabs[idx].title.clone();
            let title_is_placeholder = title.trim().is_empty() || title == "New session";
            if title_is_placeholder
                && let Some(prompt) = events.iter().find_map(|ev| match &ev.msg {
                    EventMsg::UserPrompt { text } => Some(text.as_str()),
                    _ => None,
                })
            {
                let derived = derive_tab_title(prompt);
                if derived != self.tabs[idx].title {
                    self.tabs[idx].title = derived;
                    changed = true;
                }
            }
            self.hydrate_entity_from_events(&entity, events);
        }

        if changed {
            self.persist_tabs();
        }
    }

    fn fresh_tab(&mut self) -> SessionTabState {
        let id = format!("{}-t{}", self.base_session_id, self.next_tab_id);
        self.next_tab_id = self.next_tab_id.saturating_add(1);
        SessionTabState {
            entity: WorkspaceEntity::Session { id: id.clone() },
            session_id: id,
            title: "New session".to_string(),
            route: Route::Home,
            transcript: Vec::new(),
            pending_approval: None,
            usage: TokenUsage::default(),
            is_running: false,
            active_step: 0,
            steps: 0,
            scroll_from_bottom: 0,
            current_epoch: 1,
            unread: None,
            entity_removed: false,
            last_hydrated_seq: 0,
            backgrounded: false,
            queued_messages: Vec::new(),
        }
    }

    /// Open or switch to a dedicated Workspace Tab matched strictly by [`WorkspaceEntity`].
    pub fn open_entity_tab(
        &mut self,
        entity: WorkspaceEntity,
        display_name: &str,
        now: Instant,
    ) -> bool {
        self.save_active_tab();
        if let Some(existing_idx) = self.tabs.iter().position(|t| t.entity == entity) {
            self.active_tab = existing_idx;
            self.tabs[existing_idx].entity_removed = false;
            self.load_active_tab();
            self.route = Route::Session;
            self.save_active_tab();
            if let WorkspaceEntity::Hive { id } = &entity {
                self.pending_hive_refresh = Some(id.clone());
            }
            self.persist_tabs();
            return true;
        }

        if let Some(pos) = self.closed_tabs.iter().rposition(|t| t.entity == entity) {
            let mut restored = self.closed_tabs.remove(pos);
            let restored_pos = self
                .closed_tab_positions
                .remove(pos.min(self.closed_tab_positions.len().saturating_sub(1)));
            restored.unread = None;
            restored.entity_removed = false;
            restored.route = Route::Session;
            let title = restored.title.clone();
            let insert_at = restored_pos.min(self.tabs.len());
            self.tabs.insert(insert_at, restored);
            self.active_tab = insert_at;
            self.load_active_tab();
            self.pending_entity_hydrate = Some(entity.clone());
            if let WorkspaceEntity::Hive { id } = &entity {
                self.pending_hive_refresh = Some(id.clone());
            }
            self.persist_tabs();
            self.toasts
                .push(ToastLevel::Info, format!("Opened {title}"), now);
            return true;
        }

        let session_id = entity.session_id();
        let raw_title = if display_name.trim().is_empty() {
            session_id.as_str()
        } else {
            display_name
        };
        let title = truncate_tab_title(raw_title, 24);
        let is_running = self
            .belief_snapshot
            .active_sessions
            .get(&session_id)
            .is_some_and(|b| b.state == vikram_kernel::SessionState::Running);
        let tab = SessionTabState {
            entity: entity.clone(),
            session_id,
            title: title.clone(),
            route: Route::Session,
            transcript: Vec::new(),
            pending_approval: None,
            usage: TokenUsage::default(),
            is_running,
            active_step: 0,
            steps: 0,
            scroll_from_bottom: 0,
            current_epoch: 1,
            unread: None,
            entity_removed: false,
            last_hydrated_seq: 0,
            backgrounded: false,
            queued_messages: Vec::new(),
        };
        self.tabs.push(tab);
        self.active_tab = self.tabs.len() - 1;
        self.load_active_tab();
        if let WorkspaceEntity::Hive { id } = &entity {
            let sid = self.session_id.clone();
            if !self.hive_session_messages.contains_key(&sid)
                && let Some(hive) = self
                    .runtime_info
                    .hive_details
                    .iter()
                    .find(|h| h.id == *id || h.name.eq_ignore_ascii_case(id))
            {
                self.hive_session_messages
                    .insert(sid, hive.messages.clone());
            }
            self.pending_hive_refresh = Some(id.clone());
        }
        if entity.is_bot_or_hive() {
            let sid = self.session_id.clone();
            self.ensure_entity_session_listed(&sid);
        }
        self.pending_entity_hydrate = Some(entity.clone());
        self.persist_tabs();
        self.toasts
            .push(ToastLevel::Info, format!("Opened {title}"), now);
        true
    }

    /// Blackboard space (`hive_msgs:<id>` or `hive_msgs:<id>--<n>`) for the active session of `hive_id`.
    pub fn hive_msgs_space_for(&self, hive_id: &str) -> String {
        if let WorkspaceEntity::Hive { id } = &self.active_entity
            && (id == hive_id || id.eq_ignore_ascii_case(hive_id))
            && let Some(space) = self.active_entity.hive_msgs_space(&self.session_id)
        {
            return space;
        }
        if let Some(tab) = self.tabs.iter().find(|t| {
            matches!(&t.entity, WorkspaceEntity::Hive { id } if id == hive_id || id.eq_ignore_ascii_case(hive_id))
        }) && let Some(space) = tab.entity.hive_msgs_space(&tab.session_id)
        {
            return space;
        }
        format!("hive_msgs:{hive_id}")
    }

    /// Current active `session_id` for `hive_id` (used when caching refreshed blackboard messages).
    pub fn active_session_id_for_hive(&self, hive_id: &str) -> String {
        if let WorkspaceEntity::Hive { id } = &self.active_entity
            && (id == hive_id || id.eq_ignore_ascii_case(hive_id))
        {
            return self.session_id.clone();
        }
        if let Some(tab) = self.tabs.iter().find(|t| {
            matches!(&t.entity, WorkspaceEntity::Hive { id } if id == hive_id || id.eq_ignore_ascii_case(hive_id))
        }) {
            return tab.session_id.clone();
        }
        format!("hive-chat-{hive_id}")
    }

    fn ensure_entity_session_listed(&mut self, sid: &str) {
        let preview = self
            .transcript
            .iter()
            .find_map(|r| match r {
                TranscriptRow::UserCard { text, .. }
                | TranscriptRow::AssistantText { text, .. } => {
                    let first = text.lines().next().unwrap_or("").trim();
                    (!first.is_empty()).then(|| truncate_tab_title(first, 48))
                }
                _ => None,
            })
            .or_else(|| {
                if let WorkspaceEntity::Hive { id } = &self.active_entity {
                    self.runtime_info
                        .hive_details
                        .iter()
                        .find(|h| h.id == *id || h.name.eq_ignore_ascii_case(id))
                        .and_then(|h| h.messages.first())
                        .map(|m| truncate_tab_title(m.body.trim(), 48))
                } else {
                    None
                }
            })
            .unwrap_or_else(|| "Session".to_owned());

        if let Some(existing) = self
            .runtime_info
            .recent_sessions
            .iter_mut()
            .find(|s| s.session_id == sid)
        {
            existing.event_count = existing.event_count.max(self.transcript.len() as u64);
            if existing.preview == "Session" || existing.preview == "New session" {
                existing.preview = preview;
            }
        } else {
            self.runtime_info
                .recent_sessions
                .push(vikram_kernel::SessionSummary {
                    session_id: sid.to_owned(),
                    event_count: self.transcript.len() as u64,
                    last_ts_ms: vikram_kernel::now_ms(),
                    preview,
                });
        }
    }

    fn save_current_entity_session_to_cache(&mut self) {
        let sid = self.session_id.clone();
        self.entity_session_cache.insert(
            sid.clone(),
            EntitySessionCache {
                transcript: self.transcript.clone(),
                usage: self.usage,
                last_hydrated_seq: self.last_hydrated_seq,
                active_step: self.active_step,
                steps: self.steps,
            },
        );
        if let WorkspaceEntity::Hive { id } = &self.active_entity
            && let Some(hive) = self
                .runtime_info
                .hive_details
                .iter()
                .find(|h| h.id == *id || h.name.eq_ignore_ascii_case(id))
        {
            self.hive_session_messages
                .insert(sid, hive.messages.clone());
        }
    }

    /// Start a new session (`<base>--<n>`) inside the currently open Bot or Hive workspace tab.
    pub fn start_new_entity_session(&mut self, now: Instant) {
        if !self.active_entity.is_bot_or_hive() {
            self.open_new_tab(now);
            return;
        }
        let base = self.active_entity.session_id();
        let prev_sid = self.session_id.clone();
        self.save_current_entity_session_to_cache();
        self.ensure_entity_session_listed(&prev_sid);

        let prefix = format!("{base}--");
        let mut max_n = 1u64;
        for sid in self
            .runtime_info
            .recent_sessions
            .iter()
            .map(|s| s.session_id.as_str())
            .chain(self.entity_session_cache.keys().map(String::as_str))
            .chain(self.hive_session_messages.keys().map(String::as_str))
            .chain(std::iter::once(prev_sid.as_str()))
        {
            if let Some(rest) = sid.strip_prefix(&prefix)
                && let Ok(n) = rest.parse::<u64>()
            {
                max_n = max_n.max(n);
            }
        }
        let new_sid = format!("{base}--{}", max_n + 1);

        self.session_id = new_sid.clone();
        self.transcript.clear();
        self.pending_approval = None;
        self.usage = TokenUsage::default();
        self.is_running = false;
        self.active_step = 0;
        self.steps = 0;
        self.scroll_from_bottom = 0;
        self.last_hydrated_seq = 0;
        self.route = Route::Session;

        if let WorkspaceEntity::Hive { id } = &self.active_entity {
            if let Some(hive) = self
                .runtime_info
                .hive_details
                .iter_mut()
                .find(|h| h.id == *id || h.name.eq_ignore_ascii_case(id))
            {
                hive.messages.clear();
            }
            self.hive_session_messages
                .insert(new_sid.clone(), Vec::new());
        }
        self.runtime_info
            .recent_sessions
            .push(vikram_kernel::SessionSummary {
                session_id: new_sid.clone(),
                event_count: 0,
                last_ts_ms: vikram_kernel::now_ms(),
                preview: "New session".to_owned(),
            });
        self.persist_tabs();
        self.toasts
            .push(ToastLevel::Info, format!("Started session {new_sid}"), now);
    }

    /// Switch the open Bot or Hive workspace tab to another session belonging to the same entity.
    pub fn switch_entity_session(&mut self, target_sid: &str, now: Instant) {
        if !self.active_entity.matches_session_id(target_sid) {
            return;
        }
        if target_sid == self.session_id {
            return;
        }
        let prev_sid = self.session_id.clone();
        self.save_current_entity_session_to_cache();
        self.ensure_entity_session_listed(&prev_sid);

        self.session_id = target_sid.to_owned();
        if let Some(cached) = self.entity_session_cache.get(target_sid).cloned() {
            self.transcript = cached.transcript;
            self.usage = cached.usage;
            self.last_hydrated_seq = cached.last_hydrated_seq;
            self.active_step = cached.active_step;
            self.steps = cached.steps;
        } else {
            self.transcript.clear();
            self.usage = TokenUsage::default();
            self.last_hydrated_seq = 0;
            self.active_step = 0;
            self.steps = 0;
        }

        if let WorkspaceEntity::Hive { id } = &self.active_entity {
            let restored_msgs = self
                .hive_session_messages
                .get(target_sid)
                .cloned()
                .unwrap_or_default();
            if let Some(hive) = self
                .runtime_info
                .hive_details
                .iter_mut()
                .find(|h| h.id == *id || h.name.eq_ignore_ascii_case(id))
            {
                hive.messages = restored_msgs;
            }
            self.pending_hive_refresh = Some(id.clone());
        }

        self.pending_approval = None;
        self.scroll_from_bottom = 0;
        self.route = Route::Session;
        self.is_running = self
            .belief_snapshot
            .active_sessions
            .get(target_sid)
            .is_some_and(|b| b.state == vikram_kernel::SessionState::Running);
        self.pending_entity_hydrate = Some(self.active_entity.clone());
        self.persist_tabs();
        self.toasts
            .push(ToastLevel::Info, format!("Switched to {target_sid}"), now);
    }

    /// Whether `DialogState::SessionPicker` should include a `+ New session` row for the active Bot/Hive.
    pub fn session_picker_has_new_option(&self) -> bool {
        if !self.active_entity.is_bot_or_hive() {
            return false;
        }
        let query = match &self.dialog {
            Some(DialogState::SessionPicker { query, .. }) => query.as_str(),
            _ => "",
        };
        query.trim().is_empty() || fuzzy_score(query, "+ New session").is_some()
    }

    /// Hydrate an open entity workspace tab from durable `KernelStore` events.
    pub fn hydrate_entity_from_events(&mut self, entity: &WorkspaceEntity, events: &[Event]) {
        if events.is_empty() {
            return;
        }
        let Some(idx) = self.tabs.iter().position(|t| &t.entity == entity) else {
            return;
        };
        if idx == self.active_tab {
            let since = self.last_hydrated_seq;
            for ev in events {
                if ev.seq > since {
                    self.apply_event(ev);
                }
            }
            self.route = Route::Session;
            self.save_active_tab();
        } else {
            let model_label = self.model_label.clone();
            let thinking_collapsed = self.thinking_collapsed_default;
            let tab = &mut self.tabs[idx];
            let since = tab.last_hydrated_seq;
            let mut belief_v = self.belief_version;
            for ev in events {
                if ev.seq > since {
                    tab.current_epoch = tab.current_epoch.max(ev.epoch);
                    tab.last_hydrated_seq = tab.last_hydrated_seq.max(ev.seq);
                    let _ = apply_event_to_tab_fields(
                        ev,
                        Instant::now(),
                        &model_label,
                        thinking_collapsed,
                        &mut tab.route,
                        &mut tab.transcript,
                        &mut tab.pending_approval,
                        &mut tab.usage,
                        &mut tab.is_running,
                        &mut tab.active_step,
                        &mut tab.steps,
                        &mut belief_v,
                        None,
                        None,
                    );
                }
            }
            tab.route = Route::Session;
            self.belief_version = belief_v;
        }
    }

    /// Open and switch to a fresh session tab.
    pub fn open_new_tab(&mut self, now: Instant) {
        self.save_active_tab();
        let tab = self.fresh_tab();
        self.tabs.push(tab);
        self.active_tab = self.tabs.len() - 1;
        self.load_active_tab();
        self.persist_tabs();
        self.toasts.push(
            ToastLevel::Info,
            format!("Opened tab {}", self.active_tab + 1),
            now,
        );
    }

    /// Switch to `index` if in range, preserving current tab state.
    pub fn select_tab(&mut self, index: usize) {
        if index >= self.tabs.len() || index == self.active_tab {
            return;
        }
        self.save_active_tab();
        self.active_tab = index;
        self.load_active_tab();
        self.persist_tabs();
    }

    /// Switch to the next open tab (wrapping around).
    pub fn next_tab(&mut self) {
        if self.tabs.len() > 1 {
            let next = (self.active_tab + 1) % self.tabs.len();
            self.select_tab(next);
        }
    }

    /// Switch to the previous open tab (wrapping around).
    pub fn prev_tab(&mut self) {
        if self.tabs.len() > 1 {
            let prev = (self.active_tab + self.tabs.len() - 1) % self.tabs.len();
            self.select_tab(prev);
        }
    }

    /// Switch to the next tab with an unread completion, wrapping around.
    pub fn next_unread_tab(&mut self) {
        self.cycle_unread_tab(1);
    }

    /// Switch to the previous tab with an unread completion, wrapping around.
    pub fn prev_unread_tab(&mut self) {
        self.cycle_unread_tab(-1);
    }

    fn cycle_unread_tab(&mut self, direction: isize) {
        let len = self.tabs.len();
        if len <= 1 {
            return;
        }
        for offset in 1..len {
            let idx = if direction > 0 {
                (self.active_tab + offset) % len
            } else {
                (self.active_tab + len - (offset % len)) % len
            };
            if self.tabs[idx].unread.is_some() {
                self.select_tab(idx);
                return;
            }
        }
    }

    fn push_closed_tab(&mut self, snapshot: TabSnapshot, index: usize) {
        if self.closed_tabs.len() >= 25 {
            self.closed_tabs.remove(0);
            if !self.closed_tab_positions.is_empty() {
                self.closed_tab_positions.remove(0);
            }
        }
        self.closed_tabs.push(snapshot);
        self.closed_tab_positions.push(index);
    }

    /// Close tab at `index` (if last tab, replaces it with a fresh Home tab).
    pub fn close_tab(&mut self, index: usize, now: Instant) {
        if index >= self.tabs.len() {
            return;
        }
        self.save_active_tab();
        if self.tabs.len() == 1 {
            let closing = self.tabs[0].clone();
            let non_empty = !closing.transcript.is_empty()
                || closing.route == Route::Session
                || closing.title != "New session"
                || !matches!(closing.entity, WorkspaceEntity::Session { .. });
            if non_empty {
                self.push_closed_tab(closing, 0);
            }
            let replacement = self.fresh_tab();
            self.tabs[0] = replacement;
            self.active_tab = 0;
            self.load_active_tab();
            self.persist_tabs();
            self.toasts
                .push(ToastLevel::Info, "Started new session tab", now);
            return;
        }
        let closing = self.tabs.remove(index);
        self.push_closed_tab(closing, index);
        if index < self.active_tab {
            self.active_tab -= 1;
        } else if self.active_tab >= self.tabs.len() {
            self.active_tab = self.tabs.len() - 1;
        }
        self.load_active_tab();
        self.persist_tabs();
        self.toasts.push(ToastLevel::Info, "Closed tab", now);
    }

    /// Reopen the most recently closed session tab from [`Self::closed_tabs`].
    pub fn reopen_closed_tab(&mut self, now: Instant) {
        let Some(mut restored) = self.closed_tabs.pop() else {
            self.toasts
                .push(ToastLevel::Info, "No recently closed tabs", now);
            return;
        };
        restored.unread = None;
        let title = restored.title.clone();
        self.save_active_tab();
        let restore_index = self
            .closed_tab_positions
            .pop()
            .unwrap_or(self.tabs.len())
            .min(self.tabs.len());
        self.tabs.insert(restore_index, restored);
        self.active_tab = restore_index;
        self.load_active_tab();
        self.persist_tabs();
        self.toasts
            .push(ToastLevel::Info, format!("Reopened tab: {title}"), now);
    }

    /// Close the currently active tab.
    pub fn close_active_tab(&mut self, now: Instant) {
        self.close_tab(self.active_tab, now);
    }

    /// Collapse all thinking blocks if any are expanded, otherwise expand all.
    pub fn toggle_all_thinking(&mut self, now: Instant) {
        let any_expanded = self.transcript.iter().any(|r| {
            matches!(
                r,
                TranscriptRow::ThinkingBlock {
                    collapsed: false,
                    ..
                }
            )
        });
        let target_collapsed = if any_expanded {
            true
        } else {
            !self.thinking_collapsed_default && self.transcript.is_empty()
        };
        for row in &mut self.transcript {
            if let TranscriptRow::ThinkingBlock { collapsed, .. } = row {
                *collapsed = target_collapsed;
            }
        }
        self.thinking_collapsed_default = target_collapsed;
        self.save_active_tab();
        let msg = if target_collapsed {
            "Thinking collapsed"
        } else {
            "Thinking expanded"
        };
        self.toasts.push(ToastLevel::Info, msg, now);
    }

    /// Toggle collapse/expand on an individual transcript row (`ThinkingBlock` or `InlineTool`).
    pub fn toggle_transcript_row(&mut self, row_idx: usize) -> bool {
        let Some(row) = self.transcript.get_mut(row_idx) else {
            return false;
        };
        let changed = match row {
            TranscriptRow::ThinkingBlock { collapsed, .. } => {
                *collapsed = !*collapsed;
                true
            }
            TranscriptRow::InlineTool { expanded, .. } => {
                *expanded = !*expanded;
                true
            }
            _ => false,
        };
        if changed {
            self.save_active_tab();
        }
        changed
    }

    /// Whether the 42-column right sidebar should render at terminal `width`.
    pub fn sidebar_visible(&self, width: u16) -> bool {
        match self.sidebar_override {
            Some(open) => open && width >= 64,
            None => width > 120,
        }
    }

    /// Whether `<leader>` (`Ctrl+X`) chord window is currently open.
    pub fn leader_active(&self) -> bool {
        self.leader_until.is_some()
    }

    /// Whether double-`Esc` interrupt confirmation is currently armed.
    pub fn esc_interrupt_armed(&self) -> bool {
        self.esc_interrupt_armed_until.is_some()
    }

    /// Build a [`Submission`] wrapping `op` with a monotonic submission ID for the active session.
    pub fn make_submission(&mut self, op: Op) -> Submission {
        let sid = self.session_id.clone();
        self.make_submission_for_session(sid, op)
    }

    /// Build a [`Submission`] wrapping `op` targeting an explicit `session_id` (e.g. a backgrounded tab).
    pub fn make_submission_for_session(&mut self, session_id: String, op: Op) -> Submission {
        let seq = self.next_sub_seq;
        self.next_sub_seq = self.next_sub_seq.saturating_add(1);
        let epoch = if session_id == self.session_id {
            self.current_epoch
        } else {
            self.tabs
                .iter()
                .find(|t| t.session_id == session_id)
                .map(|t| t.current_epoch)
                .unwrap_or(1)
        };
        Submission {
            id: format!("tui-{session_id}-{seq}"),
            session_id,
            epoch,
            lease: None,
            op,
        }
    }

    /// Apply a kernel [`Event`] to the transcript and session indicators.
    pub fn apply_event(&mut self, ev: &Event) {
        self.apply_event_at(ev, Instant::now());
    }

    /// Deterministic version of [`Self::apply_event`] for tests.
    pub fn apply_event_at(&mut self, ev: &Event, now: Instant) {
        match &ev.msg {
            EventMsg::EntityActivity(activity_ev) => {
                let should_update = match self.entity_activities.get(&activity_ev.entity_id) {
                    Some(existing) => activity_ev.timestamp_ms >= existing.timestamp_ms,
                    None => true,
                };
                if should_update {
                    self.entity_activities
                        .insert(activity_ev.entity_id.clone(), activity_ev.clone());
                }
                return;
            }
            EventMsg::RegistryChanged {
                entity_type,
                entity_id,
                name,
                change,
            } => {
                self.apply_registry_change(*entity_type, entity_id, name, *change, now);
                return;
            }
            EventMsg::LiveViewportUpdated {
                kind,
                title,
                action,
                width,
                height,
                rgb,
                image_path,
            } => {
                let vp_kind = match kind.as_str() {
                    "browser" => LiveViewportKind::Browser,
                    "image" => LiveViewportKind::Image,
                    "video" => LiveViewportKind::Video,
                    _ => LiveViewportKind::Desktop,
                };
                let pixels = rgb.as_chunks::<3>().0.to_vec();
                let frame_id = self.next_viewport_frame_id;
                self.next_viewport_frame_id = self.next_viewport_frame_id.wrapping_add(1).max(1);
                let decoded = ViewportGraphics::load_frame_image(
                    image_path.as_deref(),
                    *width as usize,
                    *height as usize,
                    &pixels,
                );
                let source_dims = decoded.as_ref().map(|img| (img.width(), img.height()));
                if let Some(img) = decoded {
                    self.viewport_gfx.set_source(frame_id, img);
                }
                self.live_viewport = Some(LiveViewportFrame {
                    kind: vp_kind,
                    title: title.clone(),
                    action: action.clone(),
                    width: *width as usize,
                    height: *height as usize,
                    pixels,
                    cursor: None,
                    frame_id,
                    image_path: image_path.clone(),
                    source_dims,
                });
                if let Some(DialogState::LiveViewportModal {
                    title: modal_title,
                    subtitle,
                    image_path: modal_path,
                }) = self.dialog.as_mut()
                {
                    *modal_title = format!("Live {} — {title}", vp_kind.label());
                    *subtitle = action.clone();
                    *modal_path = image_path.clone();
                }
                return;
            }
            EventMsg::LiveViewportClosed => {
                self.live_viewport = None;
                self.viewport_gfx.clear();
                self.reset_viewport_zoom();
                if matches!(self.dialog, Some(DialogState::LiveViewportModal { .. })) {
                    self.dialog = None;
                }
                self.needs_terminal_clear = true;
                return;
            }
            _ => {}
        }

        let model_label = self.model_label.clone();
        let thinking_collapsed = self.thinking_collapsed_default;
        if ev.session_id == self.session_id {
            self.current_epoch = self.current_epoch.max(ev.epoch);
            self.last_hydrated_seq = self.last_hydrated_seq.max(ev.seq);
            let _ = apply_event_to_tab_fields(
                ev,
                now,
                &model_label,
                thinking_collapsed,
                &mut self.route,
                &mut self.transcript,
                &mut self.pending_approval,
                &mut self.usage,
                &mut self.is_running,
                &mut self.active_step,
                &mut self.steps,
                &mut self.belief_version,
                Some(&mut self.toasts),
                Some(&mut self.esc_interrupt_armed_until),
            );
            if let EventMsg::AskUserRequested {
                request_id,
                question,
                choices,
            } = &ev.msg
            {
                self.dialog = Some(DialogState::AskUser {
                    request_id: request_id.clone(),
                    question: question.clone(),
                    choices: choices.clone(),
                    selected: 0,
                    input: String::new(),
                });
            }
            self.save_active_tab();
            return;
        }

        if let Some(bg_idx) = self.tabs.iter().position(|t| t.session_id == ev.session_id) {
            let mut belief_v = self.belief_version;
            let tab = &mut self.tabs[bg_idx];
            tab.current_epoch = tab.current_epoch.max(ev.epoch);
            tab.last_hydrated_seq = tab.last_hydrated_seq.max(ev.seq);
            let was_backgrounded = tab.backgrounded;
            let tab_title = tab.title.clone();
            if let Some(unread) = apply_event_to_tab_fields(
                ev,
                now,
                &model_label,
                thinking_collapsed,
                &mut tab.route,
                &mut tab.transcript,
                &mut tab.pending_approval,
                &mut tab.usage,
                &mut tab.is_running,
                &mut tab.active_step,
                &mut tab.steps,
                &mut belief_v,
                None,
                None,
            ) {
                tab.unread = Some(unread);
                if was_backgrounded && matches!(&ev.msg, EventMsg::TurnFinished { .. }) {
                    tab.backgrounded = false;
                    let (level, verb) = match &ev.msg {
                        EventMsg::TurnFinished {
                            outcome: TurnOutcome::Completed,
                            ..
                        } => (ToastLevel::Success, "completed"),
                        EventMsg::TurnFinished {
                            outcome: TurnOutcome::Cancelled,
                            ..
                        } => (ToastLevel::Warning, "stopped"),
                        _ => (ToastLevel::Error, "failed"),
                    };
                    self.toasts
                        .push(level, format!("Background task '{tab_title}' {verb}"), now);
                }
            }
            self.belief_version = belief_v;
        }
    }

    fn apply_registry_change(
        &mut self,
        entity_type: EntityType,
        entity_id: &str,
        name: &str,
        change: RegistryChangeKind,
        now: Instant,
    ) {
        match change {
            RegistryChangeKind::Created => {
                self.pending_registry_refresh = true;
                match entity_type {
                    EntityType::Bot => {
                        if !self
                            .runtime_info
                            .bot_details
                            .iter()
                            .any(|b| b.name.eq_ignore_ascii_case(name) || b.name == entity_id)
                        {
                            self.runtime_info.bot_details.push(crate::TuiBotInfo {
                                name: name.to_owned(),
                                ..Default::default()
                            });
                        }
                        if !self
                            .runtime_info
                            .bots
                            .iter()
                            .any(|(n, _)| n.eq_ignore_ascii_case(name) || n == entity_id)
                        {
                            self.runtime_info
                                .bots
                                .push((name.to_owned(), String::new()));
                        }
                        for tab in &mut self.tabs {
                            if matches!(&tab.entity, WorkspaceEntity::Bot { id } if id == entity_id || id.eq_ignore_ascii_case(name))
                            {
                                tab.entity_removed = false;
                            }
                        }
                        if matches!(&self.active_entity, WorkspaceEntity::Bot { id } if id == entity_id || id.eq_ignore_ascii_case(name))
                        {
                            self.active_entity_removed = false;
                        }
                    }
                    EntityType::Hive => {
                        if !self
                            .runtime_info
                            .hive_details
                            .iter()
                            .any(|h| h.id == entity_id || h.name.eq_ignore_ascii_case(name))
                        {
                            self.runtime_info.hive_details.push(crate::TuiHiveInfo {
                                id: entity_id.to_owned(),
                                name: name.to_owned(),
                                ..Default::default()
                            });
                        }
                        if !self
                            .runtime_info
                            .hives
                            .iter()
                            .any(|(n, _)| n.eq_ignore_ascii_case(name) || n == entity_id)
                        {
                            self.runtime_info.hives.push((name.to_owned(), 0));
                        }
                        for tab in &mut self.tabs {
                            if matches!(&tab.entity, WorkspaceEntity::Hive { id } if id == entity_id || id.eq_ignore_ascii_case(name))
                            {
                                tab.entity_removed = false;
                            }
                        }
                        if matches!(&self.active_entity, WorkspaceEntity::Hive { id } if id == entity_id || id.eq_ignore_ascii_case(name))
                        {
                            self.active_entity_removed = false;
                        }
                    }
                    EntityType::Agent => {
                        for tab in &mut self.tabs {
                            if matches!(&tab.entity, WorkspaceEntity::Agent { id } if id == entity_id)
                            {
                                tab.entity_removed = false;
                            }
                        }
                        if matches!(&self.active_entity, WorkspaceEntity::Agent { id } if id == entity_id)
                        {
                            self.active_entity_removed = false;
                        }
                    }
                }
            }
            RegistryChangeKind::Updated => {
                self.pending_registry_refresh = true;
            }
            RegistryChangeKind::Removed => {
                self.entity_activities.retain(|k, v| {
                    !(k == entity_id
                        || (v.entity_type == entity_type
                            && (v.entity_id == entity_id
                                || v.display_name.eq_ignore_ascii_case(name))))
                });
                match entity_type {
                    EntityType::Bot => {
                        self.runtime_info.bots.retain(|(bname, _)| {
                            bname != entity_id && !bname.eq_ignore_ascii_case(name)
                        });
                        self.runtime_info
                            .bot_details
                            .retain(|b| b.name != entity_id && !b.name.eq_ignore_ascii_case(name));
                        if matches!(
                            &self.hovered_sidebar,
                            Some(SidebarHitTarget::Bot { id, name: hname })
                            if id == entity_id || id.eq_ignore_ascii_case(name) || hname.eq_ignore_ascii_case(name)
                        ) {
                            self.hovered_sidebar = None;
                        }
                        for tab in &mut self.tabs {
                            if matches!(&tab.entity, WorkspaceEntity::Bot { id } if id == entity_id || id.eq_ignore_ascii_case(name))
                            {
                                tab.entity_removed = true;
                                tab.is_running = false;
                            }
                        }
                        if matches!(&self.active_entity, WorkspaceEntity::Bot { id } if id == entity_id || id.eq_ignore_ascii_case(name))
                        {
                            self.active_entity_removed = true;
                            self.is_running = false;
                        }
                    }
                    EntityType::Hive => {
                        self.runtime_info.hives.retain(|(hname, _)| {
                            hname != entity_id && !hname.eq_ignore_ascii_case(name)
                        });
                        self.runtime_info
                            .hive_details
                            .retain(|h| h.id != entity_id && !h.name.eq_ignore_ascii_case(name));
                        if matches!(
                            &self.hovered_sidebar,
                            Some(SidebarHitTarget::Hive { id, name: hname })
                            if id == entity_id || id.eq_ignore_ascii_case(name) || hname.eq_ignore_ascii_case(name)
                        ) {
                            self.hovered_sidebar = None;
                        }
                        for tab in &mut self.tabs {
                            if matches!(&tab.entity, WorkspaceEntity::Hive { id } if id == entity_id || id.eq_ignore_ascii_case(name))
                            {
                                tab.entity_removed = true;
                                tab.is_running = false;
                            }
                        }
                        if matches!(&self.active_entity, WorkspaceEntity::Hive { id } if id == entity_id || id.eq_ignore_ascii_case(name))
                        {
                            self.active_entity_removed = true;
                            self.is_running = false;
                        }
                        if let Some(DialogState::HiveChat { hive_id, .. }) = &self.dialog
                            && (hive_id == entity_id || hive_id.eq_ignore_ascii_case(name))
                        {
                            self.dialog = None;
                            self.toasts.push(ToastLevel::Warning, "Hive removed", now);
                        }
                    }
                    EntityType::Agent => {
                        if matches!(
                            &self.hovered_sidebar,
                            Some(SidebarHitTarget::Agent { id, .. }) if id == entity_id
                        ) {
                            self.hovered_sidebar = None;
                        }
                        for tab in &mut self.tabs {
                            if matches!(&tab.entity, WorkspaceEntity::Agent { id } if id == entity_id)
                            {
                                tab.entity_removed = true;
                                tab.is_running = false;
                            }
                        }
                        if matches!(&self.active_entity, WorkspaceEntity::Agent { id } if id == entity_id)
                        {
                            self.active_entity_removed = true;
                            self.is_running = false;
                        }
                    }
                }
            }
        }
    }

    /// Synchronize live hive, session, and awakeable data from [`BeliefSnapshot`].
    pub fn apply_belief(&mut self, belief: &BeliefSnapshot) {
        self.belief_snapshot = belief.clone();
        self.belief_version = belief.version;
        if let Some(me) = belief.active_sessions.get(&self.session_id)
            && me.active_step > 0
        {
            self.active_step = me.active_step;
        }
        for tab in &mut self.tabs {
            if let Some(b) = belief.active_sessions.get(&tab.session_id)
                && b.active_step > 0
            {
                tab.active_step = b.active_step;
            }
        }
    }

    /// Advance 40ms animation & timeout state; returns `true` if a redraw is needed.
    pub fn tick_40ms(&mut self) -> bool {
        self.tick_40ms_at(Instant::now())
    }

    /// Deterministic version of [`Self::tick_40ms`] for unit tests.
    pub fn tick_40ms_at(&mut self, now: Instant) -> bool {
        let mut dirty = false;
        self.tick_count = self.tick_count.wrapping_add(1);

        let has_running_tool = self.transcript.iter().any(|row| {
            matches!(
                row,
                TranscriptRow::InlineTool {
                    status: ToolRowStatus::Running,
                    ..
                }
            )
        });
        let any_tab_running = self.is_running
            || has_running_tool
            || self
                .entity_activities
                .values()
                .any(|e| e.activity.is_active())
            || self
                .belief_snapshot
                .active_sessions
                .values()
                .any(|s| s.state == vikram_kernel::SessionState::Running)
            || self.tabs.iter().any(|t| {
                t.is_running
                    || t.transcript.iter().any(|r| {
                        matches!(
                            r,
                            TranscriptRow::InlineTool {
                                status: ToolRowStatus::Running,
                                ..
                            }
                        )
                    })
            });

        if any_tab_running && !self.reduced_motion {
            if self.scanner_dir_forward {
                if self.scanner_phase + 1 >= SCANNER_CELLS {
                    self.scanner_dir_forward = false;
                    self.scanner_phase = SCANNER_CELLS.saturating_sub(2);
                } else {
                    self.scanner_phase += 1;
                }
            } else if self.scanner_phase == 0 {
                self.scanner_dir_forward = true;
                self.scanner_phase = 1;
            } else {
                self.scanner_phase -= 1;
            }

            if self.tick_count.is_multiple_of(2) {
                self.spinner_frame = (self.spinner_frame + 1) % SPINNER_FRAMES.len();
            }
            dirty = true;
        }

        if let Some(deadline) = self.leader_until
            && now >= deadline
        {
            self.leader_until = None;
            dirty = true;
        }

        if let Some(deadline) = self.esc_interrupt_armed_until
            && now >= deadline
        {
            self.esc_interrupt_armed_until = None;
            dirty = true;
        }

        if self.toasts.prune_expired(now) {
            dirty = true;
        }

        dirty
    }

    /// Current braille spinner character.
    pub fn current_spinner_char(&self) -> char {
        SPINNER_FRAMES[self.spinner_frame % SPINNER_FRAMES.len()]
    }

    /// Current Claude-style starburst spinner glyph.
    pub fn current_starburst_char(&self) -> &'static str {
        STARBURST_FRAMES[self.spinner_frame % STARBURST_FRAMES.len()]
    }

    /// Current 6-frame 120ms Claude spinner glyph for active entities, or `None` when inactive.
    pub fn current_claude_spinner(&self, active: bool) -> Option<&'static str> {
        ClaudeSpinner::frame_for_tick(self.tick_count, active, self.reduced_motion)
    }

    /// Process a terminal `KeyEvent`, mutating UI state and returning `Op`s to submit.
    pub fn handle_key(&mut self, key: KeyEvent, viewport_width: u16) -> Vec<Op> {
        self.handle_key_at(key, viewport_width, Instant::now())
    }

    /// Deterministic version of [`Self::handle_key`] for unit tests.
    pub fn handle_key_at(&mut self, key: KeyEvent, viewport_width: u16, now: Instant) -> Vec<Op> {
        self.last_viewport_width = viewport_width;
        let ctx = KeyContext {
            leader_active: self.leader_until.is_some(),
            dialog_open: self.dialog.is_some(),
            autocomplete_open: self.prompt.autocomplete.is_some(),
            permission_open: self.pending_approval.is_some(),
            permission_reject_input: self
                .pending_approval
                .as_ref()
                .is_some_and(|p| p.reject_reason.is_some()),
            prompt_empty: self.prompt.is_empty(),
            prompt_at_col0: self.prompt.cursor_col == 0 && self.prompt.cursor_row == 0,
            prompt_single_line: self.prompt.is_single_line(),
            shell_mode: self.prompt.shell_mode,
        };

        let action = map_key_event(key, &ctx);
        if key.kind != crossterm::event::KeyEventKind::Release {
            self.selection = None;
        }
        if ctx.leader_active && !matches!(action, KeyAction::EnterLeader) {
            self.leader_until = None;
        }

        let mut ops = Vec::new();
        if let KeyAction::InsertChar(c) = action
            && matches!(self.dialog, Some(DialogState::Queue { .. }))
        {
            self.handle_queue_insert_char(c, &mut ops);
            return ops;
        }
        match action {
            KeyAction::None | KeyAction::CancelLeader => {}
            KeyAction::Quit => {
                self.should_quit = true;
                ops.push(Op::Shutdown);
            }
            KeyAction::EnterLeader => {
                self.leader_until = Some(now + LEADER_TIMEOUT);
            }
            KeyAction::OpenCommandPalette => {
                self.dialog = Some(DialogState::CommandPalette {
                    query: String::new(),
                    selected: 0,
                });
            }
            KeyAction::OpenThemePicker => {
                let idx = ThemeName::all()
                    .iter()
                    .position(|t| *t == self.theme.name)
                    .unwrap_or(0);
                self.dialog = Some(DialogState::ThemePicker { selected: idx });
            }
            KeyAction::CyclePermissionPosture => {
                let idx = TuiPermissionPosture::ALL
                    .iter()
                    .position(|p| *p == self.permission_posture)
                    .unwrap_or(0);
                let next = TuiPermissionPosture::ALL[(idx + 1) % TuiPermissionPosture::ALL.len()];
                self.pending_permission_switch = Some(next);
            }
            KeyAction::OpenSessionPicker => {
                self.dialog = Some(DialogState::SessionPicker {
                    query: String::new(),
                    selected: 0,
                });
            }
            KeyAction::OpenProviderPicker => {
                self.dialog = Some(DialogState::ProviderPicker {
                    query: String::new(),
                    selected: 0,
                    connect: false,
                });
            }
            KeyAction::OpenQueue => {
                self.dialog = Some(DialogState::Queue {
                    selected: 0,
                    mode: QueueDialogMode::List,
                    input: String::new(),
                });
            }
            KeyAction::ToggleSidebar => {
                let currently_open = self.sidebar_visible(viewport_width);
                self.sidebar_override = Some(!currently_open);
                if self.route == Route::Home && !currently_open {
                    self.route = Route::Session;
                }
            }
            KeyAction::CompactNow => {
                ops.push(Op::CompactNow);
                self.toasts
                    .push(ToastLevel::Info, "Compacting context...", now);
            }
            KeyAction::ShowModelInfo => {
                self.toasts.push(
                    ToastLevel::Info,
                    format!("{} ({})", self.model_label, self.provider_label),
                    now,
                );
            }
            KeyAction::ToggleThinking => {
                self.toggle_all_thinking(now);
            }
            KeyAction::CopyLastResponse => {
                self.copy_last_response_or_all(false, now);
            }
            KeyAction::PasteClipboard => {
                self.paste_from_clipboard_at(now);
            }
            KeyAction::MoveToBackground => {
                ops.extend(self.move_active_to_background_or_shell(now));
            }
            KeyAction::OpenLiveViewport => {
                if matches!(self.dialog, Some(DialogState::LiveViewportModal { .. })) {
                    self.dialog = None;
                    self.reset_viewport_zoom();
                    self.needs_terminal_clear = true;
                } else {
                    self.open_live_viewport_modal(now);
                }
            }
            KeyAction::NewSessionView => {
                self.transcript.clear();
                self.scroll_from_bottom = 0;
                self.route = Route::Home;
                self.toasts
                    .push(ToastLevel::Info, "Started new session view", now);
            }
            KeyAction::NewTab => {
                self.open_new_tab(now);
            }
            KeyAction::CloseTab => {
                self.close_active_tab(now);
            }
            KeyAction::ReopenTab => {
                self.reopen_closed_tab(now);
            }
            KeyAction::NextTab => {
                self.next_tab();
            }
            KeyAction::PrevTab => {
                self.prev_tab();
            }
            KeyAction::NextUnreadTab => {
                self.next_unread_tab();
            }
            KeyAction::PrevUnreadTab => {
                self.prev_unread_tab();
            }
            KeyAction::SelectTab(idx) => {
                self.select_tab(idx);
            }
            KeyAction::EscPressed => {
                if !self.is_running && !self.mouse_capture_enabled {
                    self.mouse_capture_enabled = true;
                    self.toasts.push(
                        ToastLevel::Info,
                        "Mouse capture enabled (drag to select + copy)",
                        now,
                    );
                } else if let Some(armed_until) = self.esc_interrupt_armed_until
                    && now < armed_until
                {
                    self.esc_interrupt_armed_until = None;
                    ops.push(Op::Interrupt);
                    self.toasts.push(ToastLevel::Warning, "Interrupt sent", now);
                } else {
                    self.esc_interrupt_armed_until = Some(now + ESC_INTERRUPT_TIMEOUT);
                }
            }
            KeyAction::ScrollUp(n) => {
                if self.dialog.is_some() {
                    self.move_dialog_selection(-(n as isize));
                } else if n == 1
                    && !self.prompt.history.is_empty()
                    && (self.prompt.is_empty() || self.prompt.history_cursor.is_some())
                {
                    self.prompt.history_up();
                } else {
                    self.scroll_from_bottom = self.scroll_from_bottom.saturating_add(n);
                }
            }
            KeyAction::ScrollDown(n) => {
                if self.dialog.is_some() {
                    self.move_dialog_selection(n as isize);
                } else if n == 1 && self.prompt.history_cursor.is_some() {
                    self.prompt.history_down();
                } else {
                    self.scroll_from_bottom = self.scroll_from_bottom.saturating_sub(n);
                }
            }
            KeyAction::CloseOverlay => {
                if self.manager_back_to_list() {
                } else if let Some(DialogState::Queue { mode, input, .. }) = self.dialog.as_mut()
                    && *mode != QueueDialogMode::List
                {
                    *mode = QueueDialogMode::List;
                    input.clear();
                } else if matches!(self.dialog, Some(DialogState::ApiKeyInput { .. }))
                    && let Some(DialogState::ApiKeyInput {
                        back_query,
                        back_selected,
                        ..
                    }) = self.dialog.take()
                {
                    self.dialog = Some(DialogState::ProviderPicker {
                        query: back_query,
                        selected: back_selected,
                        connect: true,
                    });
                } else if let Some(dlg) = self.dialog.take() {
                    match dlg {
                        DialogState::LiveViewportModal { .. } => {
                            self.reset_viewport_zoom();
                            self.needs_terminal_clear = true;
                        }
                        DialogState::AskUser { request_id, .. } => {
                            self.record_question_answer("cancelled");
                            ops.push(Op::AnswerAskUser {
                                request_id,
                                answer: "cancelled".to_owned(),
                            });
                        }
                        _ => {}
                    }
                } else if self.prompt.autocomplete.is_some() {
                    self.prompt.autocomplete = None;
                } else if let Some(perm) = self.pending_approval.as_mut() {
                    perm.reject_reason = None;
                }
            }
            KeyAction::AcceptAutocomplete => {
                if let Some(AutocompleteKind::Command) = self.prompt.accept_autocomplete() {
                    // Execute immediately if command matches cleanly without extra args.
                    let cmd = self.prompt.lines[0].trim().to_string();
                    if let Some(handled_ops) =
                        self.try_execute_slash_with_arg(&cmd, "", "", viewport_width, now)
                    {
                        self.prompt.lines = vec![String::new()];
                        self.prompt.cursor_row = 0;
                        self.prompt.cursor_col = 0;
                        ops.extend(handled_ops);
                    }
                }
            }
            KeyAction::SubmitPrompt => {
                if self.dialog.is_some() {
                    ops.extend(self.confirm_dialog(viewport_width, now));
                } else {
                    let raw_submission = self.prompt.lines.join("\n");
                    if let Some((text, chips)) = self.prompt.take_submission() {
                        let trimmed = text.trim();
                        let (cmd_word, arg) = trimmed
                            .split_once(char::is_whitespace)
                            .unwrap_or((trimmed, ""));
                        let raw_arg = raw_submission
                            .trim_start()
                            .split_once(char::is_whitespace)
                            .map(|(_, rest)| rest)
                            .unwrap_or("");
                        if trimmed.starts_with('/') && !trimmed.contains('\n') {
                            if let Some(handled_ops) = self.try_execute_slash_with_arg(
                                cmd_word,
                                arg.trim(),
                                raw_arg,
                                viewport_width,
                                now,
                            ) {
                                ops.extend(handled_ops);
                            } else {
                                self.prompt.autocomplete = None;
                                self.toasts.push(
                                    ToastLevel::Warning,
                                    format!("Unknown command `{cmd_word}` (try /help)"),
                                    now,
                                );
                            }
                        } else {
                            ops.extend(self.submit_user_prompt(text, chips));
                        }
                    } else if !self.pending_images.is_empty() {
                        ops.extend(self.submit_user_prompt(String::new(), Vec::new()));
                    }
                }
            }
            KeyAction::ClearPrompt => {
                if self.dialog.is_none() && self.pending_approval.is_none() {
                    self.prompt.clear();
                }
            }
            KeyAction::InsertNewline => {
                self.prompt.insert_newline();
            }
            KeyAction::EnterShellMode => {
                self.prompt.shell_mode = true;
            }
            KeyAction::ExitShellMode => {
                self.prompt.shell_mode = false;
            }
            KeyAction::InsertChar(c) => {
                if matches!(self.dialog, Some(DialogState::BotManager(_))) {
                    self.handle_bot_manager_char(c, now);
                    return ops;
                }
                if matches!(self.dialog, Some(DialogState::HiveManager(_))) {
                    self.handle_hive_manager_char(c, now);
                    return ops;
                }
                if let Some(DialogState::ActionPalette(pal)) = self.dialog.as_mut() {
                    if pal.filterable {
                        pal.query.push(c);
                        pal.selected = 0;
                    }
                    return ops;
                }
                match self.dialog.as_mut() {
                    Some(DialogState::CommandPalette { query, selected })
                    | Some(DialogState::SessionPicker { query, selected })
                    | Some(DialogState::ProviderPicker {
                        query, selected, ..
                    })
                    | Some(DialogState::ModelPicker {
                        query, selected, ..
                    }) => {
                        query.push(c);
                        *selected = 0;
                    }
                    Some(DialogState::ApiKeyInput { input, error, .. }) => {
                        input.push(c);
                        *error = None;
                    }
                    Some(DialogState::HiveChat { input, .. }) => {
                        input.push(c);
                    }
                    Some(DialogState::AskUser {
                        request_id,
                        choices,
                        input,
                        ..
                    }) => {
                        if input.is_empty()
                            && ('1'..='9').contains(&c)
                            && let Some(idx) = c.to_digit(10).map(|d| (d - 1) as usize)
                            && let Some(choice) = choices.get(idx).cloned()
                        {
                            let req_id = request_id.clone();
                            self.dialog = None;
                            self.record_question_answer(&choice);
                            ops.push(Op::AnswerAskUser {
                                request_id: req_id,
                                answer: choice,
                            });
                        } else {
                            input.push(c);
                        }
                    }
                    Some(DialogState::DiffViewer { .. }) if c == 'j' => {
                        self.move_dialog_selection(1);
                    }
                    Some(DialogState::DiffViewer { .. }) if c == 'k' => {
                        self.move_dialog_selection(-1);
                    }
                    Some(DialogState::TaskManager { items, selected }) => match c {
                        'k' | 'x' | 'K' | 'X' => {
                            if let Some(item) = items.get(*selected) {
                                self.pending_task_op = Some(PendingTaskOp::Kill(item.id.clone()));
                            }
                        }
                        'r' | 'R' => {
                            self.pending_task_op = Some(PendingTaskOp::Refresh);
                        }
                        _ => {}
                    },
                    Some(DialogState::LiveViewportModal { image_path, .. }) => match c {
                        'q' | 'Q' => {
                            self.dialog = None;
                            self.viewport_zoom = 1;
                            self.viewport_pan_x = 50;
                            self.viewport_pan_y = 50;
                            self.needs_terminal_clear = true;
                        }
                        '+' | '=' => {
                            self.viewport_zoom = (self.viewport_zoom + 1).min(4);
                        }
                        '-' => {
                            self.viewport_zoom = self.viewport_zoom.saturating_sub(1).max(1);
                            if self.viewport_zoom == 1 {
                                self.viewport_pan_x = 50;
                                self.viewport_pan_y = 50;
                            }
                        }
                        '0' => {
                            self.viewport_zoom = 1;
                            self.viewport_pan_x = 50;
                            self.viewport_pan_y = 50;
                        }
                        'h' if self.viewport_zoom > 1 => {
                            self.viewport_pan_x = self.viewport_pan_x.saturating_sub(15);
                        }
                        'l' if self.viewport_zoom > 1 => {
                            self.viewport_pan_x = self.viewport_pan_x.saturating_add(15).min(100);
                        }
                        'k' if self.viewport_zoom > 1 => {
                            self.viewport_pan_y = self.viewport_pan_y.saturating_sub(15);
                        }
                        'j' if self.viewport_zoom > 1 => {
                            self.viewport_pan_y = self.viewport_pan_y.saturating_add(15).min(100);
                        }
                        ' ' if self.media_stream_active => {
                            self.media_stream_paused = !self.media_stream_paused;
                            let msg = if self.media_stream_paused {
                                "Stream paused"
                            } else {
                                "Stream resumed"
                            };
                            self.toasts.push(ToastLevel::Info, msg, now);
                        }
                        's' | 'S' if self.media_stream_active => {
                            self.stop_media_stream(now);
                        }
                        'p' | 'P' => {
                            let proto = self.viewport_gfx.cycle_protocol();
                            self.needs_terminal_clear = true;
                            self.toasts.push(
                                ToastLevel::Info,
                                format!("Image protocol: {proto}"),
                                now,
                            );
                        }
                        'o' | 'O' => {
                            if let Some(path) = image_path.clone() {
                                self.pending_external_open = Some(path);
                                self.toasts.push(
                                    ToastLevel::Info,
                                    "Opening image in external viewer...",
                                    now,
                                );
                            } else {
                                self.toasts.push(
                                    ToastLevel::Warning,
                                    "No saved image file path to open externally",
                                    now,
                                );
                            }
                        }
                        _ => {}
                    },
                    Some(_) => {}
                    None => self.prompt.insert_char(c),
                }
            }
            KeyAction::Backspace => {
                if let Some(DialogState::ActionPalette(pal)) = self.dialog.as_mut() {
                    if pal.filterable {
                        pal.query.pop();
                        pal.selected = 0;
                    }
                    return ops;
                }
                if let Some(DialogState::BotManager(mgr)) = self.dialog.as_mut() {
                    match mgr.mode {
                        BotManagerMode::List => {}
                        BotManagerMode::ConfirmDelete => {
                            mgr.mode = BotManagerMode::List;
                            mgr.target = None;
                        }
                        _ => {
                            mgr.input.pop();
                            mgr.error = None;
                        }
                    }
                    return ops;
                }
                if let Some(DialogState::HiveManager(mgr)) = self.dialog.as_mut() {
                    match mgr.mode {
                        HiveManagerMode::List => {}
                        HiveManagerMode::ConfirmDelete => {
                            mgr.mode = HiveManagerMode::List;
                            mgr.target_id = None;
                            mgr.target_name = None;
                        }
                        _ => {
                            mgr.input.pop();
                            mgr.error = None;
                        }
                    }
                    return ops;
                }
                match self.dialog.as_mut() {
                    Some(DialogState::CommandPalette { query, selected })
                    | Some(DialogState::SessionPicker { query, selected })
                    | Some(DialogState::ProviderPicker {
                        query, selected, ..
                    })
                    | Some(DialogState::ModelPicker {
                        query, selected, ..
                    }) => {
                        query.pop();
                        *selected = 0;
                    }
                    Some(DialogState::ApiKeyInput { input, error, .. }) => {
                        input.pop();
                        *error = None;
                    }
                    Some(DialogState::HiveChat { input, .. })
                    | Some(DialogState::AskUser { input, .. }) => {
                        input.pop();
                    }
                    Some(DialogState::Queue { input, mode, .. })
                        if *mode != QueueDialogMode::List =>
                    {
                        input.pop();
                    }
                    Some(_) => {}
                    None => {
                        if self.prompt.is_empty()
                            && !self.pending_images.is_empty()
                            && !self.prompt.shell_mode
                        {
                            if let Some((name, _)) = self.pending_images.pop() {
                                self.toasts.push(
                                    ToastLevel::Info,
                                    format!("Removed attachment: {name}"),
                                    now,
                                );
                            }
                        } else {
                            self.prompt.backspace();
                        }
                    }
                }
            }
            KeyAction::Delete => {
                if self.dialog.is_none() {
                    self.prompt.delete();
                }
            }
            KeyAction::MoveLeft => {
                if matches!(self.dialog, Some(DialogState::LiveViewportModal { .. })) {
                    if self.viewport_zoom > 1 {
                        self.viewport_pan_x = self.viewport_pan_x.saturating_sub(15);
                    }
                } else if self.dialog.is_none() {
                    self.prompt.move_left();
                }
            }
            KeyAction::MoveRight => {
                if matches!(self.dialog, Some(DialogState::LiveViewportModal { .. })) {
                    if self.viewport_zoom > 1 {
                        self.viewport_pan_x = self.viewport_pan_x.saturating_add(15).min(100);
                    }
                } else if self.dialog.is_none() {
                    self.prompt.move_right();
                }
            }
            KeyAction::MoveUp => {
                if matches!(self.dialog, Some(DialogState::LiveViewportModal { .. })) {
                    if self.viewport_zoom > 1 {
                        self.viewport_pan_y = self.viewport_pan_y.saturating_sub(15);
                    }
                } else if self.dialog.is_some() {
                    self.move_dialog_selection(-1);
                } else if let Some(popup) = self.prompt.autocomplete.as_mut() {
                    if popup.items.is_empty() {
                        popup.selected = 0;
                    } else if popup.selected == 0 {
                        popup.selected = popup.items.len() - 1;
                    } else {
                        popup.selected -= 1;
                    }
                } else {
                    self.prompt.move_up();
                }
            }
            KeyAction::MoveDown => {
                if matches!(self.dialog, Some(DialogState::LiveViewportModal { .. })) {
                    if self.viewport_zoom > 1 {
                        self.viewport_pan_y = self.viewport_pan_y.saturating_add(15).min(100);
                    }
                } else if self.dialog.is_some() {
                    self.move_dialog_selection(1);
                } else if let Some(popup) = self.prompt.autocomplete.as_mut() {
                    if popup.items.is_empty() {
                        popup.selected = 0;
                    } else {
                        popup.selected = (popup.selected + 1) % popup.items.len();
                    }
                } else {
                    self.prompt.move_down();
                }
            }
            KeyAction::MoveHome => {
                self.prompt.move_home();
            }
            KeyAction::MoveEnd => {
                self.prompt.move_end();
            }
            KeyAction::KillToLineStart => {
                if self.dialog.is_none() {
                    self.prompt.kill_to_line_start();
                }
            }
            KeyAction::KillToLineEnd => {
                if self.dialog.is_none() {
                    self.prompt.kill_to_line_end();
                }
            }
            KeyAction::DeleteWordBack => {
                if self.dialog.is_none() {
                    self.prompt.delete_word_back();
                }
            }
            KeyAction::MoveWordLeft => {
                if self.dialog.is_none() {
                    self.prompt.move_word_left();
                }
            }
            KeyAction::MoveWordRight => {
                if self.dialog.is_none() {
                    self.prompt.move_word_right();
                }
            }
            KeyAction::PermissionPrevPill => {
                if let Some(perm) = self.pending_approval.as_mut() {
                    perm.selected_pill = (perm.selected_pill + 3) % 4;
                }
            }
            KeyAction::PermissionNextPill => {
                if let Some(perm) = self.pending_approval.as_mut() {
                    perm.selected_pill = (perm.selected_pill + 1) % 4;
                }
            }
            KeyAction::PermissionQuickPick(idx) => {
                if let Some(perm) = self.pending_approval.as_mut() {
                    perm.selected_pill = idx.min(3);
                    if let Some(op) = self.confirm_permission() {
                        ops.push(op);
                    }
                }
            }
            KeyAction::PermissionConfirm => {
                if let Some(op) = self.confirm_permission() {
                    ops.push(op);
                }
            }
            KeyAction::PermissionRejectChar(c) => {
                if let Some(perm) = self.pending_approval.as_mut()
                    && let Some(reason) = perm.reject_reason.as_mut()
                {
                    reason.push(c);
                }
            }
            KeyAction::PermissionRejectBackspace => {
                if let Some(perm) = self.pending_approval.as_mut()
                    && let Some(reason) = perm.reject_reason.as_mut()
                {
                    reason.pop();
                }
            }
            KeyAction::PermissionRejectCancel => {
                if let Some(perm) = self.pending_approval.as_mut()
                    && let Some(reason) = perm.reject_reason.as_mut()
                {
                    if reason.is_empty() {
                        perm.reject_reason = None;
                    } else {
                        reason.clear();
                    }
                }
            }
        }
        ops
    }

    /// Process a terminal `MouseEvent` (tab bar clicks, transcript toggles, and wheel scroll).
    pub fn handle_mouse(&mut self, mouse: MouseEvent) -> bool {
        self.handle_mouse_at(
            mouse,
            self.last_viewport_width,
            self.last_viewport_height,
            Instant::now(),
        )
    }

    /// Process a mouse event with explicit viewport width (for tests using default height).
    pub fn handle_mouse_with_width(&mut self, mouse: MouseEvent, viewport_width: u16) -> bool {
        self.handle_mouse_with_size(mouse, viewport_width, self.last_viewport_height)
    }

    /// Process a mouse event with explicit viewport size.
    pub fn handle_mouse_with_size(
        &mut self,
        mouse: MouseEvent,
        viewport_width: u16,
        viewport_height: u16,
    ) -> bool {
        self.handle_mouse_at(mouse, viewport_width, viewport_height, Instant::now())
    }

    /// Deterministic version of [`Self::handle_mouse`] for tests.
    pub fn handle_mouse_at(
        &mut self,
        mouse: MouseEvent,
        viewport_width: u16,
        viewport_height: u16,
        now: Instant,
    ) -> bool {
        self.last_viewport_width = viewport_width;
        self.last_viewport_height = viewport_height;

        if matches!(mouse.kind, MouseEventKind::Drag(MouseButton::Left))
            && let Some(sel) = self.selection.as_mut()
            && sel.dragging
        {
            sel.cursor = (mouse.column, mouse.row);
            return true;
        }

        if matches!(mouse.kind, MouseEventKind::Up(MouseButton::Left))
            && self.selection.as_ref().is_some_and(|s| s.dragging)
            && let Some(mut sel) = self.selection.take()
        {
            if sel.anchor == sel.cursor {
                if self.dialog.is_none()
                    && self.route == Route::Session
                    && let Some(target) = crate::render::transcript_click_target(
                        self,
                        mouse.column,
                        mouse.row,
                        viewport_width,
                        viewport_height,
                    )
                {
                    match target {
                        crate::render::TranscriptClick::JumpToLatest => {
                            self.scroll_from_bottom = 0;
                            return true;
                        }
                        crate::render::TranscriptClick::Row(idx) => {
                            return self.toggle_transcript_row(idx);
                        }
                    }
                }
                return true;
            }
            sel.dragging = false;
            let copied =
                crate::render::extract_selected_text(self, viewport_width, viewport_height, sel);
            if !copied.is_empty() {
                let chars = copied.chars().count();
                self.selection = Some(sel);
                self.pending_clipboard_copy = Some(copied);
                self.toasts.push(
                    ToastLevel::Success,
                    format!("Copied {chars} chars to clipboard"),
                    now,
                );
            }
            return true;
        }

        if mouse.row == 0 {
            match mouse.kind {
                MouseEventKind::Down(MouseButton::Left) => {
                    self.selection = None;
                    let layout = compute_tab_bar_layout(self, viewport_width);
                    if let (Some(px0), Some(px1)) = (layout.plus_x_start, layout.plus_x_end)
                        && mouse.column >= px0
                        && mouse.column < px1
                    {
                        self.open_new_tab(now);
                        return true;
                    }
                    let in_before = matches!(
                        (layout.before_x_start, layout.before_x_end),
                        (Some(bx0), Some(bx1)) if mouse.column >= bx0 && mouse.column < bx1
                    );
                    if in_before {
                        if let Some(first) = layout.pills.first()
                            && first.tab_index > 0
                        {
                            self.select_tab(first.tab_index - 1);
                        }
                        return true;
                    }
                    let in_after = matches!(
                        (layout.after_x_start, layout.after_x_end),
                        (Some(ax0), Some(ax1)) if mouse.column >= ax0 && mouse.column < ax1
                    );
                    if in_after {
                        if let Some(last) = layout.pills.last()
                            && last.tab_index + 1 < self.tabs.len()
                        {
                            self.select_tab(last.tab_index + 1);
                        }
                        return true;
                    }
                    if let Some(pill) = layout
                        .pills
                        .iter()
                        .find(|p| mouse.column >= p.x_start && mouse.column < p.x_end)
                    {
                        if mouse.column >= pill.close_x_start && mouse.column < pill.close_x_end {
                            self.close_tab(pill.tab_index, now);
                        } else {
                            self.select_tab(pill.tab_index);
                        }
                        return true;
                    }
                    return false;
                }
                MouseEventKind::Down(MouseButton::Middle) => {
                    self.selection = None;
                    let layout = compute_tab_bar_layout(self, viewport_width);
                    if let Some(pill) = layout
                        .pills
                        .iter()
                        .find(|p| mouse.column >= p.x_start && mouse.column < p.x_end)
                    {
                        self.close_tab(pill.tab_index, now);
                        return true;
                    }
                    return false;
                }
                _ => {}
            }
        } else if matches!(mouse.kind, MouseEventKind::Down(MouseButton::Left))
            && self.dialog.is_none()
            && self.prompt.autocomplete.is_some()
            && let Some(item_idx) = crate::render::autocomplete_click_target(
                self,
                mouse.column,
                mouse.row,
                viewport_width,
                viewport_height,
            )
        {
            self.selection = None;
            if let Some(popup) = self.prompt.autocomplete.as_mut()
                && item_idx < popup.items.len()
            {
                popup.selected = item_idx;
            }
            if let Some(AutocompleteKind::Command) = self.prompt.accept_autocomplete() {
                let cmd = self.prompt.lines[0].trim().to_string();
                if let Some(handled_ops) =
                    self.try_execute_slash_with_arg(&cmd, "", "", viewport_width, now)
                {
                    self.prompt.lines = vec![String::new()];
                    self.prompt.cursor_row = 0;
                    self.prompt.cursor_col = 0;
                    self.pending_mouse_ops.extend(handled_ops);
                }
            }
            return true;
        } else if matches!(mouse.kind, MouseEventKind::Moved) {
            let next_hover = if self.dialog.is_none() && self.route == Route::Session {
                crate::render::sidebar_click_target(
                    self,
                    mouse.column,
                    mouse.row,
                    viewport_width,
                    viewport_height,
                )
            } else {
                None
            };
            if next_hover != self.hovered_sidebar {
                self.hovered_sidebar = next_hover;
                return true;
            }
            return false;
        } else if matches!(mouse.kind, MouseEventKind::Down(MouseButton::Left))
            && self.dialog.is_none()
            && self.route == Route::Session
            && let Some(hit) = crate::render::sidebar_click_target(
                self,
                mouse.column,
                mouse.row,
                viewport_width,
                viewport_height,
            )
        {
            self.selection = None;
            return match hit {
                SidebarHitTarget::Agent { id, name } => {
                    self.open_entity_tab(WorkspaceEntity::Agent { id }, &name, now)
                }
                SidebarHitTarget::Bot { id, name } => {
                    self.open_entity_tab(WorkspaceEntity::Bot { id }, &name, now)
                }
                SidebarHitTarget::Hive { id, name } => {
                    self.open_entity_tab(WorkspaceEntity::Hive { id }, &name, now)
                }
                SidebarHitTarget::LiveViewport => {
                    self.open_live_viewport_modal(now);
                    true
                }
            };
        } else if matches!(mouse.kind, MouseEventKind::Down(MouseButton::Left))
            && self.dialog.is_none()
        {
            self.selection = Some(TextSelection {
                anchor: (mouse.column, mouse.row),
                cursor: (mouse.column, mouse.row),
                dragging: true,
            });
            return true;
        }

        match mouse.kind {
            MouseEventKind::ScrollUp => {
                if self.dialog.is_some() {
                    let step = if matches!(
                        self.dialog,
                        Some(
                            DialogState::DiffViewer { .. }
                                | DialogState::DoctorPanel { .. }
                                | DialogState::RuntimeInspector { .. }
                                | DialogState::HiveChat { .. }
                        )
                    ) {
                        -3
                    } else {
                        -1
                    };
                    self.move_dialog_selection(step);
                    return true;
                }
                self.scroll_from_bottom = self.scroll_from_bottom.saturating_add(3);
                true
            }
            MouseEventKind::ScrollDown => {
                if self.dialog.is_some() {
                    let step = if matches!(
                        self.dialog,
                        Some(
                            DialogState::DiffViewer { .. }
                                | DialogState::DoctorPanel { .. }
                                | DialogState::RuntimeInspector { .. }
                                | DialogState::HiveChat { .. }
                        )
                    ) {
                        3
                    } else {
                        1
                    };
                    self.move_dialog_selection(step);
                    return true;
                }
                let prev = self.scroll_from_bottom;
                self.scroll_from_bottom = self.scroll_from_bottom.saturating_sub(3);
                self.scroll_from_bottom != prev
            }
            _ => false,
        }
    }

    /// Filtered palette commands for the active `CommandPalette` query.
    pub fn filtered_palette_commands(&self) -> Vec<PaletteCommand> {
        let query = match &self.dialog {
            Some(DialogState::CommandPalette { query, .. }) => query.as_str(),
            _ => "",
        };
        let mut items: Vec<(i32, PaletteCommand)> = PaletteCommand::all()
            .iter()
            .copied()
            .filter_map(|cmd| fuzzy_score(query, cmd.label()).map(|score| (score, cmd)))
            .collect();
        items.sort_by_key(|item| std::cmp::Reverse(item.0));
        items.into_iter().map(|(_, c)| c).collect()
    }

    /// Filtered past SQLite sessions for `DialogState::SessionPicker`.
    /// When inside a Bot or Hive workspace tab, scoped strictly to that entity's sessions.
    pub fn filtered_sessions(&self) -> Vec<vikram_kernel::SessionSummary> {
        let query = match &self.dialog {
            Some(DialogState::SessionPicker { query, .. }) => query.as_str(),
            _ => "",
        };
        let scoped_entity = self.active_entity.is_bot_or_hive();
        let mut pool: Vec<vikram_kernel::SessionSummary> = if scoped_entity {
            let mut list: Vec<vikram_kernel::SessionSummary> = self
                .runtime_info
                .recent_sessions
                .iter()
                .filter(|s| self.active_entity.matches_session_id(&s.session_id))
                .cloned()
                .collect();
            if !list.iter().any(|s| s.session_id == self.session_id) {
                list.push(vikram_kernel::SessionSummary {
                    session_id: self.session_id.clone(),
                    event_count: self.transcript.len() as u64,
                    last_ts_ms: 0,
                    preview: "Current session".to_owned(),
                });
            }
            list
        } else {
            self.runtime_info.recent_sessions.clone()
        };

        let mut items: Vec<(i32, vikram_kernel::SessionSummary)> = pool
            .drain(..)
            .filter_map(|s| {
                let score = fuzzy_score(query, &s.session_id).max(fuzzy_score(query, &s.preview));
                score.map(|sc| (sc, s))
            })
            .collect();
        if !query.is_empty() {
            items.sort_by_key(|item| std::cmp::Reverse(item.0));
        }
        items.into_iter().map(|(_, s)| s).collect()
    }

    /// Filtered providers for `DialogState::ProviderPicker`.
    pub fn filtered_providers(&self) -> Vec<&crate::TuiProviderItem> {
        let query = match &self.dialog {
            Some(DialogState::ProviderPicker { query, .. }) => query.as_str(),
            _ => "",
        };
        let mut items: Vec<(i32, &crate::TuiProviderItem)> = self
            .runtime_info
            .providers
            .iter()
            .filter_map(|p| {
                let score = fuzzy_score(query, &p.id)
                    .max(fuzzy_score(query, &p.name))
                    .max(fuzzy_score(query, &p.model));
                score.map(|sc| (sc, p))
            })
            .collect();
        if !query.is_empty() {
            items.sort_by_key(|item| std::cmp::Reverse(item.0));
        }
        items.into_iter().map(|(_, p)| p).collect()
    }

    /// Filtered model IDs for `DialogState::ModelPicker`; the active model sorts first on empty query.
    pub fn filtered_models(&self) -> Vec<String> {
        let (query, models): (&str, &[String]) = match &self.dialog {
            Some(DialogState::ModelPicker { query, models, .. }) => {
                (query.as_str(), models.as_slice())
            }
            _ => ("", &[]),
        };
        let mut items: Vec<(i32, &str)> = models
            .iter()
            .map(String::as_str)
            .filter_map(|m| fuzzy_score(query, m).map(|sc| (sc, m)))
            .collect();
        if !query.is_empty() {
            items.sort_by_key(|item| std::cmp::Reverse(item.0));
        } else {
            items.sort_by_key(|(_, m)| usize::from(!m.eq_ignore_ascii_case(&self.model_label)));
        }
        items.into_iter().map(|(_, m)| m.to_owned()).collect()
    }

    /// Opens the `/model` picker for `provider_id` and queues a live model-list fetch.
    pub fn open_model_picker(&mut self, provider_id: String) {
        self.dialog = Some(DialogState::ModelPicker {
            provider_id: provider_id.clone(),
            query: String::new(),
            selected: 0,
            models: Vec::new(),
            note: Some("Loading models…".to_owned()),
        });
        self.pending_model_fetch = Some(provider_id);
    }

    /// Handles `/provider <id>`: opens the model picker first when the provider has no default model.
    fn provider_arg_switch(&mut self, arg: &str) {
        if let Some(item) = self
            .runtime_info
            .providers
            .iter()
            .find(|p| p.id.eq_ignore_ascii_case(arg))
            && item.model.trim().is_empty()
        {
            let pid = item.id.clone();
            self.open_model_picker(pid);
            return;
        }
        self.pending_provider_switch = Some((arg.to_owned(), None));
    }

    /// Opens the `/connect` API-key prompt for a provider missing credentials.
    pub fn open_api_key_input(
        &mut self,
        item: &crate::TuiProviderItem,
        back_query: String,
        back_selected: usize,
    ) {
        self.dialog = Some(DialogState::ApiKeyInput {
            provider_id: item.id.clone(),
            provider_name: item.name.clone(),
            env_name: item.api_key_env.clone(),
            input: String::new(),
            error: None,
            back_query,
            back_selected,
        });
    }

    /// Drains any `Op`s queued by mouse clicks (e.g. clicking `/compact` or `/quit`).
    pub fn drain_mouse_ops(&mut self) -> Vec<Op> {
        std::mem::take(&mut self.pending_mouse_ops)
    }

    /// Applies the outcome of a live provider/model hot-swap triggered from `/provider` or `/model`.
    pub fn apply_provider_switch_result(
        &mut self,
        res: std::result::Result<(String, String), String>,
    ) {
        let now = Instant::now();
        match res {
            Ok((new_provider, new_model)) => {
                self.provider_label = new_provider.clone();
                self.model_label = new_model.clone();
                self.toasts.push(
                    ToastLevel::Success,
                    format!("Switched to {new_provider} · {new_model}"),
                    now,
                );
            }
            Err(err) => {
                self.toasts.push(ToastLevel::Error, err, now);
            }
        }
    }

    /// Applies the outcome of a `/connect` API-key flow; an empty model means the provider
    /// has no default, so the model picker opens next.
    pub fn apply_provider_connect_result(
        &mut self,
        res: std::result::Result<(String, String), String>,
    ) {
        let now = Instant::now();
        match res {
            Ok((pid, model)) if model.trim().is_empty() => {
                self.toasts.push(
                    ToastLevel::Success,
                    format!("Connected {pid} — choose a model"),
                    now,
                );
                self.open_model_picker(pid);
            }
            other => self.apply_provider_switch_result(other),
        }
    }

    /// Fills the open `/model` picker with a fetched model list, or records the failure.
    pub fn apply_model_fetch_result(&mut self, res: std::result::Result<Vec<String>, String>) {
        if let Some(DialogState::ModelPicker { models, note, .. }) = self.dialog.as_mut() {
            match res {
                Ok(list) => {
                    *models = list;
                    *note = None;
                }
                Err(err) => {
                    *models = Vec::new();
                    *note = Some(format!(
                        "Could not load models: {err} — use `/model <id>` to set one manually"
                    ));
                }
            }
        }
    }

    /// Applies the outcome of a permission posture change triggered from `/permissions`.
    pub fn apply_permission_switch_result(
        &mut self,
        posture: TuiPermissionPosture,
        res: std::result::Result<(), String>,
    ) {
        let now = Instant::now();
        match res {
            Ok(()) => {
                self.permission_posture = posture;
                self.toasts.push(
                    ToastLevel::Success,
                    format!("Permissions: {}", posture.label()),
                    now,
                );
            }
            Err(err) => {
                self.toasts.push(ToastLevel::Error, err, now);
            }
        }
    }

    /// Applies the outcome of a thinking / reasoning change triggered from `/thinking`.
    pub fn apply_reasoning_switch_result(
        &mut self,
        mode: TuiReasoningMode,
        res: std::result::Result<(), String>,
    ) {
        let now = Instant::now();
        match res {
            Ok(()) => {
                self.reasoning_mode = mode;
                self.toasts.push(
                    ToastLevel::Success,
                    format!("Thinking: {}", mode.label()),
                    now,
                );
            }
            Err(err) => {
                self.toasts.push(ToastLevel::Error, err, now);
            }
        }
    }

    /// Opens or switches to a session tab hydrated from `KernelStore` replay `events`.
    pub fn resume_session_from_events(&mut self, session_id: &str, events: &[Event]) {
        self.save_active_tab();
        if let Some(existing_idx) = self.tabs.iter().position(|t| t.session_id == session_id) {
            self.active_tab = existing_idx;
            self.load_active_tab();
        } else {
            let preview_title = self
                .runtime_info
                .recent_sessions
                .iter()
                .find(|s| s.session_id == session_id)
                .map(|s| truncate_tab_title(&s.preview, 24))
                .filter(|t| !t.trim().is_empty())
                .unwrap_or_else(|| truncate_tab_title(session_id, 24));
            let tab = SessionTabState {
                entity: WorkspaceEntity::Session {
                    id: session_id.to_owned(),
                },
                session_id: session_id.to_owned(),
                title: preview_title,
                route: Route::Session,
                transcript: Vec::new(),
                pending_approval: None,
                usage: TokenUsage::default(),
                is_running: false,
                active_step: 0,
                steps: 0,
                scroll_from_bottom: 0,
                current_epoch: 1,
                unread: None,
                entity_removed: false,
                last_hydrated_seq: 0,
                backgrounded: false,
                queued_messages: Vec::new(),
            };
            self.tabs.push(tab);
            self.active_tab = self.tabs.len() - 1;
            self.load_active_tab();
        }
        self.transcript.clear();
        self.usage = TokenUsage::default();
        self.active_step = 0;
        self.steps = 0;
        self.pending_approval = None;
        for ev in events {
            self.apply_event(ev);
        }
        self.is_running = false;
        self.route = Route::Session;
        self.scroll_from_bottom = 0;
        self.persist_tabs();
    }

    fn confirm_permission(&mut self) -> Option<Op> {
        let perm = self.pending_approval.as_mut()?;
        match perm.selected_pill {
            0 => {
                let request_id = perm.request_id.clone();
                self.pending_approval = None;
                Some(Op::Approve {
                    request_id,
                    decision: ApprovalDecision::AllowOnce,
                })
            }
            1 => {
                let request_id = perm.request_id.clone();
                self.pending_approval = None;
                Some(Op::Approve {
                    request_id,
                    decision: ApprovalDecision::AllowSession,
                })
            }
            3 => {
                let request_id = perm.request_id.clone();
                self.pending_approval = None;
                Some(Op::Approve {
                    request_id,
                    decision: ApprovalDecision::AllowAlways,
                })
            }
            _ => {
                if let Some(reason) = perm.reject_reason.take() {
                    let request_id = perm.request_id.clone();
                    let trimmed = reason.trim().to_string();
                    self.pending_approval = None;
                    Some(Op::Approve {
                        request_id,
                        decision: ApprovalDecision::Deny {
                            reason: (!trimmed.is_empty()).then_some(trimmed),
                        },
                    })
                } else {
                    perm.reject_reason = Some(String::new());
                    None
                }
            }
        }
    }

    pub(crate) fn push_notice(&mut self, text: String, is_error: bool) {
        self.route = Route::Session;
        self.scroll_from_bottom = 0;
        self.transcript
            .push(TranscriptRow::SystemNotice { text, is_error });
        self.save_active_tab();
    }

    /// Attach the operator's answer to the most recent unanswered question row.
    fn record_question_answer(&mut self, answer: &str) {
        for row in self.transcript.iter_mut().rev() {
            if let TranscriptRow::QuestionNotice { answer: slot, .. } = row {
                if slot.is_none() {
                    *slot = Some(answer.to_owned());
                }
                break;
            }
        }
        self.save_active_tab();
    }

    /// Inspect `.vikram/memory` for consolidated `MEMORY.md` lines and compiled skills.
    pub(crate) fn dream_workspace_status(&self) -> (Option<usize>, Vec<String>) {
        let mem_dir = self.workspace_root.join(".vikram").join("memory");
        let memory_lines = std::fs::read_to_string(mem_dir.join("MEMORY.md"))
            .ok()
            .map(|content| content.lines().count());

        let mut compiled_skills = Vec::new();
        let skills_dir = mem_dir.join("skills");
        if let Ok(entries) = std::fs::read_dir(&skills_dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir()
                    && path.join("SKILL.md").is_file()
                    && let Some(name) = entry.file_name().to_str()
                {
                    compiled_skills.push(name.to_owned());
                }
            }
        }
        compiled_skills.sort();
        (memory_lines, compiled_skills)
    }

    fn dream_workspace_status_summary(&self) -> String {
        let (memory_lines, compiled_skills) = self.dream_workspace_status();
        let mem_part = match memory_lines {
            Some(lines) => format!("MEMORY.md ({lines} lines)"),
            None => "MEMORY.md (none)".to_owned(),
        };
        let skills_part = if compiled_skills.is_empty() {
            "0 compiled skills".to_owned()
        } else {
            format!(
                "{} compiled skill(s): {}",
                compiled_skills.len(),
                compiled_skills.join(", ")
            )
        };
        format!("Dreamer consolidation status: {mem_part}, {skills_part}.")
    }

    fn export_active_transcript(&mut self, now: Instant) {
        let export_dir = self.workspace_root.join(".vikram").join("exports");
        if let Err(err) = std::fs::create_dir_all(&export_dir) {
            self.toasts
                .push(ToastLevel::Error, format!("Export failed: {err}"), now);
            return;
        }
        let safe_id: String = self
            .session_id
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        let file_path = export_dir.join(format!("{safe_id}.md"));
        let mut md = vec![
            format!("# Vikram Session `{}`", self.session_id),
            format!(
                "Provider: `{}` · Model: `{}`",
                self.provider_label, self.model_label
            ),
            String::new(),
        ];
        for row in &self.transcript {
            match row {
                TranscriptRow::UserCard { text, .. } => {
                    md.push(format!("## User\n\n{text}\n"));
                }
                TranscriptRow::ThinkingBlock { text, .. } => {
                    md.push(format!("### Thinking\n\n```text\n{text}\n```\n"));
                }
                TranscriptRow::AssistantText { text, .. } => {
                    md.push(format!("## Vikram\n\n{text}\n"));
                }
                TranscriptRow::InlineTool {
                    tool,
                    summary,
                    status,
                    duration_ms,
                    error,
                    ..
                } => {
                    let s = summary.as_deref().unwrap_or("");
                    let ms = duration_ms.map(|d| format!(" ({d}ms)")).unwrap_or_default();
                    let err_txt = error
                        .as_deref()
                        .map(|e| format!(" — error: {e}"))
                        .unwrap_or_default();
                    md.push(format!("- `{tool}` [{status:?}] {s}{ms}{err_txt}"));
                }
                TranscriptRow::CompactionDivider {
                    folded_messages,
                    saved_chars,
                    ..
                } => {
                    md.push(format!(
                        "\n---\n*Compacted {folded_messages} msgs ({saved_chars} chars saved)*\n"
                    ));
                }
                TranscriptRow::StopGateNotice { gate, reason } => {
                    md.push(format!("> Stop gate `{gate}`: {reason}"));
                }
                TranscriptRow::QuestionNotice {
                    question,
                    choices,
                    answer,
                } => {
                    md.push(format!("### Question\n\n{question}\n"));
                    for (idx, choice) in choices.iter().enumerate() {
                        md.push(format!("{}. {choice}", idx + 1));
                    }
                    if let Some(answer) = answer {
                        let shown = if answer == "cancelled" {
                            "Skipped"
                        } else {
                            answer.as_str()
                        };
                        md.push(format!("\n**Answer:** {shown}\n"));
                    }
                }
                TranscriptRow::SystemNotice { text, .. } => {
                    md.push(format!("> {text}"));
                }
            }
        }
        match std::fs::write(&file_path, md.join("\n")) {
            Ok(()) => {
                self.toasts.push(
                    ToastLevel::Success,
                    format!("Exported to {}", file_path.display()),
                    now,
                );
            }
            Err(err) => {
                self.toasts
                    .push(ToastLevel::Error, format!("Export failed: {err}"), now);
            }
        }
    }

    /// Return `true` when the active transcript currently has a running `shell.run` tool.
    pub fn has_running_shell_tool(&self) -> bool {
        self.transcript.iter().any(|row| {
            matches!(
                row,
                TranscriptRow::InlineTool {
                    tool,
                    status: ToolRowStatus::Running,
                    ..
                } if tool == "shell.run"
            )
        })
    }

    /// Detach an active `shell.run` command into the background, or move the active tab.
    pub fn move_active_to_background_or_shell(&mut self, now: Instant) -> Vec<Op> {
        if self.has_running_shell_tool() {
            self.toasts.push(
                ToastLevel::Info,
                "Moved running shell command to background",
                now,
            );
            vec![Op::BackgroundActiveTool]
        } else {
            self.move_active_to_background(now);
            vec![]
        }
    }

    /// Move the active running tab into the background without stopping its execution.
    pub fn move_active_to_background(&mut self, now: Instant) {
        if !self.is_running {
            self.toasts.push(
                ToastLevel::Info,
                "Nothing is currently running in this tab",
                now,
            );
            return;
        }
        self.save_active_tab();
        let moved_title = self
            .tabs
            .get(self.active_tab)
            .map(|t| t.title.clone())
            .unwrap_or_else(|| "task".to_owned());
        if let Some(tab) = self.tabs.get_mut(self.active_tab) {
            tab.backgrounded = true;
        }
        let idle_idx = self
            .tabs
            .iter()
            .enumerate()
            .position(|(i, t)| i != self.active_tab && !t.is_running);
        if let Some(idx) = idle_idx {
            self.active_tab = idx;
            self.load_active_tab();
        } else {
            let tab = self.fresh_tab();
            self.tabs.push(tab);
            self.active_tab = self.tabs.len() - 1;
            self.load_active_tab();
        }
        self.persist_tabs();
        self.toasts.push(
            ToastLevel::Info,
            format!("Moved '{moved_title}' to background — still running"),
            now,
        );
    }

    fn copy_last_response_or_all(&mut self, all: bool, now: Instant) {
        let text = if all {
            let mut parts = Vec::new();
            for row in &self.transcript {
                match row {
                    TranscriptRow::UserCard { text, .. } if !text.is_empty() => {
                        parts.push(format!("User:\n{text}"));
                    }
                    TranscriptRow::AssistantText { text, .. } if !text.is_empty() => {
                        parts.push(text.clone());
                    }
                    TranscriptRow::InlineTool {
                        tool,
                        summary,
                        output_preview,
                        error,
                        ..
                    } => {
                        let mut block = match summary.as_deref().filter(|s| !s.is_empty()) {
                            Some(s) => format!("[{tool}] {s}"),
                            None => format!("[{tool}]"),
                        };
                        if let Some(out) = output_preview.as_deref().filter(|s| !s.is_empty()) {
                            block.push('\n');
                            block.push_str(out);
                        }
                        if let Some(err) = error.as_deref().filter(|s| !s.is_empty()) {
                            block.push_str("\nerror: ");
                            block.push_str(err);
                        }
                        parts.push(block);
                    }
                    TranscriptRow::StopGateNotice { gate, reason } => {
                        parts.push(format!("[stop gate {gate}] {reason}"));
                    }
                    TranscriptRow::QuestionNotice {
                        question,
                        choices,
                        answer,
                    } => {
                        let mut block = format!("Question: {question}");
                        for (idx, choice) in choices.iter().enumerate() {
                            block.push_str(&format!("\n{}. {choice}", idx + 1));
                        }
                        if let Some(answer) = answer {
                            block.push_str(&format!("\nAnswer: {answer}"));
                        }
                        parts.push(block);
                    }
                    TranscriptRow::SystemNotice { text, .. } if !text.is_empty() => {
                        parts.push(text.clone());
                    }
                    _ => {}
                }
            }
            parts.join("\n\n")
        } else {
            self.transcript
                .iter()
                .rev()
                .find_map(|row| match row {
                    TranscriptRow::AssistantText { text, .. } if !text.trim().is_empty() => {
                        Some(text.clone())
                    }
                    _ => None,
                })
                .unwrap_or_default()
        };

        if text.is_empty() {
            self.toasts
                .push(ToastLevel::Warning, "Nothing to copy", now);
            return;
        }
        let chars = text.chars().count();
        self.pending_clipboard_copy = Some(text);
        self.toasts.push(
            ToastLevel::Success,
            format!("Copied {chars} chars to clipboard"),
            now,
        );
    }

    fn push_tasks_notice(&mut self) {
        let mut lines = Vec::new();
        for (idx, tab) in self.tabs.iter().enumerate() {
            let (running, step) = if idx == self.active_tab {
                (self.is_running, self.active_step)
            } else {
                (tab.is_running, tab.active_step)
            };
            if running || tab.backgrounded {
                let status = if tab.backgrounded {
                    "background"
                } else {
                    "running"
                };
                lines.push(format!(
                    "  Tab {} · {} · step {} ({})",
                    idx + 1,
                    tab.title,
                    step,
                    status
                ));
            }
        }
        if lines.is_empty() {
            self.push_notice("No running or backgrounded tasks.".to_owned(), false);
        } else {
            let mut out = vec![format!("Tasks ({}):", lines.len())];
            out.extend(lines);
            self.push_notice(out.join("\n"), false);
        }
    }

    /// Submit a user prompt (or expanded custom command) to the active session tab.
    pub fn submit_user_prompt(&mut self, text: String, mut chips: Vec<String>) -> Vec<Op> {
        self.route = Route::Session;
        self.scroll_from_bottom = 0;
        if let Some(tab) = self.tabs.get_mut(self.active_tab)
            && tab.title == "New session"
        {
            tab.title = derive_tab_title(if text.trim().is_empty() {
                "Image attachment"
            } else {
                &text
            });
        }
        if let WorkspaceEntity::Hive { id } = &self.active_entity {
            let hive_id = id.clone();
            let ts_ms = vikram_kernel::now_ms();
            let local_msg = crate::TuiHiveMessage {
                from_member: "user".to_owned(),
                to_member: None,
                body: text.clone(),
                ts_ms,
            };
            if let Some(hive) = self
                .runtime_info
                .hive_details
                .iter_mut()
                .find(|h| h.id == hive_id || h.name.eq_ignore_ascii_case(&hive_id))
            {
                hive.messages.push(local_msg.clone());
            }
            self.hive_session_messages
                .entry(self.session_id.clone())
                .or_default()
                .push(local_msg);
            self.pending_hive_post = Some((hive_id, text.clone()));
        }
        for (filename, _) in &self.pending_images {
            chips.push(format!("[img: {filename}]"));
        }
        self.transcript.push(TranscriptRow::UserCard {
            text: text.clone(),
            permission_posture: self.permission_posture,
            chips,
        });
        let delivery = if self.is_running {
            DeliveryMode::Steer
        } else {
            DeliveryMode::Queue
        };
        let op = if !self.pending_images.is_empty() {
            let images: Vec<vikram_kernel::ImageAttachment> =
                self.pending_images.drain(..).map(|(_, att)| att).collect();
            Op::UserPromptMultimodal {
                text,
                images,
                delivery,
            }
        } else {
            Op::UserPrompt { text, delivery }
        };
        self.persist_tabs();
        vec![op]
    }

    /// Open the Hive group chat modal for `hive_id_or_name`, queuing a blackboard message refresh.
    pub fn open_hive_chat(&mut self, hive_id_or_name: &str) -> bool {
        if let Some(hive) = self
            .runtime_info
            .hive_details
            .iter()
            .find(|h| h.id == hive_id_or_name || h.name.eq_ignore_ascii_case(hive_id_or_name))
            .cloned()
        {
            self.pending_hive_refresh = Some(hive.id.clone());
            self.dialog = Some(DialogState::HiveChat {
                hive_id: hive.id,
                hive_name: hive.name,
                description: hive.description,
                members: hive.members,
                messages: hive.messages,
                input: String::new(),
                scroll: 0,
            });
            return true;
        }
        if let Some((name, members)) = self
            .runtime_info
            .hives
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(hive_id_or_name))
            .cloned()
        {
            self.pending_hive_refresh = Some(name.clone());
            self.dialog = Some(DialogState::HiveChat {
                hive_id: name.clone(),
                hive_name: name,
                description: format!("{members} member(s)"),
                members: Vec::new(),
                messages: Vec::new(),
                input: String::new(),
                scroll: 0,
            });
            return true;
        }
        false
    }

    pub fn open_bot_tab(&mut self, name_or_id: &str, now: Instant) -> bool {
        let name = self
            .runtime_info
            .bot_details
            .iter()
            .find(|b| b.name.eq_ignore_ascii_case(name_or_id))
            .map(|b| b.name.clone())
            .or_else(|| {
                self.runtime_info
                    .bots
                    .iter()
                    .find(|(n, _)| n.eq_ignore_ascii_case(name_or_id))
                    .map(|(n, _)| n.clone())
            });
        let Some(name) = name else {
            return false;
        };
        self.open_entity_tab(WorkspaceEntity::Bot { id: name.clone() }, &name, now)
    }

    /// Open the read-only doctor panel; check data is filled in by the event loop.
    pub fn open_doctor_panel(&mut self) {
        self.dialog = Some(DialogState::DoctorPanel {
            checks: Vec::new(),
            note: Some(DoctorPanelNote::Loading),
            scroll: 0,
        });
    }

    /// Replace the doctor panel contents, keeping the panel open.
    pub fn set_doctor_panel(
        &mut self,
        checks: Vec<crate::TuiDoctorCheck>,
        note: Option<DoctorPanelNote>,
    ) {
        self.dialog = Some(DialogState::DoctorPanel {
            checks,
            note,
            scroll: 0,
        });
    }

    /// Open the read-only unified runtime inspector; snapshot data is filled in by the event loop.
    pub fn open_runtime_inspector(&mut self) {
        self.dialog = Some(DialogState::RuntimeInspector {
            entries: Vec::new(),
            note: Some(RuntimeInspectorNote::Loading),
            scroll: 0,
        });
    }

    /// Replace the runtime inspector contents, keeping the panel open.
    pub fn set_runtime_inspector_panel(
        &mut self,
        entries: Vec<crate::TuiRuntimeInspectorEntry>,
        note: Option<RuntimeInspectorNote>,
    ) {
        self.dialog = Some(DialogState::RuntimeInspector {
            entries,
            note,
            scroll: 0,
        });
    }

    pub fn open_action_palette(
        &mut self,
        title: &str,
        hint: &str,
        empty: &str,
        items: Vec<ActionPaletteItem>,
        filterable: bool,
    ) {
        self.dialog = Some(DialogState::ActionPalette(ActionPalette {
            title: title.to_owned(),
            hint: hint.to_owned(),
            items,
            selected: 0,
            query: String::new(),
            filterable,
            empty: empty.to_owned(),
        }));
    }

    /// Filtered rows for the active [`ActionPalette`].
    pub fn filtered_action_items(&self) -> Vec<ActionPaletteItem> {
        let Some(DialogState::ActionPalette(pal)) = &self.dialog else {
            return Vec::new();
        };
        let q = pal.query.trim().to_lowercase();
        if q.is_empty() {
            return pal.items.clone();
        }
        pal.items
            .iter()
            .filter(|item| {
                item.label.to_lowercase().contains(&q) || item.detail.to_lowercase().contains(&q)
            })
            .cloned()
            .collect()
    }

    fn apply_palette_action(
        &mut self,
        action: PaletteAction,
        viewport_width: u16,
        now: Instant,
    ) -> Vec<Op> {
        match action {
            PaletteAction::Close => {
                self.dialog = None;
                vec![]
            }
            PaletteAction::InsertPrompt(text) => {
                self.dialog = None;
                self.prompt.insert_text_str(&text);
                self.prompt.autocomplete = None;
                vec![]
            }
            PaletteAction::ShowNotice(text) => {
                self.dialog = None;
                self.push_notice(text, false);
                vec![]
            }
            PaletteAction::RevokeApproval(tool) => {
                self.dialog = None;
                self.pending_approvals_op = Some(PendingApprovalsOp::Revoke(tool));
                vec![]
            }
            PaletteAction::SetAutoCompact {
                enabled,
                threshold_tokens,
            } => {
                self.dialog = None;
                let msg = if enabled {
                    match threshold_tokens {
                        Some(t) => format!("Auto-compaction enabled at {t} tokens"),
                        None => "Auto-compaction enabled (default 64k)".to_owned(),
                    }
                } else {
                    "Auto-compaction disabled".to_owned()
                };
                self.toasts.push(ToastLevel::Info, msg, now);
                let _ = viewport_width;
                vec![Op::SetAutoCompact {
                    enabled,
                    threshold_tokens,
                }]
            }
        }
    }

    fn bot_rows(&self) -> Vec<(String, String)> {
        if !self.runtime_info.bot_details.is_empty() {
            self.runtime_info
                .bot_details
                .iter()
                .map(|b| (b.name.clone(), b.role.clone()))
                .collect()
        } else {
            self.runtime_info.bots.clone()
        }
    }

    fn hive_rows(&self) -> Vec<(String, String, String)> {
        if !self.runtime_info.hive_details.is_empty() {
            self.runtime_info
                .hive_details
                .iter()
                .map(|h| {
                    (
                        h.id.clone(),
                        h.name.clone(),
                        format!("{} member(s) · {}", h.members.len(), h.description),
                    )
                })
                .collect()
        } else {
            self.runtime_info
                .hives
                .iter()
                .map(|(name, members)| (name.clone(), name.clone(), format!("{members} member(s)")))
                .collect()
        }
    }

    fn bot_manager_confirm(&mut self, now: Instant) {
        let bots = self.runtime_info.bots.clone();
        let bot_details = self.runtime_info.bot_details.clone();
        let mut pending_bot: Option<(crate::TuiBotDraft, Option<String>)> = None;
        let Some(DialogState::BotManager(mgr)) = self.dialog.as_mut() else {
            return;
        };
        let name_exists = |candidate: &str| {
            bots.iter().any(|(n, _)| n.eq_ignore_ascii_case(candidate))
                || bot_details
                    .iter()
                    .any(|b| b.name.eq_ignore_ascii_case(candidate))
        };
        match mgr.mode {
            BotManagerMode::List => {}
            BotManagerMode::CreateName => {
                let name = mgr.input.trim().to_owned();
                if name.is_empty() {
                    mgr.error = Some("Bot name is required".to_owned());
                } else if name_exists(&name) {
                    mgr.error = Some(format!("Bot `{name}` already exists"));
                } else {
                    mgr.draft_name = Some(name);
                    mgr.mode = BotManagerMode::CreateRole;
                    mgr.input.clear();
                    mgr.error = None;
                }
            }
            BotManagerMode::CreateRole => {
                let role = mgr.input.trim().to_owned();
                if role.is_empty() {
                    mgr.error = Some("Role is required".to_owned());
                } else {
                    let Some(name) = mgr.draft_name.clone() else {
                        mgr.mode = BotManagerMode::List;
                        return;
                    };
                    let draft = crate::TuiBotDraft {
                        name,
                        role: Some(role),
                        ..Default::default()
                    };
                    mgr.mode = BotManagerMode::List;
                    mgr.input.clear();
                    mgr.draft_name = None;
                    mgr.error = None;
                    let _ = now;
                    pending_bot = Some((draft, None));
                }
            }
            BotManagerMode::Rename => {
                let new_name = mgr.input.trim().to_owned();
                let Some(old_name) = mgr.target.clone() else {
                    mgr.mode = BotManagerMode::List;
                    return;
                };
                if new_name.is_empty() {
                    mgr.error = Some("Bot name is required".to_owned());
                } else if new_name.eq_ignore_ascii_case(&old_name) {
                    mgr.mode = BotManagerMode::List;
                    mgr.input.clear();
                    mgr.error = None;
                } else if name_exists(&new_name) {
                    mgr.error = Some(format!("Bot `{new_name}` already exists"));
                } else {
                    let draft = crate::TuiBotDraft {
                        name: new_name,
                        ..Default::default()
                    };
                    mgr.mode = BotManagerMode::List;
                    mgr.input.clear();
                    mgr.target = None;
                    mgr.error = None;
                    pending_bot = Some((draft, Some(old_name)));
                }
            }
            BotManagerMode::EditRole => {
                let role = mgr.input.trim().to_owned();
                let Some(name) = mgr.target.clone() else {
                    mgr.mode = BotManagerMode::List;
                    return;
                };
                if role.is_empty() {
                    mgr.error = Some("Role is required".to_owned());
                } else {
                    let draft = crate::TuiBotDraft {
                        name,
                        role: Some(role),
                        ..Default::default()
                    };
                    mgr.mode = BotManagerMode::List;
                    mgr.input.clear();
                    mgr.target = None;
                    mgr.error = None;
                    pending_bot = Some((draft, None));
                }
            }
            BotManagerMode::ConfirmDelete => {}
        }
        if let Some(op) = pending_bot {
            self.pending_bot_save = Some(op);
        }
    }

    fn hive_manager_confirm(&mut self, now: Instant) {
        let hives = self.hive_rows();
        let mut pending_hive: Option<(crate::TuiHiveDraft, Option<String>)> = None;
        let Some(DialogState::HiveManager(mgr)) = self.dialog.as_mut() else {
            return;
        };
        let name_exists = |candidate: &str| {
            hives
                .iter()
                .any(|(_, name, _)| name.eq_ignore_ascii_case(candidate))
        };
        match mgr.mode {
            HiveManagerMode::List => {}
            HiveManagerMode::CreateName => {
                let name = mgr.input.trim().to_owned();
                if name.is_empty() {
                    mgr.error = Some("Hive name is required".to_owned());
                } else if name_exists(&name) {
                    mgr.error = Some(format!("Hive `{name}` already exists"));
                } else {
                    mgr.draft_name = Some(name);
                    mgr.mode = HiveManagerMode::CreateDescription;
                    mgr.input.clear();
                    mgr.error = None;
                }
            }
            HiveManagerMode::CreateDescription => {
                mgr.draft_description = mgr.input.trim().to_owned();
                mgr.mode = HiveManagerMode::CreateMembers;
                mgr.input.clear();
                mgr.error = None;
            }
            HiveManagerMode::CreateMembers => {
                let members: Vec<String> = mgr
                    .input
                    .split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .collect();
                if members.is_empty() {
                    mgr.error =
                        Some("Add at least one member (bot name, or bot:<name>:<role>)".to_owned());
                } else {
                    let Some(name) = mgr.draft_name.clone() else {
                        mgr.mode = HiveManagerMode::List;
                        return;
                    };
                    let draft = crate::TuiHiveDraft {
                        name,
                        description: Some(mgr.draft_description.clone()),
                        members: Some(members),
                    };
                    mgr.mode = HiveManagerMode::List;
                    mgr.input.clear();
                    mgr.draft_name = None;
                    mgr.draft_description.clear();
                    mgr.error = None;
                    let _ = now;
                    pending_hive = Some((draft, None));
                }
            }
            HiveManagerMode::Rename => {
                let new_name = mgr.input.trim().to_owned();
                let Some(target_id) = mgr.target_id.clone() else {
                    mgr.mode = HiveManagerMode::List;
                    return;
                };
                let old_name = mgr.target_name.clone().unwrap_or_default();
                if new_name.is_empty() {
                    mgr.error = Some("Hive name is required".to_owned());
                } else if new_name.eq_ignore_ascii_case(&old_name) {
                    mgr.mode = HiveManagerMode::List;
                    mgr.input.clear();
                    mgr.error = None;
                } else if name_exists(&new_name) {
                    mgr.error = Some(format!("Hive `{new_name}` already exists"));
                } else {
                    let draft = crate::TuiHiveDraft {
                        name: new_name,
                        description: None,
                        members: None,
                    };
                    mgr.mode = HiveManagerMode::List;
                    mgr.input.clear();
                    mgr.target_id = None;
                    mgr.target_name = None;
                    mgr.error = None;
                    pending_hive = Some((draft, Some(target_id)));
                }
            }
            HiveManagerMode::EditDescription => {
                let Some(target_id) = mgr.target_id.clone() else {
                    mgr.mode = HiveManagerMode::List;
                    return;
                };
                let name = mgr.target_name.clone().unwrap_or_default();
                let desc = mgr.input.trim().to_owned();
                let draft = crate::TuiHiveDraft {
                    name,
                    description: Some(desc),
                    members: None,
                };
                mgr.mode = HiveManagerMode::List;
                mgr.input.clear();
                mgr.target_id = None;
                mgr.target_name = None;
                mgr.error = None;
                pending_hive = Some((draft, Some(target_id)));
            }
            HiveManagerMode::ConfirmDelete => {}
        }
        if let Some(op) = pending_hive {
            self.pending_hive_save = Some(op);
        }
    }

    fn handle_bot_manager_char(&mut self, c: char, now: Instant) {
        let rows = self.bot_rows();
        let mut delete_target: Option<String> = None;
        let Some(DialogState::BotManager(mgr)) = self.dialog.as_mut() else {
            return;
        };
        match mgr.mode {
            BotManagerMode::List => match c {
                'n' | 'c' | 'N' | 'C' => {
                    mgr.mode = BotManagerMode::CreateName;
                    mgr.input.clear();
                    mgr.draft_name = None;
                    mgr.target = None;
                    mgr.error = None;
                }
                'r' | 'R' => {
                    if let Some((name, _)) = rows.get(mgr.selected) {
                        mgr.mode = BotManagerMode::Rename;
                        mgr.target = Some(name.clone());
                        mgr.input = name.clone();
                        mgr.error = None;
                    }
                }
                'e' | 'E' => {
                    if let Some((name, role)) = rows.get(mgr.selected) {
                        mgr.mode = BotManagerMode::EditRole;
                        mgr.target = Some(name.clone());
                        mgr.input = role.clone();
                        mgr.error = None;
                    }
                }
                'd' | 'D' => {
                    if let Some((name, _)) = rows.get(mgr.selected) {
                        mgr.mode = BotManagerMode::ConfirmDelete;
                        mgr.target = Some(name.clone());
                        mgr.input.clear();
                        mgr.error = None;
                    }
                }
                _ => {}
            },
            BotManagerMode::ConfirmDelete => match c {
                'y' | 'Y' => {
                    let target = mgr.target.take();
                    mgr.mode = BotManagerMode::List;
                    mgr.input.clear();
                    mgr.error = None;
                    if let Some(name) = target {
                        delete_target = Some(name);
                    }
                }
                'n' | 'N' => {
                    mgr.mode = BotManagerMode::List;
                    mgr.input.clear();
                    mgr.target = None;
                    mgr.error = None;
                }
                _ => {}
            },
            BotManagerMode::CreateName
            | BotManagerMode::CreateRole
            | BotManagerMode::Rename
            | BotManagerMode::EditRole => {
                mgr.input.push(c);
                mgr.error = None;
            }
        }
        if let Some(name) = delete_target {
            self.pending_bot_delete = Some(name);
        }
        let _ = now;
    }

    fn handle_hive_manager_char(&mut self, c: char, now: Instant) {
        let rows = self.hive_rows();
        let mut open_tab: Option<(String, String)> = None;
        let mut delete_target: Option<String> = None;
        let Some(DialogState::HiveManager(mgr)) = self.dialog.as_mut() else {
            return;
        };
        match mgr.mode {
            HiveManagerMode::List => match c {
                'n' | 'c' | 'N' | 'C' => {
                    mgr.mode = HiveManagerMode::CreateName;
                    mgr.input.clear();
                    mgr.draft_name = None;
                    mgr.draft_description.clear();
                    mgr.target_id = None;
                    mgr.target_name = None;
                    mgr.error = None;
                }
                'r' | 'R' => {
                    if let Some((id, name, _)) = rows.get(mgr.selected) {
                        mgr.mode = HiveManagerMode::Rename;
                        mgr.target_id = Some(id.clone());
                        mgr.target_name = Some(name.clone());
                        mgr.input = name.clone();
                        mgr.error = None;
                    }
                }
                'e' | 'E' => {
                    if let Some((id, name, detail)) = rows.get(mgr.selected) {
                        let desc = detail
                            .split_once(" · ")
                            .map(|(_, d)| d.to_owned())
                            .unwrap_or_default();
                        mgr.mode = HiveManagerMode::EditDescription;
                        mgr.target_id = Some(id.clone());
                        mgr.target_name = Some(name.clone());
                        mgr.input = desc;
                        mgr.error = None;
                    }
                }
                'd' | 'D' => {
                    if let Some((id, name, _)) = rows.get(mgr.selected) {
                        mgr.mode = HiveManagerMode::ConfirmDelete;
                        mgr.target_id = Some(id.clone());
                        mgr.target_name = Some(name.clone());
                        mgr.input.clear();
                        mgr.error = None;
                    }
                }
                'o' | 'O' => {
                    if let Some((id, name, _)) = rows.get(mgr.selected) {
                        open_tab = Some((id.clone(), name.clone()));
                    }
                }
                _ => {}
            },
            HiveManagerMode::ConfirmDelete => match c {
                'y' | 'Y' => {
                    let target = mgr.target_id.take();
                    mgr.mode = HiveManagerMode::List;
                    mgr.input.clear();
                    mgr.target_name = None;
                    mgr.error = None;
                    if let Some(id) = target {
                        delete_target = Some(id);
                    }
                }
                'n' | 'N' => {
                    mgr.mode = HiveManagerMode::List;
                    mgr.input.clear();
                    mgr.target_id = None;
                    mgr.target_name = None;
                    mgr.error = None;
                }
                _ => {}
            },
            HiveManagerMode::CreateName
            | HiveManagerMode::CreateDescription
            | HiveManagerMode::CreateMembers
            | HiveManagerMode::Rename
            | HiveManagerMode::EditDescription => {
                mgr.input.push(c);
                mgr.error = None;
            }
        }
        if let Some(id) = delete_target {
            self.pending_hive_delete = Some(id);
        }
        if let Some((id, name)) = open_tab {
            self.dialog = None;
            self.open_entity_tab(WorkspaceEntity::Hive { id }, &name, now);
        }
    }

    fn manager_back_to_list(&mut self) -> bool {
        match self.dialog.as_mut() {
            Some(DialogState::BotManager(mgr)) if mgr.mode != BotManagerMode::List => {
                mgr.mode = BotManagerMode::List;
                mgr.input.clear();
                mgr.target = None;
                mgr.draft_name = None;
                mgr.error = None;
                true
            }
            Some(DialogState::HiveManager(mgr)) if mgr.mode != HiveManagerMode::List => {
                mgr.mode = HiveManagerMode::List;
                mgr.input.clear();
                mgr.target_id = None;
                mgr.target_name = None;
                mgr.draft_name = None;
                mgr.draft_description.clear();
                mgr.error = None;
                true
            }
            _ => false,
        }
    }

    fn try_execute_slash_with_arg(
        &mut self,
        cmd: &str,
        arg: &str,
        raw_arg: &str,
        viewport_width: u16,
        now: Instant,
    ) -> Option<Vec<Op>> {
        let cmd = resolve_slash_command(cmd)
            .map(|spec| spec.name)
            .unwrap_or(cmd);
        match cmd {
            "/help" => {
                let mut items: Vec<ActionPaletteItem> = SLASH_COMMANDS
                    .iter()
                    .map(|spec| ActionPaletteItem {
                        label: spec.name.to_owned(),
                        detail: spec.detail.to_owned(),
                        action: PaletteAction::InsertPrompt(format!("{} ", spec.name)),
                    })
                    .collect();
                for custom in &self.runtime_info.custom_commands {
                    let clean = custom.name.trim_start_matches('/');
                    if clean.is_empty() {
                        continue;
                    }
                    let slash_name = format!("/{clean}");
                    if items.iter().any(|item| item.label == slash_name) {
                        continue;
                    }
                    let detail = if custom.description.trim().is_empty() {
                        "custom command".to_owned()
                    } else {
                        custom.description.clone()
                    };
                    items.push(ActionPaletteItem {
                        label: slash_name.clone(),
                        detail,
                        action: PaletteAction::InsertPrompt(format!("{slash_name} ")),
                    });
                }
                self.open_action_palette(
                    "Slash Commands",
                    "enter insert command · type to filter · esc close",
                    "No commands available.",
                    items,
                    true,
                );
                Some(vec![])
            }
            "/commands" => {
                let items: Vec<ActionPaletteItem> = self
                    .runtime_info
                    .custom_commands
                    .iter()
                    .filter_map(|custom| {
                        let clean = custom.name.trim_start_matches('/').trim();
                        if clean.is_empty() {
                            return None;
                        }
                        let slash_name = format!("/{clean}");
                        let detail = if custom.description.trim().is_empty() {
                            "custom command".to_owned()
                        } else {
                            custom.description.clone()
                        };
                        Some(ActionPaletteItem {
                            label: slash_name.clone(),
                            detail,
                            action: PaletteAction::InsertPrompt(format!("{slash_name} ")),
                        })
                    })
                    .collect();
                self.open_action_palette(
                    "Custom Commands",
                    "enter insert command · type to filter · esc close",
                    "No custom commands found in .vikram/commands or ~/.vikram/commands.",
                    items,
                    true,
                );
                Some(vec![])
            }
            "/custom-agents" => {
                let items: Vec<ActionPaletteItem> = self
                    .runtime_info
                    .custom_agents
                    .iter()
                    .map(|agent| {
                        let model = agent
                            .model
                            .as_deref()
                            .map(|model| format!(" · {model}"))
                            .unwrap_or_default();
                        let hidden = if agent.hidden { " · hidden" } else { "" };
                        let detail =
                            format!("{} mode{}{} · {}", agent.mode, hidden, model, agent.source);
                        let description = agent
                            .description
                            .as_deref()
                            .map(|desc| format!("\n  description: {desc}"))
                            .unwrap_or_default();
                        let body = format!(
                            "Custom agent `{}`\n  mode: {}\n  model: {}\n  source: {}{}",
                            agent.name,
                            agent.mode,
                            agent.model.as_deref().unwrap_or("-"),
                            agent.source,
                            description
                        );
                        ActionPaletteItem {
                            label: agent.name.clone(),
                            detail,
                            action: PaletteAction::ShowNotice(body),
                        }
                    })
                    .collect();
                self.open_action_palette(
                    "Custom Agents",
                    "enter inspect · type to filter · esc close",
                    "No custom agents found in .opencode/.vikram agent dirs or config.json.",
                    items,
                    true,
                );
                Some(vec![])
            }
            "/retry" => {
                let previous = self.transcript.iter().rev().find_map(|row| match row {
                    TranscriptRow::UserCard { text, .. } if !text.trim().is_empty() => {
                        Some(text.clone())
                    }
                    _ => None,
                });
                let Some(text) = previous else {
                    self.toasts
                        .push(ToastLevel::Warning, "Nothing to retry yet", now);
                    return Some(vec![]);
                };
                Some(self.submit_user_prompt(text, Vec::new()))
            }
            "/provider" => {
                if arg.is_empty() {
                    self.dialog = Some(DialogState::ProviderPicker {
                        query: String::new(),
                        selected: 0,
                        connect: false,
                    });
                } else {
                    self.provider_arg_switch(arg);
                }
                Some(vec![])
            }
            "/connect" => {
                if arg.is_empty() {
                    self.dialog = Some(DialogState::ProviderPicker {
                        query: String::new(),
                        selected: 0,
                        connect: true,
                    });
                } else {
                    let item = self
                        .runtime_info
                        .providers
                        .iter()
                        .find(|p| p.id.eq_ignore_ascii_case(arg))
                        .cloned();
                    match item {
                        Some(item) if item.key_status == "missing" => {
                            self.open_api_key_input(&item, String::new(), 0);
                        }
                        Some(item) if item.model.trim().is_empty() => {
                            self.open_model_picker(item.id);
                        }
                        Some(_) => {
                            self.pending_provider_switch = Some((arg.to_owned(), None));
                        }
                        None => {
                            self.toasts.push(
                                ToastLevel::Warning,
                                format!(
                                    "Unknown provider `{arg}` — run `/connect` to pick from the list"
                                ),
                                now,
                            );
                        }
                    }
                }
                Some(vec![])
            }
            "/model" => {
                if arg.is_empty() {
                    let provider_id = self.provider_label.clone();
                    self.open_model_picker(provider_id);
                } else {
                    self.pending_provider_switch =
                        Some((self.provider_label.clone(), Some(arg.to_owned())));
                }
                Some(vec![])
            }
            "/permissions" => {
                if arg.trim().is_empty() {
                    let idx = TuiPermissionPosture::ALL
                        .iter()
                        .position(|p| *p == self.permission_posture)
                        .unwrap_or(0);
                    self.dialog = Some(DialogState::PermissionPicker { selected: idx });
                } else if let Some(posture) = TuiPermissionPosture::parse(arg) {
                    self.pending_permission_switch = Some(posture);
                } else {
                    self.toasts.push(
                        ToastLevel::Warning,
                        format!(
                            "Unknown permission posture `{}`. Use one of: ask, accept edit, plan, auto, unattended, bypass, allow list",
                            arg.trim()
                        ),
                        now,
                    );
                }
                Some(vec![])
            }
            "/approve-plan" => {
                if self.permission_posture != TuiPermissionPosture::Plan {
                    self.toasts.push(
                        ToastLevel::Warning,
                        "No active plan to approve: posture is not Plan".to_owned(),
                        now,
                    );
                } else {
                    self.pending_permission_switch = Some(TuiPermissionPosture::AcceptEdits);
                }
                Some(vec![])
            }
            "/thinking" => {
                if arg.trim().is_empty() {
                    let idx = TuiReasoningMode::ALL
                        .iter()
                        .position(|m| *m == self.reasoning_mode)
                        .unwrap_or(0);
                    self.dialog = Some(DialogState::ReasoningPicker { selected: idx });
                } else if let Some(mode) = TuiReasoningMode::parse(arg) {
                    self.pending_reasoning_switch = Some(mode);
                } else {
                    self.toasts.push(
                        ToastLevel::Warning,
                        format!(
                            "Unknown thinking mode `{}`. Use one of: default, off, low, medium, high, max",
                            arg.trim()
                        ),
                        now,
                    );
                }
                Some(vec![])
            }
            "/sessions" => {
                self.dialog = Some(DialogState::SessionPicker {
                    query: String::new(),
                    selected: 0,
                });
                Some(vec![])
            }
            "/skills" => {
                let items: Vec<ActionPaletteItem> = self
                    .runtime_info
                    .skills
                    .iter()
                    .map(|(name, desc)| ActionPaletteItem {
                        label: format!("@{name}"),
                        detail: if desc.trim().is_empty() {
                            "skill".to_owned()
                        } else {
                            desc.clone()
                        },
                        action: PaletteAction::InsertPrompt(format!("@skill:{name} ")),
                    })
                    .collect();
                self.open_action_palette(
                    "Skills",
                    "enter insert @skill · type to filter · esc close",
                    "No SKILL.md skills found in skills/, .vikram/skills/, or ~/.vikram/skills/.\nCreate one with: vikram-os skills create <name> --description \"...\"",
                    items,
                    true,
                );
                Some(vec![])
            }
            "/plugins" => {
                let items: Vec<ActionPaletteItem> = self
                    .runtime_info
                    .plugins
                    .iter()
                    .map(|(name, hooks)| ActionPaletteItem {
                        label: name.clone(),
                        detail: if hooks.trim().is_empty() {
                            "no hooks".to_owned()
                        } else {
                            hooks.clone()
                        },
                        action: PaletteAction::ShowNotice(format!(
                            "Plugin `{name}` hooks: {}",
                            if hooks.trim().is_empty() {
                                "none"
                            } else {
                                hooks
                            }
                        )),
                    })
                    .collect();
                self.open_action_palette(
                    "Verified Wasm Plugins",
                    "enter details · type to filter · esc close",
                    "No verified Wasm plugins loaded from .vikram/plugins/ or ~/.vikram/plugins/.\nInit one with: vikram-os plugins init <name>",
                    items,
                    true,
                );
                Some(vec![])
            }
            "/mcp" => {
                let items: Vec<ActionPaletteItem> = self
                    .runtime_info
                    .mcp_servers
                    .iter()
                    .map(|(name, count, err)| ActionPaletteItem {
                        label: name.clone(),
                        detail: match err {
                            Some(e) => format!("error: {e}"),
                            None => format!("{count} deferred tool(s)"),
                        },
                        action: PaletteAction::ShowNotice(match err {
                            Some(e) => format!("MCP server `{name}`: error ({e})"),
                            None => {
                                format!("MCP server `{name}`: {count} deferred tool(s)")
                            }
                        }),
                    })
                    .collect();
                self.open_action_palette(
                    "MCP Servers",
                    "enter details · type to filter · esc close",
                    "No external MCP servers configured in .vikram/mcp.json or ~/.vikram/mcp.json.\nAdd one with: vikram-os mcp add <name> --command ... (or --url ...)",
                    items,
                    true,
                );
                Some(vec![])
            }
            "/cron" => {
                let items: Vec<ActionPaletteItem> = self
                    .runtime_info
                    .cron_jobs
                    .iter()
                    .map(|(name, sched, enabled)| ActionPaletteItem {
                        label: name.clone(),
                        detail: format!(
                            "{sched} · {}",
                            if *enabled { "enabled" } else { "disabled" }
                        ),
                        action: PaletteAction::ShowNotice(format!(
                            "Cron job `{name}`: schedule {sched}, {}",
                            if *enabled { "enabled" } else { "disabled" }
                        )),
                    })
                    .collect();
                self.open_action_palette(
                    "Cron Jobs",
                    "enter details · type to filter · esc close",
                    "No scheduled cron jobs persisted.",
                    items,
                    true,
                );
                Some(vec![])
            }
            "/bot" => {
                if !arg.trim().is_empty() {
                    if !self.open_bot_tab(arg.trim(), now) {
                        self.push_notice(format!("Bot `{}` not found.", arg.trim()), true);
                    }
                    return Some(vec![]);
                }
                self.dialog = Some(DialogState::BotManager(BotManagerState {
                    selected: 0,
                    mode: BotManagerMode::List,
                    input: String::new(),
                    target: None,
                    draft_name: None,
                    error: None,
                }));
                Some(vec![])
            }
            "/hive" => {
                if !arg.trim().is_empty() {
                    if !self.open_hive_chat(arg.trim()) {
                        self.push_notice(format!("Hive `{}` not found.", arg.trim()), true);
                    }
                    return Some(vec![]);
                }
                self.dialog = Some(DialogState::HiveManager(HiveManagerState {
                    selected: 0,
                    mode: HiveManagerMode::List,
                    input: String::new(),
                    target_id: None,
                    target_name: None,
                    draft_name: None,
                    draft_description: String::new(),
                    error: None,
                }));
                Some(vec![])
            }
            "/export" => {
                self.export_active_transcript(now);
                Some(vec![])
            }
            "/diff" => {
                self.pending_diff_refresh = true;
                Some(vec![])
            }
            "/undo" | "/rewind" => {
                self.pending_checkpoints_refresh = true;
                Some(vec![])
            }
            "/usage" => {
                self.pending_usage_refresh = true;
                Some(vec![])
            }
            "/tickets" => {
                self.pending_tickets_refresh = true;
                Some(vec![])
            }
            "/memory" => {
                self.pending_memory_query = Some(arg.trim().to_owned());
                Some(vec![])
            }
            "/dream" => {
                self.pending_dream_refresh = true;
                self.push_notice(self.dream_workspace_status_summary(), false);
                Some(vec![])
            }
            "/approvals" => {
                let trimmed = arg.trim();
                if trimmed.is_empty() {
                    self.pending_approvals_op = Some(PendingApprovalsOp::List);
                } else if trimmed.eq_ignore_ascii_case("clear") {
                    self.pending_approvals_op = Some(PendingApprovalsOp::Clear);
                } else if let Some(rest) = trimmed
                    .strip_prefix("revoke")
                    .or_else(|| trimmed.strip_prefix("REVOKE"))
                    .filter(|s| s.is_empty() || s.starts_with(char::is_whitespace))
                {
                    let tool = rest.trim();
                    if tool.is_empty() {
                        self.toasts.push(
                            ToastLevel::Warning,
                            "Usage: /approvals [clear | revoke <tool>]",
                            now,
                        );
                    } else {
                        self.pending_approvals_op =
                            Some(PendingApprovalsOp::Revoke(tool.to_owned()));
                    }
                } else {
                    self.toasts.push(
                        ToastLevel::Warning,
                        "Usage: /approvals [clear | revoke <tool>]",
                        now,
                    );
                }
                Some(vec![])
            }
            "/cd" => {
                let raw_arg = arg.trim();
                if raw_arg.is_empty() {
                    self.push_notice(
                        format!("Workspace: {}", self.workspace_root.display()),
                        false,
                    );
                    return Some(vec![]);
                }
                let expanded = if raw_arg == "~" || raw_arg.starts_with("~/") {
                    let Some(home) = std::env::var_os("HOME").filter(|h| !h.is_empty()) else {
                        self.toasts.push(
                            ToastLevel::Warning,
                            "Cannot expand `~`: HOME is not set",
                            now,
                        );
                        return Some(vec![]);
                    };
                    let suffix = raw_arg.strip_prefix("~/").unwrap_or("");
                    if suffix.is_empty() {
                        PathBuf::from(home)
                    } else {
                        PathBuf::from(home).join(suffix)
                    }
                } else {
                    let p = Path::new(raw_arg);
                    if p.is_absolute() {
                        p.to_path_buf()
                    } else {
                        self.workspace_root.join(p)
                    }
                };
                if !expanded.is_dir() {
                    self.toasts.push(
                        ToastLevel::Warning,
                        format!("Not a directory: {}", expanded.display()),
                        now,
                    );
                    return Some(vec![]);
                }
                match std::fs::canonicalize(&expanded) {
                    Ok(new_root) => {
                        self.workspace_root = new_root.clone();
                        self.git_branch = detect_git_branch(&new_root);
                        self.prompt.set_workspace_root(&new_root);
                        self.toasts.push(
                            ToastLevel::Success,
                            format!("Workspace -> {}", new_root.display()),
                            now,
                        );
                    }
                    Err(err) => {
                        self.toasts.push(
                            ToastLevel::Warning,
                            format!("Cannot open directory {}: {err}", expanded.display()),
                            now,
                        );
                    }
                }
                Some(vec![])
            }
            "/copy" => {
                let copy_all = arg.eq_ignore_ascii_case("all");
                self.copy_last_response_or_all(copy_all, now);
                Some(vec![])
            }
            "/paste" => {
                self.paste_from_clipboard_at(now);
                Some(vec![])
            }
            "/mouse" => {
                match arg.to_ascii_lowercase().as_str() {
                    "on" => self.mouse_capture_enabled = true,
                    "off" => self.mouse_capture_enabled = false,
                    "" => self.mouse_capture_enabled = !self.mouse_capture_enabled,
                    _ => {
                        self.toasts
                            .push(ToastLevel::Warning, "Usage: /mouse [on|off]", now);
                        return Some(vec![]);
                    }
                }
                if self.mouse_capture_enabled {
                    self.toasts.push(
                        ToastLevel::Info,
                        "Mouse capture enabled (drag to select + copy)",
                        now,
                    );
                } else {
                    self.selection = None;
                    self.toasts.push(
                        ToastLevel::Info,
                        "Mouse capture disabled (native terminal select; Esc or /mouse to re-enable)",
                        now,
                    );
                }
                Some(vec![])
            }
            "/tasks" => {
                if self.tabs.iter().enumerate().any(|(idx, tab)| {
                    let running = if idx == self.active_tab {
                        self.is_running
                    } else {
                        tab.is_running
                    };
                    running || tab.backgrounded
                }) {
                    self.push_tasks_notice();
                }
                self.pending_task_op = Some(PendingTaskOp::ListAndOpen);
                Some(vec![])
            }
            "/queue" => {
                self.dialog = Some(DialogState::Queue {
                    selected: 0,
                    mode: QueueDialogMode::List,
                    input: String::new(),
                });
                Some(vec![])
            }
            "/doctor" => {
                self.open_doctor_panel();
                self.pending_doctor_op = Some(PendingDoctorOp::Load);
                Some(vec![])
            }
            "/inspect" => {
                self.open_runtime_inspector();
                self.pending_runtime_inspector_op = Some(PendingRuntimeInspectorOp::Load);
                Some(vec![])
            }
            "/kill" => {
                let id = arg.trim();
                if id.is_empty() {
                    self.toasts
                        .push(ToastLevel::Warning, "Usage: /kill <proc-id>", now);
                } else {
                    self.pending_task_op = Some(PendingTaskOp::Kill(id.to_owned()));
                }
                Some(vec![])
            }
            "/live" => {
                let trimmed = arg.trim();
                if trimmed.is_empty() {
                    self.open_live_viewport_modal(now);
                } else {
                    let mut parts = trimmed.split_whitespace();
                    let sub = parts.next().unwrap_or("");
                    if sub.eq_ignore_ascii_case("stop") || sub.eq_ignore_ascii_case("off") {
                        self.stop_media_stream(now);
                    } else if sub.eq_ignore_ascii_case("screen")
                        || sub.eq_ignore_ascii_case("desktop")
                        || sub.eq_ignore_ascii_case("start")
                    {
                        let fps = parts
                            .next()
                            .and_then(|s| s.parse::<u8>().ok())
                            .unwrap_or(3)
                            .clamp(1, 10);
                        self.start_desktop_stream(fps, now);
                    } else {
                        self.toasts.push(
                            ToastLevel::Warning,
                            "Usage: /live [screen [fps] | stop]",
                            now,
                        );
                    }
                }
                Some(vec![])
            }
            "/image" => {
                if arg.is_empty() {
                    self.toasts
                        .push(ToastLevel::Warning, "Usage: /image <path>", now);
                } else {
                    self.open_image_file(arg, now);
                }
                Some(vec![])
            }
            "/attach" => {
                let trimmed = arg.trim();
                if trimmed.is_empty() {
                    self.toasts.push(
                        ToastLevel::Warning,
                        "Usage: /attach <path> | /attach remove <index> | /attach clear",
                        now,
                    );
                } else if trimmed.eq_ignore_ascii_case("clear") {
                    let count = self.pending_images.len();
                    self.pending_images.clear();
                    self.toasts.push(
                        ToastLevel::Info,
                        format!("Cleared {count} staged image(s)"),
                        now,
                    );
                } else {
                    let mut parts = trimmed.split_whitespace();
                    if parts
                        .next()
                        .is_some_and(|w| w.eq_ignore_ascii_case("remove"))
                    {
                        let idx_str = parts.next().unwrap_or("");
                        if parts.next().is_some() || idx_str.is_empty() {
                            self.toasts.push(
                                ToastLevel::Warning,
                                "Usage: /attach remove <1-based-index>",
                                now,
                            );
                        } else if let Ok(one_based) = idx_str.parse::<usize>()
                            && one_based >= 1
                            && one_based <= self.pending_images.len()
                        {
                            let (name, _) = self.pending_images.remove(one_based - 1);
                            self.toasts.push(
                                ToastLevel::Info,
                                format!("Removed attachment: {name}"),
                                now,
                            );
                        } else {
                            self.toasts.push(
                                ToastLevel::Warning,
                                format!("Invalid attachment index: {idx_str}"),
                                now,
                            );
                        }
                    } else {
                        self.attach_image_file(trimmed, now);
                    }
                }
                Some(vec![])
            }
            "/video" => {
                if arg.trim().is_empty() {
                    self.toasts
                        .push(ToastLevel::Warning, "Usage: /video <path|url> [fps]", now);
                } else {
                    self.start_video_stream(arg, now);
                }
                Some(vec![])
            }
            "/autocompact" => {
                let trimmed = arg.trim();
                if trimmed.is_empty() {
                    let items = vec![
                        ActionPaletteItem {
                            label: "On · 64k tokens".to_owned(),
                            detail: "default threshold".to_owned(),
                            action: PaletteAction::SetAutoCompact {
                                enabled: true,
                                threshold_tokens: None,
                            },
                        },
                        ActionPaletteItem {
                            label: "On · 32k tokens".to_owned(),
                            detail: "compact earlier".to_owned(),
                            action: PaletteAction::SetAutoCompact {
                                enabled: true,
                                threshold_tokens: Some(32_000),
                            },
                        },
                        ActionPaletteItem {
                            label: "On · 128k tokens".to_owned(),
                            detail: "compact later".to_owned(),
                            action: PaletteAction::SetAutoCompact {
                                enabled: true,
                                threshold_tokens: Some(128_000),
                            },
                        },
                        ActionPaletteItem {
                            label: "Off".to_owned(),
                            detail: "disable auto-compaction".to_owned(),
                            action: PaletteAction::SetAutoCompact {
                                enabled: false,
                                threshold_tokens: None,
                            },
                        },
                    ];
                    self.open_action_palette(
                        "Auto-Compaction",
                        "enter apply · type to filter · esc close",
                        "No auto-compaction options available.",
                        items,
                        false,
                    );
                    Some(vec![])
                } else if trimmed.eq_ignore_ascii_case("off")
                    || trimmed.eq_ignore_ascii_case("disable")
                    || trimmed == "0"
                {
                    self.toasts
                        .push(ToastLevel::Info, "Auto-compaction disabled", now);
                    Some(vec![Op::SetAutoCompact {
                        enabled: false,
                        threshold_tokens: None,
                    }])
                } else if trimmed.eq_ignore_ascii_case("on")
                    || trimmed.eq_ignore_ascii_case("enable")
                {
                    self.toasts
                        .push(ToastLevel::Info, "Auto-compaction enabled", now);
                    Some(vec![Op::SetAutoCompact {
                        enabled: true,
                        threshold_tokens: None,
                    }])
                } else {
                    let parsed = if let Some(num_str) = trimmed.strip_suffix(['k', 'K']) {
                        num_str
                            .trim()
                            .parse::<usize>()
                            .ok()
                            .and_then(|n| n.checked_mul(1000))
                    } else {
                        trimmed.parse::<usize>().ok()
                    };
                    if let Some(tokens) = parsed.filter(|&t| t > 0) {
                        self.toasts.push(
                            ToastLevel::Info,
                            format!("Auto-compaction threshold set to {tokens} tokens"),
                            now,
                        );
                        Some(vec![Op::SetAutoCompact {
                            enabled: true,
                            threshold_tokens: Some(tokens),
                        }])
                    } else {
                        self.toasts.push(
                            ToastLevel::Warning,
                            "Usage: /autocompact [on|off|<tokens>]",
                            now,
                        );
                        Some(vec![])
                    }
                }
            }
            "/bg" => {
                let trimmed = arg.trim();
                if trimmed.eq_ignore_ascii_case("cmd")
                    || trimmed.eq_ignore_ascii_case("shell")
                    || trimmed.eq_ignore_ascii_case("tool")
                {
                    self.toasts.push(
                        ToastLevel::Info,
                        "Moving running command to background...",
                        now,
                    );
                    return Some(vec![Op::BackgroundActiveTool]);
                }
                if trimmed.is_empty() {
                    return Some(self.move_active_to_background_or_shell(now));
                } else if trimmed.eq_ignore_ascii_case("list") {
                    self.push_tasks_notice();
                } else {
                    self.save_active_tab();
                    let mut bg_tab = self.fresh_tab();
                    bg_tab.title = derive_tab_title(trimmed);
                    bg_tab.route = Route::Session;
                    bg_tab.backgrounded = true;
                    bg_tab.is_running = true;
                    bg_tab.transcript.push(TranscriptRow::UserCard {
                        text: trimmed.to_owned(),
                        permission_posture: self.permission_posture,
                        chips: Vec::new(),
                    });
                    let bg_sid = bg_tab.session_id.clone();
                    self.tabs.push(bg_tab);
                    self.persist_tabs();
                    self.pending_bg_submission = Some((
                        bg_sid,
                        Op::UserPrompt {
                            text: trimmed.to_owned(),
                            delivery: DeliveryMode::Queue,
                        },
                    ));
                    self.toasts
                        .push(ToastLevel::Info, "Started background task", now);
                }
                Some(vec![])
            }
            "/version" => {
                let items = vec![
                    ActionPaletteItem {
                        label: format!("vikram-os v{}", env!("CARGO_PKG_VERSION")),
                        detail: "current build".to_owned(),
                        action: PaletteAction::Close,
                    },
                    ActionPaletteItem {
                        label: format!("workspace: {}", self.workspace_root.display()),
                        detail: "active workspace".to_owned(),
                        action: PaletteAction::Close,
                    },
                ];
                self.open_action_palette(
                    "Version",
                    "enter close · esc close",
                    "No version information available.",
                    items,
                    false,
                );
                Some(vec![])
            }
            "/compact" | "/theme" | "/sidebar" | "/status" | "/clear" | "/new" | "/close"
            | "/reopen" | "/tabs" | "/quit" => {
                Some(self.execute_slash_command(cmd, viewport_width, now))
            }
            _ => {
                let cmd_name = cmd.trim_start_matches('/');
                if let Some(custom) = self
                    .runtime_info
                    .custom_commands
                    .iter()
                    .find(|c| {
                        c.name
                            .trim_start_matches('/')
                            .eq_ignore_ascii_case(cmd_name)
                    })
                    .cloned()
                {
                    let requested_agent = custom
                        .agent
                        .as_deref()
                        .map(str::trim)
                        .filter(|name| !name.is_empty());
                    let resolved_agent = requested_agent
                        .and_then(|name| {
                            find_tui_custom_agent(&self.runtime_info.custom_agents, name)
                        })
                        .cloned();
                    // ToastQueue keeps at most 3 recent items, so custom-command warnings are
                    // aggregated into one toast to avoid dropping critical notices.
                    let mut warnings = Vec::new();
                    if let Some(name) = requested_agent
                        && resolved_agent.is_none()
                    {
                        warnings.push(format!(
                            "Custom agent `{name}` not found in the custom agent registry; running command without agent settings"
                        ));
                    }
                    let command_model = custom
                        .model
                        .as_deref()
                        .and_then(CommandModelSelection::parse_short);
                    if custom.model.is_some() && command_model.is_none() {
                        warnings.push(format!(
                            "Invalid custom command model `{}`",
                            custom.model.as_deref().unwrap_or("")
                        ));
                    }
                    let effective_model = command_model
                        .or_else(|| resolved_agent.as_ref().and_then(parse_tui_agent_model));
                    if let Some(selection) = effective_model {
                        self.pending_provider_switch =
                            Some((selection.provider_id, Some(selection.model)));
                        self.pending_model_variant = selection.variant.clone();
                        if let Some(variant) = selection.variant.as_deref() {
                            warnings.push(format!(
                                "Model variant `{variant}` is not applied by this runtime"
                            ));
                        }
                    }
                    let agent_mode_subagent = resolved_agent
                        .as_ref()
                        .is_some_and(|agent| agent.mode == "subagent");
                    let dispatch_subagent = custom.subagent.unwrap_or(agent_mode_subagent);
                    if dispatch_subagent {
                        warnings.push(
                            "Custom command subagent dispatch is not available in the TUI; running inline"
                                .to_owned(),
                        );
                    }
                    if let Some(agent) = resolved_agent.as_ref() {
                        warnings.extend(tui_agent_inline_limitations(agent));
                    }
                    if !warnings.is_empty() {
                        self.toasts
                            .push(ToastLevel::Warning, warnings.join("\n"), now);
                    }
                    let expanded = custom.expand(raw_arg);
                    let prompt = compose_tui_agent_prompt(&expanded, resolved_agent.as_ref());
                    return Some(self.submit_user_prompt(prompt, vec![]));
                }
                None
            }
        }
    }

    fn execute_slash_command(&mut self, cmd: &str, viewport_width: u16, now: Instant) -> Vec<Op> {
        match cmd {
            "/compact" => {
                self.toasts
                    .push(ToastLevel::Info, "Compacting context...", now);
                vec![Op::CompactNow]
            }
            "/theme" => {
                let idx = ThemeName::all()
                    .iter()
                    .position(|t| *t == self.theme.name)
                    .unwrap_or(0);
                self.dialog = Some(DialogState::ThemePicker { selected: idx });
                vec![]
            }
            "/permissions" => {
                let idx = TuiPermissionPosture::ALL
                    .iter()
                    .position(|p| *p == self.permission_posture)
                    .unwrap_or(0);
                self.dialog = Some(DialogState::PermissionPicker { selected: idx });
                vec![]
            }
            "/approve-plan" => {
                if self.permission_posture == TuiPermissionPosture::Plan {
                    self.pending_permission_switch = Some(TuiPermissionPosture::AcceptEdits);
                } else {
                    self.toasts.push(
                        ToastLevel::Warning,
                        "No active plan to approve: posture is not Plan".to_owned(),
                        now,
                    );
                }
                vec![]
            }
            "/sidebar" => {
                let open = self.sidebar_visible(viewport_width);
                self.sidebar_override = Some(!open);
                if self.route == Route::Home && !open {
                    self.route = Route::Session;
                }
                vec![]
            }
            "/status" => {
                let items = vec![
                    ActionPaletteItem {
                        label: "Session".to_owned(),
                        detail: self.session_id.clone(),
                        action: PaletteAction::Close,
                    },
                    ActionPaletteItem {
                        label: "Model".to_owned(),
                        detail: format!("{} ({})", self.model_label, self.provider_label),
                        action: PaletteAction::Close,
                    },
                    ActionPaletteItem {
                        label: "Permissions".to_owned(),
                        detail: self.permission_posture.label().to_owned(),
                        action: PaletteAction::Close,
                    },
                    ActionPaletteItem {
                        label: "Thinking".to_owned(),
                        detail: self.reasoning_mode.label().to_owned(),
                        action: PaletteAction::Close,
                    },
                    ActionPaletteItem {
                        label: "Belief".to_owned(),
                        detail: format!(
                            "v{} · {} active · {} awakeables",
                            self.belief_version,
                            self.belief_snapshot.active_sessions.len(),
                            self.belief_snapshot.pending_awakeables.len()
                        ),
                        action: PaletteAction::Close,
                    },
                    ActionPaletteItem {
                        label: "Workspace".to_owned(),
                        detail: self.workspace_root.display().to_string(),
                        action: PaletteAction::Close,
                    },
                ];
                self.open_action_palette(
                    "Session Status",
                    "enter close · esc close",
                    "No status available.",
                    items,
                    false,
                );
                vec![]
            }
            "/clear" => {
                self.transcript.clear();
                self.scroll_from_bottom = 0;
                self.route = Route::Home;
                self.save_active_tab();
                vec![]
            }
            "/new" => {
                if self.active_entity.is_bot_or_hive() {
                    self.start_new_entity_session(now);
                } else {
                    self.open_new_tab(now);
                }
                vec![]
            }
            "/close" => {
                self.close_active_tab(now);
                vec![]
            }
            "/reopen" => {
                self.reopen_closed_tab(now);
                vec![]
            }
            "/tabs" => {
                self.next_tab();
                vec![]
            }
            "/quit" => {
                self.should_quit = true;
                vec![Op::Shutdown]
            }
            _ => vec![],
        }
    }

    /// Reset modal viewport zoom and pan to default (1x, centered).
    pub fn reset_viewport_zoom(&mut self) {
        self.viewport_zoom = 1;
        self.viewport_pan_x = 50;
        self.viewport_pan_y = 50;
    }

    pub fn open_live_viewport_modal(&mut self, now: Instant) {
        if let Some(vp) = &self.live_viewport {
            self.dialog = Some(DialogState::LiveViewportModal {
                title: format!("Live {} — {}", vp.kind.label(), vp.title),
                subtitle: vp.action.clone(),
                image_path: vp.image_path.clone(),
            });
            self.needs_terminal_clear = true;
        } else {
            self.toasts.push(
                ToastLevel::Warning,
                "No live desktop, browser, or image active (try /image <path>)",
                now,
            );
        }
    }

    pub fn open_image_file(&mut self, raw_path: &str, now: Instant) {
        let trimmed = raw_path.trim().trim_matches('"').trim_matches('\'');
        if trimmed.is_empty() {
            self.toasts
                .push(ToastLevel::Warning, "Usage: /image <path>", now);
            return;
        }
        let Some(resolved) = self.resolve_media_path(trimmed, now) else {
            return;
        };
        if is_video_extension(&resolved) {
            let path_str = resolved.to_string_lossy().into_owned();
            self.start_video_stream_resolved(path_str, 12, now);
            return;
        }
        match ViewportGraphics::load_image_file(&resolved) {
            Ok(img) => {
                let frame_id = self.next_viewport_frame_id;
                self.next_viewport_frame_id = self.next_viewport_frame_id.wrapping_add(1).max(1);
                let dims = (img.width(), img.height());
                let title = resolved
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("image")
                    .to_owned();
                let path_str = resolved.to_string_lossy().into_owned();
                self.viewport_gfx.set_source(frame_id, img);
                self.reset_viewport_zoom();
                self.live_viewport = Some(LiveViewportFrame {
                    kind: LiveViewportKind::Image,
                    title: title.clone(),
                    action: path_str.clone(),
                    width: 0,
                    height: 0,
                    pixels: Vec::new(),
                    cursor: None,
                    frame_id,
                    image_path: Some(path_str.clone()),
                    source_dims: Some(dims),
                });
                self.dialog = Some(DialogState::LiveViewportModal {
                    title: format!("Live Image — {title}"),
                    subtitle: path_str.clone(),
                    image_path: Some(path_str),
                });
                self.needs_terminal_clear = true;
            }
            Err(err) => {
                self.toasts.push(ToastLevel::Warning, err, now);
            }
        }
    }

    /// Handle bracketed paste: stage dropped image files, reference dropped non-image files,
    /// or fall through to text paste in the composer.
    pub fn handle_paste(&mut self, text: &str) {
        self.handle_paste_at(text, Instant::now());
    }

    pub(crate) fn handle_paste_at(&mut self, text: &str, now: Instant) {
        let candidates = parse_dropped_paths(text);
        if !candidates.is_empty() {
            let resolved: Vec<PathBuf> = candidates
                .into_iter()
                .map(|p| {
                    if p.is_relative() {
                        self.workspace_root.join(&p)
                    } else {
                        p
                    }
                })
                .collect();
            if resolved.iter().all(|p| p.is_file()) {
                for path in &resolved {
                    if let Some(media_type) = image_media_type_for_path(path) {
                        self.stage_image_file(path, media_type, now);
                    } else {
                        let display_path = path.strip_prefix(&self.workspace_root).unwrap_or(path);
                        let mention = format!("@{} ", display_path.display());
                        self.prompt.insert_text_str(&mention);
                        self.toasts.push(
                            ToastLevel::Info,
                            format!("Referenced @{}", display_path.display()),
                            now,
                        );
                    }
                }
                return;
            }
        }
        self.prompt.handle_paste(text);
    }

    /// Read image or text from the system clipboard and apply it to the composer.
    pub fn paste_from_clipboard(&mut self) {
        self.paste_from_clipboard_at(Instant::now());
    }

    fn paste_from_clipboard_at(&mut self, now: Instant) {
        let img = crate::clipboard::read_clipboard_image();
        let text = if img.is_none() {
            crate::clipboard::read_clipboard_text()
        } else {
            None
        };
        self.paste_clipboard_content_at(img, text, now);
    }

    /// Testable clipboard paste handler taking pre-read image/text payloads.
    pub fn paste_clipboard_content(&mut self, img: Option<ClipboardImage>, text: Option<String>) {
        self.paste_clipboard_content_at(img, text, Instant::now());
    }

    fn paste_clipboard_content_at(
        &mut self,
        img: Option<ClipboardImage>,
        text: Option<String>,
        now: Instant,
    ) {
        if let Some(image) = img {
            if image.bytes.is_empty()
                || image.bytes.len() > crate::clipboard::MAX_CLIPBOARD_IMAGE_BYTES
            {
                self.toasts.push(
                    ToastLevel::Warning,
                    "Clipboard image is empty or exceeds 20 MiB limit",
                    now,
                );
                return;
            }
            let mut idx = self.pending_images.len() + 1;
            while self
                .pending_images
                .iter()
                .any(|(name, _)| name.starts_with(&format!("clipboard-{idx}.")))
            {
                idx += 1;
            }
            let filename = format!("clipboard-{idx}.{}", image.extension);
            let data_base64 = crate::clipboard::base64_encode(&image.bytes);
            self.pending_images.push((
                filename.clone(),
                vikram_kernel::ImageAttachment {
                    media_type: image.media_type,
                    data_base64,
                    label: Some(filename.clone()),
                },
            ));
            self.toasts
                .push(ToastLevel::Success, format!("Pasted image {filename}"), now);
            return;
        }
        if let Some(t) = text.filter(|s| !s.is_empty()) {
            self.handle_paste_at(&t, now);
        } else {
            self.toasts
                .push(ToastLevel::Info, "Clipboard is empty", now);
        }
    }

    fn attach_image_file(&mut self, raw_path: &str, now: Instant) {
        let Some(path) = self.resolve_media_path(raw_path, now) else {
            return;
        };
        let Some(media_type) = image_media_type_for_path(&path) else {
            self.toasts.push(
                ToastLevel::Warning,
                "Unsupported image format (use png, jpg, jpeg, webp, or gif)",
                now,
            );
            return;
        };
        self.stage_image_file(&path, media_type, now);
    }

    fn stage_image_file(&mut self, path: &Path, media_type: &str, now: Instant) {
        let bytes = match std::fs::read(path) {
            Ok(b) => b,
            Err(err) => {
                self.toasts.push(
                    ToastLevel::Error,
                    format!("Failed reading {}: {err}", path.display()),
                    now,
                );
                return;
            }
        };
        if bytes.is_empty() {
            self.toasts.push(
                ToastLevel::Warning,
                format!("Image file is empty: {}", path.display()),
                now,
            );
            return;
        }
        if bytes.len() > crate::clipboard::MAX_CLIPBOARD_IMAGE_BYTES {
            self.toasts.push(
                ToastLevel::Warning,
                format!("Image exceeds 20 MiB limit: {}", path.display()),
                now,
            );
            return;
        }
        let filename = path
            .file_name()
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("image")
            .to_owned();
        let data_base64 = crate::clipboard::base64_encode(&bytes);
        self.pending_images.push((
            filename.clone(),
            vikram_kernel::ImageAttachment {
                media_type: media_type.to_owned(),
                data_base64,
                label: Some(filename.clone()),
            },
        ));
        self.toasts
            .push(ToastLevel::Success, format!("Attached {filename}"), now);
    }

    fn resolve_media_path(&mut self, raw: &str, now: Instant) -> Option<PathBuf> {
        let trimmed = raw.trim().trim_matches('"').trim_matches('\'');
        if trimmed == "~" || trimmed.starts_with("~/") {
            let Some(home) = std::env::var_os("HOME") else {
                self.toasts.push(
                    ToastLevel::Warning,
                    "Cannot expand `~`: HOME is not set",
                    now,
                );
                return None;
            };
            let suffix = trimmed.strip_prefix("~/").unwrap_or("");
            Some(if suffix.is_empty() {
                PathBuf::from(home)
            } else {
                PathBuf::from(home).join(suffix)
            })
        } else {
            let p = Path::new(trimmed);
            Some(if p.is_absolute() {
                p.to_path_buf()
            } else {
                self.workspace_root.join(p)
            })
        }
    }

    pub fn start_video_stream(&mut self, raw_arg: &str, now: Instant) {
        let trimmed = raw_arg.trim();
        if trimmed.is_empty() {
            self.toasts
                .push(ToastLevel::Warning, "Usage: /video <path|url> [fps]", now);
            return;
        }
        let parts: Vec<&str> = trimmed.split_whitespace().collect();
        let (source_raw, fps) = if parts.len() >= 2 {
            if let Ok(parsed_fps) = parts[parts.len() - 1].parse::<u8>() {
                (parts[..parts.len() - 1].join(" "), parsed_fps.clamp(1, 24))
            } else {
                (trimmed.to_owned(), 12)
            }
        } else {
            (trimmed.to_owned(), 12)
        };
        let clean = source_raw.trim().trim_matches('"').trim_matches('\'');
        let resolved_source = if clean.contains("://") || clean.starts_with("/dev/") {
            clean.to_owned()
        } else {
            let Some(p) = self.resolve_media_path(clean, now) else {
                return;
            };
            p.to_string_lossy().into_owned()
        };
        self.start_video_stream_resolved(resolved_source, fps, now);
    }

    fn start_video_stream_resolved(&mut self, source: String, fps: u8, now: Instant) {
        let title = Path::new(&source)
            .file_name()
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())
            .unwrap_or(&source)
            .to_owned();
        let frame_id = self.next_viewport_frame_id;
        self.next_viewport_frame_id = self.next_viewport_frame_id.wrapping_add(1).max(1);
        self.live_viewport = Some(LiveViewportFrame {
            kind: LiveViewportKind::Video,
            title: title.clone(),
            action: format!("{source} · connecting ({fps}fps)"),
            width: 0,
            height: 0,
            pixels: Vec::new(),
            cursor: None,
            frame_id,
            image_path: Some(source.clone()),
            source_dims: None,
        });
        self.dialog = Some(DialogState::LiveViewportModal {
            title: format!("Live Video — {title}"),
            subtitle: format!("{source} · {fps}fps"),
            image_path: Some(source.clone()),
        });
        self.media_stream_active = true;
        self.media_stream_paused = false;
        self.pending_media_stream = Some(MediaStreamRequest::Video { source, fps });
        self.needs_terminal_clear = true;
        self.toasts.push(
            ToastLevel::Info,
            format!("Starting video stream @ {fps}fps"),
            now,
        );
    }

    pub fn start_desktop_stream(&mut self, fps: u8, now: Instant) {
        let fps = fps.clamp(1, 10);
        let frame_id = self.next_viewport_frame_id;
        self.next_viewport_frame_id = self.next_viewport_frame_id.wrapping_add(1).max(1);
        self.live_viewport = Some(LiveViewportFrame {
            kind: LiveViewportKind::Desktop,
            title: "Desktop Stream".to_owned(),
            action: format!("Wayland live · {fps}fps"),
            width: 0,
            height: 0,
            pixels: Vec::new(),
            cursor: None,
            frame_id,
            image_path: None,
            source_dims: None,
        });
        self.dialog = Some(DialogState::LiveViewportModal {
            title: "Live Desktop — Desktop Stream".to_owned(),
            subtitle: format!("Wayland live · {fps}fps"),
            image_path: None,
        });
        self.media_stream_active = true;
        self.media_stream_paused = false;
        self.pending_media_stream = Some(MediaStreamRequest::LiveDesktop { fps });
        self.needs_terminal_clear = true;
        self.toasts.push(
            ToastLevel::Info,
            format!("Starting live desktop stream @ {fps}fps"),
            now,
        );
    }

    pub fn stop_media_stream(&mut self, now: Instant) {
        self.pending_media_stream = Some(MediaStreamRequest::Stop);
        self.media_stream_active = false;
        self.media_stream_paused = false;
        self.needs_terminal_clear = true;
        self.toasts
            .push(ToastLevel::Info, "Stopped live stream", now);
    }

    pub fn apply_stream_frame(&mut self, frame: &StreamFrame) {
        let frame_id = self.next_viewport_frame_id;
        self.next_viewport_frame_id = self.next_viewport_frame_id.wrapping_add(1).max(1);
        let kind = if frame.is_video {
            LiveViewportKind::Video
        } else {
            LiveViewportKind::Desktop
        };
        let dims = (frame.image.width(), frame.image.height());
        let preserved_path = self
            .live_viewport
            .as_ref()
            .and_then(|vp| vp.image_path.clone());
        self.viewport_gfx
            .set_source_arc(frame_id, std::sync::Arc::clone(&frame.image));
        self.live_viewport = Some(LiveViewportFrame {
            kind,
            title: frame.title.clone(),
            action: frame.subtitle.clone(),
            width: 0,
            height: 0,
            pixels: Vec::new(),
            cursor: None,
            frame_id,
            image_path: preserved_path.clone(),
            source_dims: Some(dims),
        });
        if let Some(DialogState::LiveViewportModal {
            title,
            subtitle,
            image_path,
        }) = self.dialog.as_mut()
        {
            *title = format!("Live {} — {}", kind.label(), frame.title);
            *subtitle = frame.subtitle.clone();
            if image_path.is_none() {
                *image_path = preserved_path;
            }
        }
    }

    fn handle_queue_insert_char(&mut self, c: char, ops: &mut Vec<Op>) -> bool {
        let Some(DialogState::Queue { mode, selected, .. }) = self.dialog.as_ref() else {
            return false;
        };
        let mode = *mode;
        let selected = *selected;

        if mode != QueueDialogMode::List {
            if let Some(DialogState::Queue { input, .. }) = self.dialog.as_mut() {
                input.push(c);
            }
            return true;
        }

        match c.to_ascii_lowercase() {
            'a' => self.set_queue_dialog_mode(QueueDialogMode::Add, String::new()),
            'e' => {
                let Some(text) = self.queued_messages.get(selected).cloned() else {
                    return true;
                };
                self.set_queue_dialog_mode(QueueDialogMode::Edit, text);
            }
            'd' => {
                if selected < self.queued_messages.len() {
                    self.queued_messages.remove(selected);
                }
                self.clamp_queue_selection();
            }
            'p' if selected < self.queued_messages.len() => {
                let text = self.queued_messages.remove(selected);
                self.clamp_queue_selection();
                ops.push(Op::UserPrompt {
                    text,
                    delivery: DeliveryMode::Steer,
                });
            }
            _ => {}
        }
        true
    }

    fn set_queue_dialog_mode(&mut self, mode: QueueDialogMode, input: String) {
        if let Some(DialogState::Queue {
            mode: dialog_mode,
            input: dialog_input,
            ..
        }) = self.dialog.as_mut()
        {
            *dialog_mode = mode;
            *dialog_input = input;
        }
    }

    fn clamp_queue_selection(&mut self) {
        let len = self.queued_messages.len();
        if let Some(DialogState::Queue { selected, .. }) = self.dialog.as_mut() {
            *selected = if len == 0 {
                0
            } else {
                (*selected).min(len - 1)
            };
        }
    }

    /// Take queued follow-up messages once the active turn is no longer running.
    pub fn take_ready_queue_ops(&mut self) -> Vec<Op> {
        if self.is_running {
            return Vec::new();
        }
        let messages = std::mem::take(&mut self.queued_messages);
        if let Some(tab) = self.tabs.get_mut(self.active_tab) {
            tab.queued_messages.clear();
        }
        messages
            .into_iter()
            .map(|text| Op::UserPrompt {
                text,
                delivery: DeliveryMode::Queue,
            })
            .collect()
    }

    /// Number of rendered rows in the runtime inspector body.
    ///
    /// Every surface contributes a header row plus one row per entry, or one
    /// placeholder row when the surface has no entries.
    fn runtime_inspector_row_count(entries: &[crate::TuiRuntimeInspectorEntry]) -> usize {
        crate::TuiRuntimeSurface::all()
            .iter()
            .map(|surface| {
                let count = entries
                    .iter()
                    .filter(|entry| entry.surface == *surface)
                    .count();
                1 + count.max(1)
            })
            .sum()
    }

    fn move_dialog_selection(&mut self, delta: isize) {
        if let Some(DialogState::DiffViewer { lines, scroll, .. }) = self.dialog.as_mut() {
            let max_idx = lines.len().saturating_sub(1);
            if delta >= 0 {
                *scroll = scroll.saturating_add(delta as usize).min(max_idx);
            } else {
                *scroll = scroll.saturating_sub((-delta) as usize);
            }
            return;
        }
        if let Some(DialogState::DoctorPanel { checks, scroll, .. }) = self.dialog.as_mut() {
            let max_idx = checks.len().saturating_sub(1);
            if delta >= 0 {
                *scroll = scroll.saturating_add(delta as usize).min(max_idx);
            } else {
                *scroll = scroll.saturating_sub((-delta) as usize);
            }
            return;
        }
        if let Some(DialogState::RuntimeInspector {
            entries, scroll, ..
        }) = self.dialog.as_mut()
        {
            let max_idx = Self::runtime_inspector_row_count(entries).saturating_sub(1);
            if delta >= 0 {
                *scroll = scroll.saturating_add(delta as usize).min(max_idx);
            } else {
                *scroll = scroll.saturating_sub((-delta) as usize);
            }
            return;
        }
        if let Some(DialogState::HiveChat { scroll, .. }) = self.dialog.as_mut() {
            if delta < 0 {
                *scroll = scroll.saturating_add((-delta) as usize);
            } else {
                *scroll = scroll.saturating_sub(delta as usize);
            }
            return;
        }
        let len = match &self.dialog {
            Some(DialogState::CommandPalette { .. }) => self.filtered_palette_commands().len(),
            Some(DialogState::ThemePicker { .. }) => ThemeName::all().len(),
            Some(DialogState::PermissionPicker { .. }) => TuiPermissionPosture::ALL.len(),
            Some(DialogState::ReasoningPicker { .. }) => TuiReasoningMode::ALL.len(),
            Some(DialogState::SessionPicker { .. }) => {
                self.filtered_sessions().len() + usize::from(self.session_picker_has_new_option())
            }
            Some(DialogState::ProviderPicker { .. }) => self.filtered_providers().len(),
            Some(DialogState::ModelPicker { .. }) => self.filtered_models().len(),
            Some(DialogState::CheckpointPicker { items, .. }) => items.len(),
            Some(DialogState::AskUser { choices, .. }) => choices.len(),
            Some(DialogState::TaskManager { items, .. }) => items.len(),
            Some(DialogState::Queue { mode, .. }) if *mode == QueueDialogMode::List => {
                self.queued_messages.len()
            }
            Some(DialogState::ActionPalette(_)) => self.filtered_action_items().len(),
            Some(DialogState::BotManager(_)) => self.bot_rows().len(),
            Some(DialogState::HiveManager(_)) => self.hive_rows().len(),
            Some(DialogState::DiffViewer { .. })
            | Some(DialogState::LiveViewportModal { .. })
            | Some(DialogState::HiveChat { .. })
            | Some(DialogState::Queue { .. })
            | Some(DialogState::DoctorPanel { .. })
            | Some(DialogState::RuntimeInspector { .. })
            | Some(DialogState::ApiKeyInput { .. })
            | None => 0,
        };
        if len == 0 {
            return;
        }
        let selected = match self.dialog.as_mut() {
            Some(DialogState::CommandPalette { selected, .. })
            | Some(DialogState::ThemePicker { selected })
            | Some(DialogState::PermissionPicker { selected })
            | Some(DialogState::ReasoningPicker { selected })
            | Some(DialogState::SessionPicker { selected, .. })
            | Some(DialogState::ProviderPicker { selected, .. })
            | Some(DialogState::ModelPicker { selected, .. })
            | Some(DialogState::CheckpointPicker { selected, .. })
            | Some(DialogState::AskUser { selected, .. })
            | Some(DialogState::TaskManager { selected, .. }) => selected,
            Some(DialogState::Queue { selected, mode, .. }) if *mode == QueueDialogMode::List => {
                selected
            }
            Some(DialogState::ActionPalette(pal)) => &mut pal.selected,
            Some(DialogState::BotManager(mgr)) => &mut mgr.selected,
            Some(DialogState::HiveManager(mgr)) => &mut mgr.selected,
            Some(DialogState::DiffViewer { .. })
            | Some(DialogState::LiveViewportModal { .. })
            | Some(DialogState::HiveChat { .. })
            | Some(DialogState::Queue { .. })
            | Some(DialogState::DoctorPanel { .. })
            | Some(DialogState::RuntimeInspector { .. })
            | Some(DialogState::ApiKeyInput { .. })
            | None => {
                return;
            }
        };
        let next = (*selected as isize + delta).clamp(0, (len - 1) as isize) as usize;
        *selected = next;
    }

    fn confirm_dialog(&mut self, viewport_width: u16, now: Instant) -> Vec<Op> {
        let Some(dialog) = self.dialog.clone() else {
            return vec![];
        };
        match dialog {
            DialogState::ActionPalette(pal) => {
                let query = pal.query.trim().to_lowercase();
                let item = pal
                    .items
                    .iter()
                    .filter(|item| {
                        query.is_empty()
                            || item.label.to_lowercase().contains(&query)
                            || item.detail.to_lowercase().contains(&query)
                    })
                    .nth(pal.selected)
                    .cloned();
                if let Some(item) = item {
                    return self.apply_palette_action(item.action, viewport_width, now);
                }
                self.dialog = None;
                vec![]
            }
            DialogState::BotManager(mgr) => {
                if mgr.mode == BotManagerMode::List {
                    let rows = self.bot_rows();
                    let name = rows.get(mgr.selected).map(|(name, _)| name.clone());
                    self.dialog = None;
                    if let Some(name) = name {
                        self.open_bot_tab(&name, now);
                    }
                    vec![]
                } else {
                    self.bot_manager_confirm(now);
                    vec![]
                }
            }
            DialogState::HiveManager(mgr) => {
                if mgr.mode == HiveManagerMode::List {
                    let rows = self.hive_rows();
                    let picked = rows
                        .get(mgr.selected)
                        .map(|(id, name, _)| (id.clone(), name.clone()));
                    self.dialog = None;
                    if let Some((id, name)) = picked
                        && !self.open_hive_chat(&id)
                    {
                        self.open_hive_chat(&name);
                    }
                    vec![]
                } else {
                    self.hive_manager_confirm(now);
                    vec![]
                }
            }
            DialogState::CommandPalette { selected, .. } => {
                let cmds = self.filtered_palette_commands();
                let Some(&cmd) = cmds.get(selected) else {
                    self.dialog = None;
                    return vec![];
                };
                self.dialog = None;
                match cmd {
                    PaletteCommand::BotsManager => {
                        self.dialog = Some(DialogState::BotManager(BotManagerState {
                            selected: 0,
                            mode: BotManagerMode::List,
                            input: String::new(),
                            target: None,
                            draft_name: None,
                            error: None,
                        }));
                        vec![]
                    }
                    PaletteCommand::HivesManager => {
                        self.dialog = Some(DialogState::HiveManager(HiveManagerState {
                            selected: 0,
                            mode: HiveManagerMode::List,
                            input: String::new(),
                            target_id: None,
                            target_name: None,
                            draft_name: None,
                            draft_description: String::new(),
                            error: None,
                        }));
                        vec![]
                    }
                    PaletteCommand::SkillsList
                    | PaletteCommand::PluginsList
                    | PaletteCommand::McpList
                    | PaletteCommand::CronList => {
                        let cmd = match cmd {
                            PaletteCommand::SkillsList => "/skills",
                            PaletteCommand::PluginsList => "/plugins",
                            PaletteCommand::McpList => "/mcp",
                            _ => "/cron",
                        };
                        self.try_execute_slash_with_arg(cmd, "", "", viewport_width, now)
                            .unwrap_or_default()
                    }
                    PaletteCommand::Compact => {
                        self.toasts
                            .push(ToastLevel::Info, "Compacting context...", now);
                        vec![Op::CompactNow]
                    }
                    PaletteCommand::ThemePicker => {
                        let idx = ThemeName::all()
                            .iter()
                            .position(|t| *t == self.theme.name)
                            .unwrap_or(0);
                        self.dialog = Some(DialogState::ThemePicker { selected: idx });
                        vec![]
                    }
                    PaletteCommand::PermissionPicker => {
                        let idx = TuiPermissionPosture::ALL
                            .iter()
                            .position(|p| *p == self.permission_posture)
                            .unwrap_or(0);
                        self.dialog = Some(DialogState::PermissionPicker { selected: idx });
                        vec![]
                    }
                    PaletteCommand::ReasoningPicker => {
                        let idx = TuiReasoningMode::ALL
                            .iter()
                            .position(|m| *m == self.reasoning_mode)
                            .unwrap_or(0);
                        self.dialog = Some(DialogState::ReasoningPicker { selected: idx });
                        vec![]
                    }
                    PaletteCommand::SessionPicker => {
                        self.dialog = Some(DialogState::SessionPicker {
                            query: String::new(),
                            selected: 0,
                        });
                        vec![]
                    }
                    PaletteCommand::ProviderPicker => {
                        self.dialog = Some(DialogState::ProviderPicker {
                            query: String::new(),
                            selected: 0,
                            connect: false,
                        });
                        vec![]
                    }
                    PaletteCommand::DiffViewer => {
                        self.pending_diff_refresh = true;
                        vec![]
                    }
                    PaletteCommand::LiveViewport => {
                        self.open_live_viewport_modal(now);
                        vec![]
                    }
                    PaletteCommand::CheckpointPicker => {
                        self.pending_checkpoints_refresh = true;
                        vec![]
                    }
                    PaletteCommand::UsageSummary => {
                        self.pending_usage_refresh = true;
                        vec![]
                    }
                    PaletteCommand::TicketsList => {
                        self.pending_tickets_refresh = true;
                        vec![]
                    }
                    PaletteCommand::MemoryInspect => {
                        self.pending_memory_query = Some(String::new());
                        vec![]
                    }
                    PaletteCommand::ApprovalsList => {
                        self.pending_approvals_op = Some(PendingApprovalsOp::List);
                        vec![]
                    }
                    PaletteCommand::TaskManager => {
                        self.pending_task_op = Some(PendingTaskOp::ListAndOpen);
                        vec![]
                    }
                    PaletteCommand::DoctorPanel => {
                        self.open_doctor_panel();
                        self.pending_doctor_op = Some(PendingDoctorOp::Load);
                        vec![]
                    }
                    PaletteCommand::RuntimeInspector => {
                        self.open_runtime_inspector();
                        self.pending_runtime_inspector_op = Some(PendingRuntimeInspectorOp::Load);
                        vec![]
                    }
                    PaletteCommand::ToggleSidebar => {
                        let open = self.sidebar_visible(viewport_width);
                        self.sidebar_override = Some(!open);
                        vec![]
                    }
                    PaletteCommand::ToggleThinking => {
                        self.toggle_all_thinking(now);
                        vec![]
                    }
                    PaletteCommand::CopyLastResponse => {
                        self.copy_last_response_or_all(false, now);
                        vec![]
                    }
                    PaletteCommand::PasteClipboard => {
                        self.paste_from_clipboard_at(now);
                        vec![]
                    }
                    PaletteCommand::MoveToBackground => {
                        self.move_active_to_background_or_shell(now)
                    }
                    PaletteCommand::ExportTranscript => {
                        self.export_active_transcript(now);
                        vec![]
                    }
                    PaletteCommand::ModelInfo => {
                        self.toasts.push(
                            ToastLevel::Info,
                            format!("{} ({})", self.model_label, self.provider_label),
                            now,
                        );
                        vec![]
                    }
                    PaletteCommand::NewSession => {
                        self.open_new_tab(now);
                        vec![]
                    }
                    PaletteCommand::CloseTab => {
                        self.close_active_tab(now);
                        vec![]
                    }
                    PaletteCommand::ReopenTab => {
                        self.reopen_closed_tab(now);
                        vec![]
                    }
                    PaletteCommand::NextTab => {
                        self.next_tab();
                        vec![]
                    }
                    PaletteCommand::PrevTab => {
                        self.prev_tab();
                        vec![]
                    }
                    PaletteCommand::Quit => {
                        self.should_quit = true;
                        vec![Op::Shutdown]
                    }
                }
            }
            DialogState::ThemePicker { selected } => {
                if let Some(&theme_name) = ThemeName::all().get(selected) {
                    self.theme = theme_name.palette();
                    self.toasts.push(
                        ToastLevel::Success,
                        format!("Theme: {}", theme_name.label()),
                        now,
                    );
                }
                self.dialog = None;
                vec![]
            }
            DialogState::PermissionPicker { selected } => {
                self.dialog = None;
                if let Some(&posture) = TuiPermissionPosture::ALL.get(selected) {
                    self.pending_permission_switch = Some(posture);
                }
                vec![]
            }
            DialogState::ReasoningPicker { selected } => {
                self.dialog = None;
                if let Some(&mode) = TuiReasoningMode::ALL.get(selected) {
                    self.pending_reasoning_switch = Some(mode);
                }
                vec![]
            }
            DialogState::SessionPicker { selected, .. } => {
                let sessions = self.filtered_sessions();
                let has_new = self.session_picker_has_new_option();
                let picked = sessions.get(selected).map(|s| s.session_id.clone());
                self.dialog = None;
                if let Some(sid) = picked {
                    if self.active_entity.is_bot_or_hive() {
                        self.switch_entity_session(&sid, now);
                    } else {
                        self.pending_resume_session = Some(sid.clone());
                        self.toasts.push(
                            ToastLevel::Info,
                            format!("Loading session {sid}..."),
                            now,
                        );
                    }
                } else if has_new && selected == sessions.len() {
                    self.start_new_entity_session(now);
                }
                vec![]
            }
            DialogState::ProviderPicker {
                query,
                selected,
                connect,
            } => {
                let picked = self
                    .filtered_providers()
                    .get(selected)
                    .map(|p| (p.id.clone(), p.model.clone(), p.key_status.clone()));
                self.dialog = None;
                if let Some((pid, default_model, key_status)) = picked {
                    if connect
                        && key_status == "missing"
                        && let Some(item) = self
                            .runtime_info
                            .providers
                            .iter()
                            .find(|p| p.id == pid)
                            .cloned()
                    {
                        self.open_api_key_input(&item, query, selected);
                        return vec![];
                    }
                    if default_model.trim().is_empty() {
                        // No default model (e.g. Ollama): pick one before switching.
                        self.open_model_picker(pid.clone());
                        return vec![];
                    }
                    self.pending_provider_switch = Some((pid.clone(), None));
                    self.toasts
                        .push(ToastLevel::Info, format!("Switching to {pid}..."), now);
                }
                vec![]
            }
            DialogState::ModelPicker {
                provider_id,
                selected,
                ..
            } => {
                let picked = self
                    .filtered_models()
                    .get(selected)
                    .map(|m| (provider_id.clone(), m.clone()));
                self.dialog = None;
                if let Some((pid, model)) = picked {
                    self.pending_provider_switch = Some((pid.clone(), Some(model.clone())));
                    self.toasts.push(
                        ToastLevel::Info,
                        format!("Switching to {pid} · {model}..."),
                        now,
                    );
                }
                vec![]
            }
            DialogState::ApiKeyInput {
                provider_id, input, ..
            } => {
                let key = input.trim().to_owned();
                if key.is_empty() {
                    if let Some(DialogState::ApiKeyInput { error, .. }) = self.dialog.as_mut() {
                        *error = Some("API key cannot be empty".to_owned());
                    }
                    return vec![];
                }
                let pid = provider_id.clone();
                self.dialog = None;
                self.pending_provider_connect = Some((pid.clone(), key));
                self.toasts
                    .push(ToastLevel::Info, format!("Connecting to {pid}..."), now);
                vec![]
            }
            DialogState::DiffViewer { .. } => {
                self.dialog = None;
                vec![]
            }
            DialogState::LiveViewportModal { .. } => {
                self.dialog = None;
                self.reset_viewport_zoom();
                self.needs_terminal_clear = true;
                vec![]
            }
            DialogState::CheckpointPicker { items, selected } => {
                let picked = items.get(selected).map(|item| item.id.clone());
                self.dialog = None;
                if let Some(id) = picked {
                    self.pending_checkpoint_restore = Some(id);
                }
                vec![]
            }
            DialogState::HiveChat { hive_id, input, .. } => {
                let body = input.trim().to_owned();
                if !body.is_empty() {
                    let ts_ms = vikram_kernel::now_ms();
                    let local_msg = crate::TuiHiveMessage {
                        from_member: "user".to_owned(),
                        to_member: None,
                        body: body.clone(),
                        ts_ms,
                    };
                    if let Some(DialogState::HiveChat {
                        messages,
                        input: active_input,
                        scroll,
                        ..
                    }) = self.dialog.as_mut()
                    {
                        messages.push(local_msg.clone());
                        active_input.clear();
                        *scroll = 0;
                    }
                    if let Some(hive) = self
                        .runtime_info
                        .hive_details
                        .iter_mut()
                        .find(|h| h.id == hive_id)
                    {
                        hive.messages.push(local_msg);
                    }
                    self.pending_hive_post = Some((hive_id, body));
                }
                vec![]
            }
            DialogState::AskUser {
                request_id,
                choices,
                selected,
                input,
                ..
            } => {
                let trimmed = input.trim();
                let answer = if !trimmed.is_empty() {
                    trimmed.to_owned()
                } else if let Some(choice) = choices.get(selected) {
                    choice.clone()
                } else {
                    String::new()
                };
                self.dialog = None;
                self.record_question_answer(&answer);
                vec![Op::AnswerAskUser { request_id, answer }]
            }
            DialogState::Queue {
                selected,
                mode,
                input,
            } => {
                match mode {
                    QueueDialogMode::List => {
                        if let Some(text) = self.queued_messages.get(selected).cloned() {
                            self.set_queue_dialog_mode(QueueDialogMode::Edit, text);
                        }
                    }
                    QueueDialogMode::Add => {
                        let text = input.trim().to_owned();
                        if !text.is_empty() {
                            self.queued_messages.push(text);
                            let new_selected = self.queued_messages.len().saturating_sub(1);
                            if let Some(DialogState::Queue { selected, .. }) = self.dialog.as_mut()
                            {
                                *selected = new_selected;
                            }
                        }
                        self.set_queue_dialog_mode(QueueDialogMode::List, String::new());
                    }
                    QueueDialogMode::Edit => {
                        let text = input.trim().to_owned();
                        if !text.is_empty()
                            && let Some(queued) = self.queued_messages.get_mut(selected)
                        {
                            *queued = text;
                        }
                        self.set_queue_dialog_mode(QueueDialogMode::List, String::new());
                    }
                }
                vec![]
            }
            DialogState::TaskManager { items, selected } => {
                let picked = items.get(selected).map(|item| item.id.clone());
                self.dialog = None;
                if let Some(id) = picked {
                    self.pending_task_op = Some(PendingTaskOp::InspectTail(id));
                }
                vec![]
            }
            DialogState::DoctorPanel { .. } => vec![],
            DialogState::RuntimeInspector { .. } => vec![],
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn apply_event_to_tab_fields(
    ev: &Event,
    now: Instant,
    model_label: &str,
    thinking_collapsed_default: bool,
    route: &mut Route,
    transcript: &mut Vec<TranscriptRow>,
    pending_approval: &mut Option<InlinePermissionState>,
    usage: &mut TokenUsage,
    is_running: &mut bool,
    active_step: &mut u32,
    steps: &mut u32,
    belief_version: &mut u64,
    toasts: Option<&mut ToastQueue>,
    esc_interrupt_armed_until: Option<&mut Option<Instant>>,
) -> Option<TabUnread> {
    match &ev.msg {
        EventMsg::UserPrompt { .. } => None,
        EventMsg::TurnStarted => {
            *route = Route::Session;
            *is_running = true;
            *active_step = 0;
            None
        }
        EventMsg::StepStarted { step } => {
            *route = Route::Session;
            *active_step = *step;
            *steps = (*steps).saturating_add(1);
            None
        }
        EventMsg::TextDelta { text } => {
            *route = Route::Session;
            finish_open_thinking_in(transcript);
            if let Some(TranscriptRow::AssistantText {
                text: existing,
                finished: false,
                ..
            }) = transcript.last_mut()
            {
                existing.push_str(text);
            } else {
                transcript.push(TranscriptRow::AssistantText {
                    text: text.clone(),
                    model: model_label.to_owned(),
                    finished: false,
                });
            }
            None
        }
        EventMsg::ThinkingDelta { text } => {
            *route = Route::Session;
            if let Some(TranscriptRow::ThinkingBlock {
                text: existing,
                finished: false,
                ..
            }) = transcript.last_mut()
            {
                existing.push_str(text);
            } else {
                transcript.push(TranscriptRow::ThinkingBlock {
                    text: text.clone(),
                    collapsed: thinking_collapsed_default,
                    finished: false,
                });
            }
            None
        }
        EventMsg::ToolCallStarted {
            call_id,
            tool,
            effect_class,
            summary,
            input_preview,
        } => {
            *route = Route::Session;
            finish_open_streaming_blocks_in(transcript);
            let expanded = matches!(
                tool.as_str(),
                "fs.write" | "fs.edit" | "fs.patch" | "fs.apply_patch"
            );
            transcript.push(TranscriptRow::InlineTool {
                call_id: call_id.clone(),
                tool: tool.clone(),
                effect_class: effect_class.clone(),
                summary: summary.clone(),
                input_preview: input_preview.clone(),
                output_preview: None,
                status: ToolRowStatus::Running,
                duration_ms: None,
                artifact_uri: None,
                expanded,
                error: None,
            });
            None
        }
        EventMsg::ToolCallCompleted {
            call_id,
            tool,
            ok,
            duration_ms,
            artifact_uri,
            output_preview,
        } => {
            *route = Route::Session;
            let status = if *ok {
                ToolRowStatus::Completed
            } else {
                ToolRowStatus::Failed
            };
            if let Some(TranscriptRow::InlineTool {
                status: row_status,
                duration_ms: row_dur,
                artifact_uri: row_art,
                output_preview: row_out,
                ..
            }) = find_tool_row_mut_in(transcript, call_id)
            {
                *row_status = status;
                *row_dur = Some(*duration_ms);
                *row_art = artifact_uri.clone();
                *row_out = output_preview.clone();
            } else {
                transcript.push(TranscriptRow::InlineTool {
                    call_id: call_id.clone(),
                    tool: tool.clone(),
                    effect_class: String::new(),
                    summary: None,
                    input_preview: None,
                    output_preview: output_preview.clone(),
                    status,
                    duration_ms: Some(*duration_ms),
                    artifact_uri: artifact_uri.clone(),
                    expanded: false,
                    error: None,
                });
            }
            None
        }
        EventMsg::ToolCallAborted {
            call_id,
            tool,
            reason,
        } => {
            *route = Route::Session;
            if let Some(TranscriptRow::InlineTool { status, error, .. }) =
                find_tool_row_mut_in(transcript, call_id)
            {
                *status = ToolRowStatus::Aborted;
                *error = Some(reason.clone());
            } else {
                transcript.push(TranscriptRow::InlineTool {
                    call_id: call_id.clone(),
                    tool: tool.clone(),
                    effect_class: String::new(),
                    summary: None,
                    input_preview: None,
                    output_preview: None,
                    status: ToolRowStatus::Aborted,
                    duration_ms: None,
                    artifact_uri: None,
                    expanded: false,
                    error: Some(reason.clone()),
                });
            }
            None
        }
        EventMsg::ApprovalRequested {
            request_id,
            tool,
            preview,
        } => {
            *route = Route::Session;
            *pending_approval = Some(InlinePermissionState {
                request_id: request_id.clone(),
                tool: tool.clone(),
                preview: preview.clone(),
                selected_pill: 0,
                reject_reason: None,
            });
            None
        }
        EventMsg::AwakeableSuspended {
            awakeable_id,
            label,
        } => {
            *route = Route::Session;
            transcript.push(TranscriptRow::SystemNotice {
                text: format!("Awakeable suspended [{awakeable_id}]: {label}"),
                is_error: false,
            });
            if let Some(q) = toasts {
                q.push(
                    ToastLevel::Info,
                    format!("Awakeable suspended: {label}"),
                    now,
                );
            }
            None
        }
        EventMsg::AwakeableResolved { awakeable_id } => {
            transcript.push(TranscriptRow::SystemNotice {
                text: format!("Awakeable resolved [{awakeable_id}]"),
                is_error: false,
            });
            None
        }
        EventMsg::ContextCompacted {
            node_id,
            folded_messages,
            saved_chars,
        } => {
            *route = Route::Session;
            finish_open_streaming_blocks_in(transcript);
            transcript.push(TranscriptRow::CompactionDivider {
                node_id: node_id.clone(),
                folded_messages: *folded_messages,
                saved_chars: *saved_chars,
            });
            if let Some(q) = toasts {
                q.push(
                    ToastLevel::Success,
                    format!("Compacted {folded_messages} msgs ({saved_chars} chars saved)"),
                    now,
                );
            }
            None
        }
        EventMsg::CacheBreakDetected { step, .. } => {
            if let Some(q) = toasts {
                q.push(
                    ToastLevel::Warning,
                    format!("Prompt cache break detected at step {step}"),
                    now,
                );
            }
            None
        }
        EventMsg::StopVetoed { gate, reason } => {
            *route = Route::Session;
            transcript.push(TranscriptRow::StopGateNotice {
                gate: gate.clone(),
                reason: reason.clone(),
            });
            None
        }
        EventMsg::TurnFinished {
            outcome,
            usage: turn_usage,
        } => {
            *is_running = false;
            if let Some(armed) = esc_interrupt_armed_until {
                *armed = None;
            }
            finish_open_streaming_blocks_in(transcript);
            *usage = usage.saturating_add(turn_usage);
            match outcome {
                TurnOutcome::Completed => Some(TabUnread::Done),
                TurnOutcome::Cancelled => {
                    if let Some(q) = toasts {
                        q.push(ToastLevel::Warning, "Turn interrupted", now);
                    }
                    Some(TabUnread::Done)
                }
                TurnOutcome::Refused => {
                    transcript.push(TranscriptRow::SystemNotice {
                        text: "Turn refused by policy".to_string(),
                        is_error: true,
                    });
                    if let Some(q) = toasts {
                        q.push(ToastLevel::Warning, "Turn refused", now);
                    }
                    Some(TabUnread::Error)
                }
                TurnOutcome::BudgetExhausted { reason } => {
                    let raw = format!("Budget exhausted: {reason}");
                    transcript.push(TranscriptRow::SystemNotice {
                        text: raw.clone(),
                        is_error: true,
                    });
                    if let Some(q) = toasts {
                        q.push(
                            ToastLevel::Warning,
                            crate::error_display::compact_error_summary(&raw),
                            now,
                        );
                    }
                    Some(TabUnread::Error)
                }
                TurnOutcome::Failed { error } => {
                    let raw = format!("Turn failed: {error}");
                    // A provider failure usually arrives twice: once as `Error` while the stream
                    // is unwinding, and again as the failed turn summary. Show it once.
                    let duplicate = matches!(
                        transcript.last(),
                        Some(TranscriptRow::SystemNotice {
                            text,
                            is_error: true
                        }) if same_error_notice(text, &raw)
                    );
                    if !duplicate {
                        transcript.push(TranscriptRow::SystemNotice {
                            text: raw.clone(),
                            is_error: true,
                        });
                        if let Some(q) = toasts {
                            q.push(
                                ToastLevel::Error,
                                crate::error_display::compact_error_summary(&raw),
                                now,
                            );
                        }
                    }
                    Some(TabUnread::Error)
                }
            }
        }
        EventMsg::BeliefUpdated { version } => {
            *belief_version = *version;
            None
        }
        EventMsg::Error { message } => {
            *route = Route::Session;
            let duplicate = matches!(
                transcript.last(),
                Some(TranscriptRow::SystemNotice {
                    text,
                    is_error: true
                }) if same_error_notice(text, message)
            );
            if !duplicate {
                transcript.push(TranscriptRow::SystemNotice {
                    text: message.clone(),
                    is_error: true,
                });
            }
            if let Some(q) = toasts {
                q.push(
                    ToastLevel::Error,
                    crate::error_display::compact_error_summary(message),
                    now,
                );
            }
            Some(TabUnread::Error)
        }
        EventMsg::AskUserRequested {
            question, choices, ..
        } => {
            *route = Route::Session;
            transcript.push(TranscriptRow::QuestionNotice {
                question: question.clone(),
                choices: choices.clone(),
                answer: None,
            });
            if let Some(q) = toasts {
                q.push(ToastLevel::Info, format!("Question: {question}"), now);
            }
            None
        }
        EventMsg::EntityActivity(_)
        | EventMsg::RegistryChanged { .. }
        | EventMsg::LiveViewportUpdated { .. }
        | EventMsg::LiveViewportClosed
        | EventMsg::AmbientSignalPromoted { .. }
        | EventMsg::TaskUpdated { .. }
        | EventMsg::ReminderDue { .. } => None,
    }
}

/// True when two raw error strings describe the same failure after formatting.
fn same_error_notice(left: &str, right: &str) -> bool {
    let left = crate::error_display::format_error(left);
    let right = crate::error_display::format_error(right);
    if left.title != right.title {
        return false;
    }
    if left.message == right.message {
        return true;
    }
    let (shorter, longer) = if left.message.chars().count() <= right.message.chars().count() {
        (&left.message, &right.message)
    } else {
        (&right.message, &left.message)
    };
    !shorter.is_empty() && longer.starts_with(shorter)
}

fn find_tool_row_mut_in<'a>(
    transcript: &'a mut [TranscriptRow],
    call_id: &str,
) -> Option<&'a mut TranscriptRow> {
    transcript.iter_mut().rev().find(|row| {
        matches!(
            row,
            TranscriptRow::InlineTool { call_id: id, .. } if id == call_id
        )
    })
}

fn finish_open_thinking_in(transcript: &mut [TranscriptRow]) {
    for row in transcript.iter_mut().rev() {
        match row {
            TranscriptRow::ThinkingBlock { finished, .. } if !*finished => {
                *finished = true;
            }
            _ => break,
        }
    }
}

fn finish_open_streaming_blocks_in(transcript: &mut [TranscriptRow]) {
    for row in transcript.iter_mut().rev() {
        match row {
            TranscriptRow::AssistantText { finished, .. }
            | TranscriptRow::ThinkingBlock { finished, .. }
                if !*finished =>
            {
                *finished = true;
            }
            _ => break,
        }
    }
}

/// Collect gitignored workspace-relative file paths for `@file` fuzzy completion.
pub fn collect_workspace_files(workspace_root: &Path, limit: usize) -> Vec<String> {
    if !workspace_root.exists() {
        return Vec::new();
    }
    let mut files = Vec::new();
    let walker = WalkBuilder::new(workspace_root)
        .hidden(true)
        .git_ignore(true)
        .max_depth(Some(8))
        .build();
    for entry in walker.flatten() {
        if entry.file_type().is_some_and(|ft| ft.is_file())
            && let Ok(rel) = entry.path().strip_prefix(workspace_root)
        {
            files.push(rel.to_string_lossy().replace('\\', "/"));
            if files.len() >= limit {
                break;
            }
        }
    }
    files.sort();
    files
}

/// Case-insensitive subsequence fuzzy scorer returning higher scores for tighter matches.
pub fn fuzzy_score(query: &str, candidate: &str) -> Option<i32> {
    let q = query.trim().to_ascii_lowercase();
    if q.is_empty() {
        return Some(0);
    }
    let cand_lower = candidate.to_ascii_lowercase();
    let q_chars: Vec<char> = q.chars().collect();
    let c_chars: Vec<char> = cand_lower.chars().collect();

    let mut qi = 0;
    let mut score = 0i32;
    let mut prev_match: Option<usize> = None;

    for (ci, &ch) in c_chars.iter().enumerate() {
        if qi < q_chars.len() && ch == q_chars[qi] {
            score += 10;
            if prev_match == Some(ci.saturating_sub(1)) {
                score += 12;
            }
            if ci == 0 || matches!(c_chars[ci - 1], '/' | '_' | '-' | '.') {
                score += 8;
            }
            prev_match = Some(ci);
            qi += 1;
        }
    }

    if qi == q_chars.len() {
        // Slightly prefer shorter paths on equal match quality.
        Some(score - (c_chars.len() as i32 / 8))
    } else {
        None
    }
}

/// Detect the current git branch by reading `.git/HEAD` (including git worktree `.git` files)
/// without spawning processes.
pub fn detect_git_branch(workspace_root: &Path) -> Option<String> {
    let mut dir = Some(workspace_root);
    while let Some(current) = dir {
        let dot_git = current.join(".git");
        let head_path = if dot_git.is_dir() {
            Some(dot_git.join("HEAD"))
        } else if dot_git.is_file() {
            std::fs::read_to_string(&dot_git).ok().and_then(|content| {
                content
                    .lines()
                    .find_map(|line| line.trim().strip_prefix("gitdir:"))
                    .map(|raw| {
                        let p = Path::new(raw.trim());
                        if p.is_absolute() {
                            p.join("HEAD")
                        } else {
                            current.join(p).join("HEAD")
                        }
                    })
            })
        } else {
            None
        };
        if let Some(head_file) = head_path
            && let Ok(head) = std::fs::read_to_string(&head_file)
        {
            let trimmed = head.trim();
            if let Some(branch) = trimmed.strip_prefix("ref: refs/heads/") {
                return Some(branch.to_string());
            }
            return Some(trimmed.chars().take(8).collect());
        }
        dir = current.parent();
    }
    None
}

fn is_video_extension(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|s| s.to_str()) else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "mp4" | "mkv" | "webm" | "mov" | "avi" | "m4v" | "gif"
    )
}

fn char_to_byte_idx(s: &str, char_idx: usize) -> usize {
    s.char_indices()
        .nth(char_idx)
        .map(|(byte_idx, _)| byte_idx)
        .unwrap_or(s.len())
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn word_left_col(line: &str, col: usize) -> usize {
    let chars: Vec<char> = line.chars().collect();
    let mut i = col.min(chars.len());
    while i > 0 && !is_word_char(chars[i - 1]) {
        i -= 1;
    }
    while i > 0 && is_word_char(chars[i - 1]) {
        i -= 1;
    }
    i
}

fn word_right_col(line: &str, col: usize) -> usize {
    let chars: Vec<char> = line.chars().collect();
    let mut i = col.min(chars.len());
    while i < chars.len() && !is_word_char(chars[i]) {
        i += 1;
    }
    while i < chars.len() && is_word_char(chars[i]) {
        i += 1;
    }
    i
}

fn image_media_type_for_path(path: &Path) -> Option<&'static str> {
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase());
    match ext.as_deref() {
        Some("png") => Some("image/png"),
        Some("jpg") | Some("jpeg") => Some("image/jpeg"),
        Some("webp") => Some("image/webp"),
        Some("gif") => Some("image/gif"),
        _ => None,
    }
}

fn percent_decode_utf8(s: &str) -> String {
    let raw = s.as_bytes();
    let mut out = Vec::with_capacity(raw.len());
    let mut i = 0;
    while i < raw.len() {
        if raw[i] == b'%'
            && i + 2 < raw.len()
            && let (Some(hi), Some(lo)) = (hex_val(raw[i + 1]), hex_val(raw[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(raw[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Parse one or more dropped file paths or `file://` URIs from a terminal paste payload.
pub fn parse_dropped_paths(raw: &str) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    let mut chars = raw.chars().peekable();

    while let Some(&ch) = chars.peek() {
        if ch.is_whitespace() {
            chars.next();
            continue;
        }

        let mut token = String::new();
        match ch {
            '\'' => {
                chars.next();
                for c in chars.by_ref() {
                    if c == '\'' {
                        break;
                    }
                    token.push(c);
                }
            }
            '"' => {
                chars.next();
                while let Some(c) = chars.next() {
                    if c == '"' {
                        break;
                    }
                    if c == '\\'
                        && let Some(&next) = chars.peek()
                        && (next == '"' || next == '\\')
                    {
                        token.push(next);
                        chars.next();
                        continue;
                    }
                    token.push(c);
                }
            }
            _ => {
                while let Some(&c) = chars.peek() {
                    if c.is_whitespace() {
                        break;
                    }
                    chars.next();
                    if c == '\\' {
                        if let Some(next) = chars.next() {
                            token.push(next);
                        }
                    } else {
                        token.push(c);
                    }
                }
            }
        }

        let normalized = if let Some(rest) = token.strip_prefix("file://localhost") {
            percent_decode_utf8(rest)
        } else if let Some(rest) = token.strip_prefix("file://") {
            percent_decode_utf8(rest)
        } else {
            token
        };

        if !normalized.is_empty() {
            paths.push(PathBuf::from(normalized));
        }
    }

    paths
}

#[cfg(test)]
mod tests {
    use super::{SLASH_COMMANDS, resolve_slash_command};
    use std::collections::HashSet;

    #[test]
    fn slash_command_table_has_unique_names_and_aliases() {
        let mut seen = HashSet::new();
        for spec in SLASH_COMMANDS {
            test_slash_token(spec.name, spec.name, &mut seen);
            assert_eq!(
                resolve_slash_command(spec.name).map(|s| s.name),
                Some(spec.name),
                "canonical command {} must resolve to itself",
                spec.name
            );
            for alias in spec.aliases {
                test_slash_token(alias, spec.name, &mut seen);
                assert_ne!(
                    alias.to_ascii_lowercase(),
                    spec.name.to_ascii_lowercase(),
                    "command {} must not list itself as an alias",
                    spec.name
                );
                assert_eq!(
                    resolve_slash_command(alias).map(|s| s.name),
                    Some(spec.name),
                    "alias {alias} must resolve to {}",
                    spec.name
                );
                assert_eq!(
                    resolve_slash_command(&alias.to_ascii_uppercase()).map(|s| s.name),
                    Some(spec.name),
                    "alias resolution must be case-insensitive: {alias}"
                );
            }
        }
        assert_eq!(
            resolve_slash_command("/MODELS").map(|s| s.name),
            Some("/model")
        );
        assert_eq!(resolve_slash_command("/?").map(|s| s.name), Some("/help"));
        assert!(resolve_slash_command("/definitely-not-a-command").is_none());
        assert!(resolve_slash_command("model").is_none());
        assert!(resolve_slash_command("").is_none());
    }

    fn test_slash_token(token: &str, canonical: &str, seen: &mut HashSet<String>) {
        assert!(
            token.starts_with('/') && token.len() > 1,
            "slash token must start with `/` and have a name: {token:?} (for {canonical})"
        );
        assert!(
            !token.chars().any(char::is_whitespace),
            "slash token must not contain whitespace: {token:?} (for {canonical})"
        );
        assert!(
            seen.insert(token.to_ascii_lowercase()),
            "duplicate command name or alias `{token}` (for {canonical})"
        );
    }
}
