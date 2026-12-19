//! Workspace-contained Git tools (`git.status`, `git.diff`, `git.log`,
//! `git.branch`, `git.commit`, `git.checkout`).

use crate::fs::{check_lease_write, resolve_workspace_path};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;
use tokio::process::Command;
use vikram_loop::{Tool, ToolContext, ToolEffectClass, ToolError, ToolOutput};
use vikram_sandbox::{Sandbox, SandboxProfile};

const GIT_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_DIFF_BYTES: usize = 32 * 1024;

async fn run_git_cmd(mut cmd: Command, ctx: &ToolContext) -> Result<String, ToolError> {
    if ctx.cancel.is_cancelled() {
        return Err(ToolError::Cancelled);
    }

    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let fut = tokio::time::timeout(GIT_TIMEOUT, cmd.output());
    let output = tokio::select! {
        biased;
        _ = ctx.cancel.cancelled() => return Err(ToolError::Cancelled),
        res = fut => match res {
            Ok(Ok(out)) => out,
            Ok(Err(err)) => {
                return Err(ToolError::ExecutionFailed(format!("failed running git: {err}")));
            }
            Err(_) => {
                return Err(ToolError::ExecutionFailed("git command timed out".to_owned()));
            }
        }
    };

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        return Err(ToolError::ExecutionFailed(if stderr.is_empty() {
            format!("git exited with status {}", output.status)
        } else {
            stderr
        }));
    }

    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Spawns git through the confinement gate. This is the only way a git tool may run git:
/// `wrap_command_enforced` fails closed, so a gated call can never silently degrade to a
/// host-run process (and git hooks/checkouts write files).
async fn run_git(
    workspace_root: &Path,
    args: &[&str],
    sandbox_profile: SandboxProfile,
    ctx: &ToolContext,
) -> Result<String, ToolError> {
    let ws_canon =
        std::fs::canonicalize(workspace_root).unwrap_or_else(|_| workspace_root.to_path_buf());
    let sandbox = Sandbox::detect_with_profile(sandbox_profile, false, Vec::new());
    let mut std_cmd = std::process::Command::new("git");
    std_cmd.args(args).current_dir(&ws_canon);
    sandbox
        .wrap_command_enforced(&mut std_cmd, &ws_canon)
        .map_err(|e| ToolError::CapabilityDenied(e.to_string()))?;
    sandbox.apply_scrubbed_env(&mut std_cmd, &ws_canon);
    run_git_cmd(Command::from(std_cmd), ctx).await
}

fn validate_rel_git_path(raw: &str, workspace_root: &Path) -> Result<String, ToolError> {
    let resolved = resolve_workspace_path(raw, workspace_root)?;
    let ws_canon =
        std::fs::canonicalize(workspace_root).unwrap_or_else(|_| workspace_root.to_path_buf());
    let rel = resolved.strip_prefix(&ws_canon).unwrap_or(&resolved);
    let s = rel.to_string_lossy().into_owned();
    if s.is_empty() {
        Ok(".".to_owned())
    } else {
        Ok(s)
    }
}

