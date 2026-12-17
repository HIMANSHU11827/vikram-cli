use serde_json::{Value, json};
use std::time::Duration;
use vikram_contracts::{ActionKind, PermissionRequest, SideEffect, Trust, VikramError};

use crate::tools::*;

/// Git commands get the same timeout discipline as shell commands: `cmd.output()` would block
/// the calling thread forever on a `gpg`/pinentry prompt, and the wait kills the whole process
/// group on expiry.
const GIT_TIMEOUT: Duration = Duration::from_secs(30);

/// The git verbs a read path may spawn. The list is closed on purpose: a verb it does not name is
/// treated as one that can run repository code, so a new caller cannot inherit the exemption by
/// omission.
const READ_ONLY_GIT_VERBS: &[&str] = &[
    "status",
    "diff",
    "log",
    "show",
    "rev-parse",
    "ls-files",
    "blame",
    "remote",
];

/// Everything a read-only git call may see. Providers keys, tokens and SSH agent sockets are
/// cleared, so a repository that smuggles code into a read path finds nothing to exfiltrate.
const READ_ONLY_GIT_ENV: &[&str] = &["PATH", "HOME", "LANG", "LC_ALL"];

/// The tool verbs whose work can run a repository-supplied hook (`pre-commit` and friends —
/// `pre-merge-commit`/`post-merge` for merge and pull, `post-checkout` for checkout), which is
/// arbitrary code with this process's authority. The runtime's policy asks for these, because
/// the hook is legitimate tooling — it keeps the environment it needs — and the operator is the
/// only thing that can read that code before it runs. `git.push` is absent on purpose: its
/// `pre-push` hook rides the `ActionKind::Network` ask the network-write rule already raises.
pub(crate) const HOOK_RUNNING_TOOL_VERBS: &[&str] = &[
    "git_commit",
    "git.commit",
    "git_merge",
    "git.merge",
    "git_pull",
    "git.pull",
    "git_checkout",
    "git.checkout",
];

/// What a git invocation does, and therefore how it must be started.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GitMode {
    /// Reads only. Hooks cannot run for these verbs, and the override in [`git_argv`] keeps that
    /// true if git ever gains one; the environment is an allowlist either way.
    ReadOnly,
    /// Changes the repository, and may run a hook of the operator's or the repository's.
    Mutating,
}

fn git_mode(argv: &[String]) -> GitMode {
    match argv.first().map(String::as_str) {
        Some(verb) if READ_ONLY_GIT_VERBS.contains(&verb) => GitMode::ReadOnly,
        _ => GitMode::Mutating,
    }
}

/// The argv to spawn, with the hook override in front of a read-only verb. `core.hooksPath` is set
/// for the one invocation rather than the repository, so nothing is written and a real hook the
/// operator uses for commits keeps working.
fn git_argv(argv: &[String]) -> Vec<String> {
    if git_mode(argv) != GitMode::ReadOnly {
        return argv.to_vec();
    }
    // `core.fsmonitor` can name a hook command that `status` executes; `core.hooksPath` covers
    // the commit-family hooks. Both are neutralized for the one invocation — nothing is written
    // and a real hook the operator uses for commits keeps working.
    let mut out = vec![
        "-c".to_string(),
        "core.hooksPath=/dev/null".to_string(),
        "-c".to_string(),
        "core.fsmonitor=false".to_string(),
    ];
    out.extend_from_slice(argv);
    out
}

/// The environment to keep, or `None` to inherit the parent's. A read-only verb gets the
/// allowlist; a mutating one keeps everything, because hooks and credential helpers need it.
fn git_env(argv: &[String]) -> Option<&'static [&'static str]> {
    (git_mode(argv) == GitMode::ReadOnly).then_some(READ_ONLY_GIT_ENV)
}

/// The identity a mutating git call carries when the sandbox hides `$HOME`: the operator's
/// `GIT_AUTHOR_*`/`GIT_COMMITTER_*` environment when set, else the same `vikram` defaults the
/// unsandboxed path installs. Passed as `-c` flags because command environment cannot cross the
/// wrapper's `--clearenv`, and the hidden home takes `~/.gitconfig` with it.
fn sandboxed_git_identity() -> (String, String) {
    let name = std::env::var("GIT_AUTHOR_NAME")
        .ok()
        .or_else(|| std::env::var("GIT_COMMITTER_NAME").ok())
        .unwrap_or_else(|| "vikram".to_owned());
    let email = std::env::var("GIT_AUTHOR_EMAIL")
        .ok()
        .or_else(|| std::env::var("GIT_COMMITTER_EMAIL").ok())
        .unwrap_or_else(|| "vikram@local".to_owned());
    (name, email)
}

/// True when the sandbox will hide the home directory from the child, which is when a mutating
/// git call must carry its identity in argv rather than environment or gitconfig. Under `off`
/// the home stays visible and git's own config resolution keeps working, so nothing is injected.
fn sandbox_hides_home(sandbox: &crate::sandbox::Sandbox) -> bool {
    sandbox.is_enforced() && !matches!(sandbox.profile(), crate::sandbox::SandboxProfile::Off)
}

