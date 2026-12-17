//! Process control beyond `process` list|kill: start a command detached, restart one, or send it
//! a signal. A started process is observable through the same plumbing `shell.run background`
//! uses — its output lands in the session spool and `output.read`/`fs.read` page the log, and the
//! watcher thread writes `[background] exit N` when it finishes.

use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;
use vikram_contracts::{ActionKind, PermissionRequest, SideEffect, Trust, VikramError};

use crate::tools::shell::{self, ShellCall};
use crate::tools::*;

/// What `process.start` needs to launch a command again: the same triple a start call carries.
#[derive(Clone)]
struct StartedSpec {
    command: String,
    cwd: Option<PathBuf>,
    env: Vec<(String, String)>,
}

/// Pids `process.start` launched in this process, so `process.restart` can relaunch the same
/// command without the caller re-sending it. Process-local like the plan map: a restart after a
/// runtime restart has no record, and the tool says so rather than guessing.
fn started() -> &'static Mutex<HashMap<u32, StartedSpec>> {
    static STARTED: std::sync::OnceLock<Mutex<HashMap<u32, StartedSpec>>> =
        std::sync::OnceLock::new();
    STARTED.get_or_init(Default::default)
}

fn positive_pid(args: &Value) -> Result<u32, VikramError> {
    let pid = arg_i64(args, "pid")?;
    if pid <= 0 || pid > u32::MAX as i64 {
        return Err(VikramError::ToolInput(format!(
            "argument `pid` must be a positive integer, not {pid}"
        )));
    }
    Ok(pid as u32)
}

fn refuse_own_tree(pid: u32) -> Result<(), VikramError> {
    if crate::tools::process::kills_own_tree(pid as i64) {
        return Err(VikramError::ProviderRejected(format!(
            "refusing to signal pid {pid}: it is the runtime's own process or an ancestor"
        )));
    }
    Ok(())
}

/// The `cwd`/`env` pair `process.start` and `process.restart` share. `cwd` resolves inside the
/// workspace like every other path argument; `env` is a flat string map.
type StartTarget = (Option<PathBuf>, Vec<(String, String)>);

fn start_args(args: &Value, ctx: &ToolContext) -> Result<StartTarget, VikramError> {
    let cwd = match args.get("cwd") {
        None | Some(Value::Null) => None,
        Some(Value::String(raw)) => {
            let (resolved, _display) = canonical_resource(&ctx.workspace_root, raw)?;
            Some(resolved)
        }
        Some(_) => {
            return Err(VikramError::ToolInput(
                "argument `cwd` must be a string".into(),
            ));
        }
    };
    let mut env = Vec::new();
    match args.get("env") {
        None | Some(Value::Null) => {}
        Some(Value::Object(map)) => {
            for (key, value) in map {
                let Some(value) = value.as_str() else {
                    return Err(VikramError::ToolInput(format!(
                        "argument `env.{key}` must be a string"
                    )));
                };
                if key.is_empty() {
                    return Err(VikramError::ToolInput(
                        "argument `env` keys must not be empty".into(),
                    ));
                }
                env.push((key.clone(), value.to_owned()));
            }
        }
        Some(_) => {
            return Err(VikramError::ToolInput(
                "argument `env` must be an object of strings".into(),
            ));
        }
    }
    Ok((cwd, env))
}

/// Launch through the same background path `shell.run background=true` uses, then record the pid
/// so `process.restart` can relaunch it.
fn launch(call: ShellCall, ctx: &ToolContext) -> (Option<u32>, ToolOutput) {
    let spawn = shell::spawn_in_background(&call, ctx);
    (spawn.pid, spawn.output)
}

#[cfg(unix)]
fn signal_pid(
    pid: u32,
    sig: i32,
    _sandbox: &crate::sandbox::Sandbox,
    _workspace_root: &std::path::Path,
) -> Result<(), String> {
    // SAFETY: `kill` is a plain syscall wrapper; pid and sig are validated by the caller.
    if unsafe { libc::kill(pid as libc::pid_t, sig) } == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error().to_string())
    }
}

