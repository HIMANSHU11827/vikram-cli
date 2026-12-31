//! Shared machinery for the optional Python helper backend (Kokoro TTS).
//!
//! Helpers are bundled into the crate with `include_str!`, written to
//! `$VIKRAM_HOME/helpers/` (or `~/.vikram/helpers/`) when first used, and run as one persistent
//! child process speaking newline-delimited JSON. `--check` runs a one-shot readiness probe that
//! reports whether the Python module is importable, with the module's own error when it is not.
//! Every read is bounded by a timeout and polls for cancellation so a wedged helper cannot hang a
//! turn.

use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::{CancelToken, Result, VoiceError};

pub(crate) const KOKORO_SCRIPT: &str = include_str!("../scripts/kokoro_helper.py");

/// How long a `--check` or helper startup may take before it is killed.
pub(crate) const STARTUP_TIMEOUT_SECS: u64 = 30;

/// A parsed `--check` readiness answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct HelperCheck {
    pub ready: bool,
    pub module: Option<String>,
    pub version: Option<String>,
    pub error: Option<String>,
}

impl HelperCheck {
    pub(crate) fn ready(module: impl Into<String>, version: Option<String>) -> Self {
        Self {
            ready: true,
            module: Some(module.into()),
            version,
            error: None,
        }
    }

    pub(crate) fn missing(error: impl Into<String>) -> Self {
        Self {
            ready: false,
            module: None,
            version: None,
            error: Some(error.into()),
        }
    }
}

/// Locate (or materialize) the helper script: an explicit path from config wins, otherwise the
/// embedded script is written under `<vikram home>/helpers/<name>` when missing or changed.
pub(crate) fn resolve_helper_script(
    override_path: Option<&Path>,
    embedded: &str,
    file_name: &str,
) -> Result<PathBuf> {
    if let Some(path) = override_path.filter(|path| !path.as_os_str().is_empty()) {
        if !path.is_file() {
            return Err(VoiceError::Config(format!(
                "helper script {} does not exist",
                path.display()
            )));
        }
        return Ok(path.to_path_buf());
    }
    let dir = crate::vikram_home().join("helpers");
    std::fs::create_dir_all(&dir)
        .map_err(|err| VoiceError::Config(format!("create {}: {err}", dir.display())))?;
    let path = dir.join(file_name);
    let needs_write = match std::fs::read_to_string(&path) {
        Ok(existing) => existing != embedded,
        Err(_) => true,
    };
    if needs_write {
        let tmp = dir.join(format!("{file_name}.tmp"));
        std::fs::write(&tmp, embedded)
            .map_err(|err| VoiceError::Config(format!("write {}: {err}", tmp.display())))?;
        std::fs::rename(&tmp, &path)
            .map_err(|err| VoiceError::Config(format!("place {}: {err}", path.display())))?;
    }
    Ok(path)
}

/// Run `program script --check` with a timeout and parse the JSON readiness line. A non-zero
/// exit with a JSON `{"ok":false,"error":...}` still yields `HelperCheck::missing(reason)`.
pub(crate) fn check_helper(program: &str, script: &Path, timeout_secs: u64) -> Result<HelperCheck> {
    let mut child = Command::new(program)
        .arg("-u")
        .arg(script)
        .arg("--check")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| map_spawn_error(program, err))?;
    let deadline = Instant::now() + Duration::from_secs(timeout_secs.max(1));
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let output = child
                    .wait_with_output()
                    .map_err(|err| VoiceError::Helper(format!("`{program}`: {err}")))?;
                let stdout = String::from_utf8_lossy(&output.stdout);
                for line in stdout.lines().rev() {
                    let Ok(value) = serde_json::from_str::<serde_json::Value>(line.trim()) else {
                        continue;
                    };
                    if value.get("ok").and_then(|v| v.as_bool()).is_some() {
                        let ok = value["ok"].as_bool().unwrap_or(false);
                        if ok {
                            return Ok(HelperCheck::ready(
                                value
                                    .get("module")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("unknown"),
                                value
                                    .get("version")
                                    .and_then(|v| v.as_str())
                                    .map(str::to_owned),
                            ));
                        }
                        return Ok(HelperCheck::missing(
                            value
                                .get("error")
                                .and_then(|v| v.as_str())
                                .unwrap_or("helper reported not ready"),
                        ));
                    }
                }
                let stderr = String::from_utf8_lossy(&output.stderr);
                let detail = stderr.trim();
                let reason = if detail.is_empty() {
                    format!("`{program} {} --check` exited {status}", script.display())
                } else {
                    format!("{detail}")
                };
                if status.success() {
                    return Ok(HelperCheck::missing(format!(
                        "helper readiness output was not understood: {reason}"
                    )));
                }
                return Ok(HelperCheck::missing(reason));
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(VoiceError::Timeout(timeout_secs.max(1)));
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(VoiceError::Helper(format!("`{program}`: {err}")));
            }
        }
    }
}

