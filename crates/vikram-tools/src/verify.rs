//! Project verification tool (`verify.run`) with stack auto-detection,
//! AST-gated custom commands, sandbox execution, and change/substring expectations.

use crate::bash_ast::{self, BashVerdict, is_protected_path};
use crate::fs::resolve_workspace_path;
use async_trait::async_trait;
use ignore::WalkBuilder;
use serde_json::{Value, json};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio_util::sync::CancellationToken;
use vikram_loop::{Tool, ToolContext, ToolEffectClass, ToolError, ToolOutput};
use vikram_sandbox::{Sandbox, SandboxProfile};

const DEFAULT_TIMEOUT_MS: u64 = 300_000;
const MIN_TIMEOUT_MS: u64 = 1_000;
const MAX_TIMEOUT_MS: u64 = 600_000;
const MAX_STREAM_BYTES: usize = 32 * 1024;
const GIT_STATUS_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_EXPECT_FILES: usize = 1_000;
const MAX_EXPECT_FILE_BYTES: u64 = 2 * 1024 * 1024;

/// Detected project build/test stack.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DetectedStack {
    pub stack: &'static str,
    pub command: &'static str,
}

/// Auto-detects the verification stack and default command in `workspace_root`.
pub fn detect_stack(workspace_root: &Path) -> Option<DetectedStack> {
    if workspace_root.join("Cargo.toml").is_file() {
        return Some(DetectedStack {
            stack: "rust",
            command: "cargo check --all-targets && cargo test",
        });
    }
    if workspace_root.join("package.json").is_file() {
        return Some(DetectedStack {
            stack: "node",
            command: "npm test",
        });
    }
    if workspace_root.join("pyproject.toml").is_file()
        || workspace_root.join("pytest.ini").is_file()
    {
        return Some(DetectedStack {
            stack: "python",
            command: "pytest",
        });
    }
    if workspace_root.join("go.mod").is_file() {
        return Some(DetectedStack {
            stack: "go",
            command: "go test ./...",
        });
    }
    None
}

/// Runs auto-detected or AST-validated verification commands in the workspace sandbox (`verify.run`).
#[derive(Debug, Clone, Copy)]
pub struct VerifyRunTool {
    sandbox_profile: SandboxProfile,
}

impl Default for VerifyRunTool {
    fn default() -> Self {
        Self::new(SandboxProfile::Strict)
    }
}

impl VerifyRunTool {
    /// Creates a [`VerifyRunTool`] enforcing `sandbox_profile`.
    pub fn new(sandbox_profile: SandboxProfile) -> Self {
        Self { sandbox_profile }
    }
}

#[async_trait]
impl Tool for VerifyRunTool {
    fn name(&self) -> &str {
        "verify.run"
    }