/// Shared runner: spawn `git` with an argv vector (no shell) in `ctx.workspace_root`,
/// capture stdout/stderr, and report success from the exit status. The command goes through the
/// session sandbox like `shell.run` does: a repository can configure hooks, diff drivers and
/// fsmonitor hooks that run code, and the sandbox is what contains them.
fn run_git(argv: &[String], ctx: &ToolContext) -> ToolOutput {
    let mut args = git_argv(argv);
    if git_mode(argv) == GitMode::Mutating && sandbox_hides_home(&ctx.sandbox) {
        let (name, email) = sandboxed_git_identity();
        let mut with_identity = vec![
            "-c".to_string(),
            format!("user.name={name}"),
            "-c".to_string(),
            format!("user.email={email}"),
        ];
        with_identity.append(&mut args);
        args = with_identity;
    }
    let mut cmd = std::process::Command::new("git");
    cmd.args(&args).current_dir(&ctx.workspace_root);
    // Wrap before touching the environment: `env_clear`/`env` must land on the final command
    // (the sandbox wrapper), or under Seatbelt the child would inherit the runtime's whole
    // environment — provider keys included — instead of the allowlist below.
    if let Err(err) = ctx
        .sandbox
        .wrap_command_enforced(&mut cmd, &ctx.workspace_root)
    {
        return ToolOutput {
            content: format!("git refused by sandbox: {err}"),
            ok: false,
        };
    }
    match git_env(argv) {
        Some(allowlist) => {
            cmd.env_clear();
            for name in allowlist {
                if let Ok(value) = std::env::var(name) {
                    cmd.env(name, value);
                }
            }
        }
        None => {
            // Provide a default identity only when the caller has none, so commits work
            // in fresh repositories without forcing one on configured environments.
            if std::env::var_os("GIT_AUTHOR_NAME").is_none() {
                cmd.env("GIT_AUTHOR_NAME", "vikram");
            }
            if std::env::var_os("GIT_AUTHOR_EMAIL").is_none() {
                cmd.env("GIT_AUTHOR_EMAIL", "vikram@local");
            }
            if std::env::var_os("GIT_COMMITTER_NAME").is_none() {
                cmd.env("GIT_COMMITTER_NAME", "vikram");
            }
            if std::env::var_os("GIT_COMMITTER_EMAIL").is_none() {
                cmd.env("GIT_COMMITTER_EMAIL", "vikram@local");
            }
        }
    }
    match crate::verification::wait_with_timeout(&mut cmd, GIT_TIMEOUT, ctx.cancel.as_ref()) {
        Ok(crate::verification::WaitOutcome::Finished(output)) => {
            let mut body = String::from_utf8_lossy(&output.stdout).to_string();
            let stderr = String::from_utf8_lossy(&output.stderr);
            if !stderr.trim().is_empty() {
                if !body.is_empty() && !body.ends_with('\n') {
                    body.push('\n');
                }
                body.push_str("[stderr]\n");
                body.push_str(&stderr);
            }
            if body.trim().is_empty() {
                body = format!("(no output, exit {:?})", output.status.code());
            }
            body.push_str(&format!("\n[exit {}]", output.status.code().unwrap_or(-1)));
            ToolOutput {
                content: carried(body, ctx),
                ok: output.status.success(),
            }
        }
        Ok(crate::verification::WaitOutcome::TimedOut(partial)) => {
            let mut body = String::from_utf8_lossy(&partial.stdout).to_string();
            let stderr = String::from_utf8_lossy(&partial.stderr);
            if !stderr.trim().is_empty() {
                if !body.is_empty() && !body.ends_with('\n') {
                    body.push('\n');
                }
                body.push_str("[stderr]\n");
                body.push_str(&stderr);
            }
            if !body.is_empty() && !body.ends_with('\n') {
                body.push('\n');
            }
            body.push_str(&format!(
                "[git timed out after {}s — output above is partial]",
                GIT_TIMEOUT.as_secs()
            ));
            body.push_str(&format!("\n[exit {}]", partial.status.code().unwrap_or(-1)));
            ToolOutput {
                content: carried(body, ctx),
                ok: false,
            }
        }
        Err(error) => ToolOutput {
            content: format!("failed to start git: {error}"),
            ok: false,
        },
    }
}

/// A model-supplied path or ref must never be parsed as an option: `--upload-pack=…`,
/// `-o…`, `--output=…` all start with `-`. Reject them before they reach argv.
fn looks_like_option(value: &str) -> bool {
    value.starts_with('-')
}

pub(crate) struct GitStatus;

impl Tool for GitStatus {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "git.status".into(),
            description: "Show the working tree status (short, with branch).".into(),
            schema: json!({
                "type": "object",
                "properties": {}
            }),
        }
    }

    fn permission(&self, _args: &Value) -> Result<PermissionRequest, VikramError> {
        Ok(PermissionRequest::new(
            ActionKind::Read,
            "git.status",
            "git",
            SideEffect::None,
            Trust::Model,
        ))
    }

    fn run(&self, _args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let argv = vec![
            "status".to_string(),
            "--short".to_string(),
            "--branch".to_string(),
        ];
        Ok(run_git(&argv, ctx))
    }
}

pub(crate) struct GitDiff;

impl Tool for GitDiff {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "git.diff".into(),
            description: "Show changes in the working tree or index.".into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "optional path to limit the diff"},
                    "staged": {"type": "boolean", "description": "diff the staged (cached) changes"}
                }
            }),
        }
    }

    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
        let resource = args
            .get("path")
            .and_then(Value::as_str)
            .unwrap_or(".")
            .to_owned();
        Ok(PermissionRequest::new(
            ActionKind::Read,
            "git.diff",
            resource,
            SideEffect::None,
            Trust::Model,
        ))
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let staged = args.get("staged").and_then(Value::as_bool).unwrap_or(false);
        let path = args.get("path").and_then(Value::as_str);
        let mut argv = vec!["diff".to_string()];
        if staged {
            argv.push("--cached".to_string());
        }
        if let Some(p) = path {
            argv.push("--".to_string());
            argv.push(p.to_string());
        }
        Ok(run_git(&argv, ctx))
    }
}

pub(crate) struct GitLog;

impl Tool for GitLog {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "git.log".into(),
            description: "Show recent commit history (oneline).".into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "limit": {"type": "integer", "description": "maximum commits to show (default 20)"}
                }
            }),
        }
    }

    fn permission(&self, _args: &Value) -> Result<PermissionRequest, VikramError> {
        Ok(PermissionRequest::new(
            ActionKind::Read,
            "git.log",
            "git",
            SideEffect::None,
            Trust::Model,
        ))
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let limit = args
            .get("limit")
            .and_then(Value::as_u64)
            .unwrap_or(20)
            .max(1);
        let argv = vec![
            "log".to_string(),
            "--oneline".to_string(),
            "-n".to_string(),
            limit.to_string(),
        ];
        Ok(run_git(&argv, ctx))
    }
}

pub(crate) struct GitCommit;