/// Whether `pid` still exists. `kill(pid, 0)` is the portable existence probe on unix.
#[cfg(unix)]
fn pid_alive(pid: u32) -> bool {
    // SAFETY: signal 0 sends nothing; it only asks whether the pid exists.
    (unsafe { libc::kill(pid as libc::pid_t, 0) }) == 0
}

/// SIGTERM, then SIGKILL if the process has not left after a short grace period — the same
/// escalation `process.restart` needs before it can start a replacement.
#[cfg(unix)]
fn terminate_pid(
    pid: u32,
    sandbox: &crate::sandbox::Sandbox,
    workspace_root: &std::path::Path,
) -> Result<String, String> {
    signal_pid(pid, libc::SIGTERM, sandbox, workspace_root)?;
    for _ in 0..40 {
        if !pid_alive(pid) {
            return Ok(format!("sent SIGTERM to pid {pid}; it exited"));
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    signal_pid(pid, libc::SIGKILL, sandbox, workspace_root)?;
    Ok(format!("pid {pid} ignored SIGTERM; sent SIGKILL"))
}

#[cfg(windows)]
fn terminate_pid(
    pid: u32,
    sandbox: &crate::sandbox::Sandbox,
    workspace_root: &std::path::Path,
) -> Result<String, String> {
    let mut cmd = std::process::Command::new("taskkill");
    cmd.args(["/PID", &pid.to_string()]);
    sandbox
        .wrap_command_enforced(&mut cmd, workspace_root)
        .map_err(|e| format!("taskkill refused by sandbox: {e}"))?;
    let termed = cmd.output().map_err(|e| e.to_string())?;
    if termed.status.success() {
        return Ok(format!("taskkill /PID {pid}"));
    }
    let mut cmd = std::process::Command::new("taskkill");
    cmd.args(["/PID", &pid.to_string(), "/F"]);
    sandbox
        .wrap_command_enforced(&mut cmd, workspace_root)
        .map_err(|e| format!("taskkill refused by sandbox: {e}"))?;
    let killed = cmd.output().map_err(|e| e.to_string())?;
    if killed.status.success() {
        Ok(format!("taskkill /PID {pid} /F"))
    } else {
        Err(format!(
            "taskkill could not stop pid {pid}: {}",
            String::from_utf8_lossy(&killed.stderr).trim()
        ))
    }
}

pub(crate) struct ProcessStart;

impl Tool for ProcessStart {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "process.start".into(),
            description: "Start a shell command detached: it keeps running after the call \
                          returns, its output goes to a log the session's `output.read` (or \
                          `fs.read` on the path) pages, and the pid is what `process.signal` \
                          and `process.restart` take."
                .into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "command": {"type": "string", "description": "shell command to run detached"},
                    "cwd": {"type": "string", "description": "working directory inside the workspace (default: workspace root)"},
                    "env": {
                        "type": "object",
                        "additionalProperties": {"type": "string"},
                        "description": "extra environment variables for the command"
                    }
                },
                "required": ["command"]
            }),
        }
    }

    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
        // The verb is `shell.run` on purpose: the command denylist — `rm -rf`, network writes,
        // `git push` without `security.allow_push` — only scans verbs it knows are command
        // lines, and this call is exactly that. Reporting the shell verb is also what a saved
        // `shell.run` allow rule should cover.
        let command = args
            .get("command")
            .and_then(Value::as_str)
            .unwrap_or("process.start");
        let side_effect = if looks_destructive(command) {
            SideEffect::Destructive
        } else {
            SideEffect::ExternalChange
        };
        Ok(PermissionRequest::new(
            ActionKind::Execute,
            "shell.run",
            command.to_owned(),
            side_effect,
            Trust::Model,
        ))
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let command = arg_str(args, "command")?;
        let (cwd, env) = start_args(args, ctx)?;
        let spec = StartedSpec {
            command: command.clone(),
            cwd: cwd.clone(),
            env: env.clone(),
        };
        let call = ShellCall::detached(command, cwd, env);
        let (pid, output) = launch(call, ctx);
        if let Some(pid) = pid {
            started().lock().expect("started lock").insert(pid, spec);
        }
        Ok(output)
    }
}

pub(crate) struct ProcessRestart;

