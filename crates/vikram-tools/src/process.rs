//! Managed background process tools (`process.spawn`, `process.read`,
//! `process.write`, `process.list`, `process.kill`).
//!
//! All spawned commands pass through fail-closed [`crate::bash_ast::analyze_command`]
//! verification, workspace-contained `cwd` resolution, and [`vikram_sandbox::Sandbox`]
//! wrapping. Output is captured asynchronously into bounded ring buffers and child
//! processes are terminated cleanly on kill or manager drop.

use crate::bash_ast::{self, BashVerdict};
use crate::fs::resolve_workspace_path;
use async_trait::async_trait;
use serde_json::{Value, json};
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::{ChildStdin, Command};
use tokio::sync::{Mutex, Notify, oneshot, watch};
use tokio::task::JoinHandle;
use tracing::debug;
use vikram_kernel::now_ms;
use vikram_loop::{Tool, ToolContext, ToolEffectClass, ToolError, ToolOutput};
use vikram_sandbox::{Sandbox, SandboxProfile};

/// Maximum number of concurrent/retained managed process slots.
pub const MAX_MANAGED_PROCESSES: usize = 16;

/// Maximum buffered bytes retained per stream (`stdout` / `stderr`) per process.
pub const RING_BUFFER_BYTES: usize = 128 * 1024;

const MAX_WAIT_MS: u64 = 5_000;
const PIPE_READ_CHUNK_BYTES: usize = 8 * 1024;
const PIPE_DRAIN_TIMEOUT: Duration = Duration::from_millis(200);
const KILL_WAIT_TIMEOUT: Duration = Duration::from_secs(2);

/// Fixed-capacity byte ring buffer keeping the newest bytes on overflow.
#[derive(Debug)]
pub(crate) struct RingBuffer {
    capacity: usize,
    buf: VecDeque<u8>,
    total_bytes_written: u64,
    truncated: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct RingSnapshot {
    pub(crate) text: String,
    pub(crate) buffered_bytes: usize,
    pub(crate) returned_bytes: usize,
    pub(crate) total_bytes: u64,
    pub(crate) start_offset: u64,
    pub(crate) truncated: bool,
}

impl RingBuffer {
    pub(crate) fn new(capacity: usize) -> Self {
        Self {
            capacity,
            buf: VecDeque::with_capacity(capacity.min(PIPE_READ_CHUNK_BYTES)),
            total_bytes_written: 0,
            truncated: false,
        }
    }

    pub(crate) fn push(&mut self, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        self.total_bytes_written = self.total_bytes_written.saturating_add(data.len() as u64);

        if self.capacity == 0 {
            self.truncated = true;
            return;
        }

        if data.len() >= self.capacity {
            self.buf.clear();
            let tail = &data[data.len() - self.capacity..];
            self.buf.extend(tail.iter().copied());
            if self.total_bytes_written > self.capacity as u64 {
                self.truncated = true;
            }
            return;
        }

        let new_len = self.buf.len() + data.len();
        if new_len > self.capacity {
            let excess = new_len - self.capacity;
            self.buf.drain(..excess);
            self.truncated = true;
        }
        self.buf.extend(data.iter().copied());
    }

    fn len(&self) -> usize {
        self.buf.len()
    }

