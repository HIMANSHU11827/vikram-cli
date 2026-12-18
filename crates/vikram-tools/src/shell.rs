//! Fail-closed, sandbox-wrapped, instantly cancellable `shell.run` tool.

use crate::bash_ast::{self, BashVerdict};
use crate::fs::resolve_workspace_path;
use crate::process::{ProcessManager, RING_BUFFER_BYTES, RingBuffer, RingSnapshot};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio_util::sync::CancellationToken;
use tracing::debug;
use vikram_loop::{Tool, ToolContext, ToolEffectClass, ToolError, ToolOutput};
use vikram_sandbox::{Sandbox, SandboxProfile};

/// Default threshold (in milliseconds) after which a long-running `shell.run`
/// command automatically moves to the background when a [`ProcessManager`] is attached.
pub const DEFAULT_AUTO_BACKGROUND_MS: u64 = 15_000;

/// Default foreground command deadline in milliseconds.
pub const DEFAULT_FOREGROUND_TIMEOUT_MS: u64 = 120_000;

/// Maximum foreground command deadline in milliseconds.
pub const MAX_FOREGROUND_TIMEOUT_MS: u64 = 300_000;

/// Runs workspace shell commands gated by `bash_ast` and optional OS sandboxing.
#[derive(Debug, Clone)]
pub struct ShellRunTool {
    sandbox_profile: SandboxProfile,
    proc_mgr: Option<Arc<ProcessManager>>,
    default_auto_bg_ms: u64,
    default_timeout_ms: u64,
    forced_sandbox: Option<Sandbox>,
}

impl Default for ShellRunTool {
    fn default() -> Self {
        Self::new(SandboxProfile::Strict)
    }
}

