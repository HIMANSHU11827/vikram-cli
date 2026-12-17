//! Agent Client Protocol (ACP) — client and server over JSON-RPC 2.0 on stdio.
//!
//! EXPERIMENTAL. `vikram-cli` uses both halves: `acp serve` hosts editors via
//! [`AcpServer`], and `acp connect` drives an external agent through
//! [`AcpClient`] (which also streams `session/update` notifications through
//! [`AcpClient::set_notification_handler`] and sends `session/cancel` as the
//! spec's bare notification via [`AcpClient::send_notification`]). Known gaps
//! before use: `new_session` cannot pass `mcpServers`.
//! `WorkspaceAgentRequestHandler` implements
//! `session/request_permission`, `fs/read_text_file`, and `fs/write_text_file` for real,
//! confined to a workspace root. The `terminal/*` methods stay `-32601` unless the handler is
//! built with [`WorkspaceAgentRequestHandler::with_terminal_support`]; those terminals are
//! real PTYs (portable-pty) and `cwd`-confined. ACP has no terminal-stdin method, so there is
//! no way to feed a running program input after `terminal/create`.
//!
//! Optional namespaced extensions expose per-session goal, queue, and safety state
//! (`vikram/session/goal/status`, `vikram/session/queue/status`,
//! `vikram/session/safety/status`). Standard ACP methods keep their exact wire
//! behavior, and an extension whose data is unavailable fails cleanly with `-32601`
//! instead of guessing.
//!
//! ACP connects a *client* (IDE/host) to an *agent* (Vikram or another compatible agent).
//! It is distinct from MCP (agent↔tools) and A2A (agent↔agent).

use portable_pty::{Child as PtyChild, CommandBuilder, MasterPty, PtySize, native_pty_system};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use thiserror::Error;
use vikram_loop::goal::GoalState;
use vikram_loop::turn::SafetyTelemetry;

pub use vikram_loop::goal::{GoalStatus, GoalVerification};

#[derive(Debug, Error)]
pub enum AcpError {
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("json: {0}")]
    Json(#[from] serde_json::Error),
    #[error("protocol: {0}")]
    Protocol(String),
    #[error("not connected")]
    NotConnected,
}

pub type Result<T> = std::result::Result<T, AcpError>;

// ---------- JSON-RPC 2.0 ----------

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct JsonRpcRequest {
    pub jsonrpc: String,
    pub id: Value,
    pub method: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params: Option<Value>,
}