    fn description(&self) -> &str {
        "Auto-detect project stack (Rust, Node, Python, Go) or run an AST-verified command inside the sandbox, checking optional expected_changes paths and literal expect substrings. Run before claiming code changes are done or passing; done means this command ran, exited 0, and you read its output. Skip only for read-only or non-code tasks."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "command": {
                    "type": "string",
                    "description": "Optional verification command override (validated with bash AST)"
                },
                "expected_changes": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Optional workspace-relative paths expected to appear in git status or exist in the workspace"
                },
                "expect": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Optional literal case-sensitive substrings verified across expected_changes or workspace files"
                },
                "timeout_ms": {
                    "type": "integer",
                    "minimum": 1000,
                    "maximum": 600000,
                    "description": "Optional verification command timeout in milliseconds (default 300000)"
                }
            }
        })
    }

    fn effect_class(&self, _input: &Value) -> ToolEffectClass {
        ToolEffectClass::Mutating
    }

    fn conflict_key(&self, _input: &Value) -> Option<String> {
        None
    }

    async fn execute(&self, input: Value, ctx: ToolContext) -> Result<ToolOutput, ToolError> {
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }

        let ws_root = std::fs::canonicalize(&ctx.workspace_root)
            .unwrap_or_else(|_| ctx.workspace_root.clone());

        let expected_changes = parse_string_array(&input, "expected_changes")?;
        let expect_patterns = parse_string_array(&input, "expect")?;
        for pat in &expect_patterns {
            if pat.is_empty() {
                return Err(ToolError::InvalidArguments(
                    "`expect` patterns must be non-empty strings".to_owned(),
                ));
            }
        }

        let mut resolved_expected: Vec<(String, PathBuf)> =
            Vec::with_capacity(expected_changes.len());
        for raw_rel in &expected_changes {
            let resolved = resolve_workspace_path(raw_rel, &ws_root)?;
            let rel = resolved
                .strip_prefix(&ws_root)
                .unwrap_or(&resolved)
                .to_string_lossy()
                .replace('\\', "/");
            resolved_expected.push((rel, resolved));
        }

        let timeout_ms = match input.get("timeout_ms") {
            None | Some(Value::Null) => DEFAULT_TIMEOUT_MS,
            Some(v) => {
                let n = v.as_u64().ok_or_else(|| {
                    ToolError::InvalidArguments(
                        "field `timeout_ms` must be a positive integer".to_owned(),
                    )
                })?;
                n.clamp(MIN_TIMEOUT_MS, MAX_TIMEOUT_MS)
            }
        };

        let custom_command = match input.get("command") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => {
                let trimmed = s.trim();
                if trimmed.is_empty() {
                    return Err(ToolError::InvalidArguments(
                        "field `command` must not be empty when provided".to_owned(),
                    ));
                }
                Some(trimmed.to_owned())
            }
            Some(_) => {
                return Err(ToolError::InvalidArguments(
                    "field `command` must be a string".to_owned(),
                ));
            }
        };

        let (stack, command, is_auto_stack) = match custom_command {
            Some(cmd) => {
                match bash_ast::analyze_command(&cmd, &ws_root, &ctx.lease) {
                    BashVerdict::ReadOnly | BashVerdict::WorkspaceMutation { .. } => {}
                    BashVerdict::Deny { reason } => {
                        return Err(ToolError::CapabilityDenied(reason));
                    }
                    BashVerdict::RequireApproval { reason } => {
                        if !ctx.pre_approved {
                            return Err(ToolError::ApprovalRequired {
                                preview: format!("verify.run: {cmd} ({reason})"),
                            });
                        }
                    }
                }
                let stack_name = detect_stack(&ws_root).map(|s| s.stack).unwrap_or("custom");
                (stack_name, cmd, false)
            }
            None => {
                let detected = detect_stack(&ws_root).ok_or_else(|| {
                    ToolError::ExecutionFailed(
                        "no project stack detected in workspace (checked Cargo.toml, package.json, pyproject.toml, pytest.ini, go.mod) and no `command` was provided".to_owned(),
                    )
                })?;
                (detected.stack, detected.command.to_owned(), true)
            }
        };

        let sandbox =
            Sandbox::detect_with_profile(self.sandbox_profile, ctx.lease.allow_network, Vec::new());
        let run_res = run_sandboxed_command(
            &command,
            &ws_root,
            &sandbox,
            Duration::from_millis(timeout_ms),
            &ctx.cancel,
        )
        .await?;

        let expected_changes_ok =
            check_expected_changes(&ws_root, &resolved_expected, &sandbox, &ctx.cancel).await?;

        let missing_expectations =
            check_expect_substrings(&ws_root, &resolved_expected, &expect_patterns, &ctx.cancel)
                .await?;

        let ok = run_res.success && expected_changes_ok && missing_expectations.is_empty();
        let verified_pass = ok
            && (is_auto_stack
                || bash_ast::looks_like_passing_test_command(
                    &command,
                    run_res.exit_code.unwrap_or(-1),
                ));

        let payload = json!({
            "stack": stack,
            "command": command,
            "ok": ok,
            "exit_code": run_res.exit_code,
            "stdout": run_res.stdout,
            "stderr": run_res.stderr,
            "expected_changes_ok": expected_changes_ok,
            "missing_expectations": missing_expectations,
        });
        let text = serde_json::to_string_pretty(&payload).unwrap_or_else(|_| payload.to_string());

        if ok {
            Ok(ToolOutput::ok(text).with_verified_pass(verified_pass))
        } else {
            Ok(ToolOutput::error(text).with_verified_pass(false))
        }
    }
}

struct CommandOutcome {
    success: bool,
    exit_code: Option<i32>,
    stdout: String,
    stderr: String,
}