impl ShellRunTool {
    /// Creates a standalone [`ShellRunTool`] without background process management.
    pub fn new(sandbox_profile: SandboxProfile) -> Self {
        Self {
            sandbox_profile,
            proc_mgr: None,
            default_auto_bg_ms: 0,
            default_timeout_ms: DEFAULT_FOREGROUND_TIMEOUT_MS,
            forced_sandbox: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn with_forced_sandbox_for_test(mut self, sandbox: Sandbox) -> Self {
        self.forced_sandbox = Some(sandbox);
        self
    }

    /// Creates a [`ShellRunTool`] backed by `proc_mgr` with [`DEFAULT_AUTO_BACKGROUND_MS`].
    pub fn with_process_manager(
        sandbox_profile: SandboxProfile,
        proc_mgr: Arc<ProcessManager>,
    ) -> Self {
        Self {
            sandbox_profile,
            proc_mgr: Some(proc_mgr),
            default_auto_bg_ms: DEFAULT_AUTO_BACKGROUND_MS,
            default_timeout_ms: DEFAULT_FOREGROUND_TIMEOUT_MS,
            forced_sandbox: None,
        }
    }

    /// Overrides the default auto-background threshold in milliseconds (`0` disables auto-backgrounding).
    pub fn with_auto_background_ms(mut self, ms: u64) -> Self {
        self.default_auto_bg_ms = ms;
        self
    }

    /// Overrides the default foreground deadline in milliseconds.
    pub fn with_default_timeout_ms(mut self, ms: u64) -> Self {
        self.default_timeout_ms = ms.clamp(1, MAX_FOREGROUND_TIMEOUT_MS);
        self
    }

    pub fn sandbox_profile(&self) -> SandboxProfile {
        self.sandbox_profile
    }
}

#[async_trait]
impl Tool for ShellRunTool {
    fn name(&self) -> &str {
        "shell.run"
    }

    fn description(&self) -> &str {
        "Run a shell command in the workspace after fail-closed AST verification and sandboxing. Use for quick commands whose result you need now; use process.spawn for long builds, servers, watchers, or anything that should outlive one step, and verify.run for project checks before claiming done."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "command": { "type": "string", "description": "Shell command to execute" },
                "cwd": { "type": "string", "description": "Optional working directory inside workspace" },
                "run_in_background": {
                    "type": "boolean",
                    "description": "If true, immediately start the command in the background and return its process_id."
                },
                "background_after_ms": {
                    "type": "integer",
                    "minimum": 0,
                    "description": "Auto-background the command after this many milliseconds (0 disables auto-backgrounding)."
                },
                "timeout_ms": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": MAX_FOREGROUND_TIMEOUT_MS,
                    "description": "Foreground command deadline in milliseconds (default 120000, maximum 300000)."
                }
            },
            "required": ["command"]
        })
    }

    fn effect_class(&self, input: &serde_json::Value) -> ToolEffectClass {
        match input.get("command").and_then(|v| v.as_str()) {
            Some(cmd) if bash_ast::is_read_only_syntax(cmd) => ToolEffectClass::PureRead,
            _ => ToolEffectClass::Mutating,
        }
    }

    fn conflict_key(&self, _input: &serde_json::Value) -> Option<String> {
        None
    }

    fn is_shell(&self) -> bool {
        true
    }

    async fn execute(
        &self,
        input: serde_json::Value,
        ctx: ToolContext,
    ) -> Result<ToolOutput, ToolError> {
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }

        let command = input
            .get("command")
            .and_then(|v| v.as_str())
            .ok_or_else(|| {
                ToolError::InvalidArguments("missing string field `command`".to_owned())
            })?;
        let timeout_ms = resolve_timeout_ms(&input, self.default_timeout_ms)?;

        let ws_root = std::fs::canonicalize(&ctx.workspace_root)
            .unwrap_or_else(|_| ctx.workspace_root.clone());

        let cwd = match input.get("cwd").and_then(|v| v.as_str()) {
            Some(sub) => resolve_workspace_path(sub, &ws_root)?,
            None => ws_root.clone(),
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
                        preview: format!("shell.run: {command} ({reason})"),
                    });
                }
            }
        };

        let sandbox = self.forced_sandbox.clone().unwrap_or_else(|| {
            Sandbox::detect_with_profile(self.sandbox_profile, ctx.lease.allow_network, Vec::new())
        });

        let mut std_cmd = std::process::Command::new("sh");
        std_cmd.arg("-c").arg(command);
        std_cmd.current_dir(&cwd);
        sandbox
            .wrap_command_enforced(&mut std_cmd, &ws_root)
            .map_err(|e| ToolError::CapabilityDenied(e.to_string()))?;
        sandbox.apply_scrubbed_env(&mut std_cmd, &ws_root);

        if self.sandbox_profile == SandboxProfile::Off
            && let Some(notice) = sandbox.enforcement_notice()
        {
            debug!(notice = %notice, "shell.run running with sandbox off");
        }

        let mut cmd = tokio::process::Command::from(std_cmd);
        cmd.stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        if let Some(proc_mgr) = &self.proc_mgr {
            let run_in_background = input
                .get("run_in_background")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let bg_ms = input
                .get("background_after_ms")
                .and_then(Value::as_u64)
                .unwrap_or(self.default_auto_bg_ms);

            cmd.stdin(Stdio::piped());

            let bg_notified = proc_mgr.background_notify();
            let notified_fut = bg_notified.notified();
            tokio::pin!(notified_fut);
            notified_fut.as_mut().enable();

            let proc = proc_mgr
                .spawn_managed_command(command.to_owned(), cwd, cmd)
                .await?;

            if run_in_background {
                return Ok(backgrounded_output(
                    "requested_background",
                    None,
                    &proc.id,
                    proc.pid,
                    command,
                    None,
                    edited_paths,
                ));
            }

            tokio::select! {
                biased;
                _ = ctx.cancel.cancelled() => {
                    let _ = proc.kill().await;
                    proc_mgr.remove_finished(&proc.id).await;
                    Err(ToolError::Cancelled)
                }
                exit_code = proc.wait_until_exit() => {
                    let (stdout, stderr) = proc.snapshot_streams().await;
                    proc_mgr.remove_finished(&proc.id).await;
                    Ok(format_completed_output(
                        command,
                        exit_code,
                        &stdout,
                        &stderr,
                        &sandbox,
                        edited_paths,
                    ))
                }
                _ = tokio::time::sleep(Duration::from_millis(timeout_ms)) => {
                    let _ = proc.kill().await;
                    proc_mgr.remove_finished(&proc.id).await;
                    Err(ToolError::Timeout {
                        context: "shell.run".to_owned(),
                        limit_ms: timeout_ms,
                    })
                }
                _ = tokio::time::sleep(Duration::from_millis(bg_ms)), if bg_ms > 0 => {
                    let (stdout, stderr) = proc.snapshot_streams().await;
                    let streams = (stdout.text, stderr.text);
                    Ok(backgrounded_output(
                        "auto_background",
                        Some(bg_ms),
                        &proc.id,
                        proc.pid,
                        command,
                        Some(streams),
                        edited_paths,
                    ))
                }
                _ = &mut notified_fut => {
                    let (stdout, stderr) = proc.snapshot_streams().await;
                    let streams = (stdout.text, stderr.text);
                    Ok(backgrounded_output(
                        "manual_background",
                        None,
                        &proc.id,
                        proc.pid,
                        command,
                        Some(streams),
                        edited_paths,
                    ))
                }
            }
        } else {
            cmd.stdin(Stdio::null());
            run_with_cancel(
                cmd,
                &ctx.cancel,
                timeout_ms,
                command,
                &sandbox,
                edited_paths,
            )
            .await
        }
    }
}