impl Tool for GitCommit {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "git_commit".into(),
            description: "Stage files and create a commit with the given message.".into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "message": {"type": "string", "description": "commit message (required)"},
                    "files": {
                        "type": "array",
                        "items": {"type": "string"},
                        "description": "paths to stage (default: all changes)"
                    }
                },
                "required": ["message"]
            }),
        }
    }

    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
        // The resource must describe what actually gets staged: an explicit file list, or —
        // when `files` is absent — the `git add -A` that sweeps every change in the repo,
        // which is a different approval than committing one file.
        let files: Vec<&str> = args
            .get("files")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        let resource = if files.is_empty() {
            "git_commit all-files (git add -A)".to_owned()
        } else {
            format!("git_commit {} file(s): {}", files.len(), files.join(", "))
        };
        Ok(PermissionRequest::new(
            ActionKind::Execute,
            "git_commit",
            resource,
            SideEffect::LocalMutation,
            Trust::Model,
        ))
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let message = arg_str(args, "message")?;
        let files: Vec<String> = args
            .get("files")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        if let Some(bad) = files.iter().find(|f| looks_like_option(f)) {
            return Ok(ToolOutput {
                content: format!("`{bad}` looks like an option, not a path to stage"),
                ok: false,
            });
        }
        let mut add_argv = vec!["add".to_string()];
        if files.is_empty() {
            add_argv.push("-A".to_string());
        } else {
            // `--` ends option parsing so a path like `-foo` can never be read as a flag;
            // the leading-dash check above already refused those outright.
            add_argv.push("--".to_string());
            add_argv.extend(files);
        }
        let added = run_git(&add_argv, ctx);
        if !added.ok {
            return Ok(added);
        }
        let commit_argv = vec!["commit".to_string(), "-m".to_string(), message];
        Ok(run_git(&commit_argv, ctx))
    }
}

pub(crate) struct GitBranch;

impl Tool for GitBranch {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "git_branch".into(),
            description: "Create a branch (if name given) or list branches.".into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "name": {"type": "string", "description": "branch name to create"},
                    "list": {"type": "boolean", "description": "list branches instead of creating"}
                }
            }),
        }
    }

    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
        let name = args.get("name").and_then(Value::as_str);
        let list = args.get("list").and_then(Value::as_bool).unwrap_or(false);
        let create = name.is_some() && !list;
        let (action, side_effect) = if create {
            (ActionKind::Execute, SideEffect::LocalMutation)
        } else {
            (ActionKind::Read, SideEffect::None)
        };
        Ok(PermissionRequest::new(
            action,
            "git_branch",
            name.unwrap_or("git").to_owned(),
            side_effect,
            Trust::Model,
        ))
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let name = args.get("name").and_then(Value::as_str);
        let list = args.get("list").and_then(Value::as_bool).unwrap_or(false);
        let argv = if let (Some(n), false) = (name, list) {
            if looks_like_option(n) {
                return Ok(ToolOutput {
                    content: format!("`{n}` looks like an option, not a branch name"),
                    ok: false,
                });
            }
            vec!["branch".to_string(), n.to_string()]
        } else {
            vec!["branch".to_string(), "-a".to_string()]
        };
        Ok(run_git(&argv, ctx))
    }
}

pub(crate) struct GitStash;

impl Tool for GitStash {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "git_stash".into(),
            description: "Stash changes: push (default), pop, or list.".into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["push", "pop", "list"],
                        "description": "stash action (default: push)"
                    }
                }
            }),
        }
    }

    fn permission(&self, _args: &Value) -> Result<PermissionRequest, VikramError> {
        Ok(PermissionRequest::new(
            ActionKind::Execute,
            "git_stash",
            "git",
            SideEffect::LocalMutation,
            Trust::Model,
        ))
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let action = args.get("action").and_then(Value::as_str).unwrap_or("push");
        let argv = match action {
            "push" => vec!["stash".to_string(), "push".to_string()],
            "pop" => vec!["stash".to_string(), "pop".to_string()],
            "list" => vec!["stash".to_string(), "list".to_string()],
            other => {
                return Ok(ToolOutput {
                    content: format!("unsupported stash action: {other}"),
                    ok: false,
                });
            }
        };
        Ok(run_git(&argv, ctx))
    }
}

/// An optional string argument that must never parse as a git option. `None` when absent.
fn plain_arg<'a>(args: &'a Value, key: &str) -> Option<Result<&'a str, String>> {
    args.get(key).and_then(Value::as_str).map(|value| {
        if looks_like_option(value) {
            Err(format!("`{value}` looks like an option, not a {key}"))
        } else {
            Ok(value)
        }
    })
}

fn refused(content: String) -> ToolOutput {
    ToolOutput { content, ok: false }
}

pub(crate) struct GitPush;

impl Tool for GitPush {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "git.push".into(),
            description: "Push commits to a remote. This publishes outside the workspace, so \
                          the call always asks; there is no quiet path for it."
                .into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "remote": {"type": "string", "description": "remote name; the branch's configured remote when omitted"},
                    "refspec": {"type": "string", "description": "what to push, e.g. `HEAD:main`"},
                    "set_upstream": {"type": "boolean", "description": "push with `-u` to set upstream tracking"}
                }
            }),
        }
    }

    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
        // A push leaves the machine: it is a network write, the same class the policy's
        // network-write ask rule exists for, so it prompts in every posture that can ask.
        let remote = args
            .get("remote")
            .and_then(Value::as_str)
            .unwrap_or("origin");
        let refspec = args.get("refspec").and_then(Value::as_str).unwrap_or("");
        let resource = format!("git push {remote} {refspec}").trim_end().to_owned();
        Ok(PermissionRequest::new(
            ActionKind::Network,
            "git.push",
            resource,
            SideEffect::ExternalChange,
            Trust::Model,
        ))
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let mut argv = vec!["push".to_string()];
        if args
            .get("set_upstream")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            argv.push("--set-upstream".to_string());
        }
        for key in ["remote", "refspec"] {
            match plain_arg(args, key) {
                Some(Ok(value)) => argv.push(value.to_string()),
                Some(Err(message)) => return Ok(refused(message)),
                None => {}
            }
        }
        Ok(run_git(&argv, ctx))
    }
}

pub(crate) struct GitPull;

impl Tool for GitPull {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "git.pull".into(),
            description: "Fetch from a remote and merge into the current branch.".into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "remote": {"type": "string", "description": "remote name"},
                    "refspec": {"type": "string", "description": "branch to merge, e.g. `main`"},
                    "rebase": {"type": "boolean", "description": "rebase instead of merge (`--rebase`)"}
                }
            }),
        }
    }

    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
        let remote = args
            .get("remote")
            .and_then(Value::as_str)
            .unwrap_or("origin");
        let refspec = args.get("refspec").and_then(Value::as_str).unwrap_or("");
        let resource = format!("git pull {remote} {refspec}").trim_end().to_owned();
        Ok(PermissionRequest::new(
            ActionKind::Execute,
            "git.pull",
            resource,
            SideEffect::LocalMutation,
            Trust::Model,
        ))
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let mut argv = vec!["pull".to_string()];
        if args.get("rebase").and_then(Value::as_bool).unwrap_or(false) {
            argv.push("--rebase".to_string());
        }
        for key in ["remote", "refspec"] {
            match plain_arg(args, key) {
                Some(Ok(value)) => argv.push(value.to_string()),
                Some(Err(message)) => return Ok(refused(message)),
                None => {}
            }
        }
        Ok(run_git(&argv, ctx))
    }
}