fn clip_utf8(s: &str, max_bytes: usize) -> (&str, bool) {
    if s.len() <= max_bytes {
        return (s, false);
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    (&s[..end], true)
}

/// Parses `git status --porcelain=v2 --branch` output into structured JSON.
pub fn parse_git_status_v2(raw: &str) -> Value {
    let mut branch: Option<String> = None;
    let mut upstream: Option<String> = None;
    let mut ahead: u64 = 0;
    let mut behind: u64 = 0;
    let mut staged: Vec<Value> = Vec::new();
    let mut unstaged: Vec<Value> = Vec::new();
    let mut untracked: Vec<String> = Vec::new();

    for line in raw.lines() {
        if let Some(rest) = line.strip_prefix("# branch.head ") {
            branch = Some(rest.trim().to_owned());
        } else if let Some(rest) = line.strip_prefix("# branch.upstream ") {
            upstream = Some(rest.trim().to_owned());
        } else if let Some(rest) = line.strip_prefix("# branch.ab ") {
            for part in rest.split_whitespace() {
                if let Some(n) = part.strip_prefix('+') {
                    ahead = n.parse().unwrap_or(0);
                } else if let Some(n) = part.strip_prefix('-') {
                    behind = n.parse().unwrap_or(0);
                }
            }
        } else if let Some(path) = line.strip_prefix("? ") {
            untracked.push(path.to_owned());
        } else if line.starts_with("1 ") || line.starts_with("2 ") {
            let parts: Vec<&str> = line.splitn(9, ' ').collect();
            if parts.len() >= 9 {
                let xy = parts[1];
                let mut chars = xy.chars();
                let x = chars.next().unwrap_or('.');
                let y = chars.next().unwrap_or('.');
                let path_part = if line.starts_with("2 ") {
                    // Rename entry has "<sep>" or "<score> <new>\t<orig>" in parts[8..]
                    let tail = parts[8];
                    let after_score = tail.split_once(' ').map(|(_, r)| r).unwrap_or(tail);
                    after_score
                        .split('\t')
                        .next()
                        .unwrap_or(after_score)
                        .to_owned()
                } else {
                    parts[8].to_owned()
                };
                if x != '.' {
                    staged.push(json!({ "status": x.to_string(), "path": path_part }));
                }
                if y != '.' {
                    unstaged.push(json!({ "status": y.to_string(), "path": path_part }));
                }
            }
        } else if line.starts_with("u ") {
            let parts: Vec<&str> = line.splitn(11, ' ').collect();
            if parts.len() >= 11 {
                unstaged.push(json!({ "status": "U", "path": parts[10] }));
            }
        }
    }

    let clean = staged.is_empty() && unstaged.is_empty() && untracked.is_empty();
    json!({
        "branch": branch,
        "upstream": upstream,
        "ahead": ahead,
        "behind": behind,
        "clean": clean,
        "staged": staged,
        "unstaged": unstaged,
        "untracked": untracked,
    })
}

/// Reports branch, ahead/behind counts, staged, unstaged, and untracked files (`git.status`).
#[derive(Debug, Clone, Copy)]
pub struct GitStatusTool {
    sandbox_profile: SandboxProfile,
}

impl Default for GitStatusTool {
    fn default() -> Self {
        Self::new(SandboxProfile::Strict)
    }
}

impl GitStatusTool {
    /// Creates a `git.status` tool executing under `sandbox_profile`.
    pub fn new(sandbox_profile: SandboxProfile) -> Self {
        Self { sandbox_profile }
    }
}

#[async_trait]
impl Tool for GitStatusTool {
    fn name(&self) -> &str {
        "git.status"
    }

    fn description(&self) -> &str {
        "Report the workspace repository's branch, upstream, ahead/behind counts, and staged, unstaged, and untracked paths as JSON (`clean` true when all are empty). Use before committing or switching branches to see what changed; use git.diff to read the changes themselves and git.log for recent history."
    }

    fn input_schema(&self) -> Value {
        json!({ "type": "object", "properties": {} })
    }

    fn effect_class(&self, _input: &Value) -> ToolEffectClass {
        ToolEffectClass::PureRead
    }

    fn conflict_key(&self, _input: &Value) -> Option<String> {
        None
    }

    async fn execute(&self, _input: Value, ctx: ToolContext) -> Result<ToolOutput, ToolError> {
        let out = run_git(
            &ctx.workspace_root,
            &["status", "--porcelain=v2", "--branch"],
            self.sandbox_profile,
            &ctx,
        )
        .await?;
        let parsed = parse_git_status_v2(&out);
        Ok(ToolOutput::ok(
            serde_json::to_string_pretty(&parsed).unwrap_or_else(|_| parsed.to_string()),
        ))
    }
}

/// Inspects staged or working-tree git diffs inside the workspace (`git.diff`).
#[derive(Debug, Clone, Copy)]
pub struct GitDiffTool {
    sandbox_profile: SandboxProfile,
}

impl Default for GitDiffTool {
    fn default() -> Self {
        Self::new(SandboxProfile::Strict)
    }
}

impl GitDiffTool {
    /// Creates a `git.diff` tool executing under `sandbox_profile`.
    pub fn new(sandbox_profile: SandboxProfile) -> Self {
        Self { sandbox_profile }
    }
}

#[async_trait]
impl Tool for GitDiffTool {
    fn name(&self) -> &str {
        "git.diff"
    }

    fn description(&self) -> &str {
        "Show the working-tree diff (or the staged diff with staged: true), optionally filtered by workspace path and context_lines, with stat_only for a summary; output is clipped at 32 KiB. Use to review changes before committing or to explain a change; use git.status for the list of changed paths and fs.read for a file's full content."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "staged": { "type": "boolean", "default": false, "description": "Diff staged changes (--cached)" },
                "path": { "type": "string", "description": "Optional workspace path to filter diff" },
                "stat_only": { "type": "boolean", "default": false, "description": "Return diffstat summary only" },
                "context_lines": { "type": "integer", "minimum": 0, "maximum": 10, "default": 3 }
            }
        })
    }

    fn effect_class(&self, _input: &Value) -> ToolEffectClass {
        ToolEffectClass::PureRead
    }

    fn conflict_key(&self, _input: &Value) -> Option<String> {
        None
    }

    async fn execute(&self, input: Value, ctx: ToolContext) -> Result<ToolOutput, ToolError> {
        let staged = input
            .get("staged")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let stat_only = input
            .get("stat_only")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let context_lines = input
            .get("context_lines")
            .and_then(Value::as_u64)
            .map(|n| n.min(10))
            .unwrap_or(3);
        let path_arg = input
            .get("path")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|p| validate_rel_git_path(p, &ctx.workspace_root))
            .transpose()?;

        let ctx_flag = format!("-U{context_lines}");
        let mut args: Vec<&str> = vec!["diff", "--no-color", &ctx_flag];
        if staged {
            args.push("--cached");
        }
        if stat_only {
            args.push("--stat");
        }
        if let Some(ref rel) = path_arg {
            args.push("--");
            args.push(rel.as_str());
        }

        let raw = run_git(&ctx.workspace_root, &args, self.sandbox_profile, &ctx).await?;
        let (clipped, truncated) = clip_utf8(&raw, MAX_DIFF_BYTES);
        let mut out = if clipped.is_empty() {
            "(no diff)".to_owned()
        } else {
            clipped.to_owned()
        };
        if truncated {
            out.push_str("\n...[diff truncated at 32 KiB]");
        }
        Ok(ToolOutput::ok(out))
    }
}