async fn run_sandboxed_command(
    command: &str,
    ws_root: &Path,
    sandbox: &Sandbox,
    timeout: Duration,
    cancel: &CancellationToken,
) -> Result<CommandOutcome, ToolError> {
    let mut std_cmd = std::process::Command::new("sh");
    std_cmd.arg("-c").arg(command);
    std_cmd.current_dir(ws_root);
    sandbox
        .wrap_command_enforced(&mut std_cmd, ws_root)
        .map_err(|e| ToolError::CapabilityDenied(e.to_string()))?;
    sandbox.apply_scrubbed_env(&mut std_cmd, ws_root);

    let mut cmd = Command::from(std_cmd);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let mut child = cmd.spawn().map_err(|err| {
        ToolError::ExecutionFailed(format!("failed spawning verification command: {err}"))
    })?;

    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();

    let stdout_task = tokio::spawn(async move {
        let mut buf = Vec::new();
        if let Some(mut out) = stdout_pipe {
            let _ = out.read_to_end(&mut buf).await;
        }
        buf
    });
    let stderr_task = tokio::spawn(async move {
        let mut buf = Vec::new();
        if let Some(mut err) = stderr_pipe {
            let _ = err.read_to_end(&mut buf).await;
        }
        buf
    });

    let mut timed_out = false;
    let status = tokio::select! {
        biased;
        _ = cancel.cancelled() => {
            let _ = child.start_kill();
            stdout_task.abort();
            stderr_task.abort();
            return Err(ToolError::Cancelled);
        }
        res = tokio::time::timeout(timeout, child.wait()) => {
            match res {
                Ok(Ok(status)) => Some(status),
                Ok(Err(err)) => {
                    stdout_task.abort();
                    stderr_task.abort();
                    return Err(ToolError::ExecutionFailed(format!(
                        "failed waiting on verification command: {err}"
                    )));
                }
                Err(_) => {
                    timed_out = true;
                    let _ = child.start_kill();
                    let _ = child.wait().await;
                    None
                }
            }
        }
    };

    let stdout_bytes = stdout_task.await.unwrap_or_default();
    let stderr_bytes = stderr_task.await.unwrap_or_default();

    let stdout = bound_stream_output(&stdout_bytes, MAX_STREAM_BYTES);
    let mut stderr = bound_stream_output(&stderr_bytes, MAX_STREAM_BYTES);
    if timed_out {
        if !stderr.is_empty() && !stderr.ends_with('\n') {
            stderr.push('\n');
        }
        stderr.push_str(&format!("[timed out after {}ms]", timeout.as_millis()));
    }

    let exit_code = status.and_then(|s| s.code());
    let success = status.is_some_and(|s| s.success()) && !timed_out;

    Ok(CommandOutcome {
        success,
        exit_code,
        stdout,
        stderr,
    })
}

fn bound_stream_output(bytes: &[u8], max_bytes: usize) -> String {
    let text = String::from_utf8_lossy(bytes);
    if text.len() <= max_bytes {
        return text.into_owned();
    }
    let head_len = max_bytes / 4;
    let tail_len = max_bytes.saturating_sub(head_len);

    let mut head_end = head_len.min(text.len());
    while head_end > 0 && !text.is_char_boundary(head_end) {
        head_end -= 1;
    }

    let mut tail_start = text.len().saturating_sub(tail_len);
    while tail_start < text.len() && !text.is_char_boundary(tail_start) {
        tail_start += 1;
    }

    if tail_start <= head_end {
        return text.into_owned();
    }

    let omitted = tail_start - head_end;
    format!(
        "{}\n… [{omitted} bytes truncated] …\n{}",
        &text[..head_end],
        &text[tail_start..]
    )
}

fn parse_string_array(input: &Value, field: &str) -> Result<Vec<String>, ToolError> {
    match input.get(field) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                let s = item.as_str().ok_or_else(|| {
                    ToolError::InvalidArguments(format!("`{field}` elements must be strings"))
                })?;
                out.push(s.to_owned());
            }
            Ok(out)
        }
        Some(_) => Err(ToolError::InvalidArguments(format!(
            "`{field}` must be an array of strings"
        ))),
    }
}

async fn check_expected_changes(
    ws_root: &Path,
    expected: &[(String, PathBuf)],
    sandbox: &Sandbox,
    cancel: &CancellationToken,
) -> Result<bool, ToolError> {
    if expected.is_empty() {
        return Ok(true);
    }

    if let Some(changed_paths) = git_status_porcelain_paths(ws_root, sandbox, cancel).await? {
        for (rel, _) in expected {
            let matched = changed_paths.iter().any(|changed| {
                changed == rel
                    || changed.starts_with(&format!("{rel}/"))
                    || (rel == "." && !changed.is_empty())
            });
            if !matched {
                return Ok(false);
            }
        }
        return Ok(true);
    }

    Ok(expected.iter().all(|(_, abs)| abs.exists()))
}