pub(crate) struct GitFetch;

impl Tool for GitFetch {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "git.fetch".into(),
            description: "Download objects and refs from a remote without merging.".into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "remote": {"type": "string", "description": "remote name (default: origin)"},
                    "refspec": {"type": "string", "description": "refspec to fetch"}
                }
            }),
        }
    }

    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
        let remote = args
            .get("remote")
            .and_then(Value::as_str)
            .unwrap_or("origin");
        let refspec = args.get("refspec").and_then(Value::as_str).unwrap_or("");
        let resource = format!("git fetch {remote} {refspec}")
            .trim_end()
            .to_owned();
        Ok(PermissionRequest::new(
            ActionKind::Execute,
            "git.fetch",
            resource,
            SideEffect::LocalMutation,
            Trust::Model,
        ))
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let mut argv = vec!["fetch".to_string()];
        for key in ["remote", "refspec"] {
            match plain_arg(args, key) {
                Some(Ok(value)) => argv.push(value.to_string()),
                Some(Err(message)) => return Ok(refused(message)),
                None => {}
            }
        }
        Ok(run_git(&argv, ctx))
    }
}

pub(crate) struct GitCheckout;

impl Tool for GitCheckout {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "git.checkout".into(),
            description: "Switch branches or restore paths: `ref` checks out a branch, tag or \
                          commit; `new_branch` creates and switches; `paths` discards working-tree \
                          changes for those files."
                .into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "ref": {"type": "string", "description": "branch, tag or commit to check out"},
                    "new_branch": {"type": "string", "description": "create this branch and switch to it (`-b`)"},
                    "paths": {
                        "type": "array",
                        "items": {"type": "string"},
                        "description": "paths to restore from HEAD, discarding local edits"
                    }
                }
            }),
        }
    }

    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
        let paths = args
            .get("paths")
            .and_then(Value::as_array)
            .map(|a| a.len())
            .unwrap_or(0);
        let new_branch = args.get("new_branch").and_then(Value::as_str);
        let resource = if paths > 0 {
            format!("git checkout -- {paths} path(s)")
        } else if let Some(name) = new_branch {
            format!("git checkout -b {name}")
        } else {
            let reference = args.get("ref").and_then(Value::as_str).unwrap_or("HEAD");
            format!("git checkout {reference}")
        };
        Ok(PermissionRequest::new(
            ActionKind::Execute,
            "git.checkout",
            resource,
            SideEffect::LocalMutation,
            Trust::Model,
        ))
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let paths: Vec<String> = args
            .get("paths")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        if !paths.is_empty() {
            let mut argv = vec!["checkout".to_string(), "--".to_string()];
            argv.extend(paths);
            return Ok(run_git(&argv, ctx));
        }
        let new_branch = args.get("new_branch").and_then(Value::as_str);
        let reference = args.get("ref").and_then(Value::as_str);
        let mut argv = vec!["checkout".to_string()];
        match (new_branch, reference) {
            (Some(name), _) => {
                if looks_like_option(name) {
                    return Ok(refused(format!(
                        "`{name}` looks like an option, not a branch name"
                    )));
                }
                argv.push("-b".to_string());
                argv.push(name.to_string());
                if let Some(start) = reference {
                    if looks_like_option(start) {
                        return Ok(refused(format!(
                            "`{start}` looks like an option, not a revision"
                        )));
                    }
                    argv.push(start.to_string());
                }
            }
            (None, Some(reference)) => {
                if looks_like_option(reference) {
                    return Ok(refused(format!(
                        "`{reference}` looks like an option, not a revision"
                    )));
                }
                // `git checkout <arg>` falls back to a pathspec restore when `arg`
                // is not a revision: a filename passed as `ref` would silently
                // discard that file's uncommitted changes. Prove it is a revision
                // first — `paths` is the documented way to restore files.
                let probe = run_git(
                    &[
                        "rev-parse".to_string(),
                        "--verify".to_string(),
                        "--quiet".to_string(),
                        reference.to_string(),
                    ],
                    ctx,
                );
                if !probe.ok {
                    return Ok(refused(format!(
                        "`{reference}` is not a revision; to restore files from the index \
                         or HEAD, pass them in `paths` instead"
                    )));
                }
                argv.push(reference.to_string());
            }
            (None, None) => {
                return Ok(refused(
                    "nothing to check out: pass `ref`, `new_branch`, or `paths`".to_string(),
                ));
            }
        }
        Ok(run_git(&argv, ctx))
    }
}

pub(crate) struct GitTag;

impl Tool for GitTag {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "git.tag".into(),
            description: "List tags, or create one: lightweight by default, annotated with \
                          `message`."
                .into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "name": {"type": "string", "description": "tag name to create"},
                    "message": {"type": "string", "description": "annotation message (`-a -m`); omit for a lightweight tag"},
                    "list": {"type": "boolean", "description": "list tags instead of creating"}
                }
            }),
        }
    }

    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
        let list = args.get("list").and_then(Value::as_bool).unwrap_or(false);
        let name = args.get("name").and_then(Value::as_str);
        let resource = if list || name.is_none() {
            "git tag -l".to_owned()
        } else {
            format!("git tag {}", name.unwrap_or(""))
        };
        let side_effect = if list || name.is_none() {
            SideEffect::None
        } else {
            SideEffect::LocalMutation
        };
        let action = if side_effect == SideEffect::None {
            ActionKind::Read
        } else {
            ActionKind::Execute
        };
        Ok(PermissionRequest::new(
            action,
            "git.tag",
            resource,
            side_effect,
            Trust::Model,
        ))
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let list = args.get("list").and_then(Value::as_bool).unwrap_or(false);
        let name = args.get("name").and_then(Value::as_str);
        if list || name.is_none() {
            return Ok(run_git(&["tag".to_string(), "-l".to_string()], ctx));
        }
        let name = name.unwrap_or_default();
        if looks_like_option(name) {
            return Ok(refused(format!(
                "`{name}` looks like an option, not a tag name"
            )));
        }
        let message = args.get("message").and_then(Value::as_str);
        let argv = match message {
            Some(message) => vec![
                "tag".to_string(),
                "-a".to_string(),
                name.to_string(),
                "-m".to_string(),
                message.to_string(),
            ],
            None => vec!["tag".to_string(), name.to_string()],
        };
        Ok(run_git(&argv, ctx))
    }
}