    pub(crate) fn snapshot(&self, tail_bytes: Option<usize>) -> RingSnapshot {
        let buffered_bytes = self.buf.len();
        let take = tail_bytes.map_or(buffered_bytes, |n| n.min(buffered_bytes));
        let skip = buffered_bytes.saturating_sub(take);
        let bytes: Vec<u8> = self.buf.iter().skip(skip).copied().collect();
        let returned_bytes = bytes.len();
        let start_offset = self
            .total_bytes_written
            .saturating_sub(returned_bytes as u64);

        RingSnapshot {
            text: String::from_utf8_lossy(&bytes).into_owned(),
            buffered_bytes,
            returned_bytes,
            total_bytes: self.total_bytes_written,
            start_offset,
            truncated: self.truncated,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProcessState {
    Running,
    Exited { code: Option<i32> },
}

impl ProcessState {
    fn is_running(self) -> bool {
        matches!(self, Self::Running)
    }

    fn exit_code(self) -> Option<i32> {
        match self {
            Self::Running => None,
            Self::Exited { code } => code,
        }
    }

    fn short_status(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Exited { .. } => "exited",
        }
    }

    fn list_status(self) -> String {
        match self {
            Self::Running => "running".to_owned(),
            Self::Exited { code } => format!("exited({})", code.unwrap_or(-1)),
        }
    }
}

#[derive(Debug)]
pub(crate) struct ManagedProcess {
    pub(crate) id: String,
    seq: u64,
    command: String,
    cwd: PathBuf,
    pub(crate) pid: Option<u32>,
    started_ms: u64,
    stdin: Mutex<Option<ChildStdin>>,
    stdout: Arc<Mutex<RingBuffer>>,
    stderr: Arc<Mutex<RingBuffer>>,
    state_rx: watch::Receiver<ProcessState>,
    kill_tx: std::sync::Mutex<Option<oneshot::Sender<()>>>,
}

impl ManagedProcess {
    fn state(&self) -> ProcessState {
        *self.state_rx.borrow()
    }

    pub(crate) async fn wait_until_exit(&self) -> Option<i32> {
        let mut rx = self.state_rx.clone();
        wait_until_exited(&mut rx).await;
        rx.borrow().exit_code()
    }

    pub(crate) async fn snapshot_streams(&self) -> (RingSnapshot, RingSnapshot) {
        let stdout = self.stdout.lock().await.snapshot(None);
        let stderr = self.stderr.lock().await.snapshot(None);
        (stdout, stderr)
    }

    fn request_kill(&self) {
        let tx = self
            .kill_tx
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(tx) = tx {
            let _ = tx.send(());
        }
    }

    pub(crate) async fn kill(&self) -> (bool, Option<i32>) {
        *self.stdin.lock().await = None;

        let current = self.state();
        if !current.is_running() {
            return (false, current.exit_code());
        }

        self.request_kill();

        let mut rx = self.state_rx.clone();
        let _ = tokio::time::timeout(KILL_WAIT_TIMEOUT, wait_until_exited(&mut rx)).await;

        let final_state = *rx.borrow();
        (true, final_state.exit_code())
    }
}

impl Drop for ManagedProcess {
    fn drop(&mut self) {
        self.request_kill();
    }
}

/// Coordinates background processes spawned by the `process.*` and `shell.run` tools.
#[derive(Debug)]
pub struct ProcessManager {
    sandbox_profile: SandboxProfile,
    forced_sandbox: Option<Sandbox>,
    next_id: AtomicU64,
    processes: Mutex<HashMap<String, Arc<ManagedProcess>>>,
    bg_notify: Arc<Notify>,
}

impl Default for ProcessManager {
    fn default() -> Self {
        Self::new(SandboxProfile::Strict)
    }
}

impl Drop for ProcessManager {
    fn drop(&mut self) {
        if let Ok(guard) = self.processes.try_lock() {
            for proc in guard.values() {
                proc.request_kill();
            }
        }
    }
}

impl ProcessManager {
    /// Creates a new [`ProcessManager`] enforcing `sandbox_profile` on spawned commands.
    pub fn new(sandbox_profile: SandboxProfile) -> Self {
        Self {
            sandbox_profile,
            forced_sandbox: None,
            next_id: AtomicU64::new(0),
            processes: Mutex::new(HashMap::new()),
            bg_notify: Arc::new(Notify::new()),
        }
    }

    /// Returns the configured [`SandboxProfile`].
    pub fn sandbox_profile(&self) -> SandboxProfile {
        self.sandbox_profile
    }

    #[cfg(test)]
    pub(crate) fn with_forced_sandbox_for_test(mut self, sandbox: Sandbox) -> Self {
        self.forced_sandbox = Some(sandbox);
        self
    }

    /// Signals any active `shell.run` wait to detach and move to background.
    pub fn request_background_active(&self) {
        self.bg_notify.notify_waiters();
    }

    /// Returns a handle to the manual-background notification signal.
    pub fn background_notify(&self) -> Arc<Notify> {
        Arc::clone(&self.bg_notify)
    }

    pub(crate) async fn spawn_managed_command(
        &self,
        command: String,
        cwd: PathBuf,
        cmd: Command,
    ) -> Result<Arc<ManagedProcess>, ToolError> {
        self.spawn_command(command, cwd, cmd).await
    }

    pub(crate) async fn remove_finished(&self, id: &str) {
        let mut guard = self.processes.lock().await;
        let is_finished = guard.get(id).is_some_and(|proc| !proc.state().is_running());
        if is_finished {
            guard.remove(id);
        }
    }

    /// Returns `(id, command, is_running, exit_code)` summaries sorted deterministically by `(started_ms, seq)`.
    pub async fn list_process_summaries(&self) -> Vec<(String, String, bool, Option<i32>)> {
        self.snapshot_list()
            .await
            .into_iter()
            .map(|proc| {
                let state = proc.state();
                (
                    proc.id.clone(),
                    proc.command.clone(),
                    state.is_running(),
                    state.exit_code(),
                )
            })
            .collect()
    }

    /// Terminates all currently running managed processes.
    pub async fn kill_all(&self) {
        let procs: Vec<Arc<ManagedProcess>> = {
            let guard = self.processes.lock().await;
            guard.values().cloned().collect()
        };
        for proc in procs {
            let _ = proc.kill().await;
        }
    }

    /// Reads the recent combined stdout/stderr tail for managed process `id`, up to `max_bytes`.
    pub async fn read_process_tail(&self, id: &str, max_bytes: usize) -> Result<String, ToolError> {
        let trimmed = id.trim();
        if trimmed.is_empty() || id.contains('\0') {
            return Err(ToolError::InvalidArguments(
                "`id` must be a non-empty string without NUL bytes".to_owned(),
            ));
        }
        let proc = self.get(trimmed).await?;
        let cap = max_bytes.min(RING_BUFFER_BYTES);
        let stdout_text = proc.stdout.lock().await.snapshot(Some(cap)).text;
        let stderr_text = proc.stderr.lock().await.snapshot(Some(cap)).text;

        let combined = match (stdout_text.is_empty(), stderr_text.is_empty()) {
            (true, true) => String::new(),
            (false, true) => stdout_text,
            (true, false) => format!("[stderr]\n{stderr_text}"),
            (false, false) => format!("{stdout_text}\n[stderr]\n{stderr_text}"),
        };
        Ok(tail_utf8_bytes(&combined, max_bytes))
    }

    /// Terminates managed process `id` if running, returning `true` if killed or `false` if already exited.
    pub async fn kill_process(&self, id: &str) -> Result<bool, ToolError> {
        let trimmed = id.trim();
        if trimmed.is_empty() || id.contains('\0') {
            return Err(ToolError::InvalidArguments(
                "`id` must be a non-empty string without NUL bytes".to_owned(),
            ));
        }
        let proc = self.get(trimmed).await?;
        let (killed, _exit_code) = proc.kill().await;
        Ok(killed)
    }

    async fn spawn_command(
        &self,
        command: String,
        cwd: PathBuf,
        mut cmd: Command,
    ) -> Result<Arc<ManagedProcess>, ToolError> {
        let mut guard = self.processes.lock().await;

        if guard.len() >= MAX_MANAGED_PROCESSES {
            let oldest_exited = guard
                .iter()
                .filter(|(_, proc)| !proc.state().is_running())
                .min_by_key(|(_, proc)| (proc.started_ms, proc.seq))
                .map(|(id, _)| id.clone());

            if let Some(evict_id) = oldest_exited {
                guard.remove(&evict_id);
            } else {
                return Err(ToolError::ExecutionFailed(format!(
                    "maximum managed processes limit ({MAX_MANAGED_PROCESSES}) reached; kill or wait for existing processes first"
                )));
            }
        }

        let mut child = cmd
            .spawn()
            .map_err(|e| ToolError::ExecutionFailed(format!("failed to spawn process: {e}")))?;

        let seq = self.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        let id = format!("proc-{seq}");
        let pid = child.id();
        let started_ms = now_ms();

        let stdin = child.stdin.take();
        let stdout_pipe = child.stdout.take();
        let stderr_pipe = child.stderr.take();

        let stdout_buf = Arc::new(Mutex::new(RingBuffer::new(RING_BUFFER_BYTES)));
        let stderr_buf = Arc::new(Mutex::new(RingBuffer::new(RING_BUFFER_BYTES)));

        let stdout_task = spawn_pipe_reader(stdout_pipe, Arc::clone(&stdout_buf));
        let stderr_task = spawn_pipe_reader(stderr_pipe, Arc::clone(&stderr_buf));

        let (state_tx, state_rx) = watch::channel(ProcessState::Running);
        let (kill_tx, mut kill_rx) = oneshot::channel::<()>();

        tokio::spawn(async move {
            let status_res = tokio::select! {
                biased;
                _ = &mut kill_rx => {
                    let _ = child.start_kill();
                    child.wait().await
                }
                res = child.wait() => res,
            };

            let _ = tokio::time::timeout(PIPE_DRAIN_TIMEOUT, async {
                let _ = stdout_task.await;
                let _ = stderr_task.await;
            })
            .await;

            let code = status_res.ok().and_then(|s| s.code());
            let _ = state_tx.send(ProcessState::Exited { code });
        });

        let managed = Arc::new(ManagedProcess {
            id: id.clone(),
            seq,
            command,
            cwd,
            pid,
            started_ms,
            stdin: Mutex::new(stdin),
            stdout: stdout_buf,
            stderr: stderr_buf,
            state_rx,
            kill_tx: std::sync::Mutex::new(Some(kill_tx)),
        });

        guard.insert(id, Arc::clone(&managed));
        Ok(managed)
    }

    async fn get(&self, id: &str) -> Result<Arc<ManagedProcess>, ToolError> {
        let guard = self.processes.lock().await;
        guard
            .get(id)
            .cloned()
            .ok_or_else(|| ToolError::ExecutionFailed(format!("unknown process `{id}`")))
    }

    async fn snapshot_list(&self) -> Vec<Arc<ManagedProcess>> {
        let guard = self.processes.lock().await;
        let mut procs: Vec<Arc<ManagedProcess>> = guard.values().cloned().collect();
        procs.sort_by_key(|p| (p.started_ms, p.seq));
        procs
    }
}

fn spawn_pipe_reader<R>(pipe: Option<R>, ring: Arc<Mutex<RingBuffer>>) -> JoinHandle<()>
where
    R: AsyncRead + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        let Some(mut reader) = pipe else {
            return;
        };
        let mut chunk = vec![0u8; PIPE_READ_CHUNK_BYTES];
        loop {
            match reader.read(&mut chunk).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let mut guard = ring.lock().await;
                    guard.push(&chunk[..n]);
                }
            }
        }
    })
}