/// Reads recent commit history inside the workspace (`git.log`).
#[derive(Debug, Clone, Copy)]
pub struct GitLogTool {
    sandbox_profile: SandboxProfile,
}

impl Default for GitLogTool {
    fn default() -> Self {
        Self::new(SandboxProfile::Strict)
    }
}

impl GitLogTool {
    /// Creates a `git.log` tool executing under `sandbox_profile`.
    pub fn new(sandbox_profile: SandboxProfile) -> Self {
        Self { sandbox_profile }
    }
}

#[async_trait]
impl Tool for GitLogTool {
    fn name(&self) -> &str {
        "git.log"
    }

    fn description(&self) -> &str {
        "Read recent commits as JSON (hash, short_hash, author, ISO date, subject), 10 by default and optionally scoped to a workspace path. Use to match commit style or check whether a change is already committed; use git.status and git.diff for uncommitted work."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "limit": { "type": "integer", "minimum": 1, "maximum": 50, "default": 10 },
                "path": { "type": "string", "description": "Optional workspace path to filter commits" }
            }
        })
    }

    fn effect_class(&self, _input: &Value) -> ToolEffectClass {
        ToolEffectClass::PureRead
    }

    fn conflict_key(&self, _input: &Value) -> Option<String> {
        None
    }

    async fn execute(&self, input: Value, ctx: ToolContext) -> Result<ToolOutput, ToolError> {
        let limit = input
            .get("limit")
            .and_then(Value::as_u64)
            .map(|n| n.clamp(1, 50))
            .unwrap_or(10);
        let path_arg = input
            .get("path")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|p| validate_rel_git_path(p, &ctx.workspace_root))
            .transpose()?;

        let limit_str = limit.to_string();
        let mut args: Vec<&str> = vec![
            "log",
            "-n",
            &limit_str,
            "--pretty=format:%H%x1f%h%x1f%an%x1f%aI%x1f%s",
        ];
        if let Some(ref rel) = path_arg {
            args.push("--");
            args.push(rel.as_str());
        }

        let raw = run_git(&ctx.workspace_root, &args, self.sandbox_profile, &ctx).await?;
        let commits: Vec<Value> = raw
            .lines()
            .filter(|line| !line.trim().is_empty())
            .filter_map(|line| {
                let mut cols = line.splitn(5, '\x1f');
                Some(json!({
                    "hash": cols.next()?,
                    "short_hash": cols.next()?,
                    "author": cols.next()?,
                    "date": cols.next()?,
                    "subject": cols.next()?,
                }))
            })
            .collect();

        let out = json!({ "commits": commits });
        Ok(ToolOutput::ok(
            serde_json::to_string_pretty(&out).unwrap_or_else(|_| out.to_string()),
        ))
    }
}