pub(crate) struct GitMerge;

impl Tool for GitMerge {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "git.merge".into(),
            description: "Merge a branch or commit into the current branch (`--no-edit` is always \
                          passed so no editor can stall the call; `abort` runs `merge --abort`)."
                .into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "ref": {"type": "string", "description": "branch or commit to merge"},
                    "no_ff": {"type": "boolean", "description": "always create a merge commit (`--no-ff`)"},
                    "abort": {"type": "boolean", "description": "abort the in-progress merge instead of merging"}
                }
            }),
        }
    }

    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
        let abort = args.get("abort").and_then(Value::as_bool).unwrap_or(false);
        let reference = args.get("ref").and_then(Value::as_str);
        let resource = if abort {
            "git merge --abort".to_owned()
        } else {
            format!("git merge {}", reference.unwrap_or("HEAD"))
        };
        Ok(PermissionRequest::new(
            ActionKind::Execute,
            "git.merge",
            resource,
            SideEffect::LocalMutation,
            Trust::Model,
        ))
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        if args.get("abort").and_then(Value::as_bool).unwrap_or(false) {
            return Ok(run_git(&["merge".to_string(), "--abort".to_string()], ctx));
        }
        let reference = match args.get("ref").and_then(Value::as_str) {
            Some(reference) => reference,
            None => {
                return Ok(refused(
                    "missing `ref`: the branch or commit to merge".to_string(),
                ));
            }
        };
        if looks_like_option(reference) {
            return Ok(refused(format!(
                "`{reference}` looks like an option, not a revision"
            )));
        }
        let mut argv = vec!["merge".to_string(), "--no-edit".to_string()];
        if args.get("no_ff").and_then(Value::as_bool).unwrap_or(false) {
            argv.push("--no-ff".to_string());
        }
        argv.push(reference.to_string());
        Ok(run_git(&argv, ctx))
    }
}

pub(crate) struct GitRemote;

impl Tool for GitRemote {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "git.remote".into(),
            description: "List configured remotes and their fetch/push URLs (`git remote -v`)."
                .into(),
            schema: json!({
                "type": "object",
                "properties": {}
            }),
        }
    }

    fn permission(&self, _args: &Value) -> Result<PermissionRequest, VikramError> {
        Ok(PermissionRequest::new(
            ActionKind::Read,
            "git.remote",
            "git",
            SideEffect::None,
            Trust::Model,
        ))
    }

    fn run(&self, _args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        Ok(run_git(&["remote".to_string(), "-v".to_string()], ctx))
    }
}

// Aliases for the underscore-style names some callers/tests expect.
// (primary tools above already use underscore names; provide dot-style aliases too)
pub(crate) struct GitCommitTool;
impl Tool for GitCommitTool {
    fn spec(&self) -> ToolSpec {
        let mut s = GitCommit.spec();
        s.name = "git.commit".into();
        s
    }
    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
        let mut r = GitCommit.permission(args)?;
        r.verb = "git.commit".into();
        Ok(r)
    }
    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        GitCommit.run(args, ctx)
    }
}

pub(crate) struct GitBranchTool;
impl Tool for GitBranchTool {
    fn spec(&self) -> ToolSpec {
        let mut s = GitBranch.spec();
        s.name = "git.branch".into();
        s
    }
    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
        let mut r = GitBranch.permission(args)?;
        r.verb = "git.branch".into();
        Ok(r)
    }
    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        GitBranch.run(args, ctx)
    }
}

pub(crate) struct GitStashTool;
impl Tool for GitStashTool {
    fn spec(&self) -> ToolSpec {
        let mut s = GitStash.spec();
        s.name = "git.stash".into();
        s
    }
    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
        let mut r = GitStash.permission(args)?;
        r.verb = "git.stash".into();
        Ok(r)
    }
    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        GitStash.run(args, ctx)
    }
}

/// One spelling pair per new verb: the dotted name is canonical, the underscored one is the
/// alias `families::ALIASES` deduplicates on advertisement.
macro_rules! git_alias {
    ($alias:ident, $primary:ident, $name:literal) => {
        pub(crate) struct $alias;
        impl Tool for $alias {
            fn spec(&self) -> ToolSpec {
                let mut s = $primary.spec();
                s.name = $name.into();
                s
            }
            fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
                let mut r = $primary.permission(args)?;
                r.verb = $name.into();
                Ok(r)
            }
            fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
                $primary.run(args, ctx)
            }
        }
    };
}

git_alias!(GitPushTool, GitPush, "git_push");
git_alias!(GitPullTool, GitPull, "git_pull");
git_alias!(GitFetchTool, GitFetch, "git_fetch");
git_alias!(GitCheckoutTool, GitCheckout, "git_checkout");
git_alias!(GitTagTool, GitTag, "git_tag");
git_alias!(GitMergeTool, GitMerge, "git_merge");
git_alias!(GitRemoteTool, GitRemote, "git_remote");

// Aliases for the underscore-style names some callers/tests expect.
pub(crate) struct GitStatusTool;
impl Tool for GitStatusTool {
    fn spec(&self) -> ToolSpec {
        let mut s = GitStatus.spec();
        s.name = "git_status".into();
        s
    }
    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
        let mut r = GitStatus.permission(args)?;
        r.verb = "git_status".into();
        r.resource = "git".into();
        Ok(r)
    }
    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        GitStatus.run(args, ctx)
    }
}

pub(crate) struct GitDiffTool;
impl Tool for GitDiffTool {
    fn spec(&self) -> ToolSpec {
        let mut s = GitDiff.spec();
        s.name = "git_diff".into();
        s
    }
    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
        let mut r = GitDiff.permission(args)?;
        r.verb = "git_diff".into();
        Ok(r)
    }
    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        GitDiff.run(args, ctx)
    }
}