fn resolve_timeout_ms(input: &Value, default_timeout_ms: u64) -> Result<u64, ToolError> {
    let Some(value) = input.get("timeout_ms") else {
        return Ok(default_timeout_ms);
    };
    let timeout_ms = value.as_u64().ok_or_else(|| {
        ToolError::InvalidArguments(
            "`timeout_ms` must be an integer between 1 and 300000 milliseconds".to_owned(),
        )
    })?;
    if timeout_ms == 0 || timeout_ms > MAX_FOREGROUND_TIMEOUT_MS {
        return Err(ToolError::InvalidArguments(
            "`timeout_ms` must be an integer between 1 and 300000 milliseconds".to_owned(),
        ));
    }
    Ok(timeout_ms)
}

fn backgrounded_output(
    reason: &str,
    after_ms: Option<u64>,
    process_id: &str,
    pid: Option<u32>,
    command: &str,
    streams: Option<(String, String)>,
    edited_paths: Vec<PathBuf>,
) -> ToolOutput {
    let mut payload = json!({
        "backgrounded": true,
        "reason": reason,
        "process_id": process_id,
        "pid": pid,
        "command": command,
        "hint": "Use process.read/process.write/process.list/process.kill with process_id",
    });
    if let Some(ms) = after_ms {
        payload["after_ms"] = json!(ms);
    }
    if let Some((stdout_so_far, stderr_so_far)) = streams {
        payload["stdout_so_far"] = json!(stdout_so_far);
        payload["stderr_so_far"] = json!(stderr_so_far);
    }
    let text = serde_json::to_string_pretty(&payload).unwrap_or_else(|_| payload.to_string());
    ToolOutput::ok(text).with_edited_paths(edited_paths)
}

fn format_completed_output(
    command: &str,
    exit_code: Option<i32>,
    stdout: &RingSnapshot,
    stderr: &RingSnapshot,
    sandbox: &Sandbox,
    edited_paths: Vec<PathBuf>,
) -> ToolOutput {
    let stdout_str = bounded_stream_text(&stdout.text);
    let stderr_str = bounded_stream_text(&stderr.text);
    let mut combined = String::new();
    if !stdout_str.is_empty() {
        if stdout.truncated {
            combined.push_str(&truncation_marker("stdout", stdout));
            combined.push('\n');
        }
        combined.push_str(&stdout_str);
    }
    if !stderr_str.is_empty() {
        if !combined.is_empty() && !combined.ends_with('\n') {
            combined.push('\n');
        }
        combined.push_str("[stderr]\n");
        if stderr.truncated {
            combined.push_str(&truncation_marker("stderr", stderr));
            combined.push('\n');
        }
        combined.push_str(&stderr_str);
    }

    let code = exit_code.unwrap_or(-1);
    let verified_pass = bash_ast::looks_like_passing_test_command(command, code);

    if exit_code == Some(0) {
        ToolOutput::ok(combined)
            .with_verified_pass(verified_pass)
            .with_edited_paths(edited_paths)
    } else {
        let denial_note = sandbox
            .classify_denial(exit_code, &stderr_str)
            .map(|d| format!("\n[sandbox denial] {}", d.describe()))
            .unwrap_or_default();
        ToolOutput::error(format!("exit code {code}\n{combined}{denial_note}"))
            .with_verified_pass(false)
            .with_edited_paths(edited_paths)
    }
}