fn validate_branch_name(raw: Option<&str>) -> Result<String, ToolError> {
    let name = raw.map(str::trim).unwrap_or("");
    if name.is_empty() {
        return Err(ToolError::InvalidArguments(
            "branch `name` must be a non-empty string".to_owned(),
        ));
    }
    if name.starts_with('-') {
        return Err(ToolError::InvalidArguments(format!(
            "branch `name` must not start with `-`: `{name}`"
        )));
    }
    if name.contains('\0') || name.chars().any(char::is_whitespace) {
        return Err(ToolError::InvalidArguments(format!(
            "branch `name` contains invalid whitespace or NUL characters: `{name}`"
        )));
    }
    Ok(name.to_owned())
}

fn parse_git_branches(raw: &str) -> Value {
    let mut current: Option<String> = None;
    let mut branches: Vec<String> = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(name) = trimmed.strip_prefix("* ") {
            let name = name.trim().to_owned();
            current = Some(name.clone());
            branches.push(name);
        } else if let Some(name) = trimmed.strip_prefix("+ ") {
            branches.push(name.trim().to_owned());
        } else {
            branches.push(trimmed.to_owned());
        }
    }
    json!({
        "current": current,
        "branches": branches,
    })
}

/// Lists, creates, or checks out git branches inside the workspace (`git.branch`).
#[derive(Debug, Clone, Copy)]
pub struct GitBranchTool {
    sandbox_profile: SandboxProfile,
}

impl Default for GitBranchTool {
    fn default() -> Self {
        Self::new(SandboxProfile::Strict)
    }
}

impl GitBranchTool {
    /// Creates a `git.branch` tool executing under `sandbox_profile`.
    pub fn new(sandbox_profile: SandboxProfile) -> Self {
        Self { sandbox_profile }
    }
}

#[async_trait]
impl Tool for GitBranchTool {
    fn name(&self) -> &str {
        "git.branch"
    }

    fn description(&self) -> &str {
        "List local branches (action: list, the default, read-only), or create/checkout a branch with action: create or checkout and a validated `name` (needs a write-capable lease and approval). Use action=list to inspect branches; for switching or creating a branch, git.checkout is the dedicated tool with the same git checkout behavior."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["list", "create", "checkout"],
                    "default": "list",
                    "description": "Branch operation: list, create, or checkout"
                },
                "name": {
                    "type": "string",
                    "description": "Branch name (required for `create` and `checkout`)"
                }
            }
        })
    }

    fn effect_class(&self, input: &Value) -> ToolEffectClass {
        match input.get("action").and_then(Value::as_str) {
            None | Some("list") => ToolEffectClass::PureRead,
            Some(_) => ToolEffectClass::Mutating,
        }
    }

    fn conflict_key(&self, input: &Value) -> Option<String> {
        match self.effect_class(input) {
            ToolEffectClass::PureRead => None,
            _ => Some("git".to_owned()),
        }
    }

    async fn execute(&self, input: Value, ctx: ToolContext) -> Result<ToolOutput, ToolError> {
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }

        let action = match input.get("action") {
            None | Some(Value::Null) => "list",
            Some(v) => v.as_str().ok_or_else(|| {
                ToolError::InvalidArguments("`action` must be a string".to_owned())
            })?,
        };

        match action {
            "list" => {
                let raw = run_git(
                    &ctx.workspace_root,
                    &["branch", "--no-color"],
                    self.sandbox_profile,
                    &ctx,
                )
                .await?;
                let parsed = parse_git_branches(&raw);
                Ok(ToolOutput::ok(
                    serde_json::to_string_pretty(&parsed).unwrap_or_else(|_| parsed.to_string()),
                ))
            }
            "create" | "checkout" => {
                let name = validate_branch_name(input.get("name").and_then(Value::as_str))?;
                check_lease_write(&ctx.lease, &ctx.workspace_root)?;
                if !ctx.pre_approved {
                    let op = if action == "create" {
                        format!("git checkout -b {name}")
                    } else {
                        format!("git checkout {name}")
                    };
                    return Err(ToolError::ApprovalRequired {
                        preview: format!("git.branch: {op}"),
                    });
                }

                let args: Vec<&str> = if action == "create" {
                    vec!["checkout", "-b", name.as_str()]
                } else {
                    vec!["checkout", name.as_str()]
                };
                run_git(&ctx.workspace_root, &args, self.sandbox_profile, &ctx).await?;
                let out = json!({
                    "action": action,
                    "branch": name,
                    "status": "ok",
                });
                Ok(ToolOutput::ok(
                    serde_json::to_string_pretty(&out).unwrap_or_else(|_| out.to_string()),
                ))
            }
            other => Err(ToolError::InvalidArguments(format!(
                "unknown git.branch action `{other}` (expected `list`, `create`, or `checkout`)"
            ))),
        }
    }
}