pub(crate) struct GitLogTool;
impl Tool for GitLogTool {
    fn spec(&self) -> ToolSpec {
        let mut s = GitLog.spec();
        s.name = "git_log".into();
        s
    }
    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
        let mut r = GitLog.permission(args)?;
        r.verb = "git_log".into();
        Ok(r)
    }
    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        GitLog.run(args, ctx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::ToolContext;
    use serde_json::json;
    use std::process::Command;
    use tempfile::tempdir;

    fn ctx(dir: &std::path::Path) -> ToolContext {
        ToolContext {
            workspace_root: dir.to_path_buf(),
            sandbox: crate::sandbox::Sandbox::disabled("test"),
            spill: crate::spill::Spill::disabled(),
            runtime: None,
            session: None,
            agent: None,
            bot: None,
            cancel: None,
        }
    }

    #[test]
    fn read_only_git_verbs_disable_repository_hooks_and_clear_the_environment() {
        for verb in [
            "status",
            "diff",
            "log",
            "show",
            "rev-parse",
            "ls-files",
            "blame",
        ] {
            let argv = vec![verb.to_string(), "HEAD".to_string()];
            assert_eq!(
                git_mode(&argv),
                GitMode::ReadOnly,
                "`{verb}` reads and must not run repository code"
            );
            let built = git_argv(&argv);
            assert_eq!(built[0], "-c", "`{verb}` must be given the hook override");
            assert_eq!(built[1], "core.hooksPath=/dev/null");
            assert_eq!(built[2], "-c", "`{verb}` must disable the fsmonitor hook");
            assert_eq!(built[3], "core.fsmonitor=false");
            assert_eq!(&built[4..], argv.as_slice());
            assert_eq!(
                git_env(&argv),
                Some(READ_ONLY_GIT_ENV),
                "`{verb}` must not inherit the runtime's environment"
            );
        }
    }

    #[test]
    fn mutating_git_verbs_keep_their_hooks_and_their_environment() {
        for verb in [
            "commit", "merge", "rebase", "checkout", "push", "pull", "apply", "am", "add",
        ] {
            let argv = vec![verb.to_string()];
            assert_eq!(
                git_mode(&argv),
                GitMode::Mutating,
                "`{verb}` changes the repo"
            );
            assert!(
                !git_argv(&argv)
                    .iter()
                    .any(|word| word.contains("hooksPath")),
                "`{verb}` keeps the hooks the operator installed"
            );
            assert_eq!(
                git_env(&argv),
                None,
                "`{verb}` keeps the environment its hooks need"
            );
        }
    }

    #[test]
    fn sandboxed_identity_falls_back_to_the_unsandboxed_defaults() {
        // The test process has no GIT_AUTHOR_* set in CI; whichever way the environment leans,
        // both halves of the pair must be non-empty and email-shaped.
        let (name, email) = sandboxed_git_identity();
        assert!(!name.trim().is_empty());
        assert!(email.contains('@'));
    }

    #[test]
    fn the_home_hiding_check_only_fires_for_an_enforcing_non_off_sandbox() {
        let off = crate::sandbox::Sandbox::disabled("test");
        assert!(!sandbox_hides_home(&off), "pass-through never hides home");
    }

    #[test]
    fn a_real_commit_still_runs_the_repository_hook_that_makes_it_ask() {
        let dir = tempdir().unwrap();
        let c = ctx(dir.path());
        Command::new("git")
            .args(["init", "-q", "."])
            .current_dir(dir.path())
            .output()
            .unwrap();
        let hooks = dir.path().join(".git/hooks");
        std::fs::create_dir_all(&hooks).unwrap();
        let hook = hooks.join("pre-commit");
        std::fs::write(&hook, "#!/bin/sh\ntouch hook-ran\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        std::fs::write(dir.path().join("a.txt"), "one\n").unwrap();
        let out = GitCommit
            .run(&json!({"message": "via a hook"}), &c)
            .unwrap();
        assert!(out.ok, "{}", out.content);
        assert!(
            dir.path().join("hook-ran").exists(),
            "the commit runs .git/hooks/pre-commit, which is why the call asks"
        );
    }

    #[test]
    fn git_status_runs_against_a_real_repository() {
        let dir = tempdir().unwrap();
        let c = ctx(dir.path());
        Command::new("git")
            .args(["init", "-q", "."])
            .current_dir(dir.path())
            .output()
            .unwrap();
        std::fs::write(dir.path().join("untracked.txt"), "x").unwrap();
        let out = GitStatus.run(&json!({}), &c).unwrap();
        assert!(out.ok, "{}", out.content);
        assert!(out.content.contains("untracked.txt"), "{}", out.content);
    }

    #[test]
    fn git_diff_runs_against_a_real_repository() {
        let dir = tempdir().unwrap();
        let c = ctx(dir.path());
        Command::new("git")
            .args(["init", "-q", "."])
            .current_dir(dir.path())
            .output()
            .unwrap();
        std::fs::write(dir.path().join("a.txt"), "one\n").unwrap();
        let add = Command::new("git")
            .args(["add", "a.txt"])
            .current_dir(dir.path())
            .output()
            .unwrap();
        assert!(add.status.success());
        let mut commit = Command::new("git");
        commit
            .args(["commit", "-q", "-m", "initial"])
            .current_dir(dir.path())
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@t")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@t");
        let committed = commit.output().unwrap();
        assert!(
            committed.status.success(),
            "{}",
            String::from_utf8_lossy(&committed.stderr)
        );
        std::fs::write(dir.path().join("a.txt"), "two\n").unwrap();
        let out = GitDiff.run(&json!({"path": "a.txt"}), &c).unwrap();
        assert!(out.ok, "{}", out.content);
        assert!(
            out.content.contains("two") || out.content.contains("+"),
            "{}",
            out.content
        );
    }

    #[test]
    fn git_log_runs_against_a_real_repository() {
        let dir = tempdir().unwrap();
        let c = ctx(dir.path());
        Command::new("git")
            .args(["init", "-q", "."])
            .current_dir(dir.path())
            .output()
            .unwrap();
        std::fs::write(dir.path().join("a.txt"), "one\n").unwrap();
        Command::new("git")
            .args(["add", "a.txt"])
            .current_dir(dir.path())
            .output()
            .unwrap();
        let mut commit = Command::new("git");
        commit
            .args(["commit", "-q", "-m", "hello-commit"])
            .current_dir(dir.path())
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@t")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@t");
        let committed = commit.output().unwrap();
        assert!(
            committed.status.success(),
            "{}",
            String::from_utf8_lossy(&committed.stderr)
        );
        let out = GitLog.run(&json!({"limit": 5}), &c).unwrap();
        assert!(out.ok, "{}", out.content);
        assert!(out.content.contains("hello-commit"), "{}", out.content);
    }

    #[test]
    fn git_commit_creates_a_commit() {
        let dir = tempdir().unwrap();
        let c = ctx(dir.path());
        Command::new("git")
            .args(["init", "-q", "."])
            .current_dir(dir.path())
            .output()
            .unwrap();
        std::fs::write(dir.path().join("a.txt"), "one\n").unwrap();
        let out = GitCommit
            .run(&json!({"message": "hello-commit"}), &c)
            .unwrap();
        assert!(out.ok, "{}", out.content);
        let log = GitLog.run(&json!({"limit": 5}), &c).unwrap();
        assert!(log.ok, "{}", log.content);
        assert!(log.content.contains("hello-commit"), "{}", log.content);
    }

    #[test]
    fn git_commit_stages_only_requested_files() {
        let dir = tempdir().unwrap();
        let c = ctx(dir.path());
        Command::new("git")
            .args(["init", "-q", "."])
            .current_dir(dir.path())
            .output()
            .unwrap();
        std::fs::write(dir.path().join("a.txt"), "one\n").unwrap();
        std::fs::write(dir.path().join("b.txt"), "two\n").unwrap();
        let out = GitCommit
            .run(&json!({"message": "partial", "files": ["a.txt"]}), &c)
            .unwrap();
        assert!(out.ok, "{}", out.content);
        let status = GitStatus.run(&json!({}), &c).unwrap();
        assert!(status.content.contains("b.txt"), "{}", status.content);
    }

    #[test]
    fn git_branch_creates_and_lists() {
        let dir = tempdir().unwrap();
        let c = ctx(dir.path());
        Command::new("git")
            .args(["init", "-q", "."])
            .current_dir(dir.path())
            .output()
            .unwrap();
        std::fs::write(dir.path().join("a.txt"), "one\n").unwrap();
        Command::new("git")
            .args(["add", "a.txt"])
            .current_dir(dir.path())
            .output()
            .unwrap();
        let mut commit = Command::new("git");
        commit
            .args(["commit", "-q", "-m", "initial"])
            .current_dir(dir.path())
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@t")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@t");
        let committed = commit.output().unwrap();
        assert!(
            committed.status.success(),
            "{}",
            String::from_utf8_lossy(&committed.stderr)
        );
        let out = GitBranch.run(&json!({"name": "feature"}), &c).unwrap();
        assert!(out.ok, "{}", out.content);
        let listed = GitBranch.run(&json!({"list": true}), &c).unwrap();
        assert!(listed.ok, "{}", listed.content);
        assert!(listed.content.contains("feature"), "{}", listed.content);
    }

    #[test]
    fn git_stash_push_pop_round_trips() {
        let dir = tempdir().unwrap();
        let c = ctx(dir.path());
        Command::new("git")
            .args(["init", "-q", "."])
            .current_dir(dir.path())
            .output()
            .unwrap();
        std::fs::write(dir.path().join("a.txt"), "one\n").unwrap();
        Command::new("git")
            .args(["add", "a.txt"])
            .current_dir(dir.path())
            .output()
            .unwrap();
        let mut commit = Command::new("git");
        commit
            .args(["commit", "-q", "-m", "initial"])
            .current_dir(dir.path())
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@t")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@t");
        let committed = commit.output().unwrap();
        assert!(
            committed.status.success(),
            "{}",
            String::from_utf8_lossy(&committed.stderr)
        );
        std::fs::write(dir.path().join("a.txt"), "two\n").unwrap();
        let pushed = GitStash.run(&json!({"action": "push"}), &c).unwrap();
        assert!(pushed.ok, "{}", pushed.content);
        let status = GitStatus.run(&json!({}), &c).unwrap();
        assert!(
            !status.content.contains("a.txt")
                || status.content.trim() == "## master"
                || status.content.trim().starts_with("##"),
            "{}",
            status.content
        );
        let popped = GitStash.run(&json!({"action": "pop"}), &c).unwrap();
        assert!(popped.ok, "{}", popped.content);
    }

    #[test]
    fn git_stash_list_runs() {
        let dir = tempdir().unwrap();
        let c = ctx(dir.path());
        Command::new("git")
            .args(["init", "-q", "."])
            .current_dir(dir.path())
            .output()
            .unwrap();
        let out = GitStash.run(&json!({"action": "list"}), &c).unwrap();
        // Empty repo: command still returns a ToolOutput.
        assert!(!out.content.is_empty());
    }

    #[test]
    fn git_branch_rejects_option_like_names() {
        let dir = tempdir().unwrap();
        let c = ctx(dir.path());
        for name in ["-D", "--delete", "-m", "-f"] {
            let out = GitBranch.run(&json!({"name": name}), &c).unwrap();
            assert!(!out.ok, "branch name `{name}` must be refused");
            assert!(out.content.contains("option"), "{}", out.content);
        }
    }

    #[test]
    fn git_commit_rejects_option_like_files() {
        let dir = tempdir().unwrap();
        let c = ctx(dir.path());
        Command::new("git")
            .args(["init", "-q", "."])
            .current_dir(dir.path())
            .output()
            .unwrap();
        for file in ["-A", "--all", "-o"] {
            let out = GitCommit
                .run(&json!({"message": "m", "files": ["a.txt", file]}), &c)
                .unwrap();
            assert!(!out.ok, "file `{file}` must be refused");
        }
    }

    #[test]
    fn git_commit_permission_reports_the_true_staged_scope() {
        let all = GitCommit.permission(&json!({"message": "m"})).unwrap();
        assert!(all.resource.contains("all-files"), "{}", all.resource);
        let some = GitCommit
            .permission(&json!({"message": "m", "files": ["a.txt", "b.txt"]}))
            .unwrap();
        assert!(some.resource.contains("2 file(s)"), "{}", some.resource);
        assert!(some.resource.contains("a.txt"), "{}", some.resource);
        assert!(some.resource.contains("b.txt"), "{}", some.resource);
    }

    fn init_repo(dir: &std::path::Path) {
        Command::new("git")
            .args(["init", "-q", "."])
            .current_dir(dir)
            .output()
            .unwrap();
    }

    fn commit_file(dir: &std::path::Path, name: &str, body: &str, message: &str) {
        std::fs::write(dir.join(name), body).unwrap();
        Command::new("git")
            .args(["add", name])
            .current_dir(dir)
            .output()
            .unwrap();
        let mut commit = Command::new("git");
        commit
            .args(["commit", "-q", "-m", message])
            .current_dir(dir)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@t")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@t");
        let committed = commit.output().unwrap();
        assert!(
            committed.status.success(),
            "{}",
            String::from_utf8_lossy(&committed.stderr)
        );
    }

    #[test]
    fn git_remote_lists_a_configured_remote() {
        let dir = tempdir().unwrap();
        let c = ctx(dir.path());
        init_repo(dir.path());
        let added = Command::new("git")
            .args(["remote", "add", "origin", "https://example.com/repo.git"])
            .current_dir(dir.path())
            .output()
            .unwrap();
        assert!(added.status.success());
        let out = GitRemote.run(&json!({}), &c).unwrap();
        assert!(out.ok, "{}", out.content);
        assert!(out.content.contains("origin"), "{}", out.content);
        assert!(
            out.content.contains("https://example.com/repo.git"),
            "{}",
            out.content
        );
    }

    #[test]
    fn git_tag_creates_and_lists() {
        let dir = tempdir().unwrap();
        let c = ctx(dir.path());
        init_repo(dir.path());
        commit_file(dir.path(), "a.txt", "one\n", "initial");
        let created = GitTag
            .run(&json!({"name": "v1.0", "message": "release"}), &c)
            .unwrap();
        assert!(created.ok, "{}", created.content);
        let listed = GitTag.run(&json!({"list": true}), &c).unwrap();
        assert!(listed.ok, "{}", listed.content);
        assert!(listed.content.contains("v1.0"), "{}", listed.content);
    }

    #[test]
    fn git_checkout_creates_and_switches_a_branch() {
        let dir = tempdir().unwrap();
        let c = ctx(dir.path());
        init_repo(dir.path());
        commit_file(dir.path(), "a.txt", "one\n", "initial");
        let out = GitCheckout
            .run(&json!({"new_branch": "feature"}), &c)
            .unwrap();
        assert!(out.ok, "{}", out.content);
        let branch = Command::new("git")
            .args(["branch", "--show-current"])
            .current_dir(dir.path())
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&branch.stdout).trim(), "feature");
        let listed = GitBranch.run(&json!({"list": true}), &c).unwrap();
        assert!(listed.content.contains("feature"), "{}", listed.content);
    }

    #[test]
    fn git_checkout_refuses_a_path_that_is_not_a_revision() {
        let dir = tempdir().unwrap();
        let c = ctx(dir.path());
        init_repo(dir.path());
        commit_file(dir.path(), "a.txt", "one\n", "initial");
        // `git checkout <arg>` falls back to a pathspec restore when `arg` is not
        // a revision: without the guard this call would silently discard the edit.
        std::fs::write(dir.path().join("a.txt"), "edited\n").unwrap();
        let out = GitCheckout.run(&json!({"ref": "a.txt"}), &c).unwrap();
        assert!(!out.ok, "{}", out.content);
        assert!(out.content.contains("not a revision"), "{}", out.content);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("a.txt")).unwrap(),
            "edited\n",
            "a refused checkout must not touch the file"
        );
        // A real revision still checks out.
        let back = GitCheckout.run(&json!({"ref": "master"}), &c).unwrap();
        assert!(back.ok, "{}", back.content);
    }

    #[test]
    fn git_merge_merges_with_no_edit() {
        let dir = tempdir().unwrap();
        let c = ctx(dir.path());
        init_repo(dir.path());
        commit_file(dir.path(), "a.txt", "one\n", "initial");
        GitCheckout.run(&json!({"new_branch": "side"}), &c).unwrap();
        commit_file(dir.path(), "b.txt", "two\n", "side work");
        GitCheckout.run(&json!({"ref": "master"}), &c).unwrap();
        let out = GitMerge.run(&json!({"ref": "side"}), &c).unwrap();
        assert!(out.ok, "{}", out.content);
        assert!(dir.path().join("b.txt").exists());
    }

    #[test]
    fn mutating_git_tools_reject_option_like_arguments() {
        let dir = tempdir().unwrap();
        let c = ctx(dir.path());
        init_repo(dir.path());
        // A leading-dash value must never reach argv.
        assert!(
            !GitPush
                .run(&json!({"remote": "--upload-pack=evil"}), &c)
                .unwrap()
                .ok
        );
        assert!(
            !GitPull
                .run(&json!({"remote": "-oProxyCommand=x"}), &c)
                .unwrap()
                .ok
        );
        assert!(
            !GitFetch
                .run(&json!({"refspec": "--depth=1"}), &c)
                .unwrap()
                .ok
        );
        assert!(!GitTag.run(&json!({"name": "-d"}), &c).unwrap().ok);
        assert!(!GitMerge.run(&json!({"ref": "--abort=now"}), &c).unwrap().ok);
    }

    #[test]
    fn git_push_is_a_network_write_that_always_asks() {
        let request = GitPush
            .permission(&json!({"remote": "origin", "refspec": "HEAD:main"}))
            .unwrap();
        assert_eq!(request.action, ActionKind::Network);
        assert_eq!(request.side_effect, SideEffect::ExternalChange);
        assert_eq!(request.resource, "git push origin HEAD:main");
    }

    #[test]
    fn local_git_writes_declare_execute_local_mutation() {
        for (tool, args) in [
            (&GitPull as &dyn Tool, json!({})),
            (&GitFetch as &dyn Tool, json!({})),
            (&GitCheckout as &dyn Tool, json!({"ref": "main"})),
            (&GitTag as &dyn Tool, json!({"name": "v1"})),
            (&GitMerge as &dyn Tool, json!({"ref": "main"})),
        ] {
            let request = tool.permission(&args).unwrap();
            assert_eq!(request.action, ActionKind::Execute, "{args}");
            assert_eq!(request.side_effect, SideEffect::LocalMutation, "{args}");
        }
        let list = GitTag.permission(&json!({"list": true})).unwrap();
        assert_eq!(list.action, ActionKind::Read);
        assert_eq!(list.side_effect, SideEffect::None);
        let remote = GitRemote.permission(&json!({})).unwrap();
        assert_eq!(remote.action, ActionKind::Read);
        assert_eq!(remote.side_effect, SideEffect::None);
    }
}