fn map_spawn_error(program: &str, err: std::io::Error) -> VoiceError {
    if err.kind() == std::io::ErrorKind::NotFound {
        VoiceError::MissingHelper(crate::helpers::missing_tool_message(program))
    } else {
        VoiceError::Helper(format!("cannot run `{program}`: {err}"))
    }
}

struct HelperChild {
    child: Child,
    stdin: ChildStdin,
    lines: Receiver<std::io::Result<String>>,
    stderr: Arc<Mutex<String>>,
}

impl HelperChild {
    fn stderr_text(&self) -> String {
        self.stderr
            .lock()
            .map(|value| value.trim().to_owned())
            .unwrap_or_default()
    }
}

impl Drop for HelperChild {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// One persistent JSON-line helper process. Reconnects once if the child died between requests.
pub(crate) struct JsonHelperProcess {
    program: String,
    script: PathBuf,
    args: Vec<String>,
    startup_timeout_secs: u64,
    child: Option<HelperChild>,
}

impl JsonHelperProcess {
    pub(crate) fn new(
        program: impl Into<String>,
        script: PathBuf,
        args: Vec<String>,
        startup_timeout_secs: u64,
    ) -> Self {
        Self {
            program: program.into(),
            script,
            args,
            startup_timeout_secs,
            child: None,
        }
    }

    pub(crate) fn is_running(&mut self) -> bool {
        match self.child.as_mut() {
            Some(handle) => match handle.child.try_wait() {
                Ok(None) => true,
                _ => {
                    self.child = None;
                    false
                }
            },
            None => false,
        }
    }

    /// Kill the helper and clear it; the next request starts a fresh one.
    pub(crate) fn stop(&mut self) {
        self.child = None;
    }