async fn git_status_porcelain_paths(
    ws_root: &Path,
    sandbox: &Sandbox,
    cancel: &CancellationToken,
) -> Result<Option<HashSet<String>>, ToolError> {
    if cancel.is_cancelled() {
        return Err(ToolError::Cancelled);
    }

    let mut top_std = std::process::Command::new("git");
    top_std
        .args(["rev-parse", "--show-toplevel"])
        .current_dir(ws_root);
    sandbox
        .wrap_command_enforced(&mut top_std, ws_root)
        .map_err(|e| ToolError::CapabilityDenied(e.to_string()))?;
    sandbox.apply_scrubbed_env(&mut top_std, ws_root);
    // Stdio goes on after wrapping: `rewrap` rebuilds the command and stdio has no getter, so a
    // pipe configured first is dropped and the child writes to the runtime's descriptors.
    top_std
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut top_cmd = Command::from(top_std);
    top_cmd.kill_on_drop(true);

    let top_out = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(ToolError::Cancelled),
        res = tokio::time::timeout(GIT_STATUS_TIMEOUT, top_cmd.output()) => match res {
            Ok(Ok(out)) if out.status.success() => out,
            _ => return Ok(None),
        }
    };

    let top_str = String::from_utf8_lossy(&top_out.stdout).trim().to_owned();
    if top_str.is_empty() {
        return Ok(None);
    }
    let top_canon = std::fs::canonicalize(&top_str).unwrap_or_else(|_| PathBuf::from(&top_str));
    let ws_canon = std::fs::canonicalize(ws_root).unwrap_or_else(|_| ws_root.to_path_buf());

    let ws_prefix = if top_canon == ws_canon {
        String::new()
    } else if let Ok(rel) = ws_canon.strip_prefix(&top_canon) {
        // If `ws_root` is inside a gitignored directory (e.g. `target/tmp`), treat it as non-git.
        let mut ign_std = std::process::Command::new("git");
        ign_std
            .args(["check-ignore", "-q", "."])
            .current_dir(ws_root);
        sandbox
            .wrap_command_enforced(&mut ign_std, ws_root)
            .map_err(|e| ToolError::CapabilityDenied(e.to_string()))?;
        sandbox.apply_scrubbed_env(&mut ign_std, ws_root);
        ign_std
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let mut ign_cmd = Command::from(ign_std);
        ign_cmd.kill_on_drop(true);
        let is_ignored = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(ToolError::Cancelled),
            res = tokio::time::timeout(GIT_STATUS_TIMEOUT, ign_cmd.status()) => {
                matches!(res, Ok(Ok(st)) if st.success())
            }
        };
        if is_ignored {
            return Ok(None);
        }
        let s = rel.to_string_lossy().replace('\\', "/");
        if s.is_empty() {
            String::new()
        } else {
            format!("{s}/")
        }
    } else {
        return Ok(None);
    };

    let mut status_std = std::process::Command::new("git");
    status_std
        .args(["status", "--porcelain", "--", "."])
        .current_dir(ws_root);
    sandbox
        .wrap_command_enforced(&mut status_std, ws_root)
        .map_err(|e| ToolError::CapabilityDenied(e.to_string()))?;
    sandbox.apply_scrubbed_env(&mut status_std, ws_root);
    status_std
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut cmd = Command::from(status_std);
    cmd.kill_on_drop(true);

    let output = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(ToolError::Cancelled),
        res = tokio::time::timeout(GIT_STATUS_TIMEOUT, cmd.output()) => match res {
            Ok(Ok(out)) => out,
            Ok(Err(_)) | Err(_) => return Ok(None),
        }
    };

    if !output.status.success() {
        return Ok(None);
    }

    let text = String::from_utf8_lossy(&output.stdout);
    let mut paths = HashSet::new();
    for line in text.lines() {
        if line.len() < 4 {
            continue;
        }
        let raw_path = &line[3..];
        let entry = raw_path
            .rsplit_once(" -> ")
            .map(|(_, new_path)| new_path)
            .unwrap_or(raw_path)
            .trim()
            .trim_matches('"')
            .replace('\\', "/");
        let rel_entry = if ws_prefix.is_empty() {
            entry
        } else if let Some(stripped) = entry.strip_prefix(&ws_prefix) {
            stripped.to_owned()
        } else {
            continue;
        };
        if !rel_entry.is_empty() {
            paths.insert(rel_entry);
        }
    }
    Ok(Some(paths))
}