impl Tool for ProcessRestart {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "process.restart".into(),
            description: "Stop a process and start it again. For a pid `process.start` launched, \
                          the recorded command/cwd/env is reused; for anything else pass \
                          `command` (and optionally `cwd`/`env`)."
                .into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "pid": {"type": "integer", "description": "process to stop before restarting"},
                    "command": {"type": "string", "description": "command to start; defaults to the recorded one for this pid"},
                    "cwd": {"type": "string", "description": "working directory inside the workspace"},
                    "env": {
                        "type": "object",
                        "additionalProperties": {"type": "string"},
                        "description": "extra environment variables"
                    }
                },
                "required": ["pid"]
            }),
        }
    }

    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
        let pid = positive_pid(args)?;
        refuse_own_tree(pid)?;
        let command = args
            .get("command")
            .and_then(Value::as_str)
            .unwrap_or("process.restart");
        Ok(PermissionRequest::new(
            ActionKind::Execute,
            "process.restart",
            format!("process.restart pid={pid} {command}"),
            SideEffect::Destructive,
            Trust::Model,
        ))
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let pid = positive_pid(args)?;
        refuse_own_tree(pid)?;
        let spec = match args.get("command").and_then(Value::as_str) {
            Some(command) => {
                let (cwd, env) = start_args(args, ctx)?;
                StartedSpec {
                    command: command.to_owned(),
                    cwd,
                    env,
                }
            }
            None => match started().lock().expect("started lock").remove(&pid) {
                Some(spec) => spec,
                None => {
                    return Ok(ToolOutput {
                        content: format!(
                            "no record of how pid {pid} was started; pass `command` (and \
                             optionally `cwd`/`env`) to restart it anyway"
                        ),
                        ok: false,
                    });
                }
            },
        };
        let stopped = match terminate_pid(pid, &ctx.sandbox, &ctx.workspace_root) {
            Ok(note) => note,
            Err(error) => {
                return Ok(ToolOutput {
                    content: format!("could not stop pid {pid}: {error}"),
                    ok: false,
                });
            }
        };
        let call = ShellCall::detached(spec.command.clone(), spec.cwd.clone(), spec.env.clone());
        let (new_pid, output) = launch(call, ctx);
        if let Some(new_pid) = new_pid {
            started()
                .lock()
                .expect("started lock")
                .insert(new_pid, spec);
        }
        let mut content = format!("[restart] {stopped}\n{}", output.content);
        if !output.ok {
            content.push_str(&format!(
                "\n[restart] pid {pid} was stopped but the new command failed to start"
            ));
        }
        Ok(ToolOutput {
            content,
            ok: output.ok,
        })
    }
}

/// The signals `process.signal` accepts, mapped to what they mean.
#[derive(Clone, Copy)]
enum Signal {
    Term,
    Kill,
    Hup,
    Int,
    Quit,
}

impl Signal {
    fn parse(raw: &str) -> Option<Self> {
        match raw {
            "term" => Some(Self::Term),
            "kill" => Some(Self::Kill),
            "hup" => Some(Self::Hup),
            "int" => Some(Self::Int),
            "quit" => Some(Self::Quit),
            _ => None,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Term => "term",
            Self::Kill => "kill",
            Self::Hup => "hup",
            Self::Int => "int",
            Self::Quit => "quit",
        }
    }
}

pub(crate) struct ProcessSignal;