async fn wait_until_exited(rx: &mut watch::Receiver<ProcessState>) {
    while rx.borrow().is_running() {
        if rx.changed().await.is_err() {
            break;
        }
    }
}

fn require_non_empty_str<'a>(input: &'a Value, field: &str) -> Result<&'a str, ToolError> {
    let val = input
        .get(field)
        .and_then(|v| v.as_str())
        .ok_or_else(|| ToolError::InvalidArguments(format!("missing string field `{field}`")))?;
    if val.trim().is_empty() || val.contains('\0') {
        return Err(ToolError::InvalidArguments(format!(
            "`{field}` must be a non-empty string without NUL bytes"
        )));
    }
    Ok(val)
}

fn serialize_json_output(value: &Value) -> ToolOutput {
    ToolOutput::ok(serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string()))
}

fn tail_utf8_bytes(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_owned();
    }
    let mut start = s.len() - max_bytes;
    while start < s.len() && !s.is_char_boundary(start) {
        start += 1;
    }
    s[start..].to_owned()
}

fn ring_snapshot_json(snap: &RingSnapshot) -> Value {
    json!({
        "text": snap.text,
        "buffered_bytes": snap.buffered_bytes,
        "returned_bytes": snap.returned_bytes,
        "total_bytes": snap.total_bytes,
        "start_offset": snap.start_offset,
        "truncated": snap.truncated,
    })
}