async fn check_expect_substrings(
    ws_root: &Path,
    resolved_expected: &[(String, PathBuf)],
    patterns: &[String],
    cancel: &CancellationToken,
) -> Result<Vec<String>, ToolError> {
    if patterns.is_empty() {
        return Ok(Vec::new());
    }

    let ws_owned = ws_root.to_path_buf();
    let expected_paths: Vec<PathBuf> = resolved_expected
        .iter()
        .map(|(_, abs)| abs.clone())
        .collect();
    let patterns_owned = patterns.to_vec();
    let cancel_clone = cancel.clone();

    tokio::task::spawn_blocking(move || {
        let files = collect_expect_search_files(&ws_owned, &expected_paths, &cancel_clone)?;
        let mut remaining: Vec<bool> = vec![true; patterns_owned.len()];
        let mut remaining_count = patterns_owned.len();

        for file in files {
            if cancel_clone.is_cancelled() {
                return Err(ToolError::Cancelled);
            }
            if remaining_count == 0 {
                break;
            }
            let Ok(meta) = std::fs::metadata(&file) else {
                continue;
            };
            if !meta.is_file() || meta.len() > MAX_EXPECT_FILE_BYTES {
                continue;
            }
            let Ok(bytes) = std::fs::read(&file) else {
                continue;
            };
            if bytes.contains(&0) {
                continue;
            }
            let text = String::from_utf8_lossy(&bytes);
            for (idx, pat) in patterns_owned.iter().enumerate() {
                if remaining[idx] && text.contains(pat.as_str()) {
                    remaining[idx] = false;
                    remaining_count -= 1;
                }
            }
        }

        let missing = patterns_owned
            .into_iter()
            .zip(remaining)
            .filter_map(|(pat, is_missing)| is_missing.then_some(pat))
            .collect();
        Ok(missing)
    })
    .await
    .map_err(|err| ToolError::ExecutionFailed(format!("expectation check task failed: {err}")))?
}