    fn spawn(&mut self) -> Result<()> {
        let mut command = Command::new(&self.program);
        command
            .arg("-u")
            .arg(&self.script)
            .args(&self.args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .env("PYTHONUNBUFFERED", "1");
        let mut child = command
            .spawn()
            .map_err(|err| map_spawn_error(&self.program, err))?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| VoiceError::Helper("helper has no stdin".into()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| VoiceError::Helper("helper has no stdout".into()))?;
        let stderr_pipe = child.stderr.take();
        let (tx, rx) = mpsc::channel::<std::io::Result<String>>();
        std::thread::spawn(move || {
            let reader = BufReader::new(stdout);
            for line in reader.lines() {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        let stderr = Arc::new(Mutex::new(String::new()));
        if let Some(mut pipe) = stderr_pipe {
            let stderr = Arc::clone(&stderr);
            std::thread::spawn(move || {
                let mut buffer = String::new();
                let _ = pipe.read_to_string(&mut buffer);
                if let Ok(mut slot) = stderr.lock() {
                    *slot = buffer;
                }
            });
        }
        let mut handle = HelperChild {
            child,
            stdin,
            lines: rx,
            stderr,
        };
        // Wait for the startup line ({"type":"ready"} or {"type":"error"}) before serving.
        let deadline = Instant::now() + Duration::from_secs(self.startup_timeout_secs.max(1));
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                let _ = handle.child.kill();
                let _ = handle.child.wait();
                return Err(VoiceError::Timeout(self.startup_timeout_secs.max(1)));
            }
            match handle
                .lines
                .recv_timeout(remaining.min(Duration::from_millis(200)))
            {
                Ok(Ok(line)) => {
                    let Ok(value) = serde_json::from_str::<serde_json::Value>(line.trim()) else {
                        // Import-time warnings may land on stdout; they are not protocol lines.
                        continue;
                    };
                    match value.get("type").and_then(|v| v.as_str()) {
                        Some("ready") => {
                            self.child = Some(handle);
                            return Ok(());
                        }
                        Some("error") => {
                            let reason = value
                                .get("error")
                                .and_then(|v| v.as_str())
                                .unwrap_or("helper failed to start")
                                .to_owned();
                            let _ = handle.child.kill();
                            let _ = handle.child.wait();
                            return Err(VoiceError::Helper(reason));
                        }
                        _ => continue,
                    }
                }
                Ok(Err(err)) => {
                    return Err(VoiceError::Helper(format!("read helper stdout: {err}")));
                }
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => {
                    let detail = handle.stderr_text();
                    let _ = handle.child.wait();
                    return Err(VoiceError::Helper(if detail.is_empty() {
                        format!("`{}` exited before it was ready", self.program)
                    } else {
                        format!("helper exited before it was ready: {detail}")
                    }));
                }
            }
        }
    }

    fn send_once(
        &mut self,
        request: &serde_json::Value,
        timeout_secs: u64,
        cancel: &CancelToken,
    ) -> Result<serde_json::Value> {
        let live = match self.child.as_mut() {
            Some(handle) => matches!(handle.child.try_wait(), Ok(None)),
            None => false,
        };
        if !live {
            return Err(VoiceError::Helper("helper is not running".into()));
        }
        let handle = self
            .child
            .as_mut()
            .ok_or_else(|| VoiceError::Helper("helper is not running".into()))?;
        let mut line = serde_json::to_string(request)
            .map_err(|err| VoiceError::Helper(format!("encode helper request: {err}")))?;
        line.push('\n');
        if let Err(err) = handle
            .stdin
            .write_all(line.as_bytes())
            .and_then(|()| handle.stdin.flush())
        {
            return Err(VoiceError::Helper(format!(
                "write helper request: {err}{}",
                suffix(&handle.stderr_text())
            )));
        }
        let deadline = Instant::now() + Duration::from_secs(timeout_secs.max(1));
        loop {
            if cancel.is_cancelled() {
                return Err(VoiceError::Cancelled);
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(VoiceError::Timeout(timeout_secs.max(1)));
            }
            match handle
                .lines
                .recv_timeout(remaining.min(Duration::from_millis(50)))
            {
                Ok(Ok(line)) => {
                    let Ok(value) = serde_json::from_str::<serde_json::Value>(line.trim()) else {
                        continue;
                    };
                    match value.get("type").and_then(|v| v.as_str()) {
                        Some("result") | Some("pong") => {
                            if value.get("ok").and_then(|v| v.as_bool()) == Some(false) {
                                let reason = value
                                    .get("error")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("helper reported an error")
                                    .to_owned();
                                return Err(VoiceError::Helper(reason));
                            }
                            return Ok(value);
                        }
                        Some("error") => {
                            let reason = value
                                .get("error")
                                .and_then(|v| v.as_str())
                                .unwrap_or("helper error")
                                .to_owned();
                            return Err(VoiceError::Helper(reason));
                        }
                        _ => continue,
                    }
                }
                Ok(Err(err)) => {
                    return Err(VoiceError::Helper(format!("read helper stdout: {err}")));
                }
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => {
                    let detail = handle.stderr_text();
                    return Err(VoiceError::Helper(if detail.is_empty() {
                        format!("helper `{}` exited", self.program)
                    } else {
                        format!("helper `{}` exited: {detail}", self.program)
                    }));
                }
            }
        }
    }

    /// Send one request and await its protocol reply, starting the child if needed. A dead child
    /// is retried once with a fresh process; protocol errors keep the child alive.
    pub(crate) fn request(
        &mut self,
        request: &serde_json::Value,
        timeout_secs: u64,
        cancel: &CancelToken,
    ) -> Result<serde_json::Value> {
        cancel.check()?;
        if self.child.is_none() {
            self.spawn()?;
        }
        match self.send_once(request, timeout_secs, cancel) {
            Ok(value) => Ok(value),
            Err(VoiceError::Cancelled) => {
                self.stop();
                Err(VoiceError::Cancelled)
            }
            Err(VoiceError::Timeout(secs)) => {
                self.stop();
                Err(VoiceError::Timeout(secs))
            }
            Err(_first) if self.child.is_some() && !self.is_running() => {
                self.stop();
                if let Err(err) = self.spawn() {
                    return Err(err);
                }
                self.send_once(request, timeout_secs, cancel)
            }
            Err(err) => Err(err),
        }
    }
}

fn suffix(stderr: &str) -> String {
    if stderr.is_empty() {
        String::new()
    } else {
        format!(" ({stderr})")
    }
}