fn truncation_marker(stream: &str, snapshot: &RingSnapshot) -> String {
    format!(
        "[truncated: {stream} exceeded {RING_BUFFER_BYTES} bytes; kept newest {} of {} bytes]",
        snapshot.returned_bytes, snapshot.total_bytes
    )
}

fn bounded_stream_text(text: &str) -> String {
    if text.len() <= RING_BUFFER_BYTES {
        return text.to_owned();
    }
    let mut start = text.len() - RING_BUFFER_BYTES;
    while start < text.len() && !text.is_char_boundary(start) {
        start += 1;
    }
    text[start..].to_owned()
}

async fn run_with_cancel(
    mut cmd: tokio::process::Command,
    cancel: &CancellationToken,
    timeout_ms: u64,
    command: &str,
    sandbox: &Sandbox,
    edited_paths: Vec<PathBuf>,
) -> Result<ToolOutput, ToolError> {
    let mut child = cmd
        .spawn()
        .map_err(|e| ToolError::ExecutionFailed(format!("failed to spawn shell command: {e}")))?;

    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();

    let stdout_task = tokio::spawn(async move {
        let mut ring = RingBuffer::new(RING_BUFFER_BYTES);
        if let Some(mut out) = stdout_pipe {
            let mut chunk = [0_u8; 8 * 1024];
            loop {
                match out.read(&mut chunk).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => ring.push(&chunk[..n]),
                }
            }
        }
        ring.snapshot(None)
    });
    let stderr_task = tokio::spawn(async move {
        let mut ring = RingBuffer::new(RING_BUFFER_BYTES);
        if let Some(mut err) = stderr_pipe {
            let mut chunk = [0_u8; 8 * 1024];
            loop {
                match err.read(&mut chunk).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => ring.push(&chunk[..n]),
                }
            }
        }
        ring.snapshot(None)
    });

    let status = tokio::select! {
        biased;
        _ = cancel.cancelled() => {
            let _ = child.start_kill();
            let _ = child.wait().await;
            stdout_task.abort();
            stderr_task.abort();
            let _ = stdout_task.await;
            let _ = stderr_task.await;
            return Err(ToolError::Cancelled);
        }
        res = child.wait() => {
            res.map_err(|e| ToolError::ExecutionFailed(format!("failed waiting on child: {e}")))?
        }
        _ = tokio::time::sleep(Duration::from_millis(timeout_ms)) => {
            let _ = child.start_kill();
            let _ = child.wait().await;
            stdout_task.abort();
            stderr_task.abort();
            let _ = stdout_task.await;
            let _ = stderr_task.await;
            return Err(ToolError::Timeout {
                context: "shell.run".to_owned(),
                limit_ms: timeout_ms,
            });
        }
    };

    let stdout = stdout_task
        .await
        .unwrap_or_else(|_| RingBuffer::new(RING_BUFFER_BYTES).snapshot(None));
    let stderr = stderr_task
        .await
        .unwrap_or_else(|_| RingBuffer::new(RING_BUFFER_BYTES).snapshot(None));

    Ok(format_completed_output(
        command,
        status.code(),
        &stdout,
        &stderr,
        sandbox,
        edited_paths,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::process::ProcessReadTool;
    use tempfile::TempDir;
    use vikram_kernel::{CapabilityLease, KernelStore};
    use vikram_loop::{FileStampTracker, PathLockTable};

    async fn make_ctx(ws: &TempDir) -> ToolContext {
        let store = KernelStore::open_in_memory().await.unwrap();
        let lease =
            CapabilityLease::new_root(0, u64::MAX, None, vec![ws.path().to_path_buf()], false, 2);
        ToolContext {
            session_id: "test-shell".to_owned(),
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

    fn parse_json(out: &ToolOutput) -> Value {
        assert!(!out.is_error, "unexpected error output: {}", out.text);
        serde_json::from_str(&out.text).expect("expected valid JSON output")
    }

    #[tokio::test]
    async fn strict_forced_passthrough_refuses_and_does_not_run() {
        use vikram_sandbox::SandboxMechanism;
        let ws = TempDir::new().unwrap();
        let ctx = make_ctx(&ws).await;
        let marker = ws.path().join("ran.txt");
        let shell = ShellRunTool::new(SandboxProfile::Strict).with_forced_sandbox_for_test(
            Sandbox::forced_for_test(
                SandboxProfile::Strict,
                SandboxMechanism::PassThrough,
                Some("no bwrap".to_owned()),
            ),
        );
        let err = shell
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

    #[tokio::test]
    async fn fast_command_completes_normally_and_cleans_up_process_manager() {
        let ws = TempDir::new().unwrap();
        let ctx = make_ctx(&ws).await;
        let proc_mgr = Arc::new(ProcessManager::new(SandboxProfile::Off));
        let shell = ShellRunTool::with_process_manager(SandboxProfile::Off, Arc::clone(&proc_mgr))
            .with_auto_background_ms(5_000);

        let ok_out = shell
            .execute(json!({ "command": "echo fast-ok" }), ctx.clone())
            .await
            .unwrap();
        assert!(!ok_out.is_error);
        assert!(ok_out.text.contains("fast-ok"));
        assert!(proc_mgr.list_process_summaries().await.is_empty());

        let mut approved_ctx = ctx;
        approved_ctx.pre_approved = true;
        let err_out = shell
            .execute(
                json!({ "command": "echo fail-msg >&2; exit 2" }),
                approved_ctx,
            )
            .await
            .unwrap();
        assert!(err_out.is_error);
        assert!(err_out.text.contains("exit code 2"));
        assert!(err_out.text.contains("fail-msg"));
        assert!(proc_mgr.list_process_summaries().await.is_empty());

        proc_mgr.kill_all().await;
    }

    #[tokio::test]
    async fn run_in_background_immediately_returns_process_id() {
        let ws = TempDir::new().unwrap();
        let ctx = make_ctx(&ws).await;
        let proc_mgr = Arc::new(ProcessManager::new(SandboxProfile::Off));
        let shell = ShellRunTool::with_process_manager(SandboxProfile::Off, Arc::clone(&proc_mgr));

        let out = shell
            .execute(
                json!({ "command": "sleep 5", "run_in_background": true }),
                ctx,
            )
            .await
            .unwrap();
        let payload = parse_json(&out);
        assert_eq!(payload["backgrounded"], true);
        assert_eq!(payload["reason"], "requested_background");
        assert_eq!(payload["command"], "sleep 5");
        let proc_id = payload["process_id"].as_str().unwrap().to_owned();
        assert!(proc_id.starts_with("proc-"));

        let summaries = proc_mgr.list_process_summaries().await;
        assert_eq!(summaries.len(), 1);
        assert_eq!(summaries[0].0, proc_id);
        assert_eq!(summaries[0].1, "sleep 5");
        assert!(summaries[0].2);
        assert_eq!(summaries[0].3, None);

        proc_mgr.kill_all().await;
    }

    #[tokio::test]
    async fn long_command_auto_backgrounds_after_threshold_and_continues_running() {
        let ws = TempDir::new().unwrap();
        let ctx = make_ctx(&ws).await;
        let proc_mgr = Arc::new(ProcessManager::new(SandboxProfile::Off));
        let shell = ShellRunTool::with_process_manager(SandboxProfile::Off, Arc::clone(&proc_mgr))
            .with_auto_background_ms(100);

        let out = shell
            .execute(
                json!({ "command": "echo auto-started; sleep 5", "timeout_ms": 1_000 }),
                ctx,
            )
            .await
            .unwrap();
        let payload = parse_json(&out);
        assert_eq!(payload["backgrounded"], true);
        assert_eq!(payload["reason"], "auto_background");
        assert_eq!(payload["after_ms"], 100);
        assert_eq!(payload["command"], "echo auto-started; sleep 5");
        let proc_id = payload["process_id"].as_str().unwrap().to_owned();
        assert!(proc_id.starts_with("proc-"));

        let summaries = proc_mgr.list_process_summaries().await;
        assert_eq!(summaries.len(), 1);
        assert_eq!(summaries[0].0, proc_id);
        assert!(summaries[0].2);

        proc_mgr.kill_all().await;
    }

    #[tokio::test]
    async fn foreground_stdout_and_stderr_are_bounded_with_truncation_markers() {
        let ws = TempDir::new().unwrap();
        let mut ctx = make_ctx(&ws).await;
        ctx.pre_approved = true;
        let shell = ShellRunTool::new(SandboxProfile::Off);

        let out = shell
            .execute(
                json!({
                    "command": "yes x | head -c 200000; yes x | head -c 200000 >&2"
                }),
                ctx,
            )
            .await
            .unwrap();

        assert!(!out.is_error);
        assert!(out.text.contains(
            "[truncated: stdout exceeded 131072 bytes; kept newest 131072 of 200000 bytes]"
        ));
        assert!(out.text.contains(
            "[truncated: stderr exceeded 131072 bytes; kept newest 131072 of 200000 bytes]"
        ));
        assert!(
            out.text.len() <= (2 * 131_072) + 1_024,
            "foreground output was not bounded: {} bytes",
            out.text.len()
        );
    }

    #[tokio::test]
    async fn foreground_timeout_kills_standalone_command_before_side_effect_completes() {
        let ws = TempDir::new().unwrap();
        let mut ctx = make_ctx(&ws).await;
        ctx.pre_approved = true;
        let marker = ws.path().join("standalone-completed.txt");
        let shell = ShellRunTool::new(SandboxProfile::Off);

        let err = shell
            .execute(
                json!({
                    "command": format!("sleep 0.5; printf done > {}", marker.display()),
                    "timeout_ms": 100
                }),
                ctx,
            )
            .await
            .expect_err("slow foreground command should time out");
        assert!(
            matches!(
                err,
                ToolError::Timeout { ref context, limit_ms: 100 }
                    if context == "shell.run"
            ),
            "{err:?}"
        );

        tokio::time::sleep(Duration::from_millis(750)).await;
        assert!(
            !marker.exists(),
            "timed-out command must be killed before its side effect completes"
        );
    }

    #[tokio::test]
    async fn foreground_timeout_kills_managed_command_before_side_effect_completes() {
        let ws = TempDir::new().unwrap();
        let mut ctx = make_ctx(&ws).await;
        ctx.pre_approved = true;
        let marker = ws.path().join("managed-completed.txt");
        let proc_mgr = Arc::new(ProcessManager::new(SandboxProfile::Off));
        let shell = ShellRunTool::with_process_manager(SandboxProfile::Off, Arc::clone(&proc_mgr))
            .with_auto_background_ms(5_000);

        let err = shell
            .execute(
                json!({
                    "command": format!("sleep 0.5; printf done > {}", marker.display()),
                    "timeout_ms": 100
                }),
                ctx,
            )
            .await
            .expect_err("slow managed foreground command should time out");
        assert!(
            matches!(
                err,
                ToolError::Timeout { ref context, limit_ms: 100 }
                    if context == "shell.run"
            ),
            "{err:?}"
        );
        assert!(proc_mgr.list_process_summaries().await.is_empty());

        tokio::time::sleep(Duration::from_millis(750)).await;
        assert!(
            !marker.exists(),
            "timed-out managed command must be killed before its side effect completes"
        );
    }

    #[tokio::test]
    async fn configured_default_foreground_timeout_is_enforced() {
        let ws = TempDir::new().unwrap();
        let ctx = make_ctx(&ws).await;
        let shell = ShellRunTool::new(SandboxProfile::Off).with_default_timeout_ms(100);

        let err = shell
            .execute(json!({ "command": "sleep 5" }), ctx)
            .await
            .expect_err("configured default foreground timeout should be enforced");
        assert!(
            matches!(
                err,
                ToolError::Timeout { ref context, limit_ms: 100 }
                    if context == "shell.run"
            ),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn foreground_timeout_rejects_zero_and_values_above_the_cap() {
        let ws = TempDir::new().unwrap();
        let ctx = make_ctx(&ws).await;
        let shell = ShellRunTool::new(SandboxProfile::Off);

        for timeout_ms in [0, 300_001] {
            let err = shell
                .execute(
                    json!({ "command": "echo invalid-timeout", "timeout_ms": timeout_ms }),
                    ctx.clone(),
                )
                .await
                .expect_err("invalid foreground timeout should be rejected");
            assert!(
                matches!(err, ToolError::InvalidArguments(ref message) if message.contains("timeout_ms")),
                "{err:?}"
            );
        }
    }

    #[tokio::test]
    async fn fast_foreground_command_keeps_unchanged_output_and_success_status() {
        let ws = TempDir::new().unwrap();
        let ctx = make_ctx(&ws).await;
        let shell = ShellRunTool::new(SandboxProfile::Off);

        let out = shell
            .execute(
                json!({ "command": "printf fast-ok", "timeout_ms": 1_000 }),
                ctx,
            )
            .await
            .unwrap();
        assert_eq!(out.text, "fast-ok");
        assert!(!out.is_error);
    }

    #[tokio::test]
    async fn managed_foreground_stdout_is_bounded_with_truncation_marker() {
        let ws = TempDir::new().unwrap();
        let mut ctx = make_ctx(&ws).await;
        ctx.pre_approved = true;
        let proc_mgr = Arc::new(ProcessManager::new(SandboxProfile::Off));
        let shell = ShellRunTool::with_process_manager(SandboxProfile::Off, Arc::clone(&proc_mgr))
            .with_auto_background_ms(5_000);

        let out = shell
            .execute(
                json!({
                    "command": "yes x | head -c 200000",
                    "timeout_ms": 2_000
                }),
                ctx,
            )
            .await
            .unwrap();

        assert!(!out.is_error);
        assert!(out.text.contains(
            "[truncated: stdout exceeded 131072 bytes; kept newest 131072 of 200000 bytes]"
        ));
        assert!(out.text.len() <= 131_072 + 1_024);
        assert!(proc_mgr.list_process_summaries().await.is_empty());
    }

    #[tokio::test]
    async fn manual_background_notification_detaches_running_shell_command_with_partial_output() {
        let ws = TempDir::new().unwrap();
        let ctx = make_ctx(&ws).await;
        let proc_mgr = Arc::new(ProcessManager::new(SandboxProfile::Off));
        let shell = ShellRunTool::with_process_manager(SandboxProfile::Off, Arc::clone(&proc_mgr))
            .with_auto_background_ms(10_000);
        let read = ProcessReadTool::new(Arc::clone(&proc_mgr));

        let ctx_run = ctx.clone();
        let handle = tokio::spawn(async move {
            shell
                .execute(
                    json!({ "command": "echo partial-before-bg; sleep 5" }),
                    ctx_run,
                )
                .await
        });

        // Wait deterministically until the running command has emitted its initial output.
        let mut saw_partial = false;
        for _ in 0..50 {
            let summaries = proc_mgr.list_process_summaries().await;
            if let Some((proc_id, _, true, _)) = summaries.first() {
                let out = read
                    .execute(json!({ "id": proc_id, "stream": "stdout" }), ctx.clone())
                    .await
                    .unwrap();
                let parsed = parse_json(&out);
                if parsed["stdout"]["text"]
                    .as_str()
                    .unwrap_or_default()
                    .contains("partial-before-bg")
                {
                    saw_partial = true;
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(
            saw_partial,
            "expected partial stdout before manual background"
        );

        proc_mgr.request_background_active();

        let out = handle.await.unwrap().unwrap();
        let payload = parse_json(&out);
        assert_eq!(payload["backgrounded"], true);
        assert_eq!(payload["reason"], "manual_background");
        assert!(
            payload["stdout_so_far"]
                .as_str()
                .unwrap()
                .contains("partial-before-bg")
        );
        let proc_id = payload["process_id"].as_str().unwrap().to_owned();

        let summaries = proc_mgr.list_process_summaries().await;
        assert_eq!(summaries.len(), 1);
        assert_eq!(summaries[0].0, proc_id);
        assert!(summaries[0].2);

        proc_mgr.kill_all().await;
    }
}