fn collect_expect_search_files(
    ws_root: &Path,
    expected_paths: &[PathBuf],
    cancel: &CancellationToken,
) -> Result<Vec<PathBuf>, ToolError> {
    let mut files = Vec::new();
    let roots: Vec<PathBuf> = if expected_paths.is_empty() {
        vec![ws_root.to_path_buf()]
    } else {
        expected_paths.to_vec()
    };

    for root in roots {
        if cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        if !root.exists() {
            continue;
        }
        if root.is_file() {
            files.push(root);
            continue;
        }
        let ws_for_filter = ws_root.to_path_buf();
        let walker = WalkBuilder::new(&root)
            .hidden(false)
            .git_ignore(true)
            .filter_entry(move |entry| {
                let name = entry.file_name().to_str().unwrap_or("");
                if name == ".git" || name == "target" || name == "node_modules" {
                    return false;
                }
                let rel = entry
                    .path()
                    .strip_prefix(&ws_for_filter)
                    .unwrap_or(entry.path());
                !is_protected_path(rel)
            })
            .build();

        for entry in walker.flatten() {
            if cancel.is_cancelled() {
                return Err(ToolError::Cancelled);
            }
            if files.len() >= MAX_EXPECT_FILES {
                return Ok(files);
            }
            if entry.file_type().is_some_and(|ft| ft.is_file()) {
                files.push(entry.into_path());
            }
        }
    }

    Ok(files)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use tempfile::TempDir;
    use vikram_kernel::{CapabilityLease, KernelStore};
    use vikram_loop::{FileStampTracker, PathLockTable};

    async fn make_ctx(ws: &TempDir) -> ToolContext {
        let store = KernelStore::open_in_memory().await.unwrap();
        let lease =
            CapabilityLease::new_root(0, u64::MAX, None, vec![ws.path().to_path_buf()], false, 2);
        ToolContext {
            session_id: "test-verify".to_owned(),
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

    #[tokio::test]
    async fn run_sandboxed_command_refuses_unenforced_strict_sandbox() {
        use vikram_sandbox::{SandboxMechanism, SandboxProfile};
        let ws = TempDir::new().unwrap();
        let sandbox = Sandbox::forced_for_test(
            SandboxProfile::Strict,
            SandboxMechanism::PassThrough,
            Some("no bwrap".to_owned()),
        );
        let marker = ws.path().join("ran.txt");
        let result = run_sandboxed_command(
            &format!("touch {}", marker.display()),
            ws.path(),
            &sandbox,
            Duration::from_secs(5),
            &CancellationToken::new(),
        )
        .await;
        let err = match result {
            Ok(_) => panic!("unenforced Strict must refuse"),
            Err(err) => err,
        };
        assert!(
            matches!(err, ToolError::CapabilityDenied(ref r) if r.contains("not enforced")),
            "{err:?}"
        );
        assert!(!marker.exists(), "refused command must not have run");
    }

    #[test]
    fn stack_detection_covers_rust_node_python_and_go() {
        let empty = TempDir::new().unwrap();
        assert_eq!(detect_stack(empty.path()), None);

        let rust_dir = TempDir::new().unwrap();
        std::fs::write(
            rust_dir.path().join("Cargo.toml"),
            "[package]\nname = \"x\"\n",
        )
        .unwrap();
        let rust = detect_stack(rust_dir.path()).unwrap();
        assert_eq!(rust.stack, "rust");
        assert_eq!(rust.command, "cargo check --all-targets && cargo test");

        let node_dir = TempDir::new().unwrap();
        std::fs::write(node_dir.path().join("package.json"), "{}").unwrap();
        let node = detect_stack(node_dir.path()).unwrap();
        assert_eq!(node.stack, "node");
        assert_eq!(node.command, "npm test");

        let py_dir = TempDir::new().unwrap();
        std::fs::write(py_dir.path().join("pyproject.toml"), "[project]\n").unwrap();
        let py = detect_stack(py_dir.path()).unwrap();
        assert_eq!(py.stack, "python");
        assert_eq!(py.command, "pytest");

        let pytest_dir = TempDir::new().unwrap();
        std::fs::write(pytest_dir.path().join("pytest.ini"), "[pytest]\n").unwrap();
        assert_eq!(detect_stack(pytest_dir.path()).unwrap().stack, "python");

        let go_dir = TempDir::new().unwrap();
        std::fs::write(go_dir.path().join("go.mod"), "module example.com/app\n").unwrap();
        let go = detect_stack(go_dir.path()).unwrap();
        assert_eq!(go.stack, "go");
        assert_eq!(go.command, "go test ./...");
    }

    #[tokio::test]
    async fn verify_run_executes_command_and_checks_expect_substrings() {
        let ws = TempDir::new().unwrap();
        std::fs::write(
            ws.path().join("lib.rs"),
            "pub fn target_marker() -> i32 { 42 }\n",
        )
        .unwrap();

        let ctx = make_ctx(&ws).await;
        let tool = VerifyRunTool::new(SandboxProfile::Off);
        assert_eq!(tool.effect_class(&json!({})), ToolEffectClass::Mutating);

        let pass_out = tool
            .execute(
                json!({
                    "command": "echo verify-pass",
                    "expected_changes": ["lib.rs"],
                    "expect": ["fn target_marker()"]
                }),
                ctx.clone(),
            )
            .await
            .unwrap();
        assert!(!pass_out.is_error, "{}", pass_out.text);
        let pass_json: Value = serde_json::from_str(&pass_out.text).unwrap();
        assert_eq!(pass_json["ok"], true);
        assert_eq!(pass_json["exit_code"], 0);
        assert!(
            pass_json["stdout"]
                .as_str()
                .unwrap()
                .contains("verify-pass")
        );
        assert_eq!(pass_json["expected_changes_ok"], true);
        assert_eq!(pass_json["missing_expectations"], json!([]));

        let fail_out = tool
            .execute(
                json!({
                    "command": "echo verify-pass",
                    "expect": ["fn target_marker()", "MISSING_SYMBOL"]
                }),
                ctx.clone(),
            )
            .await
            .unwrap();
        assert!(fail_out.is_error, "{}", fail_out.text);
        let fail_json: Value = serde_json::from_str(&fail_out.text).unwrap();
        assert_eq!(fail_json["ok"], false);
        assert_eq!(fail_json["missing_expectations"], json!(["MISSING_SYMBOL"]));

        let denied = tool
            .execute(json!({ "command": "sudo echo nope" }), ctx)
            .await
            .unwrap_err();
        assert!(
            matches!(denied, ToolError::CapabilityDenied(_)),
            "expected CapabilityDenied, got {denied:?}"
        );
    }

    #[tokio::test]
    async fn core_registration_includes_all_five_new_tools() {
        let registry = vikram_loop::ToolRegistry::with_builtins();
        crate::register_core_tools(&registry, false, SandboxProfile::Off);
        for name in [
            "doc.read",
            "media.play",
            "media.stop",
            "media.status",
            "verify.run",
        ] {
            assert!(
                registry.get(name).is_some(),
                "expected core tool `{name}` to be registered"
            );
        }
    }
}