/// Stages workspace-contained files (optional) and creates a git commit (`git.commit`).
#[derive(Debug, Clone, Copy)]
pub struct GitCommitTool {
    sandbox_profile: SandboxProfile,
}

impl Default for GitCommitTool {
    fn default() -> Self {
        Self::new(SandboxProfile::Strict)
    }
}

impl GitCommitTool {
    /// Creates a `git.commit` tool executing under `sandbox_profile`.
    pub fn new(sandbox_profile: SandboxProfile) -> Self {
        Self { sandbox_profile }
    }
}

#[async_trait]
impl Tool for GitCommitTool {
    fn name(&self) -> &str {
        "git.commit"
    }

    fn description(&self) -> &str {
        "Create a git commit with `message`, optionally staging workspace-contained `files` first; with no `files` it commits what is already staged and errors when nothing is staged. Use when asked to commit finished work, after reviewing with git.status and git.diff; it needs a write-capable lease and approval, rejects protected paths such as .env, and does not push."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "message": { "type": "string", "description": "Non-empty commit message" },
                "files": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Optional workspace-contained paths to stage before committing"
                }
            },
            "required": ["message"]
        })
    }

    fn effect_class(&self, _input: &Value) -> ToolEffectClass {
        ToolEffectClass::Mutating
    }

    fn conflict_key(&self, _input: &Value) -> Option<String> {
        Some("git".to_owned())
    }

    async fn execute(&self, input: Value, ctx: ToolContext) -> Result<ToolOutput, ToolError> {
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }

        let message = input
            .get("message")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| {
                ToolError::InvalidArguments("missing non-empty string field `message`".to_owned())
            })?;
        if message.contains('\0') {
            return Err(ToolError::InvalidArguments(
                "commit `message` must not contain NUL bytes".to_owned(),
            ));
        }

        let files_to_stage: Vec<String> = match input.get("files") {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::Array(arr)) => {
                let mut validated = Vec::with_capacity(arr.len());
                for item in arr {
                    let raw = item.as_str().ok_or_else(|| {
                        ToolError::InvalidArguments("`files` entries must be strings".to_owned())
                    })?;
                    validated.push(validate_rel_git_path(raw, &ctx.workspace_root)?);
                }
                validated
            }
            Some(_) => {
                return Err(ToolError::InvalidArguments(
                    "`files` must be an array of path strings".to_owned(),
                ));
            }
        };

        check_lease_write(&ctx.lease, &ctx.workspace_root)?;
        if !ctx.pre_approved {
            let summary = message.lines().next().unwrap_or(message);
            let preview = if files_to_stage.is_empty() {
                format!("git.commit: {summary}")
            } else {
                format!(
                    "git.commit: {summary} (files: {})",
                    files_to_stage.join(", ")
                )
            };
            return Err(ToolError::ApprovalRequired { preview });
        }

        if !files_to_stage.is_empty() {
            let mut add_args: Vec<&str> = Vec::with_capacity(2 + files_to_stage.len());
            add_args.push("add");
            add_args.push("--");
            for f in &files_to_stage {
                add_args.push(f.as_str());
            }
            run_git(&ctx.workspace_root, &add_args, self.sandbox_profile, &ctx).await?;
        } else {
            let staged = run_git(
                &ctx.workspace_root,
                &["diff", "--cached", "--name-only"],
                self.sandbox_profile,
                &ctx,
            )
            .await?;
            if staged.trim().is_empty() {
                return Err(ToolError::ExecutionFailed(
                    "no staged changes to commit (pass `files` to stage paths or stage changes first)"
                        .to_owned(),
                ));
            }
        }

        let commit_out = run_git(
            &ctx.workspace_root,
            &["commit", "-m", message],
            self.sandbox_profile,
            &ctx,
        )
        .await?;
        let head = run_git(
            &ctx.workspace_root,
            &["rev-parse", "HEAD"],
            self.sandbox_profile,
            &ctx,
        )
        .await
        .ok()
        .map(|s| s.trim().to_owned());

        let out = json!({
            "committed": true,
            "hash": head,
            "staged_files": files_to_stage,
            "output": commit_out.trim(),
        });
        Ok(ToolOutput::ok(
            serde_json::to_string_pretty(&out).unwrap_or_else(|_| out.to_string()),
        ))
    }
}