/// Spawns a background workspace shell process (`process.spawn`).
#[derive(Debug, Clone)]
pub struct ProcessSpawnTool {
    manager: Arc<ProcessManager>,
}

impl ProcessSpawnTool {
    /// Creates a new [`ProcessSpawnTool`] backed by `manager`.
    pub fn new(manager: Arc<ProcessManager>) -> Self {
        Self { manager }
    }
}

#[async_trait]
impl Tool for ProcessSpawnTool {
    fn name(&self) -> &str {
        "process.spawn"
    }

    fn description(&self) -> &str {
        "Spawn a background shell process in the workspace after fail-closed AST verification and sandboxing. Use for long-running commands (builds, servers, watchers) or parallel jobs; read results with process.read before ending the turn. Skip for quick commands whose output you need immediately."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "command": { "type": "string", "description": "Shell command to execute" },
                "cwd": { "type": "string", "description": "Optional working directory inside workspace" },
                "wait_ms": {
                    "type": "integer",
                    "minimum": 0,
                    "maximum": MAX_WAIT_MS,
                    "description": "Optional milliseconds (0-5000) to wait for initial output or early exit"
                }
            },
            "required": ["command"]
        })
    }

    fn effect_class(&self, _input: &Value) -> ToolEffectClass {
        ToolEffectClass::Mutating
    }

    fn conflict_key(&self, _input: &Value) -> Option<String> {
        None
    }

    fn is_shell(&self) -> bool {
        true
    }

    async fn execute(&self, input: Value, ctx: ToolContext) -> Result<ToolOutput, ToolError> {
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }

        let command = input
            .get("command")
            .and_then(|v| v.as_str())
            .ok_or_else(|| {
                ToolError::InvalidArguments("missing string field `command`".to_owned())
            })?;
        if command.contains('\0') {
            return Err(ToolError::InvalidArguments(
                "`command` must not contain NUL bytes".to_owned(),
            ));
        }

        let ws_root = std::fs::canonicalize(&ctx.workspace_root)
            .unwrap_or_else(|_| ctx.workspace_root.clone());

        let cwd = match input.get("cwd") {
            None | Some(Value::Null) => ws_root.clone(),
            Some(v) => {
                let sub = v.as_str().ok_or_else(|| {
                    ToolError::InvalidArguments("`cwd` must be a string".to_owned())
                })?;
                resolve_workspace_path(sub, &ws_root)?
            }
        };

        let wait_ms = match input.get("wait_ms") {
            None | Some(Value::Null) => 0,
            Some(v) => v
                .as_u64()
                .ok_or_else(|| {
                    ToolError::InvalidArguments(
                        "`wait_ms` must be a non-negative integer".to_owned(),
                    )
                })?
                .min(MAX_WAIT_MS),
        };

        let verdict = bash_ast::analyze_command(command, &ws_root, &ctx.lease);
        let edited_paths = match &verdict {
            BashVerdict::ReadOnly => Vec::new(),
            BashVerdict::WorkspaceMutation { paths } => paths.clone(),
            BashVerdict::Deny { reason } => {
                return Err(ToolError::CapabilityDenied(reason.clone()));
            }
            BashVerdict::RequireApproval { reason } => {
                if ctx.pre_approved {
                    Vec::new()
                } else {
                    return Err(ToolError::ApprovalRequired {
                        preview: format!("process.spawn: {command} ({reason})"),
                    });
                }
            }
        };

        let sandbox = self.manager.forced_sandbox.clone().unwrap_or_else(|| {
            Sandbox::detect_with_profile(
                self.manager.sandbox_profile(),
                ctx.lease.allow_network,
                Vec::new(),
            )
        });

        let mut std_cmd = std::process::Command::new("sh");
        std_cmd.arg("-c").arg(command);
        std_cmd.current_dir(&cwd);
        sandbox
            .wrap_command_enforced(&mut std_cmd, &ws_root)
            .map_err(|e| ToolError::CapabilityDenied(e.to_string()))?;
        sandbox.apply_scrubbed_env(&mut std_cmd, &ws_root);

        if self.manager.sandbox_profile() == SandboxProfile::Off
            && let Some(notice) = sandbox.enforcement_notice()
        {
            debug!(notice = %notice, "process.spawn running with sandbox off");
        }

        let mut cmd = Command::from(std_cmd);
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        let proc = self
            .manager
            .spawn_command(command.to_owned(), cwd, cmd)
            .await?;

        if wait_ms > 0 {
            let sleep = tokio::time::sleep(Duration::from_millis(wait_ms));
            tokio::pin!(sleep);
            let mut rx = proc.state_rx.clone();
            tokio::select! {
                biased;
                _ = ctx.cancel.cancelled() => {
                    let _ = proc.kill().await;
                    return Err(ToolError::Cancelled);
                }
                _ = &mut sleep => {}
                _ = wait_until_exited(&mut rx) => {}
            }
        }

        let state = proc.state();
        let mut payload = json!({
            "id": proc.id,
            "status": state.short_status(),
            "pid": proc.pid,
            "exit_code": state.exit_code(),
            "started_ms": proc.started_ms,
        });

        if wait_ms > 0 || !state.is_running() {
            let stdout_snap = proc.stdout.lock().await.snapshot(None);
            let stderr_snap = proc.stderr.lock().await.snapshot(None);
            if !stdout_snap.text.is_empty() || !stderr_snap.text.is_empty() {
                payload["initial_output"] = json!({
                    "stdout": stdout_snap.text,
                    "stderr": stderr_snap.text,
                });
            }
        }

        Ok(serialize_json_output(&payload).with_edited_paths(edited_paths))
    }
}