impl Tool for ProcessSignal {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "process.signal".into(),
            description: "Send a signal to a process: `term` (SIGTERM, default), `kill` \
                          (SIGKILL), `hup`, `int` or `quit`."
                .into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "pid": {"type": "integer", "description": "process to signal"},
                    "signal": {
                        "type": "string",
                        "enum": ["term", "kill", "hup", "int", "quit"],
                        "description": "signal to send (default: term)"
                    }
                },
                "required": ["pid"]
            }),
        }
    }

    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
        let pid = positive_pid(args)?;
        refuse_own_tree(pid)?;
        let signal = args.get("signal").and_then(Value::as_str).unwrap_or("term");
        // Every signal offered can end the process, so the whole tool is destructive rather
        // than only `kill`: `term`/`int`/`quit`/`hup` all default-terminate.
        Ok(PermissionRequest::new(
            ActionKind::Execute,
            "process.signal",
            format!("process.signal pid={pid} sig={signal}"),
            SideEffect::Destructive,
            Trust::Model,
        ))
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let pid = positive_pid(args)?;
        refuse_own_tree(pid)?;
        let signal = match args.get("signal").and_then(Value::as_str) {
            None => Signal::Term,
            Some(raw) => match Signal::parse(raw) {
                Some(signal) => signal,
                None => {
                    return Ok(ToolOutput {
                        content: format!(
                            "unknown signal `{raw}`; expected term, kill, hup, int or quit"
                        ),
                        ok: false,
                    });
                }
            },
        };
        #[cfg(unix)]
        let sig = match signal {
            Signal::Term => libc::SIGTERM,
            Signal::Kill => libc::SIGKILL,
            Signal::Hup => libc::SIGHUP,
            Signal::Int => libc::SIGINT,
            Signal::Quit => libc::SIGQUIT,
        };
        #[cfg(windows)]
        {
            // Windows has no signals; only termination maps onto taskkill.
            if !matches!(signal, Signal::Term | Signal::Kill) {
                return Ok(ToolOutput {
                    content: format!(
                        "signal `{}` is not supported on windows; use `term` or `kill`",
                        signal.as_str()
                    ),
                    ok: false,
                });
            }
        }
        #[cfg(unix)]
        let result = signal_pid(pid, sig, &ctx.sandbox, &ctx.workspace_root)
            .map(|()| format!("sent {} to pid {pid}", signal.as_str()));
        #[cfg(windows)]
        let result = {
            let mut cmd = std::process::Command::new("taskkill");
            cmd.arg("/PID").arg(pid.to_string());
            if matches!(signal, Signal::Kill) {
                cmd.arg("/F");
            }
            ctx.sandbox
                .wrap_command_enforced(&mut cmd, &ctx.workspace_root)
                .map_err(|e| format!("taskkill refused by sandbox: {e}"))
                .and_then(|()| cmd.output().map_err(|e| e.to_string()))
                .and_then(|output| {
                    if output.status.success() {
                        Ok(format!(
                            "taskkill /PID {pid}{}",
                            if matches!(signal, Signal::Kill) {
                                " /F"
                            } else {
                                ""
                            }
                        ))
                    } else {
                        Err(format!(
                            "taskkill failed for pid {pid}: {}",
                            String::from_utf8_lossy(&output.stderr).trim()
                        ))
                    }
                })
        };
        Ok(match result {
            Ok(note) => ToolOutput {
                content: carried(format!("{note} (signal {})", signal.as_str()), ctx),
                ok: true,
            },
            Err(error) => ToolOutput {
                content: format!("could not signal pid {pid}: {error}"),
                ok: false,
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn ctx(dir: &std::path::Path) -> ToolContext {
        ToolContext {
            workspace_root: dir.to_path_buf(),
            ..ToolContext::default()
        }
    }

    /// The pid a `process.start` answer names, read back out of its `(pid N)` marker rather than
    /// the registry, so a parallel test's entry cannot be mistaken for this one's.
    fn reported_pid(content: &str) -> u32 {
        let at = content.find("(pid ").expect("the start names a pid") + 5;
        content[at..]
            .split(')')
            .next()
            .expect("the pid is closed")
            .trim()
            .parse()
            .expect("the pid is a number")
    }

    #[test]
    fn process_start_runs_a_command_and_reports_a_pid() {
        let dir = tempfile::tempdir().unwrap();
        let c = ctx(dir.path());
        let out = ProcessStart
            .run(&json!({"command": "echo hello-from-start"}), &c)
            .unwrap();
        assert!(out.ok, "{}", out.content);
        assert!(out.content.contains("pid"), "{}", out.content);
        assert!(
            out.content.contains("output.read") || out.content.contains("fs.read"),
            "the output names how to read the log: {}",
            out.content
        );
    }

    #[test]
    fn process_start_honours_cwd_and_env() {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        let c = ctx(dir.path());
        let out = ProcessStart
            .run(
                &json!({
                    "command": "pwd > where.txt && echo \"$MARKER\" > mark.txt",
                    "cwd": "sub",
                    "env": {"MARKER": "vikram-test"}
                }),
                &c,
            )
            .unwrap();
        assert!(out.ok, "{}", out.content);
        // The detached command may need a moment; poll briefly for the files.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            if sub.join("where.txt").exists() && sub.join("mark.txt").exists() {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the detached command never wrote its files"
            );
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        assert_eq!(
            std::fs::read_to_string(sub.join("mark.txt"))
                .unwrap()
                .trim(),
            "vikram-test"
        );
        let pwd = std::fs::read_to_string(sub.join("where.txt")).unwrap();
        assert!(
            pwd.contains("sub") || pwd.contains(dir.path().to_str().unwrap()),
            "{pwd}"
        );
    }

    #[test]
    fn process_signal_kills_a_started_sleep() {
        let dir = tempfile::tempdir().unwrap();
        let c = ctx(dir.path());
        let started_out = ProcessStart
            .run(&json!({"command": "sleep 60"}), &c)
            .unwrap();
        assert!(started_out.ok, "{}", started_out.content);
        let pid = reported_pid(&started_out.content);
        let out = ProcessSignal
            .run(&json!({"pid": pid, "signal": "kill"}), &c)
            .unwrap();
        assert!(out.ok, "{}", out.content);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        #[cfg(unix)]
        while pid_alive(pid) && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        #[cfg(unix)]
        assert!(!pid_alive(pid), "pid {pid} survived SIGKILL");
    }

    #[test]
    fn process_restart_relaunches_the_recorded_command() {
        let dir = tempfile::tempdir().unwrap();
        let c = ctx(dir.path());
        let started_out = ProcessStart
            .run(&json!({"command": "sleep 60"}), &c)
            .unwrap();
        assert!(started_out.ok, "{}", started_out.content);
        let old_pid = reported_pid(&started_out.content);
        let out = ProcessRestart.run(&json!({"pid": old_pid}), &c).unwrap();
        assert!(out.ok, "{}", out.content);
        assert!(out.content.contains("[restart]"), "{}", out.content);
        let new_pid = reported_pid(&out.content);
        assert_ne!(new_pid, old_pid, "a new process got a new pid");
        let map = started().lock().expect("started lock");
        let tracked: Vec<u32> = map.keys().copied().collect();
        assert!(
            map.contains_key(&new_pid) && !map.contains_key(&old_pid),
            "the registry tracks the replacement, not the stopped pid: {tracked:?}"
        );
        drop(map);
        // Clean up the replacement.
        let _ = ProcessSignal.run(&json!({"pid": new_pid, "signal": "kill"}), &c);
    }

    #[test]
    fn process_restart_without_a_record_needs_a_command() {
        let dir = tempfile::tempdir().unwrap();
        let c = ctx(dir.path());
        // An unrecorded pid with no command is refused before any kill is attempted.
        let mut foreign = std::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .unwrap();
        let foreign_pid = foreign.id();
        let refused = ProcessRestart
            .run(&json!({"pid": foreign_pid}), &c)
            .unwrap();
        assert!(!refused.ok, "{}", refused.content);
        assert!(refused.content.contains("no record"), "{}", refused.content);
        let _ = ProcessSignal.run(&json!({"pid": foreign_pid, "signal": "kill"}), &c);
        let _ = foreign.wait();
    }

    #[test]
    fn process_tools_validate_pid_and_signal() {
        let dir = tempfile::tempdir().unwrap();
        let c = ctx(dir.path());
        assert!(ProcessSignal.run(&json!({"pid": 0}), &c).is_err());
        let out = ProcessSignal
            .run(&json!({"pid": 1, "signal": "bogus"}), &c)
            .unwrap();
        assert!(!out.ok, "{}", out.content);
        assert!(out.content.contains("unknown signal"), "{}", out.content);
        assert!(ProcessRestart.permission(&json!({"pid": -3})).is_err());
    }

    #[test]
    fn process_start_reports_the_shell_verb_for_the_command_denylist() {
        let request = ProcessStart
            .permission(&json!({"command": "rm -rf /tmp/x"}))
            .unwrap();
        assert_eq!(request.verb, "shell.run");
        assert_eq!(request.action, ActionKind::Execute);
        assert_eq!(request.side_effect, SideEffect::Destructive);
        let plain = ProcessStart
            .permission(&json!({"command": "cargo build"}))
            .unwrap();
        assert_eq!(plain.side_effect, SideEffect::ExternalChange);
    }
}