impl JsonRpcRequest {
    pub fn new(id: i64, method: impl Into<String>, params: Option<Value>) -> Self {
        Self {
            jsonrpc: "2.0".into(),
            id: Value::Number(id.into()),
            method: method.into(),
            params,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct JsonRpcResponse {
    pub jsonrpc: String,
    pub id: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<JsonRpcError>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct JsonRpcError {
    pub code: i64,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct JsonRpcNotification {
    pub jsonrpc: String,
    pub method: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params: Option<Value>,
}

// ---------- ACP types ----------

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct InitializeParams {
    #[serde(rename = "protocolVersion")]
    pub protocol_version: u32,
    #[serde(default, rename = "clientCapabilities")]
    pub client_capabilities: Value,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct InitializeResult {
    #[serde(rename = "protocolVersion")]
    pub protocol_version: u32,
    #[serde(default, rename = "agentCapabilities")]
    pub agent_capabilities: Value,
    #[serde(default, rename = "agentInfo")]
    pub agent_info: Option<Value>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct NewSessionParams {
    #[serde(rename = "cwd")]
    pub cwd: String,
    #[serde(default, rename = "mcpServers")]
    pub mcp_servers: Vec<Value>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct NewSessionResult {
    #[serde(rename = "sessionId")]
    pub session_id: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PromptParams {
    #[serde(rename = "sessionId")]
    pub session_id: String,
    pub prompt: Vec<ContentBlock>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ContentBlock {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub text: Option<String>,
    /// Inline image data (base64), for `type: "image"` blocks. Absent on text blocks.
    #[serde(default)]
    pub data: Option<String>,
    /// The image's media type (`mimeType` on the wire), for `type: "image"` blocks.
    #[serde(default, rename = "mimeType")]
    pub mime_type: Option<String>,
}

impl ContentBlock {
    pub fn text(s: impl Into<String>) -> Self {
        Self {
            kind: "text".into(),
            text: Some(s.into()),
            data: None,
            mime_type: None,
        }
    }

    /// An inline image block: base64 `data` and its media type, as editors send a pasted
    /// or attached screenshot.
    pub fn image(data: impl Into<String>, mime_type: impl Into<String>) -> Self {
        Self {
            kind: "image".into(),
            text: None,
            data: Some(data.into()),
            mime_type: Some(mime_type.into()),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CancelParams {
    #[serde(rename = "sessionId")]
    pub session_id: String,
}

/// Optional Vikram extension for reporting per-session safety diagnostics.
/// It is namespaced so standard ACP methods keep their exact wire behavior.
pub const VIKRAM_SESSION_SAFETY_STATUS_METHOD: &str = "vikram/session/safety/status";

/// Request shape for `vikram/session/safety/status`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SafetyStatusParams {
    #[serde(rename = "sessionId")]
    pub session_id: String,
}

/// One stuck or guard signal summarized for transport over ACP.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StuckSignalSummary {
    pub shape: String,
    pub count: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guidance: Option<String>,
}

/// Safety data available for one session. Each subset is optional so a
/// provider can report only the diagnostics it actually owns.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SafetyStatusResult {
    #[serde(rename = "sessionId")]
    pub session_id: String,
    #[serde(
        rename = "stuckSignals",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub stuck_signals: Option<Vec<StuckSignalSummary>>,
    #[serde(
        rename = "vetoReasons",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub veto_reasons: Option<Vec<String>>,
}

/// Optional source of per-session safety diagnostics.
///
/// `None` means no snapshot is available for the requested session; the ACP
/// server turns that into JSON-RPC `-32601 Method not found`.
pub trait SafetyReportProvider: Send + Sync {
    fn safety_status(&self, params: &SafetyStatusParams) -> Option<SafetyStatusResult>;
}

impl SafetyStatusResult {
    /// Build the transport snapshot from the loop's canonical safety telemetry,
    /// so ACP reports the same counts and veto reasons the turn loop recorded.
    pub fn from_telemetry(session_id: impl Into<String>, telemetry: &SafetyTelemetry) -> Self {
        let stuck_signals = telemetry
            .stuck_signal_counts
            .iter()
            .map(|(shape, count)| StuckSignalSummary {
                shape: shape.clone(),
                count: u64::from(*count),
                guidance: None,
            })
            .collect();
        Self {
            session_id: session_id.into(),
            stuck_signals: Some(stuck_signals),
            veto_reasons: Some(telemetry.veto_reasons.clone()),
        }
    }
}

/// Optional Vikram extension for reporting the session's goal state.
/// It is namespaced so standard ACP methods keep their exact wire behavior.
pub const VIKRAM_SESSION_GOAL_STATUS_METHOD: &str = "vikram/session/goal/status";

/// Optional Vikram extension for reporting the session's request queue.
/// It is namespaced so standard ACP methods keep their exact wire behavior.
pub const VIKRAM_SESSION_QUEUE_STATUS_METHOD: &str = "vikram/session/queue/status";

/// Request shape for `vikram/session/goal/status`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct GoalStatusParams {
    #[serde(rename = "sessionId")]
    pub session_id: String,
}

/// Request shape for `vikram/session/queue/status`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct QueueStatusParams {
    #[serde(rename = "sessionId")]
    pub session_id: String,
}

/// The goal budget carried on the wire.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct GoalBudgetStatus {
    #[serde(rename = "maxSteps")]
    pub max_steps: u32,
    #[serde(rename = "stepsUsed")]
    pub steps_used: u32,
}

/// Goal data available for one session, mapped from the loop's canonical goal state.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct GoalStatusResult {
    #[serde(rename = "sessionId")]
    pub session_id: String,
    #[serde(rename = "goalId")]
    pub goal_id: String,
    #[serde(rename = "completionCondition")]
    pub completion_condition: String,
    pub status: GoalStatus,
    pub budget: GoalBudgetStatus,
    pub epoch: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verification: Option<GoalVerification>,
}

impl GoalStatusResult {
    /// Build the transport snapshot from the loop's canonical goal state, so ACP
    /// reports the same goal the loop enforces.
    pub fn from_goal(session_id: impl Into<String>, goal: &GoalState) -> Self {
        Self {
            session_id: session_id.into(),
            goal_id: goal.goal_id().to_owned(),
            completion_condition: goal.completion_condition().to_owned(),
            status: goal.status(),
            budget: GoalBudgetStatus {
                max_steps: goal.budget().max_steps(),
                steps_used: goal.budget().steps_used(),
            },
            epoch: goal.epoch(),
            verification: goal.verification(),
        }
    }
}

/// Optional source of per-session goal state.
///
/// `None` means no goal is known for the requested session; the ACP server
/// turns that into JSON-RPC `-32601` with a message naming the missing data.
pub trait GoalReportProvider: Send + Sync {
    fn goal_status(&self, params: &GoalStatusParams) -> Option<GoalStatusResult>;
}

/// One in-flight agent→client request waiting for the host's answer.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PendingRequestSummary {
    pub method: String,
}

/// Queue data for one session: the requests the ACP server still waits on.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct QueueStatusResult {
    #[serde(rename = "sessionId")]
    pub session_id: String,
    pub pending: Vec<PendingRequestSummary>,
    #[serde(rename = "pendingCount")]
    pub pending_count: usize,
}

// ---------- agent→client request types ----------

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PermissionOption {
    #[serde(rename = "optionId")]
    pub option_id: String,
    pub name: String,
    #[serde(default)]
    pub kind: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RequestPermissionParams {
    #[serde(rename = "sessionId")]
    pub session_id: String,
    #[serde(rename = "toolCall", default)]
    pub tool_call: Value,
    #[serde(default)]
    pub options: Vec<PermissionOption>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PermissionOutcome {
    #[serde(rename = "outcome")]
    pub outcome: String,
    #[serde(default, rename = "optionId", skip_serializing_if = "Option::is_none")]
    pub option_id: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RequestPermissionResult {
    pub outcome: PermissionOutcome,
}

impl RequestPermissionResult {
    /// The agent asked and the answer was no — either a policy refusal or a dismissed prompt.
    /// Per the ACP spec this carries no `optionId`.
    pub fn cancelled() -> Self {
        Self {
            outcome: PermissionOutcome {
                outcome: "cancelled".into(),
                option_id: None,
            },
        }
    }

    /// The agent asked and one of its offered options was chosen.
    pub fn selected(option_id: impl Into<String>) -> Self {
        Self {
            outcome: PermissionOutcome {
                outcome: "selected".into(),
                option_id: Some(option_id.into()),
            },
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ReadTextFileParams {
    #[serde(rename = "sessionId")]
    pub session_id: String,
    pub path: String,
    #[serde(default)]
    pub line: Option<u64>,
    #[serde(default)]
    pub limit: Option<u64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ReadTextFileResult {
    pub content: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WriteTextFileParams {
    #[serde(rename = "sessionId")]
    pub session_id: String,
    pub path: String,
    pub content: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TerminalEnvVariable {
    pub name: String,
    pub value: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TerminalCreateParams {
    #[serde(rename = "sessionId")]
    pub session_id: String,
    pub command: String,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub env: Option<Vec<TerminalEnvVariable>>,
    #[serde(default, rename = "outputByteLimit")]
    pub output_byte_limit: Option<usize>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TerminalCreateResult {
    #[serde(rename = "terminalId")]
    pub terminal_id: String,
}

/// `terminal/output`, `terminal/release`, `terminal/wait_for_exit`, and `terminal/kill`
/// all take the same `{sessionId, terminalId}` shape.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TerminalIdParams {
    #[serde(rename = "sessionId")]
    pub session_id: String,
    #[serde(rename = "terminalId")]
    pub terminal_id: String,
}

/// Exit information shared by `terminal/output` (`exitStatus`) and `terminal/wait_for_exit`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TerminalExitStatus {
    #[serde(rename = "exitCode")]
    pub exit_code: Option<i32>,
    #[serde(default)]
    pub signal: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TerminalOutputResult {
    pub output: String,
    pub truncated: bool,
    #[serde(
        rename = "exitStatus",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub exit_status: Option<TerminalExitStatus>,
}

/// Handles requests an ACP agent sends back to the client
/// (`session/request_permission`, `fs/read_text_file`, `fs/write_text_file`, `terminal/*`).
///
/// Every method defaults to a `-32601 Method not found` error, so implementers
/// only override what they support. There is no built-in filesystem or
/// permission policy — the caller decides what `read_text_file` /
/// `write_text_file` / `request_permission` are allowed to do.
pub trait AgentRequestHandler {
    fn request_permission(
        &self,
        _params: RequestPermissionParams,
    ) -> std::result::Result<RequestPermissionResult, JsonRpcError> {
        Err(method_not_found())
    }

    fn read_text_file(
        &self,
        _params: ReadTextFileParams,
    ) -> std::result::Result<ReadTextFileResult, JsonRpcError> {
        Err(method_not_found())
    }

    fn write_text_file(
        &self,
        _params: WriteTextFileParams,
    ) -> std::result::Result<(), JsonRpcError> {
        Err(method_not_found())
    }

    fn terminal_create(
        &self,
        _params: TerminalCreateParams,
    ) -> std::result::Result<TerminalCreateResult, JsonRpcError> {
        Err(method_not_found())
    }

    fn terminal_output(
        &self,
        _params: TerminalIdParams,
    ) -> std::result::Result<TerminalOutputResult, JsonRpcError> {
        Err(method_not_found())
    }

    fn terminal_release(&self, _params: TerminalIdParams) -> std::result::Result<(), JsonRpcError> {
        Err(method_not_found())
    }

    fn terminal_wait_for_exit(
        &self,
        _params: TerminalIdParams,
    ) -> std::result::Result<TerminalExitStatus, JsonRpcError> {
        Err(method_not_found())
    }

    fn terminal_kill(&self, _params: TerminalIdParams) -> std::result::Result<(), JsonRpcError> {
        Err(method_not_found())
    }
}

/// Default handler: every agent→client request gets `-32601`.
pub struct NoopAgentRequestHandler;

impl AgentRequestHandler for NoopAgentRequestHandler {}

/// Largest payload `fs/write_text_file` will put on disk in one call — mirrors the
/// runtime's `MAX_WRITE_BYTES` in `tools/fs.rs`.
const MAX_WRITE_BYTES: usize = 4 * 1024 * 1024;

/// Largest file `fs/read_text_file` will return. Reads are cheaper than writes but an
/// agent asking for a multi-gigabyte file is still a memory event, so the read is capped.
const MAX_READ_BYTES: u64 = 16 * 1024 * 1024;

/// JSON-RPC implementation-defined error for a request the handler understood but refused
/// on policy grounds (path outside the workspace, oversize payload).
const ERR_REQUEST_DENIED: i64 = -32001;

/// Live ACP terminals are capped: each one is a real child process with reader threads, and
/// the handler may live as long as the ACP session.
const MAX_TERMINALS: usize = 8;

/// Output retained per terminal. Older bytes are dropped so a chatty process cannot exhaust memory.
const MAX_TERMINAL_OUTPUT: usize = 1024 * 1024;

/// Per-call `terminal/output` byte limit when the agent does not send `outputByteLimit`.
const DEFAULT_OUTPUT_LIMIT: usize = 256 * 1024;

/// PTY window size for `terminal/create`; the ACP terminal API has no cols/rows fields.
const TERMINAL_PTY_COLS: u16 = 80;
const TERMINAL_PTY_ROWS: u16 = 24;

const TERMINAL_POLL_INTERVAL: Duration = Duration::from_millis(10);

fn request_denied(message: &str) -> JsonRpcError {
    JsonRpcError {
        code: ERR_REQUEST_DENIED,
        message: format!("Request denied: {message}"),
        data: None,
    }
}

/// Decide an agent's `session/request_permission` request. The ACP crate cannot reach the
/// runtime's policy engine, so the host installs a decider; the default refuses everything.
pub type PermissionDecider =
    Box<dyn Fn(&RequestPermissionParams) -> RequestPermissionResult + Send + Sync>;

/// A live `terminal/*` session: a command running under a real PTY. `_master` and `_writer`
/// are never read directly — they must simply stay alive: dropping the master hangs up the
/// pty and dropping the writer sends EOF to the slave. There is no ACP method that writes to
/// a terminal's stdin, so `_writer` is kept only to avoid that EOF.
struct TerminalState {
    _master: Box<dyn MasterPty + Send>,
    _writer: Box<dyn Write + Send>,
    child: Box<dyn PtyChild + Send + Sync>,
    output: Arc<Mutex<OutputBuffer>>,
    exit: Option<TerminalExitStatus>,
    /// Absolute offset of the next byte `terminal/output` has not yet returned.
    read_offset: u64,
    byte_limit: usize,
}

/// Ring of retained terminal output. `base` is the absolute offset of `data[0]`; bytes
/// drained off the front advance `base` so a reader can tell it missed output.
#[derive(Default)]
struct OutputBuffer {
    data: Vec<u8>,
    base: u64,
}

fn terminal_shell_command(command: &str) -> CommandBuilder {
    #[cfg(windows)]
    {
        let comspec = std::env::var("COMSPEC")
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "cmd".to_owned());
        let mut cmd = CommandBuilder::new(comspec);
        cmd.arg("/C");
        cmd.arg(command);
        cmd
    }
    #[cfg(not(windows))]
    {
        let shell = std::env::var("SHELL")
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "sh".to_owned());
        let mut cmd = CommandBuilder::new(shell);
        cmd.arg("-c");
        cmd.arg(command);
        cmd
    }
}

/// Drain a pty output stream into the shared buffer, dropping the oldest bytes past the cap.
fn pump_terminal_output<R: Read + Send + 'static>(mut reader: R, output: Arc<Mutex<OutputBuffer>>) {
    std::thread::spawn(move || {
        let mut chunk = [0u8; 8192];
        loop {
            match reader.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if let Ok(mut out) = output.lock() {
                        out.data.extend_from_slice(&chunk[..n]);
                        if out.data.len() > MAX_TERMINAL_OUTPUT {
                            let excess = out.data.len() - MAX_TERMINAL_OUTPUT;
                            out.data.drain(..excess);
                            out.base += excess as u64;
                        }
                    }
                }
            }
        }
    });
}

/// portable-pty reports the signal name from `strsignal` (e.g. "Hangup", "Killed") rather
/// than the `SIG*` constant name; pass it through verbatim rather than guess a mapping.
fn pty_exit_status(status: portable_pty::ExitStatus) -> TerminalExitStatus {
    TerminalExitStatus {
        exit_code: if status.signal().is_some() {
            None
        } else {
            Some(status.exit_code() as i32)
        },
        signal: status.signal().map(str::to_string),
    }
}

/// A real [`AgentRequestHandler`] for hosts that want filesystem, permission, and terminal
/// requests answered instead of `-32601`.
///
/// `fs/read_text_file` and `fs/write_text_file` are confined to `workspace_root` with the
/// same symlink-aware resolution the runtime uses (`resolve_within` in
/// `vikram-runtime/src/config.rs`, duplicated here because this crate cannot depend on it).
/// `session/request_permission` is deny-first: without an installed
/// [`Self::with_permission_decider`] every request resolves to `cancelled`, which the agent
/// must treat as a refusal — never a fake approval. `terminal/*` is likewise deny-first:
/// without [`Self::with_terminal_support`] every terminal request gets `-32601`.
pub struct WorkspaceAgentRequestHandler {
    workspace_root: PathBuf,
    permission_decider: PermissionDecider,
    terminal_support: bool,
    terminals: Mutex<HashMap<String, Arc<Mutex<TerminalState>>>>,
    terminal_seq: AtomicU64,
}

impl WorkspaceAgentRequestHandler {
    /// `workspace_root` must exist and be resolvable; the canonical root is stored so every
    /// later confinement check compares against the real path, not a symlink spelling.
    pub fn new(workspace_root: impl AsRef<Path>) -> Result<Self> {
        let root = resolve_symlinks(workspace_root.as_ref())
            .ok_or_else(|| AcpError::Protocol("workspace root cannot be resolved".into()))?;
        Ok(Self {
            workspace_root: root,
            permission_decider: Box::new(|_| RequestPermissionResult::cancelled()),
            terminal_support: false,
            terminals: Mutex::new(HashMap::new()),
            terminal_seq: AtomicU64::new(0),
        })
    }

    /// Install the function that turns an agent permission request into a decision. The host
    /// wires its own policy (or an interactive prompt) here; whatever it returns is sent back
    /// verbatim, so a decider that cannot decide should return [`RequestPermissionResult::cancelled`].
    pub fn with_permission_decider(
        mut self,
        decider: impl Fn(&RequestPermissionParams) -> RequestPermissionResult + Send + Sync + 'static,
    ) -> Self {
        self.permission_decider = Box::new(decider);
        self
    }

    /// Enable the `terminal/*` agent→client methods. Off by default — enabling is the host's
    /// policy decision, since `terminal/create` runs an arbitrary command line. Terminals are
    /// real PTYs (default size 80x24; the ACP API carries no cols/rows), and `cwd` is confined
    /// to the workspace root.
    pub fn with_terminal_support(mut self) -> Self {
        self.terminal_support = true;
        self
    }

    fn confined_path(&self, raw: &str) -> std::result::Result<PathBuf, JsonRpcError> {
        resolve_within(&self.workspace_root, Path::new(raw))
            .ok_or_else(|| request_denied(&format!("`{raw}` is outside the workspace root")))
    }

    fn terminal_state(
        &self,
        terminal_id: &str,
    ) -> std::result::Result<Arc<Mutex<TerminalState>>, JsonRpcError> {
        self.terminals
            .lock()
            .map_err(|_| internal_error("terminal registry poisoned"))?
            .get(terminal_id)
            .cloned()
            .ok_or_else(|| invalid_params(&format!("unknown terminal `{terminal_id}`")))
    }

    fn reap_if_exited(state: &mut TerminalState) -> std::result::Result<(), JsonRpcError> {
        if state.exit.is_some() {
            return Ok(());
        }
        match state.child.try_wait() {
            Ok(Some(status)) => {
                state.exit = Some(pty_exit_status(status));
                Ok(())
            }
            Ok(None) => Ok(()),
            Err(e) => Err(internal_error(&format!("cannot poll terminal: {e}"))),
        }
    }
}

impl AgentRequestHandler for WorkspaceAgentRequestHandler {
    fn request_permission(
        &self,
        params: RequestPermissionParams,
    ) -> std::result::Result<RequestPermissionResult, JsonRpcError> {
        Ok((self.permission_decider)(&params))
    }

    fn read_text_file(
        &self,
        params: ReadTextFileParams,
    ) -> std::result::Result<ReadTextFileResult, JsonRpcError> {
        let path = self.confined_path(&params.path)?;
        let metadata = std::fs::metadata(&path)
            .map_err(|e| internal_error(&format!("cannot stat `{}`: {e}", path.display())))?;
        if !metadata.is_file() {
            return Err(internal_error(&format!(
                "`{}` is not a file",
                path.display()
            )));
        }
        if metadata.len() > MAX_READ_BYTES {
            return Err(request_denied(&format!(
                "`{}` is {} bytes, over the {MAX_READ_BYTES} byte read limit",
                params.path,
                metadata.len()
            )));
        }
        let content = std::fs::read_to_string(&path)
            .map_err(|e| internal_error(&format!("cannot read `{}`: {e}", path.display())))?;
        Ok(ReadTextFileResult {
            content: apply_line_window(&content, params.line, params.limit),
        })
    }

    fn write_text_file(
        &self,
        params: WriteTextFileParams,
    ) -> std::result::Result<(), JsonRpcError> {
        if params.content.len() > MAX_WRITE_BYTES {
            return Err(request_denied(&format!(
                "content is {} bytes, over the {MAX_WRITE_BYTES} byte write limit",
                params.content.len()
            )));
        }
        let path = self.confined_path(&params.path)?;
        if let Some(parent) = path.parent()
            && let Err(e) = std::fs::create_dir_all(parent)
        {
            return Err(internal_error(&format!(
                "cannot create `{}`: {e}",
                parent.display()
            )));
        }
        std::fs::write(&path, &params.content)
            .map_err(|e| internal_error(&format!("cannot write `{}`: {e}", path.display())))
    }

    fn terminal_create(
        &self,
        params: TerminalCreateParams,
    ) -> std::result::Result<TerminalCreateResult, JsonRpcError> {
        if !self.terminal_support {
            return Err(method_not_found());
        }
        if params.command.trim().is_empty() {
            return Err(invalid_params("`command` must not be empty"));
        }
        let cwd = match params.cwd.as_deref() {
            Some(raw) => self.confined_path(raw)?,
            None => self.workspace_root.clone(),
        };
        let byte_limit = params
            .output_byte_limit
            .unwrap_or(DEFAULT_OUTPUT_LIMIT)
            .clamp(1, MAX_TERMINAL_OUTPUT);

        {
            let terminals = self
                .terminals
                .lock()
                .map_err(|_| internal_error("terminal registry poisoned"))?;
            if terminals.len() >= MAX_TERMINALS {
                return Err(request_denied(&format!(
                    "terminal limit reached ({MAX_TERMINALS}); release one first"
                )));
            }
        }

        let mut cmd = terminal_shell_command(params.command.trim());
        cmd.env("TERM", "xterm-256color");
        cmd.cwd(cwd.as_path());
        for var in params.env.unwrap_or_default() {
            cmd.env(var.name, var.value);
        }

        let pair = native_pty_system()
            .openpty(PtySize {
                rows: TERMINAL_PTY_ROWS,
                cols: TERMINAL_PTY_COLS,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|e| internal_error(&format!("cannot open terminal pty: {e}")))?;
        let child = pair
            .slave
            .spawn_command(cmd)
            .map_err(|e| internal_error(&format!("cannot spawn terminal: {e}")))?;
        drop(pair.slave);
        let reader = pair
            .master
            .try_clone_reader()
            .map_err(|e| internal_error(&format!("cannot read terminal pty: {e}")))?;
        let writer = pair
            .master
            .take_writer()
            .map_err(|e| internal_error(&format!("cannot write terminal pty: {e}")))?;

        let output = Arc::new(Mutex::new(OutputBuffer::default()));
        pump_terminal_output(reader, Arc::clone(&output));

        let id = format!(
            "term-{}-{}",
            std::process::id(),
            self.terminal_seq.fetch_add(1, Ordering::Relaxed)
        );
        let state = Arc::new(Mutex::new(TerminalState {
            _master: pair.master,
            _writer: writer,
            child,
            output,
            exit: None,
            read_offset: 0,
            byte_limit,
        }));
        self.terminals
            .lock()
            .map_err(|_| internal_error("terminal registry poisoned"))?
            .insert(id.clone(), state);
        Ok(TerminalCreateResult { terminal_id: id })
    }

    fn terminal_output(
        &self,
        params: TerminalIdParams,
    ) -> std::result::Result<TerminalOutputResult, JsonRpcError> {
        if !self.terminal_support {
            return Err(method_not_found());
        }
        let state = self.terminal_state(&params.terminal_id)?;
        let mut st = state
            .lock()
            .map_err(|_| internal_error("terminal state poisoned"))?;
        Self::reap_if_exited(&mut st)?;
        let (output, chunk_end, truncated) = {
            let buf = st
                .output
                .lock()
                .map_err(|_| internal_error("terminal output poisoned"))?;
            let end = buf.base + buf.data.len() as u64;
            let start = st.read_offset.max(buf.base);
            let mut truncated = st.read_offset < buf.base;
            let mut chunk_end = end;
            if chunk_end.saturating_sub(start) > st.byte_limit as u64 {
                chunk_end = start + st.byte_limit as u64;
                truncated = true;
            }
            let output = String::from_utf8_lossy(
                &buf.data[(start - buf.base) as usize..(chunk_end - buf.base) as usize],
            )
            .into_owned();
            (output, chunk_end, truncated)
        };
        st.read_offset = chunk_end;
        Ok(TerminalOutputResult {
            output,
            truncated,
            exit_status: st.exit.clone(),
        })
    }

    fn terminal_release(&self, params: TerminalIdParams) -> std::result::Result<(), JsonRpcError> {
        if !self.terminal_support {
            return Err(method_not_found());
        }
        let removed = self
            .terminals
            .lock()
            .map_err(|_| internal_error("terminal registry poisoned"))?
            .remove(&params.terminal_id);
        let Some(state) = removed else {
            return Err(invalid_params(&format!(
                "unknown terminal `{}`",
                params.terminal_id
            )));
        };
        if let Ok(mut st) = state.lock()
            && st.exit.is_none()
        {
            let _ = st.child.kill();
            let _ = st.child.wait();
        }
        Ok(())
    }

    fn terminal_wait_for_exit(
        &self,
        params: TerminalIdParams,
    ) -> std::result::Result<TerminalExitStatus, JsonRpcError> {
        if !self.terminal_support {
            return Err(method_not_found());
        }
        let state = self.terminal_state(&params.terminal_id)?;
        loop {
            let result = {
                let mut st = state
                    .lock()
                    .map_err(|_| internal_error("terminal state poisoned"))?;
                Self::reap_if_exited(&mut st)?;
                st.exit.clone()
            };
            if let Some(exit) = result {
                return Ok(exit);
            }
            std::thread::sleep(TERMINAL_POLL_INTERVAL);
        }
    }

    fn terminal_kill(&self, params: TerminalIdParams) -> std::result::Result<(), JsonRpcError> {
        if !self.terminal_support {
            return Err(method_not_found());
        }
        let state = self.terminal_state(&params.terminal_id)?;
        let mut st = state
            .lock()
            .map_err(|_| internal_error("terminal state poisoned"))?;
        if st.exit.is_none() {
            // kill() on an already-dead child errors harmlessly; wait() then reaps and
            // records the real exit status either way.
            let _ = st.child.kill();
            match st.child.wait() {
                Ok(status) => st.exit = Some(pty_exit_status(status)),
                Err(e) => return Err(internal_error(&format!("cannot reap terminal: {e}"))),
            }
        }
        Ok(())
    }
}

impl Drop for WorkspaceAgentRequestHandler {
    fn drop(&mut self) {
        // Dropping a std Child does not kill the process; reap every live terminal so a
        // dropped handler cannot leak shells.
        if let Ok(mut terminals) = self.terminals.lock() {
            for (_, state) in terminals.drain() {
                if let Ok(mut st) = state.lock()
                    && st.exit.is_none()
                {
                    let _ = st.child.kill();
                    let _ = st.child.wait();
                }
            }
        }
    }
}

/// `line` is 1-indexed per the ACP spec; `limit` caps the number of lines returned. Both
/// absent means the whole file.
fn apply_line_window(content: &str, line: Option<u64>, limit: Option<u64>) -> String {
    if line.is_none() && limit.is_none() {
        return content.to_string();
    }
    let start = line.unwrap_or(1).saturating_sub(1) as usize;
    let mut lines: Vec<&str> = content.lines().skip(start).collect();
    if let Some(limit) = limit {
        lines.truncate(limit as usize);
    }
    let mut out = lines.join("\n");
    if content.ends_with('\n') && !out.is_empty() {
        out.push('\n');
    }
    out
}

/// Resolve a path against a root and refuse escapes — same semantics as the runtime's
/// `resolve_within`, duplicated here because this crate cannot depend on it.
fn resolve_within(root: &Path, candidate: &Path) -> Option<PathBuf> {
    let canonical_root = resolve_symlinks(root)?;
    let resolved = if candidate.is_absolute() {
        resolve_symlinks(candidate)?
    } else {
        resolve_symlinks(&canonical_root.join(candidate))?
    };
    (resolved == canonical_root || resolved.starts_with(&canonical_root)).then_some(resolved)
}

/// Resolve `path` one component at a time, canonicalizing every component that exists so symlink
/// targets — including the parent a `..` climbs to — are the real ones. A component that exists
/// but cannot be canonicalized refuses the whole path; a not-yet-existing tail is kept verbatim
/// because it cannot contain symlinks.
fn resolve_symlinks(path: &Path) -> Option<PathBuf> {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().ok()?.join(path)
    };
    let mut current = PathBuf::new();
    for component in absolute.components() {
        use std::path::Component;
        match component {
            Component::Prefix(prefix) => current.push(prefix.as_os_str()),
            Component::RootDir => current.push(component.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                current.pop();
            }
            Component::Normal(name) => {
                current.push(name);
                match current.canonicalize() {
                    Ok(canonical) => current = canonical,
                    Err(_) => {
                        if current.symlink_metadata().is_ok() {
                            return None;
                        }
                    }
                }
            }
        }
    }
    Some(current)
}

fn method_not_found() -> JsonRpcError {
    JsonRpcError {
        code: -32601,
        message: "Method not found".into(),
        data: None,
    }
}

/// A namespaced extension that cannot answer: the method exists but the
/// data behind it is not available in this session.
fn extension_unavailable(method: &str, reason: &str) -> JsonRpcError {
    JsonRpcError {
        code: -32601,
        message: format!("{method} is unavailable: {reason}"),
        data: None,
    }
}

fn invalid_params(message: &str) -> JsonRpcError {
    JsonRpcError {
        code: -32602,
        message: format!("Invalid params: {message}"),
        data: None,
    }
}

fn internal_error(message: &str) -> JsonRpcError {
    JsonRpcError {
        code: -32603,
        message: format!("Internal error: {message}"),
        data: None,
    }
}

fn decode_params<T: serde::de::DeserializeOwned>(
    req: &JsonRpcRequest,
) -> std::result::Result<T, JsonRpcError> {
    let value = req
        .params
        .clone()
        .ok_or_else(|| invalid_params("missing params"))?;
    serde_json::from_value(value).map_err(|e| invalid_params(&e.to_string()))
}

fn respond<T: Serialize>(
    res: std::result::Result<T, JsonRpcError>,
) -> (Option<Value>, Option<JsonRpcError>) {
    match res {
        Ok(v) => match serde_json::to_value(v) {
            Ok(value) => (Some(value), None),
            Err(e) => (None, Some(internal_error(&e.to_string()))),
        },
        Err(e) => (None, Some(e)),
    }
}

fn agent_request_response(
    handler: &dyn AgentRequestHandler,
    req: &JsonRpcRequest,
) -> JsonRpcResponse {
    let (result, error) = match req.method.as_str() {
        "session/request_permission" => respond(
            decode_params::<RequestPermissionParams>(req)
                .and_then(|p| handler.request_permission(p)),
        ),
        "fs/read_text_file" => respond(
            decode_params::<ReadTextFileParams>(req).and_then(|p| handler.read_text_file(p)),
        ),
        "fs/write_text_file" => respond(
            decode_params::<WriteTextFileParams>(req).and_then(|p| handler.write_text_file(p)),
        ),
        "terminal/create" => respond(
            decode_params::<TerminalCreateParams>(req).and_then(|p| handler.terminal_create(p)),
        ),
        "terminal/output" => {
            respond(decode_params::<TerminalIdParams>(req).and_then(|p| handler.terminal_output(p)))
        }
        "terminal/release" => respond(
            decode_params::<TerminalIdParams>(req).and_then(|p| handler.terminal_release(p)),
        ),
        "terminal/wait_for_exit" => respond(
            decode_params::<TerminalIdParams>(req).and_then(|p| handler.terminal_wait_for_exit(p)),
        ),
        "terminal/kill" => {
            respond(decode_params::<TerminalIdParams>(req).and_then(|p| handler.terminal_kill(p)))
        }
        _ => (None, Some(method_not_found())),
    };
    JsonRpcResponse {
        jsonrpc: "2.0".into(),
        id: req.id.clone(),
        result,
        error,
    }
}

// ---------- ACP Client ----------

/// `(method, params)` tap for agent→client notifications.
type NotifyTap = dyn Fn(&str, Option<Value>) + Send;

pub struct AcpClient {
    child: Option<Child>,
    stdin: Option<std::process::ChildStdin>,
    rx: Option<Receiver<String>>,
    request_timeout: Duration,
    next_id: i64,
    agent_handler: Box<dyn AgentRequestHandler>,
    /// Bare notifications from the agent (`session/update` chunks and friends).
    /// They carry no id and get no reply; without a tap they are dropped.
    notify: Box<NotifyTap>,
}

impl AcpClient {
    pub fn new() -> Self {
        Self {
            child: None,
            stdin: None,
            rx: None,
            request_timeout: Duration::from_secs(300),
            next_id: 1,
            agent_handler: Box::new(NoopAgentRequestHandler),
            notify: Box::new(|_, _| {}),
        }
    }

    /// Spawn an agent process and connect over stdio.
    pub fn spawn(command: &str, args: &[&str]) -> Result<Self> {
        let mut child = Command::new(command)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()?;
        let stdin = child.stdin.take();
        let (tx, rx) = std::sync::mpsc::channel();
        if let Some(stdout) = child.stdout.take() {
            std::thread::spawn(move || {
                let mut reader = BufReader::new(stdout);
                let mut line = String::new();
                loop {
                    line.clear();
                    match reader.read_line(&mut line) {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {
                            if tx.send(line.trim_end().to_string()).is_err() {
                                break;
                            }
                        }
                    }
                }
            });
        }
        Ok(Self {
            child: Some(child),
            stdin,
            rx: Some(rx),
            request_timeout: Duration::from_secs(300),
            next_id: 1,
            agent_handler: Box::new(NoopAgentRequestHandler),
            notify: Box::new(|_, _| {}),
        })
    }

    pub fn set_request_timeout(&mut self, timeout: Duration) {
        self.request_timeout = timeout;
    }

    /// Install a handler for agent→client requests. Defaults to
    /// `NoopAgentRequestHandler` (`-32601` for every request).
    pub fn set_agent_request_handler<H: AgentRequestHandler + 'static>(&mut self, handler: H) {
        self.agent_handler = Box::new(handler);
    }

    /// Install a tap for agent→client *notifications* (`session/update`,
    /// `session/notification`, ...). They arrive while a `send_request` is
    /// waiting for its response; the tap sees `(method, params)` and nothing
    /// is sent back. Defaults to dropping them.
    pub fn set_notification_handler<N: Fn(&str, Option<Value>) + Send + 'static>(
        &mut self,
        handler: N,
    ) {
        self.notify = Box::new(handler);
    }

    fn alloc_id(&mut self) -> i64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    /// Handle one inbound line from the agent. Returns `Some` when it is the
    /// response to `our_id`; agent→client requests are answered by `handler`,
    /// bare notifications (a `method` with no `id`) go to `notify`.
    fn handle_inbound<W: Write>(
        out: &mut W,
        line: &str,
        our_id: i64,
        handler: &dyn AgentRequestHandler,
        notify: &dyn Fn(&str, Option<Value>),
    ) -> Result<Option<JsonRpcResponse>> {
        let value: Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(_) => return Ok(None),
        };
        if value.get("method").is_some() {
            // A notification has no id: forward it, never answer it.
            if value.get("id").is_none() {
                if let (Some(method), params) = (
                    value.get("method").and_then(Value::as_str),
                    value.get("params").cloned(),
                ) {
                    notify(method, params);
                }
                return Ok(None);
            }
            // Agent→client request, not a response to us.
            if let Ok(req) = serde_json::from_value::<JsonRpcRequest>(value.clone()) {
                let resp = agent_request_response(handler, &req);
                writeln!(out, "{}", serde_json::to_string(&resp)?)?;
                out.flush()?;
            }
            return Ok(None);
        }
        if let Ok(resp) = serde_json::from_value::<JsonRpcResponse>(value)
            && resp.id == Value::Number(our_id.into())
        {
            return Ok(Some(resp));
        }
        Ok(None)
    }

    /// Send a JSON-RPC notification: a `method` with `params` and no `id`.
    /// Per the spec these get no response, so nothing is awaited — which is
    /// also why `cancel` must be one: a prompt blocked server-side cannot
    /// answer a request, but it can always read a notification.
    pub fn send_notification(&mut self, method: &str, params: Option<Value>) -> Result<()> {
        let mut note = serde_json::json!({
            "jsonrpc": "2.0",
            "method": method,
        });
        if let Some(params) = params {
            note["params"] = params;
        }
        let line = serde_json::to_string(&note)?;
        let stdin = self.stdin.as_mut().ok_or(AcpError::NotConnected)?;
        writeln!(stdin, "{line}")?;
        stdin.flush()?;
        Ok(())
    }

    pub fn send_request(&mut self, method: &str, params: Option<Value>) -> Result<JsonRpcResponse> {
        self.send_request_inner(method, params, None)
    }

    /// `send_request` plus a cancellation flag: while awaiting the response the
    /// flag is polled, and the first time it is set a `session/cancel`
    /// notification (with the `sessionId` from `params`, when present) is sent
    /// to the agent. The request itself still waits for its real response —
    /// a well-behaved agent answers the prompt with `stopReason: "cancelled"`.
    pub fn send_request_cancellable(
        &mut self,
        method: &str,
        params: Option<Value>,
        cancel: &std::sync::atomic::AtomicBool,
    ) -> Result<JsonRpcResponse> {
        self.send_request_inner(method, params, Some(cancel))
    }

    fn send_request_inner(
        &mut self,
        method: &str,
        params: Option<Value>,
        cancel: Option<&std::sync::atomic::AtomicBool>,
    ) -> Result<JsonRpcResponse> {
        let id = self.alloc_id();
        let req = JsonRpcRequest::new(id, method, params.clone());
        let line = serde_json::to_string(&req)?;
        let stdin = self.stdin.as_mut().ok_or(AcpError::NotConnected)?;
        writeln!(stdin, "{line}")?;
        stdin.flush()?;

        let rx = self.rx.as_mut().ok_or(AcpError::NotConnected)?;
        let deadline = Instant::now() + self.request_timeout;
        let mut cancel_sent = false;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(AcpError::Protocol("request timeout".into()));
            }
            // Poll in short slices so a cancel flag is noticed promptly even
            // when the agent is silent; 50ms is far below any human reaction.
            let wait = remaining.min(Duration::from_millis(50));
            let line = match rx.recv_timeout(wait) {
                Ok(line) => line,
                Err(RecvTimeoutError::Timeout) => {
                    if let Some(flag) = cancel
                        && !cancel_sent
                        && flag.load(std::sync::atomic::Ordering::Relaxed)
                    {
                        cancel_sent = true;
                        let session = params
                            .as_ref()
                            .and_then(|p| p.get("sessionId").cloned())
                            .unwrap_or(Value::Null);
                        // Inline write: `self.stdin` is a disjoint field from
                        // the `self.rx` borrow held by this loop, so a
                        // `&mut self` method call would not compile here.
                        let note = serde_json::json!({
                            "jsonrpc": "2.0",
                            "method": "session/cancel",
                            "params": {"sessionId": session},
                        });
                        let note = serde_json::to_string(&note)?;
                        let out = self.stdin.as_mut().ok_or(AcpError::NotConnected)?;
                        writeln!(out, "{note}")?;
                        out.flush()?;
                    }
                    if remaining <= wait {
                        return Err(AcpError::Protocol("request timeout".into()));
                    }
                    continue;
                }
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(AcpError::Protocol("eof".into()));
                }
            };
            if line.trim().is_empty() {
                continue;
            }
            let stdin = self.stdin.as_mut().ok_or(AcpError::NotConnected)?;
            let handler = &*self.agent_handler;
            let notify = &*self.notify;
            if let Some(resp) = Self::handle_inbound(stdin, &line, id, handler, notify)? {
                return Ok(resp);
            }
        }
    }

    pub fn initialize(&mut self, client_caps: Value) -> Result<InitializeResult> {
        let params = serde_json::to_value(InitializeParams {
            protocol_version: 1,
            client_capabilities: client_caps,
        })?;
        let resp = self.send_request("initialize", Some(params))?;
        if let Some(err) = resp.error {
            return Err(AcpError::Protocol(err.message));
        }
        let result = resp
            .result
            .ok_or_else(|| AcpError::Protocol("no result".into()))?;
        serde_json::from_value(result).map_err(AcpError::Json)
    }

    pub fn new_session(&mut self, cwd: &str) -> Result<String> {
        let params = serde_json::to_value(NewSessionParams {
            cwd: cwd.to_string(),
            mcp_servers: vec![],
        })?;
        let resp = self.send_request("session/new", Some(params))?;
        if let Some(err) = resp.error {
            return Err(AcpError::Protocol(err.message));
        }
        let result = resp
            .result
            .ok_or_else(|| AcpError::Protocol("no result".into()))?;
        let r: NewSessionResult = serde_json::from_value(result)?;
        Ok(r.session_id)
    }

    pub fn prompt(&mut self, session_id: &str, text: &str) -> Result<Value> {
        let params = serde_json::to_value(PromptParams {
            session_id: session_id.to_string(),
            prompt: vec![ContentBlock::text(text)],
        })?;
        let resp = self.send_request("session/prompt", Some(params))?;
        if let Some(err) = resp.error {
            return Err(AcpError::Protocol(err.message));
        }
        Ok(resp.result.unwrap_or(Value::Null))
    }

    /// `prompt` that honours a cancel flag: setting it mid-turn sends
    /// `session/cancel` to the agent while this call keeps waiting for the
    /// prompt's real response.
    pub fn prompt_cancellable(
        &mut self,
        session_id: &str,
        text: &str,
        cancel: &std::sync::atomic::AtomicBool,
    ) -> Result<Value> {
        let params = serde_json::to_value(PromptParams {
            session_id: session_id.to_string(),
            prompt: vec![ContentBlock::text(text)],
        })?;
        let resp = self.send_request_cancellable("session/prompt", Some(params), cancel)?;
        if let Some(err) = resp.error {
            return Err(AcpError::Protocol(err.message));
        }
        Ok(resp.result.unwrap_or(Value::Null))
    }

    /// `session/cancel` is a notification in ACP — no id, no response. Sending
    /// it as a request would deadlock against an agent whose prompt is still
    /// running and cannot answer until the cancel lands.
    pub fn cancel(&mut self, session_id: &str) -> Result<()> {
        let params = serde_json::to_value(CancelParams {
            session_id: session_id.to_string(),
        })?;
        self.send_notification("session/cancel", Some(params))
    }

    pub fn shutdown(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        self.stdin = None;
        self.rx = None;
    }
}

impl Default for AcpClient {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for AcpClient {
    fn drop(&mut self) {
        self.shutdown();
    }
}

// ---------- ACP Server (minimal stdio) ----------

/// Why an agent→client request did not produce a host answer.
#[derive(Debug, Error)]
pub enum ClientLinkError {
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("json: {0}")]
    Json(#[from] serde_json::Error),
    #[error("request timeout")]
    Timeout,
    #[error("request cancelled")]
    Cancelled,
    #[error("host error {code}: {message}")]
    Host { code: i64, message: String },
    #[error("protocol io lock poisoned")]
    Poisoned,
}

/// The terminal answer for one pending agent→client request.
#[derive(Debug)]
enum PendingReply {
    Answer(Value),
    Host(JsonRpcError),
    Cancelled,
}

/// One in-flight request and the session it belongs to.
struct PendingRequest {
    session_id: Option<String>,
    method: String,
    reply: Sender<PendingReply>,
}

/// Shared protocol state: the stdout writer every response and every
/// agent→client request serializes through, plus the in-flight request table
/// the reader thread fulfils as responses arrive.
struct SharedIo {
    next_agent_id: u64,
    pending: HashMap<String, PendingRequest>,
    out: Box<dyn Write + Send>,
}

/// A handle the dispatch handler uses to ask the host an agent→client question
/// and wait for the answer. The typed helpers cover the whole request set —
/// `session/request_permission`, `fs/read_text_file`, `fs/write_text_file`, and
/// `terminal/create|output|release|wait_for_exit|kill` — though `acp serve`
/// only ever sends `session/request_permission` today: Vikram's own tools
/// already read, write, and exec inside the workspace, so asking the *client*
/// to do it would bypass the runtime's confinement and permission policy for
/// no gain. The reader thread keeps reading stdin the whole time, so a
/// `request` blocked inside a `session/prompt` dispatch never starves the
/// channel that would answer it — including the `session/cancel` notification
/// tap.
#[derive(Clone)]
pub struct ClientLink {
    shared: Arc<Mutex<SharedIo>>,
}

impl ClientLink {
    /// `out` is the process's stdout in `serve`; tests inject a buffer.
    pub fn new(out: Box<dyn Write + Send>) -> Self {
        Self {
            shared: Arc::new(Mutex::new(SharedIo {
                next_agent_id: 0,
                pending: HashMap::new(),
                out,
            })),
        }
    }

    /// Ask the host `method` and wait up to `timeout` for its response. The id
    /// is a string namespaced to this agent, so it cannot collide with an id
    /// the host chose for a request of its own.
    pub fn request(
        &self,
        method: &str,
        params: Option<Value>,
        timeout: Duration,
    ) -> std::result::Result<Value, ClientLinkError> {
        let (tx, rx) = std::sync::mpsc::channel();
        let session_id = params
            .as_ref()
            .and_then(|value| value.get("sessionId"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        let id = {
            let mut shared = self.shared.lock().map_err(|_| ClientLinkError::Poisoned)?;
            shared.next_agent_id += 1;
            let id = format!("vkrm-{}", shared.next_agent_id);
            shared.pending.insert(
                id.clone(),
                PendingRequest {
                    session_id,
                    method: method.to_owned(),
                    reply: tx,
                },
            );
            let req = JsonRpcRequest {
                jsonrpc: "2.0".into(),
                id: Value::String(id.clone()),
                method: method.to_owned(),
                params,
            };
            let line = serde_json::to_string(&req)?;
            if let Err(err) = writeln!(shared.out, "{line}").and_then(|()| shared.out.flush()) {
                shared.pending.remove(&id);
                return Err(ClientLinkError::Io(err));
            }
            id
        };
        match rx.recv_timeout(timeout) {
            Ok(PendingReply::Answer(value)) => Ok(value),
            Ok(PendingReply::Host(err)) => Err(ClientLinkError::Host {
                code: err.code,
                message: err.message,
            }),
            Ok(PendingReply::Cancelled) => Err(ClientLinkError::Cancelled),
            Err(RecvTimeoutError::Timeout) => {
                if let Ok(mut shared) = self.shared.lock() {
                    shared.pending.remove(&id);
                }
                Err(ClientLinkError::Timeout)
            }
            // The reader thread owns every sender; it can only drop one by
            // removing the pending entry, which only this function does.
            Err(RecvTimeoutError::Disconnected) => Err(ClientLinkError::Poisoned),
        }
    }

    /// Cancel every pending request that belongs to one session and wake its
    /// waiter with [`ClientLinkError::Cancelled`]. Returns the number of
    /// requests that were cancelled.
    pub fn cancel_session(&self, session_id: &str) -> usize {
        let Ok(mut shared) = self.shared.lock() else {
            return 0;
        };
        let ids: Vec<String> = shared
            .pending
            .iter()
            .filter(|(_, pending)| pending.session_id.as_deref() == Some(session_id))
            .map(|(id, _)| id.clone())
            .collect();
        let mut cancelled = 0;
        for id in ids {
            if let Some(pending) = shared.pending.remove(&id) {
                let _ = pending.reply.send(PendingReply::Cancelled);
                cancelled += 1;
            }
        }
        cancelled
    }

    /// The ACP-side request queue for one session: every agent→client request
    /// still waiting for the host's answer, e.g. a pending permission
    /// (approval) prompt. An empty queue is a real answer, not missing data.
    pub fn queue_status(
        &self,
        session_id: &str,
    ) -> std::result::Result<QueueStatusResult, ClientLinkError> {
        let shared = self.shared.lock().map_err(|_| ClientLinkError::Poisoned)?;
        let mut pending: Vec<PendingRequestSummary> = shared
            .pending
            .values()
            .filter(|pending| pending.session_id.as_deref() == Some(session_id))
            .map(|pending| PendingRequestSummary {
                method: pending.method.clone(),
            })
            .collect();
        pending.sort_by(|left, right| left.method.cmp(&right.method));
        Ok(QueueStatusResult {
            session_id: session_id.to_owned(),
            pending_count: pending.len(),
            pending,
        })
    }

    /// `request` with serde on both ends: `params` is serialized into the
    /// request and the host's `result` is deserialized into `T`. A malformed
    /// result is a [`ClientLinkError::Json`], distinct from a host refusal.
    fn request_as<T>(
        &self,
        method: &str,
        params: impl Serialize,
        timeout: Duration,
    ) -> std::result::Result<T, ClientLinkError>
    where
        T: serde::de::DeserializeOwned,
    {
        let value = self.request(method, Some(serde_json::to_value(params)?), timeout)?;
        serde_json::from_value(value).map_err(ClientLinkError::Json)
    }

    /// `request` for the agent→client methods whose result carries no data
    /// (`fs/write_text_file`, `terminal/release`, `terminal/kill`): the host's
    /// `result` is `null` per spec and is not interpreted.
    fn request_unit(
        &self,
        method: &str,
        params: impl Serialize,
        timeout: Duration,
    ) -> std::result::Result<(), ClientLinkError> {
        self.request(method, Some(serde_json::to_value(params)?), timeout)
            .map(|_| ())
    }

    /// `session/request_permission`: ask the host to approve a tool call and
    /// wait for the chosen option (or `cancelled`).
    pub fn request_permission(
        &self,
        params: RequestPermissionParams,
        timeout: Duration,
    ) -> std::result::Result<RequestPermissionResult, ClientLinkError> {
        self.request_as("session/request_permission", params, timeout)
    }

    /// `fs/read_text_file`: ask the host to read a file on the client's
    /// behalf. Whether the host honours it is the client's policy, not ours.
    pub fn read_text_file(
        &self,
        params: ReadTextFileParams,
        timeout: Duration,
    ) -> std::result::Result<ReadTextFileResult, ClientLinkError> {
        self.request_as("fs/read_text_file", params, timeout)
    }

    /// `fs/write_text_file`: ask the host to write a file on the client's
    /// behalf.
    pub fn write_text_file(
        &self,
        params: WriteTextFileParams,
        timeout: Duration,
    ) -> std::result::Result<(), ClientLinkError> {
        self.request_unit("fs/write_text_file", params, timeout)
    }

    /// `terminal/create`: ask the host to spawn a command in a client-side
    /// terminal and return its `terminalId`.
    pub fn terminal_create(
        &self,
        params: TerminalCreateParams,
        timeout: Duration,
    ) -> std::result::Result<TerminalCreateResult, ClientLinkError> {
        self.request_as("terminal/create", params, timeout)
    }

    /// `terminal/output`: drain the next chunk of a client-side terminal's
    /// output.
    pub fn terminal_output(
        &self,
        params: TerminalIdParams,
        timeout: Duration,
    ) -> std::result::Result<TerminalOutputResult, ClientLinkError> {
        self.request_as("terminal/output", params, timeout)
    }

    /// `terminal/release`: destroy a client-side terminal.
    pub fn terminal_release(
        &self,
        params: TerminalIdParams,
        timeout: Duration,
    ) -> std::result::Result<(), ClientLinkError> {
        self.request_unit("terminal/release", params, timeout)
    }

    /// `terminal/wait_for_exit`: block until a client-side terminal exits and
    /// return its exit status.
    pub fn terminal_wait_for_exit(
        &self,
        params: TerminalIdParams,
        timeout: Duration,
    ) -> std::result::Result<TerminalExitStatus, ClientLinkError> {
        self.request_as("terminal/wait_for_exit", params, timeout)
    }

    /// `terminal/kill`: kill a client-side terminal's process.
    pub fn terminal_kill(
        &self,
        params: TerminalIdParams,
        timeout: Duration,
    ) -> std::result::Result<(), ClientLinkError> {
        self.request_unit("terminal/kill", params, timeout)
    }
}

/// A line with an `id` and no `method` is a response. Ours answer a pending
/// [`ClientLink::request`]; anything else is stray and dropped — replying to
/// it would be a protocol lie to the host.
fn is_response_line(line: &str) -> bool {
    let Ok(value) = serde_json::from_str::<Value>(line) else {
        return false;
    };
    value.get("method").is_none() && value.get("id").is_some()
}

fn fulfill_link_response(shared: &Arc<Mutex<SharedIo>>, line: &str) {
    let Ok(value) = serde_json::from_str::<Value>(line) else {
        return;
    };
    let Ok(mut guard) = shared.lock() else {
        return;
    };
    let Some(id) = value.get("id").and_then(Value::as_str) else {
        return;
    };
    let Some(pending) = guard.pending.remove(id) else {
        return;
    };
    let answer = match value.get("error") {
        Some(error) => match serde_json::from_value::<JsonRpcError>(error.clone()) {
            Ok(err) => PendingReply::Host(err),
            Err(_) => PendingReply::Host(JsonRpcError {
                code: -32603,
                message: "malformed error".into(),
                data: None,
            }),
        },
        None => PendingReply::Answer(value.get("result").cloned().unwrap_or(Value::Null)),
    };
    let _ = pending.reply.send(answer);
}

pub struct AcpServer {
    agent_name: String,
    safety_provider: Option<Arc<dyn SafetyReportProvider>>,
    goal_provider: Option<Arc<dyn GoalReportProvider>>,
}

impl AcpServer {
    pub fn new(agent_name: impl Into<String>) -> Self {
        Self {
            agent_name: agent_name.into(),
            safety_provider: None,
            goal_provider: None,
        }
    }

    /// Install the optional provider for `vikram/session/safety/status`.
    /// Without a provider, the namespaced method returns `-32601`.
    pub fn with_safety_provider(mut self, provider: impl SafetyReportProvider + 'static) -> Self {
        self.safety_provider = Some(Arc::new(provider));
        self
    }

    /// Install the optional provider for `vikram/session/goal/status`.
    /// Without a provider, the namespaced method returns `-32601`.
    pub fn with_goal_provider(mut self, provider: impl GoalReportProvider + 'static) -> Self {
        self.goal_provider = Some(Arc::new(provider));
        self
    }

    /// Run the server on stdin/stdout, dispatching requests to the provided handler.
    /// The handler receives (method, params, link) and returns (result, error);
    /// `link` is how the handler asks the host agent→client questions.
    pub fn run<F>(&self, handler: F) -> Result<()>
    where
        F: FnMut(&str, Option<Value>, &ClientLink) -> (Option<Value>, Option<JsonRpcError>),
    {
        self.run_with_notify(handler, |_, _| {})
    }

    /// Run like [`run`], but notifications are forwarded to `notify` the moment
    /// the reader thread sees them instead of queueing behind a blocked request
    /// handler. This is what lets a host's `session/cancel` interrupt a prompt
    /// that is still running: the notification never waits for the prompt's
    /// response. Notifications get no reply, per JSON-RPC.
    ///
    /// Requests still dispatch strictly in arrival order on this thread; only
    /// the notification tap runs concurrently. Lines answering a
    /// [`ClientLink::request`] never reach the dispatch thread at all — the
    /// reader fulfils them directly, which is what keeps a permission prompt
    /// from deadlocking the prompt it belongs to.
    pub fn run_with_notify<F, N>(&self, handler: F, notify: N) -> Result<()>
    where
        F: FnMut(&str, Option<Value>, &ClientLink) -> (Option<Value>, Option<JsonRpcError>),
        N: Fn(&str, Option<Value>) + Send + 'static,
    {
        let link = ClientLink::new(Box::new(std::io::stdout()));
        self.run_inner_with_extensions(std::io::stdin(), link, handler, notify)
    }

    /// The reader/dispatch core, split from stdio so tests can feed it a pipe
    /// and watch what it writes back.
    #[cfg(test)]
    fn run_inner<R, F, N>(reader: R, link: ClientLink, handler: F, notify: N) -> Result<()>
    where
        R: Read + Send + 'static,
        F: FnMut(&str, Option<Value>, &ClientLink) -> (Option<Value>, Option<JsonRpcError>),
        N: Fn(&str, Option<Value>) + Send + 'static,
    {
        AcpServer::new("test").run_inner_with_extensions(reader, link, handler, notify)
    }

    fn run_inner_with_extensions<R, F, N>(
        &self,
        reader: R,
        link: ClientLink,
        mut handler: F,
        notify: N,
    ) -> Result<()>
    where
        R: Read + Send + 'static,
        F: FnMut(&str, Option<Value>, &ClientLink) -> (Option<Value>, Option<JsonRpcError>),
        N: Fn(&str, Option<Value>) + Send + 'static,
    {
        let shared = Arc::clone(&link.shared);
        let cancel_link = link.clone();
        let (tx, rx) = std::sync::mpsc::channel::<String>();
        std::thread::spawn(move || {
            let reader = BufReader::new(reader);
            for line in reader.lines() {
                let Ok(line) = line else { break };
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if let Some((method, params)) = notification_parts(trimmed) {
                    if method == "session/cancel" {
                        let session_id = params
                            .as_ref()
                            .and_then(|value| value.get("sessionId"))
                            .and_then(Value::as_str);
                        if let Some(session_id) = session_id {
                            let _ = cancel_link.cancel_session(session_id);
                        }
                    }
                    notify(&method, params);
                    continue;
                }
                if is_response_line(trimmed) {
                    fulfill_link_response(&shared, trimmed);
                    continue;
                }
                if tx.send(trimmed.to_string()).is_err() {
                    break;
                }
            }
        });

        for line in rx {
            Self::dispatch_line_with_extensions(
                &line,
                &mut handler,
                &link,
                self.safety_provider.as_deref(),
                self.goal_provider.as_deref(),
            )?;
        }
        Ok(())
    }

    fn write_error(link: &ClientLink, id: Value, code: i64, message: &str) -> Result<()> {
        let resp = JsonRpcResponse {
            jsonrpc: "2.0".into(),
            id,
            result: None,
            error: Some(JsonRpcError {
                code,
                message: message.into(),
                data: None,
            }),
        };
        Self::write_response(link, &resp)
    }

    /// Every byte on stdout goes through the link's shared writer, so a
    /// dispatch response and an agent→client request can never interleave
    /// mid-line.
    fn write_response(link: &ClientLink, resp: &JsonRpcResponse) -> Result<()> {
        let mut shared = link
            .shared
            .lock()
            .map_err(|_| AcpError::Protocol("io lock poisoned".into()))?;
        writeln!(shared.out, "{}", serde_json::to_string(resp)?)?;
        shared.out.flush()?;
        Ok(())
    }

    fn safety_status_response(
        req: &JsonRpcRequest,
        provider: Option<&dyn SafetyReportProvider>,
    ) -> (Option<Value>, Option<JsonRpcError>) {
        let Some(provider) = provider else {
            return (None, Some(method_not_found()));
        };
        let params = match decode_params::<SafetyStatusParams>(req) {
            Ok(params) => params,
            Err(err) => return (None, Some(err)),
        };
        let Some(status) = provider.safety_status(&params) else {
            return (None, Some(method_not_found()));
        };
        respond(Ok(status))
    }

    fn goal_status_response(
        req: &JsonRpcRequest,
        provider: Option<&dyn GoalReportProvider>,
    ) -> (Option<Value>, Option<JsonRpcError>) {
        let Some(provider) = provider else {
            return (
                None,
                Some(extension_unavailable(
                    VIKRAM_SESSION_GOAL_STATUS_METHOD,
                    "no goal provider is installed",
                )),
            );
        };
        let params = match decode_params::<GoalStatusParams>(req) {
            Ok(params) => params,
            Err(err) => return (None, Some(err)),
        };
        let Some(status) = provider.goal_status(&params) else {
            return (
                None,
                Some(extension_unavailable(
                    VIKRAM_SESSION_GOAL_STATUS_METHOD,
                    "no goal state is available for the session",
                )),
            );
        };
        respond(Ok(status))
    }

    fn queue_status_response(
        req: &JsonRpcRequest,
        link: &ClientLink,
    ) -> (Option<Value>, Option<JsonRpcError>) {
        let params = match decode_params::<QueueStatusParams>(req) {
            Ok(params) => params,
            Err(err) => return (None, Some(err)),
        };
        respond(
            link.queue_status(&params.session_id)
                .map_err(|err| internal_error(&err.to_string())),
        )
    }

    #[cfg(test)]
    fn dispatch_line<F>(line: &str, handler: &mut F, link: &ClientLink) -> Result<()>
    where
        F: FnMut(&str, Option<Value>, &ClientLink) -> (Option<Value>, Option<JsonRpcError>),
    {
        Self::dispatch_line_with_extensions(line, handler, link, None, None)
    }

    fn dispatch_line_with_extensions<F>(
        line: &str,
        handler: &mut F,
        link: &ClientLink,
        safety_provider: Option<&dyn SafetyReportProvider>,
        goal_provider: Option<&dyn GoalReportProvider>,
    ) -> Result<()>
    where
        F: FnMut(&str, Option<Value>, &ClientLink) -> (Option<Value>, Option<JsonRpcError>),
    {
        let value: Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(_) => {
                return Self::write_error(link, Value::Null, -32700, "Parse error");
            }
        };
        let req = match serde_json::from_value::<JsonRpcRequest>(value.clone()) {
            Ok(r) => r,
            Err(_) => {
                if serde_json::from_value::<JsonRpcNotification>(value.clone()).is_ok() {
                    return Ok(());
                }
                let id = value.get("id").cloned().unwrap_or(Value::Null);
                return Self::write_error(link, id, -32600, "Invalid Request");
            }
        };
        let (result, error) = match req.method.as_str() {
            VIKRAM_SESSION_SAFETY_STATUS_METHOD => {
                Self::safety_status_response(&req, safety_provider)
            }
            VIKRAM_SESSION_GOAL_STATUS_METHOD => Self::goal_status_response(&req, goal_provider),
            VIKRAM_SESSION_QUEUE_STATUS_METHOD => Self::queue_status_response(&req, link),
            _ => handler(&req.method, req.params.clone(), link),
        };
        let resp = JsonRpcResponse {
            jsonrpc: "2.0".into(),
            id: req.id.clone(),
            result,
            error,
        };
        Self::write_response(link, &resp)
    }

    pub fn agent_name(&self) -> &str {
        &self.agent_name
    }
}

/// The `(method, params)` of a JSON-RPC *notification* — a message with a
/// `method` and no `id`. Requests, responses and malformed lines return `None`
/// so the dispatch loop handles them exactly as before.
fn notification_parts(line: &str) -> Option<(String, Option<Value>)> {
    let value: Value = serde_json::from_str(line).ok()?;
    if value.get("id").is_some() {
        return None;
    }
    let method = value.get("method")?.as_str()?.to_string();
    Some((method, value.get("params").cloned()))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn jsonrpc_roundtrip() {
        let req = JsonRpcRequest::new(1, "initialize", None);
        let s = serde_json::to_string(&req).unwrap();
        let back: JsonRpcRequest = serde_json::from_str(&s).unwrap();
        assert_eq!(back.method, "initialize");
        assert_eq!(back.id, serde_json::json!(1));
        assert_eq!(back.jsonrpc, "2.0");
    }
    #[test]
    fn content_block_text() {
        let c = ContentBlock::text("hi");
        assert_eq!(c.kind, "text");
        assert_eq!(c.text.as_deref(), Some("hi"));
    }
    #[test]
    fn content_block_image_round_trips_its_data_and_mime_type() {
        let c = ContentBlock::image("aGVsbG8=", "image/png");
        let s = serde_json::to_string(&c).unwrap();
        let back: ContentBlock = serde_json::from_str(&s).unwrap();
        assert_eq!(back.kind, "image");
        assert_eq!(back.data.as_deref(), Some("aGVsbG8="));
        assert_eq!(back.mime_type.as_deref(), Some("image/png"));
        // And the shape an editor actually sends parses into the same block.
        let sent: ContentBlock =
            serde_json::from_str(r#"{"type":"image","data":"aGk=","mimeType":"image/jpeg"}"#)
                .unwrap();
        assert_eq!(sent.mime_type.as_deref(), Some("image/jpeg"));
    }
    #[test]
    fn notification_parts_only_matches_bare_notifications() {
        // A notification: method, params, no id.
        let (method, params) = notification_parts(
            r#"{"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":"s-1"}}"#,
        )
        .unwrap();
        assert_eq!(method, "session/cancel");
        assert_eq!(params.unwrap()["sessionId"], "s-1");

        // A request has an id and must reach the dispatch loop, not the tap.
        assert!(
            notification_parts(r#"{"jsonrpc":"2.0","id":7,"method":"session/prompt","params":{}}"#)
                .is_none()
        );
        // A response has no method at all.
        assert!(notification_parts(r#"{"jsonrpc":"2.0","id":7,"result":{}}"#).is_none());
        // Malformed input is the dispatch loop's parse error, not a notification.
        assert!(notification_parts("not json").is_none());
        // A method that is not a string is not a notification either.
        assert!(notification_parts(r#"{"method":42}"#).is_none());
    }
    #[test]
    fn initialize_params_roundtrip() {
        let p = InitializeParams {
            protocol_version: 1,
            client_capabilities: serde_json::json!({"fs": true}),
        };
        let v = serde_json::to_value(&p).unwrap();
        assert_eq!(v["protocolVersion"], 1);
        let back: InitializeParams = serde_json::from_value(v).unwrap();
        assert_eq!(back.protocol_version, 1);
    }
    #[test]
    fn new_session_result_roundtrip() {
        let r = NewSessionResult {
            session_id: "sess-42".into(),
        };
        let v = serde_json::to_value(&r).unwrap();
        assert_eq!(v["sessionId"], "sess-42");
        let back: NewSessionResult = serde_json::from_value(v).unwrap();
        assert_eq!(back.session_id, "sess-42");
    }
    #[test]
    fn prompt_params_camel_case() {
        let p = PromptParams {
            session_id: "s1".into(),
            prompt: vec![ContentBlock::text("hello")],
        };
        let v = serde_json::to_value(&p).unwrap();
        assert_eq!(v["sessionId"], "s1");
        assert_eq!(v["prompt"][0]["type"], "text");
        assert_eq!(v["prompt"][0]["text"], "hello");
    }
    #[test]
    fn cancel_params_camel_case() {
        let p = CancelParams {
            session_id: "s9".into(),
        };
        let v = serde_json::to_value(&p).unwrap();
        assert_eq!(v["sessionId"], "s9");
    }
    #[test]
    fn jsonrpc_response_error_shape() {
        let e = JsonRpcError {
            code: -32600,
            message: "bad".into(),
            data: Some(serde_json::json!({"x": 1})),
        };
        let resp = JsonRpcResponse {
            jsonrpc: "2.0".into(),
            id: serde_json::json!(7),
            result: None,
            error: Some(e),
        };
        let s = serde_json::to_string(&resp).unwrap();
        let back: JsonRpcResponse = serde_json::from_str(&s).unwrap();
        assert!(back.result.is_none());
        assert_eq!(back.error.unwrap().code, -32600);
    }
    #[test]
    fn acp_client_starts_at_id_one() {
        let c = AcpClient::new();
        assert_eq!(c.next_id, 1);
    }
    #[test]
    fn acp_server_agent_name() {
        let s = AcpServer::new("vikram");
        assert_eq!(s.agent_name(), "vikram");
    }
    #[test]
    fn acp_client_spawn_missing_binary_errors() {
        let res = AcpClient::spawn("/definitely/not/a/binary", &[]);
        assert!(res.is_err());
    }

    fn handle_inbound(
        out: &mut Vec<u8>,
        line: &str,
        our_id: i64,
    ) -> Result<Option<JsonRpcResponse>> {
        AcpClient::handle_inbound(out, line, our_id, &NoopAgentRequestHandler, &|_, _| {})
    }

    #[test]
    fn handle_inbound_matches_response_by_id() {
        let mut out = Vec::new();
        let resp = handle_inbound(
            &mut out,
            r#"{"jsonrpc":"2.0","id":7,"result":{"ok":true}}"#,
            7,
        )
        .unwrap();
        assert_eq!(resp.unwrap().id, serde_json::json!(7));
        assert!(out.is_empty());
    }

    #[test]
    fn handle_inbound_ignores_response_for_other_id() {
        let mut out = Vec::new();
        let resp = handle_inbound(&mut out, r#"{"jsonrpc":"2.0","id":9,"result":{}}"#, 7).unwrap();
        assert!(resp.is_none());
        assert!(out.is_empty());
    }

    #[test]
    fn handle_inbound_answers_unknown_agent_request() {
        let mut out = Vec::new();
        let resp = handle_inbound(
            &mut out,
            r#"{"jsonrpc":"2.0","id":"agent-1","method":"unknown/method","params":{}}"#,
            1,
        )
        .unwrap();
        assert!(resp.is_none());
        let written: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(written["id"], serde_json::json!("agent-1"));
        assert_eq!(written["error"]["code"], serde_json::json!(-32601));
    }

    #[test]
    fn handle_inbound_known_method_default_handler_is_method_not_found() {
        let mut out = Vec::new();
        let resp = handle_inbound(
            &mut out,
            r#"{"jsonrpc":"2.0","id":3,"method":"session/request_permission","params":{"sessionId":"s1","toolCall":{},"options":[]}}"#,
            1,
        )
        .unwrap();
        assert!(resp.is_none());
        let written: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(written["id"], serde_json::json!(3));
        assert_eq!(written["error"]["code"], serde_json::json!(-32601));
    }

    #[test]
    fn handle_inbound_known_method_bad_params_is_invalid_params() {
        let mut out = Vec::new();
        let resp = handle_inbound(
            &mut out,
            r#"{"jsonrpc":"2.0","id":4,"method":"fs/read_text_file","params":{}}"#,
            1,
        )
        .unwrap();
        assert!(resp.is_none());
        let written: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(written["id"], serde_json::json!(4));
        assert_eq!(written["error"]["code"], serde_json::json!(-32602));
    }

    struct TestAgentHandler;

    impl AgentRequestHandler for TestAgentHandler {
        fn request_permission(
            &self,
            params: RequestPermissionParams,
        ) -> std::result::Result<RequestPermissionResult, JsonRpcError> {
            assert_eq!(params.session_id, "s1");
            assert_eq!(params.options.len(), 1);
            Ok(RequestPermissionResult {
                outcome: PermissionOutcome {
                    outcome: "selected".into(),
                    option_id: Some("allow".into()),
                },
            })
        }

        fn read_text_file(
            &self,
            params: ReadTextFileParams,
        ) -> std::result::Result<ReadTextFileResult, JsonRpcError> {
            Ok(ReadTextFileResult {
                content: format!("contents of {}", params.path),
            })
        }

        fn write_text_file(
            &self,
            params: WriteTextFileParams,
        ) -> std::result::Result<(), JsonRpcError> {
            assert_eq!(params.content, "data");
            Ok(())
        }
    }

    fn handle_inbound_with(handler: &dyn AgentRequestHandler, line: &str) -> JsonRpcResponse {
        let mut out = Vec::new();
        AcpClient::handle_inbound(&mut out, line, 1, handler, &|_, _| {}).unwrap();
        serde_json::from_slice(out.trim_ascii()).unwrap()
    }

    #[test]
    fn handle_inbound_dispatches_request_permission() {
        let resp = handle_inbound_with(
            &TestAgentHandler,
            r#"{"jsonrpc":"2.0","id":"p1","method":"session/request_permission","params":{"sessionId":"s1","toolCall":{"title":"rm"},"options":[{"optionId":"allow","name":"Allow","kind":"allow_once"}]}}"#,
        );
        assert!(resp.error.is_none());
        let result = resp.result.unwrap();
        assert_eq!(result["outcome"]["outcome"], "selected");
        assert_eq!(result["outcome"]["optionId"], "allow");
    }

    #[test]
    fn handle_inbound_dispatches_read_text_file() {
        let resp = handle_inbound_with(
            &TestAgentHandler,
            r#"{"jsonrpc":"2.0","id":5,"method":"fs/read_text_file","params":{"sessionId":"s1","path":"/tmp/x.txt"}}"#,
        );
        assert!(resp.error.is_none());
        assert_eq!(resp.result.unwrap()["content"], "contents of /tmp/x.txt");
    }

    #[test]
    fn handle_inbound_dispatches_write_text_file() {
        let resp = handle_inbound_with(
            &TestAgentHandler,
            r#"{"jsonrpc":"2.0","id":6,"method":"fs/write_text_file","params":{"sessionId":"s1","path":"/tmp/x.txt","content":"data"}}"#,
        );
        assert!(resp.error.is_none());
        // `()` serializes to `"result":null`, which round-trips as `None`.
        assert!(resp.result.is_none());
    }

    #[test]
    fn handle_inbound_ignores_agent_notification() {
        let mut out = Vec::new();
        let resp = handle_inbound(
            &mut out,
            r#"{"jsonrpc":"2.0","method":"session/update","params":{}}"#,
            1,
        )
        .unwrap();
        assert!(resp.is_none());
        assert!(out.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn client_send_request_survives_interleaved_agent_request() {
        let dir = std::env::temp_dir();
        let capture = dir.join(format!("vikram-acp-capture-{}", std::process::id()));
        let script = format!(
            "read -r _req\n\
             printf '%s\\n' '{{\"jsonrpc\":\"2.0\",\"id\":\"agent-1\",\"method\":\"fs/read_text_file\",\"params\":{{\"sessionId\":\"s\",\"path\":\"/tmp/x\"}}}}'\n\
             read -r _resp\n\
             printf '%s\\n' \"$_resp\" > {}\n\
             printf '%s\\n' '{{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{{\"ok\":true}}}}'\n",
            capture.display()
        );
        let mut client = AcpClient::spawn("sh", &["-c", script.as_str()]).unwrap();
        let resp = client.send_request("initialize", None).unwrap();
        assert_eq!(resp.result.unwrap()["ok"], serde_json::json!(true));
        let written: Value = serde_json::from_slice(&std::fs::read(&capture).unwrap()).unwrap();
        assert_eq!(written["id"], serde_json::json!("agent-1"));
        assert_eq!(written["error"]["code"], serde_json::json!(-32601));
        let _ = std::fs::remove_file(&capture);
    }

    #[cfg(unix)]
    #[test]
    fn client_send_request_times_out() {
        let mut client = AcpClient::spawn("sh", &["-c", "sleep 30"]).unwrap();
        client.set_request_timeout(Duration::from_millis(200));
        let err = client.send_request("initialize", None).unwrap_err();
        assert!(matches!(err, AcpError::Protocol(ref m) if m == "request timeout"));
    }

    /// A `Write + Send` buffer both the link and the test can look at.
    #[derive(Clone, Default)]
    struct SharedOut(Arc<Mutex<Vec<u8>>>);

    impl SharedOut {
        fn text(&self) -> String {
            String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
        }
    }

    impl Write for SharedOut {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// A `BufRead`-shaped stdin fed one line per channel message; closing the
    /// sender is EOF.
    struct ChanReader {
        rx: std::sync::mpsc::Receiver<String>,
        pending: Vec<u8>,
        pos: usize,
    }

    impl ChanReader {
        fn new(rx: std::sync::mpsc::Receiver<String>) -> Self {
            Self {
                rx,
                pending: Vec::new(),
                pos: 0,
            }
        }
    }

    impl Read for ChanReader {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            loop {
                if self.pos < self.pending.len() {
                    let n = (self.pending.len() - self.pos).min(buf.len());
                    buf[..n].copy_from_slice(&self.pending[self.pos..self.pos + n]);
                    self.pos += n;
                    return Ok(n);
                }
                match self.rx.recv() {
                    Ok(line) => {
                        self.pending = line.into_bytes();
                        self.pending.push(b'\n');
                        self.pos = 0;
                    }
                    Err(_) => return Ok(0),
                }
            }
        }
    }

    fn dispatch(lines: &[&str]) -> String {
        let out = SharedOut::default();
        let link = ClientLink::new(Box::new(out.clone()));
        let mut handler =
            |_: &str, _: Option<Value>, _: &ClientLink| (Some(serde_json::json!({})), None);
        for line in lines {
            AcpServer::dispatch_line(line, &mut handler, &link).unwrap();
        }
        out.text()
    }

    #[test]
    fn server_responds_parse_error() {
        let out = dispatch(&["not json"]);
        let resp: Value = serde_json::from_str(out.trim()).unwrap();
        assert_eq!(resp["error"]["code"], serde_json::json!(-32700));
        assert_eq!(resp["id"], Value::Null);
    }

    #[test]
    fn server_responds_invalid_request() {
        let out = dispatch(&[r#"{"jsonrpc":"2.0","id":3,"params":{}}"#]);
        let resp: Value = serde_json::from_str(out.trim()).unwrap();
        assert_eq!(resp["error"]["code"], serde_json::json!(-32600));
        assert_eq!(resp["id"], serde_json::json!(3));
    }

    /// A unique scratch directory under the system temp dir; removed on drop.
    struct ScratchDir(PathBuf);

    impl ScratchDir {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "vikram-acp-{name}-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for ScratchDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn workspace_handler() -> (ScratchDir, WorkspaceAgentRequestHandler) {
        let dir = ScratchDir::new("ws");
        let handler = WorkspaceAgentRequestHandler::new(dir.path()).unwrap();
        (dir, handler)
    }

    #[test]
    fn workspace_handler_reads_file_inside_root() {
        let (dir, handler) = workspace_handler();
        std::fs::write(dir.path().join("a.txt"), "hello\nworld\n").unwrap();
        let resp = handle_inbound_with(
            &handler,
            r#"{"jsonrpc":"2.0","id":1,"method":"fs/read_text_file","params":{"sessionId":"s","path":"a.txt"}}"#,
        );
        assert!(resp.error.is_none());
        assert_eq!(resp.result.unwrap()["content"], "hello\nworld\n");
    }

    #[test]
    fn workspace_handler_read_honors_line_and_limit() {
        let (dir, handler) = workspace_handler();
        std::fs::write(dir.path().join("a.txt"), "one\ntwo\nthree\n").unwrap();
        let resp = handle_inbound_with(
            &handler,
            r#"{"jsonrpc":"2.0","id":1,"method":"fs/read_text_file","params":{"sessionId":"s","path":"a.txt","line":2,"limit":1}}"#,
        );
        assert!(resp.error.is_none());
        assert_eq!(resp.result.unwrap()["content"], "two\n");
    }

    #[test]
    fn workspace_handler_writes_file_inside_root() {
        let (dir, handler) = workspace_handler();
        let resp = handle_inbound_with(
            &handler,
            r#"{"jsonrpc":"2.0","id":1,"method":"fs/write_text_file","params":{"sessionId":"s","path":"sub/b.txt","content":"data"}}"#,
        );
        assert!(resp.error.is_none());
        assert_eq!(
            std::fs::read_to_string(dir.path().join("sub/b.txt")).unwrap(),
            "data"
        );
    }

    #[test]
    fn workspace_handler_refuses_read_outside_root() {
        let (dir, handler) = workspace_handler();
        let outside = dir.path().parent().unwrap().join("vikram-acp-outside.txt");
        std::fs::write(&outside, "secret").unwrap();
        for path in [
            "../vikram-acp-outside.txt".to_string(),
            outside.to_string_lossy().into_owned(),
        ] {
            let resp = handle_inbound_with(
                &handler,
                &format!(
                    r#"{{"jsonrpc":"2.0","id":1,"method":"fs/read_text_file","params":{{"sessionId":"s","path":{}}}}}"#,
                    serde_json::to_string(&path).unwrap()
                ),
            );
            assert_eq!(resp.error.unwrap().code, ERR_REQUEST_DENIED, "{path}");
        }
        let _ = std::fs::remove_file(&outside);
    }

    #[test]
    fn workspace_handler_refuses_write_outside_root() {
        let (dir, handler) = workspace_handler();
        let outside = dir.path().parent().unwrap().join("vikram-acp-escape.txt");
        let _ = std::fs::remove_file(&outside);
        let resp = handle_inbound_with(
            &handler,
            r#"{"jsonrpc":"2.0","id":1,"method":"fs/write_text_file","params":{"sessionId":"s","path":"../vikram-acp-escape.txt","content":"x"}}"#,
        );
        assert_eq!(resp.error.unwrap().code, ERR_REQUEST_DENIED);
        assert!(!outside.exists());
    }

    #[cfg(unix)]
    #[test]
    fn workspace_handler_refuses_symlink_escape() {
        let (dir, handler) = workspace_handler();
        let outside = ScratchDir::new("outside");
        std::fs::write(outside.path().join("secret.txt"), "secret").unwrap();
        std::os::unix::fs::symlink(outside.path(), dir.path().join("link")).unwrap();
        let resp = handle_inbound_with(
            &handler,
            r#"{"jsonrpc":"2.0","id":1,"method":"fs/read_text_file","params":{"sessionId":"s","path":"link/secret.txt"}}"#,
        );
        assert_eq!(resp.error.unwrap().code, ERR_REQUEST_DENIED);
    }

    #[test]
    fn workspace_handler_write_over_size_cap_is_denied() {
        let (dir, handler) = workspace_handler();
        let huge = "x".repeat(MAX_WRITE_BYTES + 1);
        let resp = handle_inbound_with(
            &handler,
            &format!(
                r#"{{"jsonrpc":"2.0","id":1,"method":"fs/write_text_file","params":{{"sessionId":"s","path":"big.txt","content":{}}}}}"#,
                serde_json::to_string(&huge).unwrap()
            ),
        );
        assert_eq!(resp.error.unwrap().code, ERR_REQUEST_DENIED);
        assert!(!dir.path().join("big.txt").exists());
    }

    #[test]
    fn workspace_handler_permission_defaults_to_cancelled() {
        let (_dir, handler) = workspace_handler();
        let resp = handle_inbound_with(
            &handler,
            r#"{"jsonrpc":"2.0","id":1,"method":"session/request_permission","params":{"sessionId":"s","toolCall":{"title":"rm"},"options":[{"optionId":"allow","name":"Allow","kind":"allow_once"}]}}"#,
        );
        assert!(resp.error.is_none());
        let result = resp.result.unwrap();
        assert_eq!(result["outcome"]["outcome"], "cancelled");
        assert!(result["outcome"].get("optionId").is_none());
    }

    #[test]
    fn workspace_handler_permission_denial_round_trips_as_a_result() {
        let (_dir, base) = workspace_handler();
        let handler =
            base.with_permission_decider(|_| RequestPermissionResult::selected("reject_once"));
        let resp = handle_inbound_with(
            &handler,
            r#"{"jsonrpc":"2.0","id":1,"method":"session/request_permission","params":{"sessionId":"s","toolCall":{},"options":[{"optionId":"reject_once","name":"Reject","kind":"reject_once"}]}}"#,
        );
        assert!(resp.error.is_none());
        let result = resp.result.unwrap();
        assert_eq!(result["outcome"]["outcome"], "selected");
        assert_eq!(result["outcome"]["optionId"], "reject_once");
    }

    #[test]
    fn workspace_handler_permission_uses_installed_decider() {
        let (_dir, base) = workspace_handler();
        let handler = base.with_permission_decider(|params| {
            assert_eq!(params.options.len(), 1);
            RequestPermissionResult::selected("allow")
        });
        let resp = handle_inbound_with(
            &handler,
            r#"{"jsonrpc":"2.0","id":1,"method":"session/request_permission","params":{"sessionId":"s","toolCall":{},"options":[{"optionId":"allow","name":"Allow","kind":"allow_once"}]}}"#,
        );
        assert!(resp.error.is_none());
        let result = resp.result.unwrap();
        assert_eq!(result["outcome"]["outcome"], "selected");
        assert_eq!(result["outcome"]["optionId"], "allow");
    }

    #[test]
    fn workspace_handler_still_rejects_terminal_methods() {
        let (_dir, handler) = workspace_handler();
        for (id, method, params) in [
            (
                1,
                "terminal/create",
                r#"{"sessionId":"s","command":"echo hi"}"#,
            ),
            (
                2,
                "terminal/output",
                r#"{"sessionId":"s","terminalId":"t"}"#,
            ),
            (
                3,
                "terminal/release",
                r#"{"sessionId":"s","terminalId":"t"}"#,
            ),
            (
                4,
                "terminal/wait_for_exit",
                r#"{"sessionId":"s","terminalId":"t"}"#,
            ),
            (5, "terminal/kill", r#"{"sessionId":"s","terminalId":"t"}"#),
        ] {
            let resp = handle_inbound_with(
                &handler,
                &format!(r#"{{"jsonrpc":"2.0","id":{id},"method":"{method}","params":{params}}}"#),
            );
            assert_eq!(resp.error.unwrap().code, -32601, "{method}");
        }
    }

    /// A PTY on a loaded machine can take seconds to produce its first byte, so the wait is
    /// measured on the clock rather than counted in polls.
    const TERMINAL_OUTPUT_DEADLINE: Duration = Duration::from_secs(10);

    fn terminal_handler() -> (ScratchDir, WorkspaceAgentRequestHandler) {
        let (dir, handler) = workspace_handler();
        (dir, handler.with_terminal_support())
    }

    fn terminal_request(
        handler: &WorkspaceAgentRequestHandler,
        id: i64,
        method: &str,
        params: &str,
    ) -> JsonRpcResponse {
        handle_inbound_with(
            handler,
            &format!(r#"{{"jsonrpc":"2.0","id":{id},"method":"{method}","params":{params}}}"#),
        )
    }

    #[test]
    fn terminal_create_output_wait_release_round_trip() {
        let (_dir, handler) = terminal_handler();
        let resp = terminal_request(
            &handler,
            1,
            "terminal/create",
            r#"{"sessionId":"s","command":"echo vikram-acp-term","cwd":"."}"#,
        );
        assert!(resp.error.is_none(), "{:?}", resp.error);
        let terminal_id = resp.result.unwrap()["terminalId"]
            .as_str()
            .unwrap()
            .to_string();

        let mut output = String::new();
        let mut exit_status = None;
        let deadline = std::time::Instant::now() + TERMINAL_OUTPUT_DEADLINE;
        while std::time::Instant::now() < deadline {
            let resp = terminal_request(
                &handler,
                2,
                "terminal/output",
                &format!(r#"{{"sessionId":"s","terminalId":"{terminal_id}"}}"#),
            );
            assert!(resp.error.is_none());
            let result = resp.result.unwrap();
            output.push_str(result["output"].as_str().unwrap());
            if let Some(exit) = result.get("exitStatus") {
                exit_status = Some(exit.clone());
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            output.contains("vikram-acp-term"),
            "no output within {TERMINAL_OUTPUT_DEADLINE:?}: {output:?}"
        );
        assert_eq!(exit_status.unwrap()["exitCode"], serde_json::json!(0));

        let resp = terminal_request(
            &handler,
            3,
            "terminal/wait_for_exit",
            &format!(r#"{{"sessionId":"s","terminalId":"{terminal_id}"}}"#),
        );
        assert!(resp.error.is_none());
        assert_eq!(resp.result.unwrap()["exitCode"], serde_json::json!(0));

        let resp = terminal_request(
            &handler,
            4,
            "terminal/release",
            &format!(r#"{{"sessionId":"s","terminalId":"{terminal_id}"}}"#),
        );
        assert!(resp.error.is_none());
        let resp = terminal_request(
            &handler,
            5,
            "terminal/output",
            &format!(r#"{{"sessionId":"s","terminalId":"{terminal_id}"}}"#),
        );
        assert_eq!(resp.error.unwrap().code, -32602);
    }

    #[cfg(unix)]
    #[test]
    fn terminal_kill_terminates_running_command() {
        let (_dir, handler) = terminal_handler();
        let resp = terminal_request(
            &handler,
            1,
            "terminal/create",
            r#"{"sessionId":"s","command":"sleep 30"}"#,
        );
        assert!(resp.error.is_none());
        let terminal_id = resp.result.unwrap()["terminalId"]
            .as_str()
            .unwrap()
            .to_string();

        let resp = terminal_request(
            &handler,
            2,
            "terminal/kill",
            &format!(r#"{{"sessionId":"s","terminalId":"{terminal_id}"}}"#),
        );
        assert!(resp.error.is_none());

        let resp = terminal_request(
            &handler,
            3,
            "terminal/wait_for_exit",
            &format!(r#"{{"sessionId":"s","terminalId":"{terminal_id}"}}"#),
        );
        assert!(resp.error.is_none());
        let result = resp.result.unwrap();
        assert_eq!(result["exitCode"], serde_json::Value::Null);
        // portable-pty reports the strsignal name (e.g. "Hangup"/"Killed"), not "SIGKILL".
        assert!(result["signal"].is_string());
    }

    /// Poll `terminal/output` until `needle` appears or the deadline passes; returns the
    /// accumulated output.
    fn poll_terminal_output(
        handler: &WorkspaceAgentRequestHandler,
        terminal_id: &str,
        needle: &str,
    ) -> String {
        let mut output = String::new();
        let deadline = std::time::Instant::now() + TERMINAL_OUTPUT_DEADLINE;
        while std::time::Instant::now() < deadline {
            let resp = terminal_request(
                handler,
                2,
                "terminal/output",
                &format!(r#"{{"sessionId":"s","terminalId":"{terminal_id}"}}"#),
            );
            assert!(resp.error.is_none());
            let result = resp.result.unwrap();
            output.push_str(result["output"].as_str().unwrap());
            if output.contains(needle) || result.get("exitStatus").is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        output
    }

    #[cfg(unix)]
    #[test]
    fn terminal_create_runs_command_on_a_real_pty() {
        let (_dir, handler) = terminal_handler();
        let resp = terminal_request(
            &handler,
            1,
            "terminal/create",
            r#"{"sessionId":"s","command":"test -t 0 && test -t 1 && echo pty-ok"}"#,
        );
        assert!(resp.error.is_none(), "{:?}", resp.error);
        let terminal_id = resp.result.unwrap()["terminalId"]
            .as_str()
            .unwrap()
            .to_string();
        let output = poll_terminal_output(&handler, &terminal_id, "pty-ok");
        assert!(output.contains("pty-ok"), "output was {output:?}");
    }

    #[cfg(unix)]
    #[test]
    fn terminal_create_applies_pty_window_size() {
        let (_dir, handler) = terminal_handler();
        let resp = terminal_request(
            &handler,
            1,
            "terminal/create",
            r#"{"sessionId":"s","command":"stty size"}"#,
        );
        assert!(resp.error.is_none(), "{:?}", resp.error);
        let terminal_id = resp.result.unwrap()["terminalId"]
            .as_str()
            .unwrap()
            .to_string();
        let output = poll_terminal_output(&handler, &terminal_id, "24 80");
        assert!(output.contains("24 80"), "output was {output:?}");
    }

    #[cfg(unix)]
    #[test]
    fn terminal_pty_accepts_stdin_written_to_the_master() {
        // ACP has no terminal-stdin method, so this exercises the pty writer directly:
        // `cat` proves bytes written to the master come back through the slave.
        let (_dir, handler) = terminal_handler();
        let resp = terminal_request(
            &handler,
            1,
            "terminal/create",
            r#"{"sessionId":"s","command":"cat"}"#,
        );
        assert!(resp.error.is_none(), "{:?}", resp.error);
        let terminal_id = resp.result.unwrap()["terminalId"]
            .as_str()
            .unwrap()
            .to_string();
        {
            let state = handler
                .terminals
                .lock()
                .unwrap()
                .get(&terminal_id)
                .cloned()
                .unwrap();
            let mut st = state.lock().unwrap();
            st._writer.write_all(b"vikram-cat-marker\n").unwrap();
            st._writer.flush().unwrap();
        }
        let output = poll_terminal_output(&handler, &terminal_id, "vikram-cat-marker");
        assert!(
            output.contains("vikram-cat-marker"),
            "output was {output:?}"
        );
        terminal_request(
            &handler,
            3,
            "terminal/kill",
            &format!(r#"{{"sessionId":"s","terminalId":"{terminal_id}"}}"#),
        );
    }

    #[test]
    fn terminal_create_rejects_empty_command_and_bad_params() {
        let (_dir, handler) = terminal_handler();
        let resp = terminal_request(
            &handler,
            1,
            "terminal/create",
            r#"{"sessionId":"s","command":"   "}"#,
        );
        assert_eq!(resp.error.unwrap().code, -32602);
        let resp = terminal_request(&handler, 2, "terminal/create", r#"{"sessionId":"s"}"#);
        assert_eq!(resp.error.unwrap().code, -32602);
    }

    #[test]
    fn terminal_create_refuses_cwd_outside_workspace() {
        let (_dir, handler) = terminal_handler();
        let resp = terminal_request(
            &handler,
            1,
            "terminal/create",
            r#"{"sessionId":"s","command":"pwd","cwd":".."}"#,
        );
        assert_eq!(resp.error.unwrap().code, ERR_REQUEST_DENIED);
    }

    #[test]
    fn terminal_methods_reject_unknown_terminal_id() {
        let (_dir, handler) = terminal_handler();
        for (id, method) in [
            (1, "terminal/output"),
            (2, "terminal/release"),
            (3, "terminal/wait_for_exit"),
            (4, "terminal/kill"),
        ] {
            let resp = terminal_request(
                &handler,
                id,
                method,
                r#"{"sessionId":"s","terminalId":"nope"}"#,
            );
            assert_eq!(resp.error.unwrap().code, -32602, "{method}");
        }
    }

    #[test]
    fn server_dispatches_request_and_ignores_notification() {
        let out = dispatch(&[
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#,
            r#"{"jsonrpc":"2.0","method":"initialized","params":{}}"#,
        ]);
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), 1);
        let resp: Value = serde_json::from_str(lines[0]).unwrap();
        assert_eq!(resp["id"], serde_json::json!(1));
        assert!(resp["result"].is_object());
    }

    #[test]
    fn client_routes_notifications_to_tap_not_responses() {
        let mut out: Vec<u8> = Vec::new();
        let seen = std::sync::Mutex::new(Vec::<(String, Value)>::new());
        let notify = |method: &str, params: Option<Value>| {
            seen.lock()
                .unwrap()
                .push((method.to_string(), params.unwrap_or(Value::Null)));
        };
        // A notification must produce no outbound reply.
        let resp = AcpClient::handle_inbound(
            &mut out,
            r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"agent_message_chunk"}}}"#,
            1,
            &NoopAgentRequestHandler,
            &notify,
        )
        .unwrap();
        assert!(resp.is_none());
        assert!(out.is_empty());
        // A response with our id still returns normally and is not notified.
        let resp = AcpClient::handle_inbound(
            &mut out,
            r#"{"jsonrpc":"2.0","id":1,"result":{"stopReason":"end_turn"}}"#,
            1,
            &NoopAgentRequestHandler,
            &notify,
        )
        .unwrap()
        .unwrap();
        assert_eq!(resp.result.unwrap()["stopReason"], "end_turn");
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].0, "session/update");
    }

    #[test]
    fn response_classification_only_matches_id_without_method() {
        assert!(is_response_line(
            r#"{"jsonrpc":"2.0","id":"vkrm-1","result":{}}"#
        ));
        assert!(is_response_line(
            r#"{"jsonrpc":"2.0","id":7,"error":{"code":1,"message":"x"}}"#
        ));
        // A request has a method; a notification has neither id nor result.
        assert!(!is_response_line(
            r#"{"jsonrpc":"2.0","id":"vkrm-1","method":"m","params":{}}"#
        ));
        assert!(!is_response_line(
            r#"{"jsonrpc":"2.0","method":"session/cancel","params":{}}"#
        ));
        assert!(!is_response_line("not json"));
    }

    #[test]
    fn fulfill_link_response_drops_stray_ids() {
        let link = ClientLink::new(Box::new(SharedOut::default()));
        fulfill_link_response(
            &link.shared,
            r#"{"jsonrpc":"2.0","id":"vkrm-99","result":{}}"#,
        );
        // A numeric id can never be one of ours (they are `vkrm-N` strings).
        fulfill_link_response(&link.shared, r#"{"jsonrpc":"2.0","id":3,"result":{}}"#);
        assert!(link.shared.lock().unwrap().pending.is_empty());
    }

    #[test]
    fn link_request_times_out_and_retires_its_pending_entry() {
        let out = SharedOut::default();
        let link = ClientLink::new(Box::new(out.clone()));
        let err = link
            .request(
                "session/request_permission",
                None,
                Duration::from_millis(50),
            )
            .unwrap_err();
        assert!(matches!(err, ClientLinkError::Timeout));
        assert!(link.shared.lock().unwrap().pending.is_empty());
        // The next request gets the next id: timeouts do not leak `vkrm-1`.
        let _ = link.request("m", None, Duration::from_millis(10));
        let text = out.text();
        assert!(text.contains(r#""id":"vkrm-2""#), "{text}");
    }

    /// A host request whose handler asks the client a question and waits for
    /// the answer: the whole point of `ClientLink`. The response line is fed
    /// back only after the agent's request is observed on the wire, so this
    /// exercises the reader thread fulfilling `pending` while dispatch is
    /// blocked inside `handler`.
    #[test]
    fn run_inner_round_trips_an_agent_request_through_the_link() {
        let out = SharedOut::default();
        let link = ClientLink::new(Box::new(out.clone()));
        let (in_tx, in_rx) = std::sync::mpsc::channel::<String>();
        let notified = Arc::new(Mutex::new(Vec::<String>::new()));
        let notified_reader = Arc::clone(&notified);
        let server = std::thread::spawn(move || {
            AcpServer::run_inner(
                ChanReader::new(in_rx),
                link,
                |method, _params, link| {
                    if method == "ask" {
                        let answer = link
                            .request(
                                "session/request_permission",
                                Some(serde_json::json!({"sessionId": "s"})),
                                Duration::from_secs(10),
                            )
                            .unwrap();
                        return (Some(answer), None);
                    }
                    (Some(serde_json::json!({"echo": method})), None)
                },
                move |method, _| notified_reader.lock().unwrap().push(method.to_string()),
            )
        });

        in_tx
            .send(
                r#"{"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":"s"}}"#.into(),
            )
            .unwrap();
        in_tx
            .send(r#"{"jsonrpc":"2.0","id":1,"method":"ask"}"#.into())
            .unwrap();
        // A stray response must not disturb the pending request.
        in_tx
            .send(r#"{"jsonrpc":"2.0","id":"vkrm-77","result":{}}"#.into())
            .unwrap();

        // Wait for the agent's request to reach the wire, then answer it.
        let deadline = Instant::now() + Duration::from_secs(10);
        let agent_id = loop {
            let text = out.text();
            if let Some(line) = text.lines().find(|l| l.contains("request_permission")) {
                let req: Value = serde_json::from_str(line).unwrap();
                break req["id"].as_str().unwrap().to_string();
            }
            assert!(Instant::now() < deadline, "agent request never written");
            std::thread::sleep(Duration::from_millis(10));
        };
        assert!(agent_id.starts_with("vkrm-"));
        in_tx
            .send(format!(
                r#"{{"jsonrpc":"2.0","id":"{agent_id}","result":{{"outcome":{{"outcome":"selected","optionId":"allow_once"}}}}}}"#
            ))
            .unwrap();

        // The dispatch response to the host's `ask` request carries the host's answer.
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let text = out.text();
            if let Some(line) = text.lines().find(|l| l.contains(r#""id":1"#)) {
                let resp: Value = serde_json::from_str(line).unwrap();
                assert_eq!(
                    resp["result"]["outcome"]["optionId"], "allow_once",
                    "the link's answer became the request's result"
                );
                break;
            }
            assert!(Instant::now() < deadline, "dispatch response never written");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(notified.lock().unwrap().as_slice(), ["session/cancel"]);

        drop(in_tx);
        server.join().unwrap().unwrap();
    }

    /// Two prompts in a row: the second dispatch must still work after the
    /// first one's permission round-trip, proving nothing about the link is
    /// single-use.
    #[test]
    fn run_inner_answers_a_second_request_after_a_link_round_trip() {
        let out = SharedOut::default();
        let link = ClientLink::new(Box::new(out.clone()));
        let (in_tx, in_rx) = std::sync::mpsc::channel::<String>();
        let server = std::thread::spawn(move || {
            AcpServer::run_inner(
                ChanReader::new(in_rx),
                link,
                |method, _params, link| {
                    if method == "ask" {
                        let answer = link
                            .request("m", None, Duration::from_secs(10))
                            .unwrap_or(Value::Null);
                        return (Some(answer), None);
                    }
                    (Some(serde_json::json!({"echo": method})), None)
                },
                |_, _| {},
            )
        });
        in_tx
            .send(r#"{"jsonrpc":"2.0","id":1,"method":"ask"}"#.into())
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        let agent_id = loop {
            let text = out.text();
            if let Some(line) = text.lines().find(|l| l.contains(r#""method":"m""#)) {
                let req: Value = serde_json::from_str(line).unwrap();
                break req["id"].as_str().unwrap().to_string();
            }
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        };
        in_tx
            .send(format!(
                r#"{{"jsonrpc":"2.0","id":"{agent_id}","result":{{"ok":true}}}}"#
            ))
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if out.text().contains(r#""id":1"#) {
                break;
            }
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        }
        in_tx
            .send(r#"{"jsonrpc":"2.0","id":2,"method":"ping"}"#.into())
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if out.text().contains(r#""id":2"#) {
                break;
            }
            assert!(Instant::now() < deadline, "second dispatch never answered");
            std::thread::sleep(Duration::from_millis(10));
        }
        drop(in_tx);
        server.join().unwrap().unwrap();
    }

    /// Wait until the agent's request for `method` reaches the wire and return
    /// the parsed request line (its `id` is what the host must answer).
    fn await_agent_request(out: &SharedOut, method: &str) -> Value {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            for line in out.text().lines() {
                if line.contains(&format!("\"method\":\"{method}\"")) {
                    let req: Value = serde_json::from_str(line).unwrap();
                    assert!(req["id"].is_string(), "agent request id: {line}");
                    return req;
                }
            }
            assert!(Instant::now() < deadline, "agent never sent `{method}`");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn host_answer(in_tx: &Sender<String>, request: &Value, response: &str) {
        let id = request["id"].as_str().unwrap();
        in_tx
            .send(format!(r#"{{"jsonrpc":"2.0","id":"{id}",{response}}}"#))
            .unwrap();
    }

    /// The typed `ClientLink` helpers for `session/request_permission`,
    /// `fs/read_text_file`, and `fs/write_text_file`: params go out typed,
    /// results come back typed, and a host error surfaces as
    /// [`ClientLinkError::Host`] rather than a silent success.
    #[test]
    fn client_link_typed_fs_and_permission_requests_round_trip() {
        let out = SharedOut::default();
        let link = ClientLink::new(Box::new(out.clone()));
        let (in_tx, in_rx) = std::sync::mpsc::channel::<String>();
        let server = std::thread::spawn(move || {
            AcpServer::run_inner(
                ChanReader::new(in_rx),
                link,
                |method, _params, link| {
                    if method != "go" {
                        return (Some(serde_json::json!({"echo": method})), None);
                    }
                    let timeout = Duration::from_secs(10);
                    let perm = link
                        .request_permission(
                            RequestPermissionParams {
                                session_id: "s".into(),
                                tool_call: serde_json::json!({"title": "rm -rf"}),
                                options: vec![PermissionOption {
                                    option_id: "allow_once".into(),
                                    name: "Allow once".into(),
                                    kind: Some("allow_once".into()),
                                }],
                            },
                            timeout,
                        )
                        .unwrap();
                    let read = link
                        .read_text_file(
                            ReadTextFileParams {
                                session_id: "s".into(),
                                path: "a.txt".into(),
                                line: Some(2),
                                limit: Some(1),
                            },
                            timeout,
                        )
                        .unwrap();
                    let write = link.write_text_file(
                        WriteTextFileParams {
                            session_id: "s".into(),
                            path: "b.txt".into(),
                            content: "data".into(),
                        },
                        timeout,
                    );
                    let result = serde_json::json!({
                        "perm": serde_json::to_value(&perm).unwrap(),
                        "read": serde_json::to_value(&read).unwrap(),
                        "write": match &write {
                            Ok(()) => serde_json::json!("ok"),
                            Err(err) => serde_json::json!(format!("{err}")),
                        },
                    });
                    (Some(result), None)
                },
                |_, _| {},
            )
        });

        in_tx
            .send(r#"{"jsonrpc":"2.0","id":1,"method":"go"}"#.into())
            .unwrap();

        let req = await_agent_request(&out, "session/request_permission");
        assert_eq!(req["params"]["sessionId"], "s");
        assert_eq!(req["params"]["options"][0]["optionId"], "allow_once");
        host_answer(
            &in_tx,
            &req,
            r#""result":{"outcome":{"outcome":"selected","optionId":"allow_once"}}"#,
        );

        let req = await_agent_request(&out, "fs/read_text_file");
        assert_eq!(req["params"]["path"], "a.txt");
        assert_eq!(req["params"]["line"], 2);
        assert_eq!(req["params"]["limit"], 1);
        host_answer(&in_tx, &req, r#""result":{"content":"hi"}"#);

        let req = await_agent_request(&out, "fs/write_text_file");
        assert_eq!(req["params"]["path"], "b.txt");
        assert_eq!(req["params"]["content"], "data");
        host_answer(
            &in_tx,
            &req,
            r#""error":{"code":-32001,"message":"denied"}"#,
        );

        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let text = out.text();
            if let Some(line) = text.lines().find(|l| l.contains(r#""id":1"#)) {
                let resp: Value = serde_json::from_str(line).unwrap();
                assert_eq!(
                    resp["result"]["perm"]["outcome"]["optionId"], "allow_once",
                    "the typed permission result decoded"
                );
                assert_eq!(resp["result"]["read"]["content"], "hi");
                assert_eq!(
                    resp["result"]["write"], "host error -32001: denied",
                    "a host refusal surfaced as ClientLinkError::Host"
                );
                break;
            }
            assert!(Instant::now() < deadline, "dispatch response never written");
            std::thread::sleep(Duration::from_millis(10));
        }

        drop(in_tx);
        server.join().unwrap().unwrap();
    }

    /// The typed `terminal/*` helpers: create/output/wait_for_exit carry
    /// results, release/kill carry none, and every request goes out under its
    /// spec method name.
    struct StaticSafetyProvider;

    impl SafetyReportProvider for StaticSafetyProvider {
        fn safety_status(&self, params: &SafetyStatusParams) -> Option<SafetyStatusResult> {
            Some(SafetyStatusResult {
                session_id: params.session_id.clone(),
                stuck_signals: Some(vec![StuckSignalSummary {
                    shape: "repeating_action".into(),
                    count: 2,
                    guidance: Some("change the action".into()),
                }]),
                veto_reasons: Some(vec!["unverified_edits".into()]),
            })
        }
    }

    #[test]
    fn safety_status_reports_provider_snapshot() {
        let out = SharedOut::default();
        let link = ClientLink::new(Box::new(out.clone()));
        let (in_tx, in_rx) = std::sync::mpsc::channel::<String>();
        let server = AcpServer::new("vikram").with_safety_provider(StaticSafetyProvider);
        let worker = std::thread::spawn(move || {
            server.run_inner_with_extensions(
                ChanReader::new(in_rx),
                link,
                |method, _, _| panic!("safety method reached the standard handler: {method}"),
                |_, _| {},
            )
        });

        in_tx
            .send(
                r#"{"jsonrpc":"2.0","id":1,"method":"vikram/session/safety/status","params":{"sessionId":"s"}}"#
                    .into(),
            )
            .unwrap();

        let deadline = Instant::now() + Duration::from_secs(2);
        let response = loop {
            if let Some(line) = out.text().lines().find(|line| line.contains(r#""id":1"#)) {
                break serde_json::from_str::<Value>(line).unwrap();
            }
            assert!(Instant::now() < deadline, "safety response never written");
            std::thread::sleep(Duration::from_millis(10));
        };
        assert_eq!(response["error"], Value::Null);
        assert_eq!(response["result"]["sessionId"], "s");
        assert_eq!(
            response["result"]["stuckSignals"][0]["shape"],
            "repeating_action"
        );
        assert_eq!(response["result"]["stuckSignals"][0]["count"], 2);
        assert_eq!(response["result"]["vetoReasons"][0], "unverified_edits");

        drop(in_tx);
        worker.join().unwrap().unwrap();
    }

    #[test]
    fn safety_status_is_method_not_found_without_a_provider() {
        let out = SharedOut::default();
        let link = ClientLink::new(Box::new(out.clone()));
        let (in_tx, in_rx) = std::sync::mpsc::channel::<String>();
        let server = AcpServer::new("vikram");
        let worker = std::thread::spawn(move || {
            server.run_inner_with_extensions(
                ChanReader::new(in_rx),
                link,
                |method, _, _| panic!("safety method reached the standard handler: {method}"),
                |_, _| {},
            )
        });

        in_tx
            .send(
                r#"{"jsonrpc":"2.0","id":1,"method":"vikram/session/safety/status","params":{"sessionId":"s"}}"#
                    .into(),
            )
            .unwrap();

        let deadline = Instant::now() + Duration::from_secs(2);
        let response = loop {
            if let Some(line) = out.text().lines().find(|line| line.contains(r#""id":1"#)) {
                break serde_json::from_str::<Value>(line).unwrap();
            }
            assert!(Instant::now() < deadline, "safety response never written");
            std::thread::sleep(Duration::from_millis(10));
        };
        assert_eq!(response["result"], Value::Null);
        assert_eq!(response["error"]["code"], -32601);
        assert_eq!(response["error"]["message"], "Method not found");

        drop(in_tx);
        worker.join().unwrap().unwrap();
    }

    #[test]
    fn session_cancel_resolves_a_pending_permission_waiter() {
        let out = SharedOut::default();
        let link = ClientLink::new(Box::new(out.clone()));
        let (in_tx, in_rx) = std::sync::mpsc::channel::<String>();
        let server = std::thread::spawn(move || {
            AcpServer::run_inner(
                ChanReader::new(in_rx),
                link,
                |_method, _params, link| {
                    let result = link.request_permission(
                        RequestPermissionParams {
                            session_id: "s".into(),
                            tool_call: serde_json::json!({"title": "write"}),
                            options: vec![PermissionOption {
                                option_id: "allow_once".into(),
                                name: "Allow once".into(),
                                kind: Some("allow_once".into()),
                            }],
                        },
                        Duration::from_millis(500),
                    );
                    match result {
                        Ok(result) => (Some(serde_json::to_value(result).unwrap()), None),
                        Err(err) => (
                            Some(serde_json::json!({
                                "cancelled": err.to_string() == "request cancelled",
                                "error": err.to_string(),
                            })),
                            None,
                        ),
                    }
                },
                |_, _| {},
            )
        });

        in_tx
            .send(r#"{"jsonrpc":"2.0","id":1,"method":"session/prompt"}"#.into())
            .unwrap();
        let request = await_agent_request(&out, "session/request_permission");
        assert_eq!(request["params"]["sessionId"], "s");
        in_tx
            .send(
                r#"{"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":"s"}}"#.into(),
            )
            .unwrap();

        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if let Some(line) = out.text().lines().find(|line| line.contains(r#""id":1"#)) {
                let response: Value = serde_json::from_str(line).unwrap();
                assert_eq!(response["result"]["cancelled"], true, "{response}");
                assert_eq!(response["result"]["error"], "request cancelled");
                break;
            }
            assert!(
                Instant::now() < deadline,
                "cancelled permission waiter never resolved"
            );
            std::thread::sleep(Duration::from_millis(10));
        }

        drop(in_tx);
        server.join().unwrap().unwrap();
    }

    #[test]
    fn incoming_prompts_are_dispatched_in_fifo_order() {
        let out = SharedOut::default();
        let link = ClientLink::new(Box::new(out.clone()));
        let (in_tx, in_rx) = std::sync::mpsc::channel::<String>();
        let order = Arc::new(Mutex::new(Vec::<String>::new()));
        let handler_order = Arc::clone(&order);
        let server = std::thread::spawn(move || {
            AcpServer::run_inner(
                ChanReader::new(in_rx),
                link,
                |_method, params, link| {
                    let marker = params
                        .as_ref()
                        .and_then(|value| value.get("marker"))
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned();
                    handler_order.lock().unwrap().push(marker.clone());
                    let answer = link
                        .request(
                            "session/request_permission",
                            Some(serde_json::json!({"sessionId": "s", "marker": marker})),
                            Duration::from_secs(2),
                        )
                        .unwrap_or(Value::Null);
                    (Some(answer), None)
                },
                |_, _| {},
            )
        });

        in_tx
            .send(
                r#"{"jsonrpc":"2.0","id":1,"method":"session/prompt","params":{"marker":"first"}}"#
                    .into(),
            )
            .unwrap();
        in_tx
            .send(r#"{"jsonrpc":"2.0","id":2,"method":"session/prompt","params":{"marker":"second"}}"#.into())
            .unwrap();

        let first = await_agent_request(&out, "session/request_permission");
        assert_eq!(first["params"]["marker"], "first");
        assert_eq!(order.lock().unwrap().as_slice(), ["first"]);
        host_answer(&in_tx, &first, r#""result":{"answer":"first"}"#);

        let deadline = Instant::now() + Duration::from_secs(2);
        let second = loop {
            let requests: Vec<Value> = out
                .text()
                .lines()
                .filter(|line| line.contains("session/request_permission"))
                .map(|line| serde_json::from_str(line).unwrap())
                .collect();
            if requests.len() >= 2 {
                break requests[1].clone();
            }
            assert!(
                Instant::now() < deadline,
                "second permission request never dispatched"
            );
            std::thread::sleep(Duration::from_millis(10));
        };
        assert_eq!(second["params"]["marker"], "second");
        assert_eq!(order.lock().unwrap().as_slice(), ["first", "second"]);
        host_answer(&in_tx, &second, r#""result":{"answer":"second"}"#);

        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let text = out.text();
            if text.contains(r#""id":1"#) && text.contains(r#""id":2"#) {
                let first_at = text.find(r#""id":1"#).unwrap();
                let second_at = text.find(r#""id":2"#).unwrap();
                assert!(first_at < second_at, "prompt responses were not FIFO");
                break;
            }
            assert!(
                Instant::now() < deadline,
                "both prompt responses were not written"
            );
            std::thread::sleep(Duration::from_millis(10));
        }

        drop(in_tx);
        server.join().unwrap().unwrap();
    }

    #[test]
    fn client_link_typed_terminal_requests_round_trip() {
        let out = SharedOut::default();
        let link = ClientLink::new(Box::new(out.clone()));
        let (in_tx, in_rx) = std::sync::mpsc::channel::<String>();
        let server = std::thread::spawn(move || {
            AcpServer::run_inner(
                ChanReader::new(in_rx),
                link,
                |_method, _params, link| {
                    let timeout = Duration::from_secs(10);
                    let id_params = |terminal_id: &str| TerminalIdParams {
                        session_id: "s".into(),
                        terminal_id: terminal_id.into(),
                    };
                    let created = link
                        .terminal_create(
                            TerminalCreateParams {
                                session_id: "s".into(),
                                command: "echo hi".into(),
                                cwd: Some(".".into()),
                                env: None,
                                output_byte_limit: None,
                            },
                            timeout,
                        )
                        .unwrap();
                    let terminal_id = created.terminal_id.clone();
                    let output = link
                        .terminal_output(id_params(&terminal_id), timeout)
                        .unwrap();
                    let exit = link
                        .terminal_wait_for_exit(id_params(&terminal_id), timeout)
                        .unwrap();
                    link.terminal_kill(id_params(&terminal_id), timeout)
                        .unwrap();
                    let released = link
                        .terminal_release(id_params("term-gone"), timeout)
                        .unwrap_err();
                    let result = serde_json::json!({
                        "terminal_id": terminal_id,
                        "output": serde_json::to_value(&output).unwrap(),
                        "exit": serde_json::to_value(&exit).unwrap(),
                        "released_err": format!("{released}"),
                    });
                    (Some(result), None)
                },
                |_, _| {},
            )
        });

        in_tx
            .send(r#"{"jsonrpc":"2.0","id":1,"method":"go"}"#.into())
            .unwrap();

        let req = await_agent_request(&out, "terminal/create");
        assert_eq!(req["params"]["command"], "echo hi");
        assert_eq!(req["params"]["cwd"], ".");
        host_answer(&in_tx, &req, r#""result":{"terminalId":"term-1"}"#);

        let req = await_agent_request(&out, "terminal/output");
        assert_eq!(req["params"]["terminalId"], "term-1");
        host_answer(
            &in_tx,
            &req,
            r#""result":{"output":"hi\n","truncated":false,"exitStatus":{"exitCode":0}}"#,
        );

        let req = await_agent_request(&out, "terminal/wait_for_exit");
        host_answer(&in_tx, &req, r#""result":{"exitCode":0,"signal":null}"#);

        let req = await_agent_request(&out, "terminal/kill");
        host_answer(&in_tx, &req, r#""result":null"#);

        let req = await_agent_request(&out, "terminal/release");
        assert_eq!(req["params"]["terminalId"], "term-gone");
        host_answer(
            &in_tx,
            &req,
            r#""error":{"code":-32602,"message":"unknown terminal"}"#,
        );

        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let text = out.text();
            if let Some(line) = text.lines().find(|l| l.contains(r#""id":1"#)) {
                let resp: Value = serde_json::from_str(line).unwrap();
                assert_eq!(resp["result"]["terminal_id"], "term-1");
                assert_eq!(resp["result"]["output"]["output"], "hi\n");
                assert_eq!(resp["result"]["output"]["exitStatus"]["exitCode"], 0);
                assert_eq!(resp["result"]["exit"]["exitCode"], 0);
                assert_eq!(
                    resp["result"]["released_err"], "host error -32602: unknown terminal",
                    "a host error on a unit-result method still surfaces"
                );
                break;
            }
            assert!(Instant::now() < deadline, "dispatch response never written");
            std::thread::sleep(Duration::from_millis(10));
        }

        drop(in_tx);
        server.join().unwrap().unwrap();
    }

    /// The namespaced goal extension is answered by the ACP server itself: a
    /// client asking for goal state must never fall through to the host's
    /// standard ACP handler.
    #[test]
    fn goal_status_is_not_routed_to_the_standard_handler() {
        let out = SharedOut::default();
        let link = ClientLink::new(Box::new(out.clone()));
        let (in_tx, in_rx) = std::sync::mpsc::channel::<String>();
        let handled = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let handler_calls = Arc::clone(&handled);
        let worker = std::thread::spawn(move || {
            AcpServer::run_inner(
                ChanReader::new(in_rx),
                link,
                move |_method, _params, _link| {
                    handler_calls.fetch_add(1, Ordering::SeqCst);
                    (None, Some(method_not_found()))
                },
                |_, _| {},
            )
        });

        in_tx
            .send(
                r#"{"jsonrpc":"2.0","id":1,"method":"vikram/session/goal/status","params":{"sessionId":"s"}}"#
                    .into(),
            )
            .unwrap();

        let deadline = Instant::now() + Duration::from_secs(2);
        let response = loop {
            if let Some(line) = out.text().lines().find(|line| line.contains(r#""id":1"#)) {
                break serde_json::from_str::<Value>(line).unwrap();
            }
            assert!(Instant::now() < deadline, "goal response never written");
            std::thread::sleep(Duration::from_millis(10));
        };

        assert_eq!(
            handled.load(Ordering::SeqCst),
            0,
            "the goal extension must be served by the ACP server, not the standard handler"
        );
        assert_eq!(response["error"]["code"], -32601);

        drop(in_tx);
        worker.join().unwrap().unwrap();
    }

    /// The namespaced queue extension is answered by the ACP server itself:
    /// queue state is server-side truth, not something the host handler owns.
    #[test]
    fn queue_status_is_not_routed_to_the_standard_handler() {
        let out = SharedOut::default();
        let link = ClientLink::new(Box::new(out.clone()));
        let (in_tx, in_rx) = std::sync::mpsc::channel::<String>();
        let handled = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let handler_calls = Arc::clone(&handled);
        let worker = std::thread::spawn(move || {
            AcpServer::run_inner(
                ChanReader::new(in_rx),
                link,
                move |_method, _params, _link| {
                    handler_calls.fetch_add(1, Ordering::SeqCst);
                    (None, Some(method_not_found()))
                },
                |_, _| {},
            )
        });

        in_tx
            .send(
                r#"{"jsonrpc":"2.0","id":1,"method":"vikram/session/queue/status","params":{"sessionId":"s"}}"#
                    .into(),
            )
            .unwrap();

        let deadline = Instant::now() + Duration::from_secs(2);
        let response = loop {
            if let Some(line) = out.text().lines().find(|line| line.contains(r#""id":1"#)) {
                break serde_json::from_str::<Value>(line).unwrap();
            }
            assert!(Instant::now() < deadline, "queue response never written");
            std::thread::sleep(Duration::from_millis(10));
        };

        assert_eq!(
            handled.load(Ordering::SeqCst),
            0,
            "the queue extension must be served by the ACP server, not the standard handler"
        );
        assert_eq!(response["error"], Value::Null);
        assert_eq!(response["result"]["sessionId"], "s");

        drop(in_tx);
        worker.join().unwrap().unwrap();
    }

    /// A standard ACP method behaves exactly as before when the optional
    /// extensions are unavailable: the host handler still answers it, and the
    /// extension methods fail cleanly instead of breaking the server.
    #[test]
    fn standard_methods_are_unaffected_when_extensions_are_unavailable() {
        let out = SharedOut::default();
        let link = ClientLink::new(Box::new(out.clone()));
        let (in_tx, in_rx) = std::sync::mpsc::channel::<String>();
        let worker = std::thread::spawn(move || {
            AcpServer::run_inner(
                ChanReader::new(in_rx),
                link,
                |method, _params, _link| {
                    if method == "session/prompt" {
                        (Some(serde_json::json!({"stopReason": "end_turn"})), None)
                    } else {
                        (None, Some(method_not_found()))
                    }
                },
                |_, _| {},
            )
        });

        in_tx
            .send(
                r#"{"jsonrpc":"2.0","id":1,"method":"session/prompt","params":{"sessionId":"s","prompt":[]}}"#
                    .into(),
            )
            .unwrap();
        in_tx
            .send(
                r#"{"jsonrpc":"2.0","id":2,"method":"vikram/session/safety/status","params":{"sessionId":"s"}}"#
                    .into(),
            )
            .unwrap();

        let deadline = Instant::now() + Duration::from_secs(2);
        let responses = loop {
            let text = out.text();
            let prompt = text.lines().find(|line| line.contains(r#""id":1"#));
            let safety = text.lines().find(|line| line.contains(r#""id":2"#));
            if let (Some(prompt), Some(safety)) = (prompt, safety) {
                break (
                    serde_json::from_str::<Value>(prompt).unwrap(),
                    serde_json::from_str::<Value>(safety).unwrap(),
                );
            }
            assert!(Instant::now() < deadline, "responses never written");
            std::thread::sleep(Duration::from_millis(10));
        };

        assert_eq!(responses.0["error"], Value::Null);
        assert_eq!(responses.0["result"]["stopReason"], "end_turn");
        assert_eq!(responses.1["result"], Value::Null);
        assert_eq!(responses.1["error"]["code"], -32601);

        drop(in_tx);
        worker.join().unwrap().unwrap();
    }

    /// A provider that reports the loop's canonical safety telemetry, so the
    /// extension exposes the same stuck-signal counts and veto reasons the
    /// turn loop recorded.
    struct TelemetrySafetyProvider;

    impl SafetyReportProvider for TelemetrySafetyProvider {
        fn safety_status(&self, params: &SafetyStatusParams) -> Option<SafetyStatusResult> {
            let telemetry = SafetyTelemetry {
                stuck_signal_counts: std::collections::BTreeMap::from([(
                    "repeating_action".to_owned(),
                    2,
                )]),
                veto_reasons: vec!["operator denied completion".to_owned()],
            };
            Some(SafetyStatusResult::from_telemetry(
                params.session_id.clone(),
                &telemetry,
            ))
        }
    }

    #[test]
    fn safety_status_reports_canonical_loop_safety_telemetry() {
        let out = SharedOut::default();
        let link = ClientLink::new(Box::new(out.clone()));
        let (in_tx, in_rx) = std::sync::mpsc::channel::<String>();
        let server = AcpServer::new("vikram").with_safety_provider(TelemetrySafetyProvider);
        let worker = std::thread::spawn(move || {
            server.run_inner_with_extensions(
                ChanReader::new(in_rx),
                link,
                |method, _, _| panic!("safety method reached the standard handler: {method}"),
                |_, _| {},
            )
        });

        in_tx
            .send(
                r#"{"jsonrpc":"2.0","id":1,"method":"vikram/session/safety/status","params":{"sessionId":"s"}}"#
                    .into(),
            )
            .unwrap();

        let deadline = Instant::now() + Duration::from_secs(2);
        let response = loop {
            if let Some(line) = out.text().lines().find(|line| line.contains(r#""id":1"#)) {
                break serde_json::from_str::<Value>(line).unwrap();
            }
            assert!(Instant::now() < deadline, "safety response never written");
            std::thread::sleep(Duration::from_millis(10));
        };

        assert_eq!(response["error"], Value::Null);
        assert_eq!(response["result"]["sessionId"], "s");
        assert_eq!(
            response["result"]["stuckSignals"][0]["shape"],
            "repeating_action"
        );
        assert_eq!(response["result"]["stuckSignals"][0]["count"], 2);
        assert_eq!(
            response["result"]["vetoReasons"][0],
            "operator denied completion"
        );

        drop(in_tx);
        worker.join().unwrap().unwrap();
    }

    /// A provider that reports the loop's canonical goal state.
    struct StaticGoalProvider;

    impl GoalReportProvider for StaticGoalProvider {
        fn goal_status(&self, params: &GoalStatusParams) -> Option<GoalStatusResult> {
            let mut goal = GoalState::new(
                "goal-1",
                "tests pass",
                vikram_loop::goal::GoalBudget::new(4),
            );
            goal.consume_step(goal.epoch()).ok()?;
            Some(GoalStatusResult::from_goal(
                params.session_id.clone(),
                &goal,
            ))
        }
    }

    #[test]
    fn goal_status_reports_the_session_goal_state() {
        let out = SharedOut::default();
        let link = ClientLink::new(Box::new(out.clone()));
        let (in_tx, in_rx) = std::sync::mpsc::channel::<String>();
        let server = AcpServer::new("vikram").with_goal_provider(StaticGoalProvider);
        let worker = std::thread::spawn(move || {
            server.run_inner_with_extensions(
                ChanReader::new(in_rx),
                link,
                |method, _, _| panic!("goal method reached the standard handler: {method}"),
                |_, _| {},
            )
        });

        in_tx
            .send(
                r#"{"jsonrpc":"2.0","id":1,"method":"vikram/session/goal/status","params":{"sessionId":"s"}}"#
                    .into(),
            )
            .unwrap();

        let deadline = Instant::now() + Duration::from_secs(2);
        let response = loop {
            if let Some(line) = out.text().lines().find(|line| line.contains(r#""id":1"#)) {
                break serde_json::from_str::<Value>(line).unwrap();
            }
            assert!(Instant::now() < deadline, "goal response never written");
            std::thread::sleep(Duration::from_millis(10));
        };

        assert_eq!(response["error"], Value::Null);
        assert_eq!(response["result"]["sessionId"], "s");
        assert_eq!(response["result"]["goalId"], "goal-1");
        assert_eq!(response["result"]["completionCondition"], "tests pass");
        assert_eq!(response["result"]["status"], "Active");
        assert_eq!(response["result"]["budget"]["maxSteps"], 4);
        assert_eq!(response["result"]["budget"]["stepsUsed"], 1);
        assert_eq!(response["result"]["epoch"], 1);
        assert_eq!(response["result"]["verification"], Value::Null);

        drop(in_tx);
        worker.join().unwrap().unwrap();
    }

    #[test]
    fn goal_status_is_unavailable_without_a_provider() {
        let out = SharedOut::default();
        let link = ClientLink::new(Box::new(out.clone()));
        let (in_tx, in_rx) = std::sync::mpsc::channel::<String>();
        let worker = std::thread::spawn(move || {
            AcpServer::run_inner(
                ChanReader::new(in_rx),
                link,
                |method, _, _| panic!("goal method reached the standard handler: {method}"),
                |_, _| {},
            )
        });

        in_tx
            .send(
                r#"{"jsonrpc":"2.0","id":1,"method":"vikram/session/goal/status","params":{"sessionId":"s"}}"#
                    .into(),
            )
            .unwrap();

        let deadline = Instant::now() + Duration::from_secs(2);
        let response = loop {
            if let Some(line) = out.text().lines().find(|line| line.contains(r#""id":1"#)) {
                break serde_json::from_str::<Value>(line).unwrap();
            }
            assert!(Instant::now() < deadline, "goal response never written");
            std::thread::sleep(Duration::from_millis(10));
        };

        assert_eq!(response["result"], Value::Null);
        assert_eq!(response["error"]["code"], -32601);
        assert!(
            response["error"]["message"]
                .as_str()
                .unwrap()
                .contains("vikram/session/goal/status")
        );

        drop(in_tx);
        worker.join().unwrap().unwrap();
    }

    #[test]
    fn queue_status_lists_pending_permission_requests() {
        let out = SharedOut::default();
        let link = ClientLink::new(Box::new(out.clone()));
        let requester_link = link.clone();
        let (in_tx, in_rx) = std::sync::mpsc::channel::<String>();
        let worker = std::thread::spawn(move || {
            AcpServer::run_inner(
                ChanReader::new(in_rx),
                link,
                |method, _, _| panic!("queue method reached the standard handler: {method}"),
                |_, _| {},
            )
        });

        let requester = std::thread::spawn(move || {
            requester_link.request(
                "session/request_permission",
                Some(serde_json::json!({"sessionId": "s"})),
                Duration::from_secs(10),
            )
        });

        let deadline = Instant::now() + Duration::from_secs(2);
        while !out.text().contains("session/request_permission") {
            assert!(
                Instant::now() < deadline,
                "permission request never reached the host"
            );
            std::thread::sleep(Duration::from_millis(10));
        }

        in_tx
            .send(
                r#"{"jsonrpc":"2.0","id":1,"method":"vikram/session/queue/status","params":{"sessionId":"s"}}"#
                    .into(),
            )
            .unwrap();

        let deadline = Instant::now() + Duration::from_secs(2);
        let response = loop {
            if let Some(line) = out.text().lines().find(|line| line.contains(r#""id":1"#)) {
                break serde_json::from_str::<Value>(line).unwrap();
            }
            assert!(Instant::now() < deadline, "queue response never written");
            std::thread::sleep(Duration::from_millis(10));
        };

        assert_eq!(response["error"], Value::Null);
        assert_eq!(response["result"]["sessionId"], "s");
        assert_eq!(response["result"]["pendingCount"], 1);
        assert_eq!(
            response["result"]["pending"][0]["method"],
            "session/request_permission"
        );

        in_tx
            .send(r#"{"jsonrpc":"2.0","id":"vkrm-1","result":{"outcome":"cancelled"}}"#.into())
            .unwrap();
        let answer = requester
            .join()
            .unwrap()
            .expect("the host answered the permission request");
        assert_eq!(answer["outcome"], "cancelled");

        drop(in_tx);
        worker.join().unwrap().unwrap();
    }

    #[test]
    fn queue_status_is_empty_when_nothing_is_pending() {
        let out = SharedOut::default();
        let link = ClientLink::new(Box::new(out.clone()));
        let (in_tx, in_rx) = std::sync::mpsc::channel::<String>();
        let worker = std::thread::spawn(move || {
            AcpServer::run_inner(
                ChanReader::new(in_rx),
                link,
                |method, _, _| panic!("queue method reached the standard handler: {method}"),
                |_, _| {},
            )
        });

        in_tx
            .send(
                r#"{"jsonrpc":"2.0","id":1,"method":"vikram/session/queue/status","params":{"sessionId":"s"}}"#
                    .into(),
            )
            .unwrap();

        let deadline = Instant::now() + Duration::from_secs(2);
        let response = loop {
            if let Some(line) = out.text().lines().find(|line| line.contains(r#""id":1"#)) {
                break serde_json::from_str::<Value>(line).unwrap();
            }
            assert!(Instant::now() < deadline, "queue response never written");
            std::thread::sleep(Duration::from_millis(10));
        };

        assert_eq!(response["error"], Value::Null);
        assert_eq!(response["result"]["pendingCount"], 0);
        assert_eq!(response["result"]["pending"], serde_json::json!([]));

        drop(in_tx);
        worker.join().unwrap().unwrap();
    }
}