/// Reads buffered stdout/stderr and status of a managed process (`process.read`).
#[derive(Debug, Clone)]
pub struct ProcessReadTool {
    manager: Arc<ProcessManager>,
}

impl ProcessReadTool {
    /// Creates a new [`ProcessReadTool`] backed by `manager`.
    pub fn new(manager: Arc<ProcessManager>) -> Self {
        Self { manager }
    }
}

#[async_trait]
impl Tool for ProcessReadTool {
    fn name(&self) -> &str {
        "process.read"
    }

    fn description(&self) -> &str {
        "Read buffered stdout/stderr output and execution status from a managed process. Use to poll a background job started with process.spawn or shell.run; check process.list if you do not know the id."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "id": { "type": "string", "description": "Managed process ID (e.g. proc-1)" },
                "stream": {
                    "type": "string",
                    "enum": ["both", "stdout", "stderr"],
                    "description": "Which stream(s) to read (default: both)"
                },
                "tail_bytes": {
                    "type": "integer",
                    "minimum": 0,
                    "description": "Optional maximum trailing bytes to return per stream"
                }
            },
            "required": ["id"]
        })
    }

    fn effect_class(&self, _input: &Value) -> ToolEffectClass {
        ToolEffectClass::PureRead
    }

    fn conflict_key(&self, _input: &Value) -> Option<String> {
        None
    }

    async fn execute(&self, input: Value, ctx: ToolContext) -> Result<ToolOutput, ToolError> {
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }

        let id = require_non_empty_str(&input, "id")?;
        let stream = match input.get("stream") {
            None | Some(Value::Null) => "both",
            Some(v) => v.as_str().ok_or_else(|| {
                ToolError::InvalidArguments("`stream` must be a string".to_owned())
            })?,
        };
        if !matches!(stream, "both" | "stdout" | "stderr") {
            return Err(ToolError::InvalidArguments(format!(
                "invalid `stream` `{stream}`; expected `both`, `stdout`, or `stderr`"
            )));
        }

        let tail_bytes = match input.get("tail_bytes") {
            None | Some(Value::Null) => None,
            Some(v) => {
                let n = v.as_u64().ok_or_else(|| {
                    ToolError::InvalidArguments(
                        "`tail_bytes` must be a non-negative integer".to_owned(),
                    )
                })?;
                Some(
                    usize::try_from(n)
                        .unwrap_or(usize::MAX)
                        .min(RING_BUFFER_BYTES),
                )
            }
        };

        let proc = self.manager.get(id).await?;
        let state = proc.state();

        let mut payload = json!({
            "id": proc.id,
            "status": state.short_status(),
            "exit_code": state.exit_code(),
            "pid": proc.pid,
        });

        if matches!(stream, "both" | "stdout") {
            let snap = proc.stdout.lock().await.snapshot(tail_bytes);
            payload["stdout"] = ring_snapshot_json(&snap);
        }
        if matches!(stream, "both" | "stderr") {
            let snap = proc.stderr.lock().await.snapshot(tail_bytes);
            payload["stderr"] = ring_snapshot_json(&snap);
        }

        Ok(serialize_json_output(&payload))
    }
}

/// Writes input to a running managed process's stdin (`process.write`).
#[derive(Debug, Clone)]
pub struct ProcessWriteTool {
    manager: Arc<ProcessManager>,
}

impl ProcessWriteTool {
    /// Creates a new [`ProcessWriteTool`] backed by `manager`.
    pub fn new(manager: Arc<ProcessManager>) -> Self {
        Self { manager }
    }
}

#[async_trait]
impl Tool for ProcessWriteTool {
    fn name(&self) -> &str {
        "process.write"
    }

    fn description(&self) -> &str {
        "Write input bytes to a running managed process's stdin pipe and optionally close stdin. Use for interactive background processes started with process.spawn that wait for input."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "id": { "type": "string", "description": "Managed process ID" },
                "input": { "type": "string", "description": "Data to write to stdin" },
                "close_stdin": {
                    "type": "boolean",
                    "description": "Close stdin after writing (default: false)"
                }
            },
            "required": ["id", "input"]
        })
    }

    fn effect_class(&self, _input: &Value) -> ToolEffectClass {
        ToolEffectClass::Mutating
    }

    fn conflict_key(&self, input: &Value) -> Option<String> {
        input
            .get("id")
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
            .map(|id| format!("process:{id}"))
    }

    async fn execute(&self, input: Value, ctx: ToolContext) -> Result<ToolOutput, ToolError> {
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }

        let id = require_non_empty_str(&input, "id")?;
        let data = input.get("input").and_then(|v| v.as_str()).ok_or_else(|| {
            ToolError::InvalidArguments("missing string field `input`".to_owned())
        })?;
        let close_stdin = match input.get("close_stdin") {
            None | Some(Value::Null) => false,
            Some(v) => v.as_bool().ok_or_else(|| {
                ToolError::InvalidArguments("`close_stdin` must be a boolean".to_owned())
            })?,
        };

        let proc = self.manager.get(id).await?;
        if !proc.state().is_running() {
            return Err(ToolError::ExecutionFailed(format!(
                "process `{id}` has already exited"
            )));
        }

        let mut stdin_guard = proc.stdin.lock().await;
        let Some(stdin) = stdin_guard.as_mut() else {
            return Err(ToolError::ExecutionFailed(format!(
                "stdin for process `{id}` is already closed"
            )));
        };

        if !data.is_empty() {
            stdin.write_all(data.as_bytes()).await.map_err(|e| {
                ToolError::ExecutionFailed(format!("failed writing to stdin of `{id}`: {e}"))
            })?;
            stdin.flush().await.map_err(|e| {
                ToolError::ExecutionFailed(format!("failed flushing stdin of `{id}`: {e}"))
            })?;
        }

        if close_stdin {
            drop(stdin_guard.take());
        }

        Ok(serialize_json_output(&json!({
            "id": proc.id,
            "bytes_written": data.len(),
            "stdin_closed": close_stdin,
        })))
    }
}