/// Checks out an existing git branch/ref or creates a new branch (`git.checkout`).
#[derive(Debug, Clone, Copy)]
pub struct GitCheckoutTool {
    sandbox_profile: SandboxProfile,
}

impl Default for GitCheckoutTool {
    fn default() -> Self {
        Self::new(SandboxProfile::Strict)
    }
}

impl GitCheckoutTool {
    /// Creates a `git.checkout` tool executing under `sandbox_profile`.
    pub fn new(sandbox_profile: SandboxProfile) -> Self {
        Self { sandbox_profile }
    }
}

#[async_trait]
impl Tool for GitCheckoutTool {
    fn name(&self) -> &str {
        "git.checkout"
    }

    fn description(&self) -> &str {
        "Switch to an existing git branch, tag, or commit ref (`target`, alias `branch`), or create and switch with create: true; needs a write-capable lease and approval, and names must not start with `-` or contain whitespace. Use after checking git.status and git.branch action=list; use git.branch action=list alone when you only need to list branches."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "target": { "type": "string", "description": "Branch, tag, or commit ref to check out (alias: `branch`)" },
                "create": { "type": "boolean", "default": false, "description": "Pass `-b` to create and switch to a new branch" }
            },
            "required": ["target"]
        })
    }

    fn effect_class(&self, _input: &Value) -> ToolEffectClass {
        ToolEffectClass::Mutating
    }

    fn conflict_key(&self, _input: &Value) -> Option<String> {
        Some("git".to_owned())
    }

    async fn execute(&self, input: Value, ctx: ToolContext) -> Result<ToolOutput, ToolError> {
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }

        let raw_target = input
            .get("target")
            .or_else(|| input.get("branch"))
            .and_then(Value::as_str);
        let target = validate_branch_name(raw_target)?;
        let create = match input.get("create") {
            None | Some(Value::Null) => false,
            Some(v) => v.as_bool().ok_or_else(|| {
                ToolError::InvalidArguments("`create` must be a boolean".to_owned())
            })?,
        };

        check_lease_write(&ctx.lease, &ctx.workspace_root)?;
        if !ctx.pre_approved {
            let cmd_preview = if create {
                format!("git checkout -b {target}")
            } else {
                format!("git checkout {target}")
            };
            return Err(ToolError::ApprovalRequired {
                preview: format!("git.checkout: {cmd_preview}"),
            });
        }

        let args: Vec<&str> = if create {
            vec!["checkout", "-b", target.as_str()]
        } else {
            vec!["checkout", target.as_str()]
        };
        run_git(&ctx.workspace_root, &args, self.sandbox_profile, &ctx).await?;

        let out = json!({
            "checked_out": target,
            "create": create,
            "status": "ok",
        });
        Ok(ToolOutput::ok(
            serde_json::to_string_pretty(&out).unwrap_or_else(|_| out.to_string()),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command as StdCommand;
    use std::sync::Arc;
    use tempfile::TempDir;
    use tokio_util::sync::CancellationToken;
    use vikram_kernel::{CapabilityLease, KernelStore, now_ms};
    use vikram_loop::{FileStampTracker, PathLockTable};

    fn git_cmd(dir: &Path, args: &[&str]) {
        let out = StdCommand::new("git")
            .args(args)
            .current_dir(dir)
            .output()
            .expect("git command should spawn");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn init_repo() -> (TempDir, TempDir) {
        let repo = TempDir::new().unwrap();
        let store_dir = TempDir::new().unwrap();
        git_cmd(repo.path(), &["init"]);
        git_cmd(repo.path(), &["config", "user.name", "Vikram Test"]);
        git_cmd(
            repo.path(),
            &["config", "user.email", "vikram-test@example.com"],
        );
        git_cmd(repo.path(), &["config", "commit.gpgsign", "false"]);
        std::fs::write(repo.path().join("README.md"), "# test\n").unwrap();
        git_cmd(repo.path(), &["add", "README.md"]);
        git_cmd(repo.path(), &["commit", "-m", "initial commit"]);
        (repo, store_dir)
    }

    async fn make_ctx(
        root: &Path,
        store_dir: &Path,
        writable: bool,
        pre_approved: bool,
    ) -> ToolContext {
        let now = now_ms();
        let store = KernelStore::open(store_dir.join("kernel.db"))
            .await
            .unwrap();
        let roots = if writable {
            vec![root.to_path_buf()]
        } else {
            Vec::new()
        };
        ToolContext {
            session_id: "ses-git-test".to_owned(),
            step_seq: 1,
            workspace_root: root.to_path_buf(),
            cancel: CancellationToken::new(),
            store,
            locks: Arc::new(PathLockTable::new()),
            stamps: Arc::new(FileStampTracker::new()),
            lease: CapabilityLease::new_root(now, now + 60_000, None, roots, false, 1),
            pre_approved,
        }
    }

    #[tokio::test]
    async fn git_branch_list_rejects_option_injection_and_gates_writes() {
        let (repo, store_dir) = init_repo();

        let ro_ctx = make_ctx(repo.path(), store_dir.path(), false, false).await;
        let list_out = GitBranchTool::new(SandboxProfile::Off)
            .execute(json!({}), ro_ctx.clone())
            .await
            .unwrap();
        let parsed: Value = serde_json::from_str(&list_out.text).unwrap();
        let branches = parsed.get("branches").and_then(Value::as_array).unwrap();
        assert!(!branches.is_empty());

        // Reject option injection starting with `-` and empty names.
        for bad in ["-D", "--help", "  ", "bad branch"] {
            let err = GitBranchTool::new(SandboxProfile::Off)
                .execute(json!({ "action": "create", "name": bad }), ro_ctx.clone())
                .await
                .unwrap_err();
            assert!(matches!(err, ToolError::InvalidArguments(_)));
        }

        // Write lease required before approval gate, and approval required when pre_approved=false.
        let denied = GitBranchTool::new(SandboxProfile::Off)
            .execute(json!({ "action": "create", "name": "feat/test" }), ro_ctx)
            .await
            .unwrap_err();
        assert!(matches!(denied, ToolError::CapabilityDenied(_)));

        let unapproved_ctx = make_ctx(repo.path(), store_dir.path(), true, false).await;
        let approval_create = GitBranchTool::new(SandboxProfile::Off)
            .execute(
                json!({ "action": "create", "name": "feat/test" }),
                unapproved_ctx.clone(),
            )
            .await
            .unwrap_err();
        assert!(matches!(
            approval_create,
            ToolError::ApprovalRequired { .. }
        ));

        let approval_checkout = GitBranchTool::new(SandboxProfile::Off)
            .execute(
                json!({ "action": "checkout", "name": "feat/test" }),
                unapproved_ctx,
            )
            .await
            .unwrap_err();
        assert!(matches!(
            approval_checkout,
            ToolError::ApprovalRequired { .. }
        ));

        let approved_ctx = make_ctx(repo.path(), store_dir.path(), true, true).await;
        GitBranchTool::new(SandboxProfile::Off)
            .execute(
                json!({ "action": "create", "name": "feat/test" }),
                approved_ctx.clone(),
            )
            .await
            .unwrap();
        let after_create = GitBranchTool::new(SandboxProfile::Off)
            .execute(json!({ "action": "list" }), approved_ctx)
            .await
            .unwrap();
        let parsed_after: Value = serde_json::from_str(&after_create.text).unwrap();
        assert_eq!(
            parsed_after.get("current").and_then(Value::as_str),
            Some("feat/test")
        );
    }

    #[tokio::test]
    async fn git_commit_gates_approval_blocks_protected_env_and_commits() {
        let (repo, store_dir) = init_repo();
        std::fs::write(repo.path().join(".env"), "API_KEY=secret\n").unwrap();
        std::fs::write(repo.path().join("hello.txt"), "hello\n").unwrap();

        let unapproved_ctx = make_ctx(repo.path(), store_dir.path(), true, false).await;
        let approval_err = GitCommitTool::new(SandboxProfile::Off)
            .execute(
                json!({ "message": "add hello", "files": ["hello.txt"] }),
                unapproved_ctx,
            )
            .await
            .unwrap_err();
        assert!(matches!(approval_err, ToolError::ApprovalRequired { .. }));

        let approved_ctx = make_ctx(repo.path(), store_dir.path(), true, true).await;
        let env_err = GitCommitTool::new(SandboxProfile::Off)
            .execute(
                json!({ "message": "leak env", "files": [".env"] }),
                approved_ctx.clone(),
            )
            .await
            .unwrap_err();
        assert!(matches!(env_err, ToolError::CapabilityDenied(_)));

        let commit_out = GitCommitTool::new(SandboxProfile::Off)
            .execute(
                json!({ "message": "add hello", "files": ["hello.txt"] }),
                approved_ctx,
            )
            .await
            .unwrap();
        let parsed: Value = serde_json::from_str(&commit_out.text).unwrap();
        assert_eq!(parsed.get("committed").and_then(Value::as_bool), Some(true));
        assert!(
            parsed
                .get("hash")
                .and_then(Value::as_str)
                .is_some_and(|h| h.len() >= 7)
        );
    }

    #[tokio::test]
    async fn git_checkout_rejects_flag_injection_gates_approval_and_switches_branches() {
        let (repo, store_dir) = init_repo();
        let tool = GitCheckoutTool::new(SandboxProfile::Off);

        assert_eq!(tool.name(), "git.checkout");
        assert_eq!(tool.effect_class(&json!({})), ToolEffectClass::Mutating);
        assert_eq!(tool.conflict_key(&json!({})).as_deref(), Some("git"));

        let ro_ctx = make_ctx(repo.path(), store_dir.path(), false, true).await;
        for bad in ["-b", "--help", "--upload-pack=evil", "", "   ", "a b"] {
            let err = tool
                .execute(json!({ "target": bad }), ro_ctx.clone())
                .await
                .unwrap_err();
            assert!(
                matches!(err, ToolError::InvalidArguments(_)),
                "expected InvalidArguments for `{bad}`, got {err:?}"
            );
        }

        let denied = tool
            .execute(json!({ "target": "feat/checkout" }), ro_ctx)
            .await
            .unwrap_err();
        assert!(matches!(denied, ToolError::CapabilityDenied(_)));

        let unapproved = make_ctx(repo.path(), store_dir.path(), true, false).await;
        let approval_err = tool
            .execute(
                json!({ "target": "feat/checkout", "create": true }),
                unapproved,
            )
            .await
            .unwrap_err();
        assert!(matches!(approval_err, ToolError::ApprovalRequired { .. }));

        let approved = make_ctx(repo.path(), store_dir.path(), true, true).await;
        let created = tool
            .execute(
                json!({ "branch": "feat/checkout", "create": true }),
                approved.clone(),
            )
            .await
            .unwrap();
        let created_json: Value = serde_json::from_str(&created.text).unwrap();
        assert_eq!(created_json["checked_out"], "feat/checkout");
        assert_eq!(created_json["create"], true);

        let list_out = GitBranchTool::new(SandboxProfile::Off)
            .execute(json!({ "action": "list" }), approved)
            .await
            .unwrap();
        let branches: Value = serde_json::from_str(&list_out.text).unwrap();
        assert_eq!(branches["current"], "feat/checkout");
    }
}