/// Lists all managed processes and their status (`process.list`).
#[derive(Debug, Clone)]
pub struct ProcessListTool {
    manager: Arc<ProcessManager>,
}

impl ProcessListTool {
    /// Creates a new [`ProcessListTool`] backed by `manager`.
    pub fn new(manager: Arc<ProcessManager>) -> Self {
        Self { manager }
    }
}

#[async_trait]
impl Tool for ProcessListTool {
    fn name(&self) -> &str {
        "process.list"
    }

    fn description(&self) -> &str {
        "List managed background processes with status, command, start time, and buffered byte counts. Use to find running or finished background jobs before reading or killing them, especially before ending a turn."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {}
        })
    }

    fn effect_class(&self, _input: &Value) -> ToolEffectClass {
        ToolEffectClass::PureRead
    }

    fn conflict_key(&self, _input: &Value) -> Option<String> {
        None
    }

    async fn execute(&self, _input: Value, ctx: ToolContext) -> Result<ToolOutput, ToolError> {
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }

        let procs = self.manager.snapshot_list().await;
        let mut entries = Vec::with_capacity(procs.len());

        for proc in procs {
            let state = proc.state();
            let stdout_bytes = proc.stdout.lock().await.len();
            let stderr_bytes = proc.stderr.lock().await.len();
            entries.push(json!({
                "id": proc.id,
                "command": proc.command,
                "cwd": proc.cwd.display().to_string(),
                "pid": proc.pid,
                "status": state.list_status(),
                "exit_code": state.exit_code(),
                "started_ms": proc.started_ms,
                "stdout_bytes": stdout_bytes,
                "stderr_bytes": stderr_bytes,
            }));
        }

        Ok(serialize_json_output(&json!({
            "count": entries.len(),
            "processes": entries,
        })))
    }
}

/// Terminates a running managed process (`process.kill`).
#[derive(Debug, Clone)]
pub struct ProcessKillTool {
    manager: Arc<ProcessManager>,
}

impl ProcessKillTool {
    /// Creates a new [`ProcessKillTool`] backed by `manager`.
    pub fn new(manager: Arc<ProcessManager>) -> Self {
        Self { manager }
    }
}

#[async_trait]
impl Tool for ProcessKillTool {
    fn name(&self) -> &str {
        "process.kill"
    }

    fn description(&self) -> &str {
        "Terminate a running managed background process. Use to stop a job you no longer need or one that is stuck; read its output first if you will need the result."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "id": { "type": "string", "description": "Managed process ID to terminate" }
            },
            "required": ["id"]
        })
    }

    fn effect_class(&self, _input: &Value) -> ToolEffectClass {
        ToolEffectClass::Mutating
    }

    fn conflict_key(&self, input: &Value) -> Option<String> {
        input
            .get("id")
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
            .map(|id| format!("process:{id}"))
    }

    async fn execute(&self, input: Value, ctx: ToolContext) -> Result<ToolOutput, ToolError> {
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }

        let id = require_non_empty_str(&input, "id")?;
        let proc = self.manager.get(id).await?;
        let (killed, exit_code) = proc.kill().await;
        let state = proc.state();

        Ok(serialize_json_output(&json!({
            "id": proc.id,
            "killed": killed,
            "already_exited": !killed,
            "status": state.short_status(),
            "exit_code": exit_code,
        })))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;
    use tokio_util::sync::CancellationToken;
    use vikram_kernel::{CapabilityLease, KernelStore};
    use vikram_loop::{FileStampTracker, PathLockTable};

    async fn make_ctx(ws: &TempDir) -> ToolContext {
        let store = KernelStore::open_in_memory().await.unwrap();
        let lease =
            CapabilityLease::new_root(0, u64::MAX, None, vec![ws.path().to_path_buf()], false, 2);
        ToolContext {
            session_id: "test-process".to_owned(),
            step_seq: 1,
            workspace_root: ws.path().to_path_buf(),
            cancel: CancellationToken::new(),
            store,
            locks: Arc::new(PathLockTable::new()),
            stamps: Arc::new(FileStampTracker::new()),
            lease,
            pre_approved: false,
        }
    }

    fn parse_output(out: &ToolOutput) -> Value {
        assert!(!out.is_error, "unexpected error output: {}", out.text);
        serde_json::from_str(&out.text).expect("tool output should be valid JSON")
    }

    #[tokio::test]
    async fn spawn_refuses_unenforced_strict_sandbox() {
        use vikram_sandbox::SandboxMechanism;
        let ws = TempDir::new().unwrap();
        let ctx = make_ctx(&ws).await;
        let manager = Arc::new(
            ProcessManager::new(SandboxProfile::Strict).with_forced_sandbox_for_test(
                Sandbox::forced_for_test(
                    SandboxProfile::Strict,
                    SandboxMechanism::PassThrough,
                    Some("no bwrap".to_owned()),
                ),
            ),
        );
        let tool = ProcessSpawnTool::new(manager);
        let marker = ws.path().join("ran.txt");
        let err = tool
            .execute(
                json!({ "command": format!("touch {}", marker.display()) }),
                ctx,
            )
            .await
            .expect_err("unenforced Strict must refuse");
        assert!(
            matches!(err, ToolError::CapabilityDenied(ref r) if r.contains("not enforced")),
            "{err:?}"
        );
        assert!(!marker.exists(), "refused command must not have run");
    }

    #[test]
    fn ring_buffer_retains_newest_bytes_and_tracks_truncation() {
        let mut rb = RingBuffer::new(8);
        rb.push(b"hello");
        let snap1 = rb.snapshot(None);
        assert_eq!(snap1.text, "hello");
        assert_eq!(snap1.total_bytes, 5);
        assert_eq!(snap1.start_offset, 0);
        assert!(!snap1.truncated);

        rb.push(b" world!");
        let snap2 = rb.snapshot(None);
        assert_eq!(snap2.text, "o world!");
        assert_eq!(snap2.buffered_bytes, 8);
        assert_eq!(snap2.total_bytes, 12);
        assert_eq!(snap2.start_offset, 4);
        assert!(snap2.truncated);

        let tail = rb.snapshot(Some(4));
        assert_eq!(tail.text, "rld!");
        assert_eq!(tail.returned_bytes, 4);
        assert_eq!(tail.start_offset, 8);

        rb.push(b"0123456789");
        let snap3 = rb.snapshot(None);
        assert_eq!(snap3.text, "23456789");
        assert_eq!(snap3.total_bytes, 22);
        assert_eq!(snap3.start_offset, 14);
        assert!(snap3.truncated);
    }

    #[tokio::test]
    async fn spawn_echo_and_read_stdout() {
        let ws = TempDir::new().unwrap();
        let ctx = make_ctx(&ws).await;
        let manager = Arc::new(ProcessManager::new(SandboxProfile::Off));
        let spawn = ProcessSpawnTool::new(Arc::clone(&manager));
        let read = ProcessReadTool::new(Arc::clone(&manager));

        assert!(spawn.is_shell());
        assert_eq!(spawn.effect_class(&json!({})), ToolEffectClass::Mutating);
        assert_eq!(read.effect_class(&json!({})), ToolEffectClass::PureRead);

        let spawned = parse_output(
            &spawn
                .execute(
                    json!({ "command": "echo hello-vikram", "wait_ms": 2000 }),
                    ctx.clone(),
                )
                .await
                .unwrap(),
        );
        let id = spawned["id"].as_str().unwrap().to_owned();
        assert_eq!(spawned["status"], "exited");
        assert_eq!(spawned["exit_code"], 0);
        assert!(
            spawned["initial_output"]["stdout"]
                .as_str()
                .unwrap()
                .contains("hello-vikram")
        );

        let read_out = parse_output(
            &read
                .execute(json!({ "id": id, "stream": "stdout" }), ctx)
                .await
                .unwrap(),
        );
        assert_eq!(read_out["status"], "exited");
        assert_eq!(read_out["exit_code"], 0);
        assert!(
            read_out["stdout"]["text"]
                .as_str()
                .unwrap()
                .contains("hello-vikram")
        );
        assert!(read_out.get("stderr").is_none());
    }

    #[tokio::test]
    async fn interactive_cat_write_read_list_and_kill() {
        let ws = TempDir::new().unwrap();
        let ctx = make_ctx(&ws).await;
        let manager = Arc::new(ProcessManager::new(SandboxProfile::Off));
        let spawn = ProcessSpawnTool::new(Arc::clone(&manager));
        let write = ProcessWriteTool::new(Arc::clone(&manager));
        let read = ProcessReadTool::new(Arc::clone(&manager));
        let list = ProcessListTool::new(Arc::clone(&manager));
        let kill = ProcessKillTool::new(Arc::clone(&manager));

        assert_eq!(
            write.conflict_key(&json!({ "id": "proc-1" })),
            Some("process:proc-1".to_owned())
        );
        assert_eq!(
            kill.conflict_key(&json!({ "id": "proc-1" })),
            Some("process:proc-1".to_owned())
        );

        let spawned = parse_output(
            &spawn
                .execute(json!({ "command": "cat" }), ctx.clone())
                .await
                .unwrap(),
        );
        let id = spawned["id"].as_str().unwrap().to_owned();
        assert_eq!(spawned["status"], "running");

        let written = parse_output(
            &write
                .execute(json!({ "id": id, "input": "ping-pong\n" }), ctx.clone())
                .await
                .unwrap(),
        );
        assert_eq!(written["bytes_written"], 10);
        assert_eq!(written["stdin_closed"], false);

        // Poll briefly until `cat` echoes the line back through stdout.
        let mut got_ping = false;
        for _ in 0..40 {
            let out = parse_output(
                &read
                    .execute(json!({ "id": id, "stream": "both" }), ctx.clone())
                    .await
                    .unwrap(),
            );
            if out["stdout"]["text"]
                .as_str()
                .unwrap_or_default()
                .contains("ping-pong")
            {
                got_ping = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(got_ping, "expected interactive cat to echo written input");

        let listed = parse_output(&list.execute(json!({}), ctx.clone()).await.unwrap());
        assert_eq!(listed["count"], 1);
        let entry = &listed["processes"][0];
        assert_eq!(entry["id"], id);
        assert_eq!(entry["command"], "cat");
        assert_eq!(entry["status"], "running");
        assert!(entry["stdout_bytes"].as_u64().unwrap() >= 10);

        let killed = parse_output(
            &kill
                .execute(json!({ "id": id }), ctx.clone())
                .await
                .unwrap(),
        );
        assert_eq!(killed["killed"], true);
        assert_eq!(killed["status"], "exited");

        let listed_after = parse_output(&list.execute(json!({}), ctx).await.unwrap());
        let after_status = listed_after["processes"][0]["status"].as_str().unwrap();
        assert!(
            after_status.starts_with("exited("),
            "expected exited status, got {after_status}"
        );
    }

    #[tokio::test]
    async fn bash_ast_rejects_rm_rf_root() {
        let ws = TempDir::new().unwrap();
        let ctx = make_ctx(&ws).await;
        let manager = Arc::new(ProcessManager::new(SandboxProfile::Off));
        let spawn = ProcessSpawnTool::new(Arc::clone(&manager));
        let list = ProcessListTool::new(Arc::clone(&manager));

        let err = spawn
            .execute(json!({ "command": "rm -rf /" }), ctx.clone())
            .await
            .unwrap_err();
        assert!(
            matches!(err, ToolError::CapabilityDenied(_)),
            "expected CapabilityDenied, got {err:?}"
        );

        let listed = parse_output(&list.execute(json!({}), ctx).await.unwrap());
        assert_eq!(listed["count"], 0);
    }

    #[tokio::test]
    async fn enforces_max_managed_processes_and_evicts_oldest_exited() {
        let ws = TempDir::new().unwrap();
        let ctx = make_ctx(&ws).await;
        let manager = Arc::new(ProcessManager::new(SandboxProfile::Off));
        let spawn = ProcessSpawnTool::new(Arc::clone(&manager));

        // Fill 1 slot with a completed process and 15 slots with running `cat` processes.
        let exited = parse_output(
            &spawn
                .execute(
                    json!({ "command": "echo first", "wait_ms": 2000 }),
                    ctx.clone(),
                )
                .await
                .unwrap(),
        );
        let exited_id = exited["id"].as_str().unwrap().to_owned();

        let mut running_ids = Vec::new();
        for _ in 0..(MAX_MANAGED_PROCESSES - 1) {
            let res = parse_output(
                &spawn
                    .execute(json!({ "command": "cat" }), ctx.clone())
                    .await
                    .unwrap(),
            );
            running_ids.push(res["id"].as_str().unwrap().to_owned());
        }
        assert_eq!(running_ids.len(), MAX_MANAGED_PROCESSES - 1);

        // Next spawn succeeds by evicting the oldest exited process (`proc-1`).
        let extra = parse_output(
            &spawn
                .execute(json!({ "command": "cat" }), ctx.clone())
                .await
                .unwrap(),
        );
        assert_ne!(extra["id"], exited_id);
        assert!(manager.get(&exited_id).await.is_err());

        // Now all 16 slots are running; spawning one more must fail.
        let err = spawn
            .execute(json!({ "command": "cat" }), ctx)
            .await
            .unwrap_err();
        assert!(
            matches!(err, ToolError::ExecutionFailed(_)),
            "expected ExecutionFailed when all slots are active, got {err:?}"
        );

        manager.kill_all().await;
    }

    #[tokio::test]
    async fn read_process_tail_and_kill_process_helpers_work() {
        let ws = TempDir::new().unwrap();
        let ctx = make_ctx(&ws).await;
        let manager = Arc::new(ProcessManager::new(SandboxProfile::Off));
        let spawn = ProcessSpawnTool::new(Arc::clone(&manager));

        // Unknown process IDs return clear errors.
        assert!(matches!(
            manager
                .read_process_tail("proc-999", 512)
                .await
                .unwrap_err(),
            ToolError::ExecutionFailed(_)
        ));
        assert!(matches!(
            manager.kill_process("proc-999").await.unwrap_err(),
            ToolError::ExecutionFailed(_)
        ));
        assert!(matches!(
            manager.read_process_tail("   ", 512).await.unwrap_err(),
            ToolError::InvalidArguments(_)
        ));

        let finished = parse_output(
            &spawn
                .execute(
                    json!({ "command": "echo out-line && echo err-line >&2", "wait_ms": 2000 }),
                    ctx.clone(),
                )
                .await
                .unwrap(),
        );
        let finished_id = finished["id"].as_str().unwrap().to_owned();
        let tail = manager.read_process_tail(&finished_id, 4096).await.unwrap();
        assert!(tail.contains("out-line"));
        assert!(tail.contains("err-line"));

        let bounded_tail = manager.read_process_tail(&finished_id, 9).await.unwrap();
        assert!(bounded_tail.len() <= 9);
        assert!(!manager.kill_process(&finished_id).await.unwrap());

        let running = parse_output(
            &spawn
                .execute(json!({ "command": "cat" }), ctx)
                .await
                .unwrap(),
        );
        let running_id = running["id"].as_str().unwrap().to_owned();
        assert!(manager.kill_process(&running_id).await.unwrap());
        assert!(!manager.kill_process(&running_id).await.unwrap());
    }
}
