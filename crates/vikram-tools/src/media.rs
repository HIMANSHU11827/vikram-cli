//! Scoped audio/media playback and inspection tools (`media.play`, `media.stop`, `media.status`, `media.probe`).
//!
//! Playback state is owned by [`MediaPlayerManager`] (zero globals) and any active
//! `mpv` child process is terminated cleanly on `media.stop` or manager drop.

use crate::bash_ast::is_protected_path;
use crate::fs::{lexical_normalize, resolve_workspace_path};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::{Child, Command as StdCommand, ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use vikram_kernel::now_ms;
use vikram_loop::{Tool, ToolContext, ToolEffectClass, ToolError, ToolOutput};

const RESOLVE_TIMEOUT: Duration = Duration::from_secs(25);
const PROBE_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_PROBE_STDOUT_BYTES: usize = 1024 * 1024;
const PLAY_GRACE: Duration = Duration::from_millis(800);
const PLAY_POLL_INTERVAL: Duration = Duration::from_millis(40);

const MPV_HINT: &str =
    "install it with `sudo pacman -S mpv` (Arch) or `sudo apt install mpv` (Debian/Ubuntu)";
const YT_DLP_HINT: &str =
    "install it with `sudo pacman -S yt-dlp` (Arch) or `sudo apt install yt-dlp` (Debian/Ubuntu)";
const FFPROBE_HINT: &str = "install ffmpeg with `sudo pacman -S ffmpeg` (Arch) or `sudo apt install ffmpeg` (Debian/Ubuntu)";

#[derive(Debug, PartialEq, Eq)]
enum MediaSource {
    Url(String),
    Query(String),
}

#[derive(Debug)]
struct ActivePlayback {
    label: String,
    url: String,
    pid: u32,
    started_ms: u64,
    child: Child,
    log_path: Option<PathBuf>,
}

impl ActivePlayback {
    fn terminate_sync(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(path) = self.log_path.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

impl Drop for ActivePlayback {
    fn drop(&mut self) {
        self.terminate_sync();
    }
}

/// Scoped manager owning the active `mpv` playback child process (zero globals).
#[derive(Debug, Default)]
pub struct MediaPlayerManager {
    active: Mutex<Option<ActivePlayback>>,
}

impl Drop for MediaPlayerManager {
    fn drop(&mut self) {
        let existing = self
            .active
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(mut playback) = existing {
            playback.terminate_sync();
        }
    }
}

/// Plays audio from a direct HTTP(S) URL or YouTube search query (`media.play`).
#[derive(Debug, Clone, Default)]
pub struct MediaPlayTool {
    manager: Arc<MediaPlayerManager>,
}

impl MediaPlayTool {
    /// Creates a `media.play` tool backed by `manager`.
    pub fn new(manager: Arc<MediaPlayerManager>) -> Self {
        Self { manager }
    }
}

#[async_trait]
impl Tool for MediaPlayTool {
    fn name(&self) -> &str {
        "media.play"
    }

    fn description(&self) -> &str {
        "Start audio-only playback in mpv from a direct http(s) url, or from a YouTube query resolved to the first result by yt-dlp (url wins when both are given), replacing any playback already running. Use when the operator asks to play music or a track. Requires a network-enabled lease, approval, and mpv (yt-dlp for queries); it returns after an 800ms startup check rather than blocking for the track's length, so use media.status and media.stop for control."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "url": { "type": "string", "description": "Direct http(s) media URL to play" },
                "query": { "type": "string", "description": "Search query resolved via yt-dlp on YouTube" }
            }
        })
    }

    fn effect_class(&self, _input: &Value) -> ToolEffectClass {
        ToolEffectClass::Mutating
    }

    fn conflict_key(&self, _input: &Value) -> Option<String> {
        Some("media".to_owned())
    }

    async fn execute(&self, input: Value, ctx: ToolContext) -> Result<ToolOutput, ToolError> {
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }

        let source = source_from_args(&input)?;

        if !ctx.lease.allow_network {
            return Err(ToolError::CapabilityDenied(
                "capability lease denies network access for media playback".to_owned(),
            ));
        }

        let preview_target = match &source {
            MediaSource::Url(url) => url.as_str(),
            MediaSource::Query(query) => query.as_str(),
        };
        if !ctx.pre_approved {
            return Err(ToolError::ApprovalRequired {
                preview: format!("media.play: {preview_target}"),
            });
        }

        let mpv_bin = find_on_path("mpv").ok_or_else(|| {
            ToolError::ExecutionFailed(format!("`mpv` is not installed — {MPV_HINT}"))
        })?;

        let (label, url) = match source {
            MediaSource::Url(url) => (url.clone(), url),
            MediaSource::Query(query) => {
                let yt_dlp_bin = find_on_path("yt-dlp").ok_or_else(|| {
                    ToolError::ExecutionFailed(format!("`yt-dlp` is not installed — {YT_DLP_HINT}"))
                })?;
                let resolved = resolve_video(&yt_dlp_bin, &query, &ctx.cancel).await?;
                (query, resolved)
            }
        };

        let (mut child, log_path) = spawn_mpv(&mpv_bin, &url)?;
        let pid = child.id();

        let deadline = tokio::time::Instant::now() + PLAY_GRACE;
        loop {
            if ctx.cancel.is_cancelled() {
                let _ = child.kill();
                let _ = child.wait();
                if let Some(path) = log_path {
                    let _ = std::fs::remove_file(path);
                }
                return Err(ToolError::Cancelled);
            }

            match child.try_wait() {
                Ok(Some(status)) => {
                    let code = status.code().unwrap_or(-1);
                    let detail = log_path
                        .as_deref()
                        .map(read_log_tail)
                        .unwrap_or_else(|| "no player log captured".to_owned());
                    if let Some(path) = log_path {
                        let _ = std::fs::remove_file(path);
                    }
                    return Err(ToolError::ExecutionFailed(format!(
                        "`mpv` exited immediately (exit {code}): {detail}"
                    )));
                }
                Ok(None) => {
                    if tokio::time::Instant::now() >= deadline {
                        break;
                    }
                }
                Err(err) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    if let Some(path) = log_path {
                        let _ = std::fs::remove_file(path);
                    }
                    return Err(ToolError::ExecutionFailed(format!(
                        "failed checking `mpv` status: {err}"
                    )));
                }
            }

            tokio::select! {
                biased;
                _ = ctx.cancel.cancelled() => {
                    let _ = child.kill();
                    let _ = child.wait();
                    if let Some(path) = log_path {
                        let _ = std::fs::remove_file(path);
                    }
                    return Err(ToolError::Cancelled);
                }
                _ = tokio::time::sleep(PLAY_POLL_INTERVAL) => {}
            }
        }

        let new_playback = ActivePlayback {
            label: label.clone(),
            url: url.clone(),
            pid,
            started_ms: now_ms(),
            child,
            log_path,
        };

        let previous = {
            let mut guard = self
                .manager
                .active
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.replace(new_playback)
        };

        let replaced_label = if let Some(mut prev) = previous {
            let prev_label = prev.label.clone();
            let _ = tokio::task::spawn_blocking(move || prev.terminate_sync()).await;
            Some(prev_label)
        } else {
            None
        };

        let mut payload = json!({
            "playing": true,
            "label": label,
            "url": url,
            "pid": pid,
        });
        if let Some(prev) = replaced_label {
            payload["replaced"] = json!(prev);
        }
        Ok(ToolOutput::ok(
            serde_json::to_string_pretty(&payload).unwrap_or_else(|_| payload.to_string()),
        ))
    }
}

/// Stops any active playback started by `media.play` (`media.stop`).
#[derive(Debug, Clone, Default)]
pub struct MediaStopTool {
    manager: Arc<MediaPlayerManager>,
}

impl MediaStopTool {
    /// Creates a `media.stop` tool backed by `manager`.
    pub fn new(manager: Arc<MediaPlayerManager>) -> Self {
        Self { manager }
    }
}

#[async_trait]
impl Tool for MediaStopTool {
    fn name(&self) -> &str {
        "media.stop"
    }

    fn description(&self) -> &str {
        "Terminate the active mpv playback started by media.play and report whether anything was stopped, returning status idle. Use when the operator asks to stop the music. Safe when nothing is playing (returns stopped: false); skip when a media.play call is about to replace playback anyway, since play stops the previous player itself."
    }

    fn input_schema(&self) -> Value {
        json!({ "type": "object", "properties": {} })
    }

    fn effect_class(&self, _input: &Value) -> ToolEffectClass {
        ToolEffectClass::Mutating
    }

    fn conflict_key(&self, _input: &Value) -> Option<String> {
        Some("media".to_owned())
    }

    async fn execute(&self, _input: Value, ctx: ToolContext) -> Result<ToolOutput, ToolError> {
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }

        let existing = {
            let mut guard = self
                .manager
                .active
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.take()
        };

        let payload = match existing {
            None => json!({
                "stopped": false,
                "status": "idle",
            }),
            Some(mut playback) => {
                let label = playback.label.clone();
                let pid = playback.pid;
                let _ = tokio::task::spawn_blocking(move || playback.terminate_sync()).await;
                json!({
                    "stopped": true,
                    "status": "idle",
                    "label": label,
                    "pid": pid,
                })
            }
        };

        Ok(ToolOutput::ok(
            serde_json::to_string_pretty(&payload).unwrap_or_else(|_| payload.to_string()),
        ))
    }
}

/// Reports the currently playing track and elapsed seconds (`media.status`).
#[derive(Debug, Clone, Default)]
pub struct MediaStatusTool {
    manager: Arc<MediaPlayerManager>,
}

impl MediaStatusTool {
    /// Creates a `media.status` tool backed by `manager`.
    pub fn new(manager: Arc<MediaPlayerManager>) -> Self {
        Self { manager }
    }
}

#[async_trait]
impl Tool for MediaStatusTool {
    fn name(&self) -> &str {
        "media.status"
    }

    fn description(&self) -> &str {
        "Report whether media is playing, with label, url, pid, and elapsed_secs while playing, or status idle when nothing is active (plus ended_label if the player exited on its own). Use to confirm a track started or to check whether playback ended. Read-only and safe to repeat; skip when you only want to stop playback, use media.stop instead."
    }

    fn input_schema(&self) -> Value {
        json!({ "type": "object", "properties": {} })
    }

    fn effect_class(&self, _input: &Value) -> ToolEffectClass {
        ToolEffectClass::PureRead
    }

    fn conflict_key(&self, _input: &Value) -> Option<String> {
        Some("media".to_owned())
    }

    async fn execute(&self, _input: Value, ctx: ToolContext) -> Result<ToolOutput, ToolError> {
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }

        let payload = {
            let mut guard = self
                .manager
                .active
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            match guard.as_mut() {
                None => json!({
                    "status": "idle",
                    "playing": false,
                }),
                Some(playback) => match playback.child.try_wait() {
                    Ok(None) => {
                        let elapsed_secs = now_ms().saturating_sub(playback.started_ms) / 1_000;
                        json!({
                            "status": "playing",
                            "playing": true,
                            "label": playback.label,
                            "url": playback.url,
                            "pid": playback.pid,
                            "elapsed_secs": elapsed_secs,
                        })
                    }
                    Ok(Some(_)) | Err(_) => {
                        let finished = guard.take().expect("checked Some");
                        let label = finished.label.clone();
                        drop(finished);
                        json!({
                            "status": "idle",
                            "playing": false,
                            "ended_label": label,
                        })
                    }
                },
            }
        };

        Ok(ToolOutput::ok(
            serde_json::to_string_pretty(&payload).unwrap_or_else(|_| payload.to_string()),
        ))
    }
}

/// Inspects container format, duration, byte size, and streams of a media file (`media.probe`).
#[derive(Debug, Default, Clone, Copy)]
pub struct MediaProbeTool;

#[async_trait]
impl Tool for MediaProbeTool {
    fn name(&self) -> &str {
        "media.probe"
    }

    fn description(&self) -> &str {
        "Inspect a local media file with ffprobe and return format_name, duration, size, and per-stream codec, dimensions, sample rate, channels, and bitrate. Use when you need technical metadata for a media file already on disk; relative paths resolve inside the workspace and protected or escaping paths are refused. Skip for remote URLs or playback control, use media.play instead."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "Workspace-contained or readable local media file path" }
            },
            "required": ["path"]
        })
    }

    fn effect_class(&self, _input: &Value) -> ToolEffectClass {
        ToolEffectClass::PureRead
    }

    fn conflict_key(&self, input: &Value) -> Option<String> {
        input.get("path").and_then(Value::as_str).map(|s| {
            lexical_normalize(Path::new(s))
                .to_string_lossy()
                .into_owned()
        })
    }

    async fn execute(&self, input: Value, ctx: ToolContext) -> Result<ToolOutput, ToolError> {
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }

        let raw_path = input
            .get("path")
            .and_then(Value::as_str)
            .ok_or_else(|| ToolError::InvalidArguments("missing string field `path`".to_owned()))?;

        let resolved = resolve_probe_path(raw_path, &ctx.workspace_root)?;
        let meta = tokio::fs::metadata(&resolved).await.map_err(|err| {
            if err.kind() == std::io::ErrorKind::NotFound {
                ToolError::NotFound(format!("media file `{raw_path}` does not exist"))
            } else {
                ToolError::ExecutionFailed(format!("cannot inspect `{raw_path}`: {err}"))
            }
        })?;
        if !meta.is_file() {
            return Err(ToolError::InvalidArguments(format!(
                "path `{raw_path}` is not a regular file"
            )));
        }

        let ffprobe = find_on_path("ffprobe").ok_or_else(|| {
            ToolError::ExecutionFailed(format!("`ffprobe` is not installed — {FFPROBE_HINT}"))
        })?;

        let args = [
            OsStr::new("-v"),
            OsStr::new("error"),
            OsStr::new("-show_format"),
            OsStr::new("-show_streams"),
            OsStr::new("-of"),
            OsStr::new("json"),
            resolved.as_os_str(),
        ];
        let (stdout, stderr, status) = run_command_capture(
            &ffprobe,
            "ffprobe",
            &args,
            PROBE_TIMEOUT,
            MAX_PROBE_STDOUT_BYTES,
            &ctx.cancel,
        )
        .await?;

        if !status.success() {
            let reason = String::from_utf8_lossy(&stderr).trim().to_owned();
            return Err(ToolError::ExecutionFailed(if reason.is_empty() {
                format!(
                    "`ffprobe` exited with status {}",
                    status.code().unwrap_or(-1)
                )
            } else {
                format!("`ffprobe` failed: {reason}")
            }));
        }

        let parsed: Value = serde_json::from_slice(&stdout).map_err(|err| {
            ToolError::ExecutionFailed(format!("invalid JSON from `ffprobe`: {err}"))
        })?;
        let summary = summarize_ffprobe_json(&parsed, &resolved, meta.len());

        Ok(ToolOutput::ok(
            serde_json::to_string_pretty(&summary).unwrap_or_else(|_| summary.to_string()),
        ))
    }
}

fn resolve_probe_path(raw_path: &str, workspace_root: &Path) -> Result<PathBuf, ToolError> {
    if raw_path.trim().is_empty() || raw_path.contains('\0') {
        return Err(ToolError::InvalidArguments(
            "`path` must be a non-empty string without NUL bytes".to_owned(),
        ));
    }
    if raw_path.trim_start().starts_with('-') {
        return Err(ToolError::InvalidArguments(format!(
            "`path` must not start with `-`: `{raw_path}`"
        )));
    }

    let candidate = Path::new(raw_path);
    if candidate.is_relative() {
        return resolve_workspace_path(raw_path, workspace_root);
    }

    let resolved = std::fs::canonicalize(candidate).map_err(|err| {
        if err.kind() == std::io::ErrorKind::NotFound {
            ToolError::NotFound(format!("media file `{raw_path}` does not exist"))
        } else {
            ToolError::ExecutionFailed(format!("cannot resolve `{raw_path}`: {err}"))
        }
    })?;

    if is_protected_path(&resolved) {
        return Err(ToolError::CapabilityDenied(format!(
            "access to protected path `{raw_path}` is forbidden"
        )));
    }

    let ws_canon =
        std::fs::canonicalize(workspace_root).unwrap_or_else(|_| lexical_normalize(workspace_root));
    if let Ok(rel) = resolved.strip_prefix(&ws_canon)
        && is_protected_path(rel)
    {
        return Err(ToolError::CapabilityDenied(format!(
            "access to protected path `{raw_path}` is forbidden"
        )));
    }

    Ok(resolved)
}

fn summarize_ffprobe_json(raw: &Value, path: &Path, fallback_size: u64) -> Value {
    let format_name = raw
        .pointer("/format/format_name")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let duration = raw.pointer("/format/duration").and_then(|v| {
        v.as_f64()
            .or_else(|| v.as_str().and_then(|s| s.parse::<f64>().ok()))
    });
    let size = raw
        .pointer("/format/size")
        .and_then(|v| {
            v.as_u64()
                .or_else(|| v.as_str().and_then(|s| s.parse::<u64>().ok()))
        })
        .unwrap_or(fallback_size);

    let streams: Vec<Value> = raw
        .get("streams")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|s| {
            let mut item = serde_json::Map::new();
            if let Some(v) = s.get("index").and_then(Value::as_u64) {
                item.insert("index".to_owned(), json!(v));
            }
            if let Some(v) = s.get("codec_type").and_then(Value::as_str) {
                item.insert("codec_type".to_owned(), json!(v));
            }
            if let Some(v) = s.get("codec_name").and_then(Value::as_str) {
                item.insert("codec_name".to_owned(), json!(v));
            }
            if let Some(v) = s.get("width").and_then(Value::as_u64) {
                item.insert("width".to_owned(), json!(v));
            }
            if let Some(v) = s.get("height").and_then(Value::as_u64) {
                item.insert("height".to_owned(), json!(v));
            }
            if let Some(v) = s.get("sample_rate").and_then(Value::as_str) {
                item.insert("sample_rate".to_owned(), json!(v));
            }
            if let Some(v) = s.get("channels").and_then(Value::as_u64) {
                item.insert("channels".to_owned(), json!(v));
            }
            if let Some(v) = s.get("bit_rate").and_then(Value::as_str) {
                item.insert("bit_rate".to_owned(), json!(v));
            }
            if let Some(v) = s.get("duration").and_then(Value::as_str) {
                item.insert("duration".to_owned(), json!(v));
            }
            Value::Object(item)
        })
        .collect();

    json!({
        "path": path.display().to_string(),
        "format_name": format_name,
        "duration": duration,
        "size": size,
        "streams": streams,
    })
}

fn source_from_args(input: &Value) -> Result<MediaSource, ToolError> {
    if let Some(url) = input
        .get("url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return validate_http_url(url).map(MediaSource::Url);
    }

    match input
        .get("query")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(query) => Ok(MediaSource::Query(query.to_owned())),
        None => Err(ToolError::InvalidArguments(
            "media.play requires a non-empty `url` or `query`".to_owned(),
        )),
    }
}

fn validate_http_url(url: &str) -> Result<String, ToolError> {
    let lower = url.to_ascii_lowercase();
    let scheme_ok = lower.starts_with("http://") || lower.starts_with("https://");
    if !scheme_ok || url.starts_with('-') || url.chars().any(char::is_whitespace) {
        return Err(ToolError::InvalidArguments(format!(
            "`{url}` is not a playable http(s) URL"
        )));
    }
    Ok(url.to_owned())
}

fn video_id_from_output(stdout: &str) -> Option<String> {
    let id = stdout
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())?;
    let valid = id.len() == 11
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    valid.then(|| id.to_owned())
}

async fn run_command_capture(
    program: &Path,
    label: &str,
    args: &[&OsStr],
    timeout: Duration,
    max_stdout: usize,
    cancel: &CancellationToken,
) -> Result<(Vec<u8>, Vec<u8>, ExitStatus), ToolError> {
    // ffmpeg/ffprobe read the host display and audio devices.
    vikram_sandbox::session_sockets_needed("ffmpeg needs host display and audio devices");
    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let mut child = cmd
        .spawn()
        .map_err(|err| ToolError::ExecutionFailed(format!("could not run `{label}`: {err}")))?;

    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();

    let stdout_task = tokio::spawn(async move {
        let mut buf = Vec::new();
        if let Some(mut out) = stdout_pipe {
            let mut limited = (&mut out).take(max_stdout as u64);
            let _ = limited.read_to_end(&mut buf).await;
        }
        buf
    });
    let stderr_task = tokio::spawn(async move {
        let mut buf = Vec::new();
        if let Some(mut err) = stderr_pipe {
            let mut limited = (&mut err).take(16 * 1024);
            let _ = limited.read_to_end(&mut buf).await;
        }
        buf
    });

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
                Ok(Ok(status)) => status,
                Ok(Err(err)) => {
                    stdout_task.abort();
                    stderr_task.abort();
                    return Err(ToolError::ExecutionFailed(format!("failed waiting on `{label}`: {err}")));
                }
                Err(_) => {
                    let _ = child.start_kill();
                    stdout_task.abort();
                    stderr_task.abort();
                    return Err(ToolError::ExecutionFailed(format!(
                        "`{label}` timed out after {}s",
                        timeout.as_secs()
                    )));
                }
            }
        }
    };

    let stdout = stdout_task.await.unwrap_or_default();
    let stderr = stderr_task.await.unwrap_or_default();
    Ok((stdout, stderr, status))
}

async fn resolve_video(
    yt_dlp: &Path,
    query: &str,
    cancel: &CancellationToken,
) -> Result<String, ToolError> {
    let search_arg = format!("ytsearch1:{query}");
    let args = [
        OsStr::new(&search_arg),
        OsStr::new("--get-id"),
        OsStr::new("--no-warnings"),
    ];
    let (stdout, stderr, status) =
        run_command_capture(yt_dlp, "yt-dlp", &args, RESOLVE_TIMEOUT, 16 * 1024, cancel).await?;

    if !status.success() {
        let err_str = String::from_utf8_lossy(&stderr);
        let reason = err_str
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .unwrap_or("no reason given");
        return Err(ToolError::ExecutionFailed(format!(
            "`yt-dlp` exited {}: {reason}",
            status.code().unwrap_or(-1)
        )));
    }

    let out_str = String::from_utf8_lossy(&stdout);
    let id = video_id_from_output(&out_str).ok_or_else(|| {
        ToolError::ExecutionFailed(format!("`yt-dlp` returned no video id for `{query}`"))
    })?;
    Ok(format!("https://www.youtube.com/watch?v={id}"))
}

fn spawn_mpv(mpv: &Path, url: &str) -> Result<(Child, Option<PathBuf>), ToolError> {
    // mpv is a player: it needs the operator's display and audio session.
    vikram_sandbox::session_sockets_needed("mpv needs the host display and audio session");
    let log_path = std::env::temp_dir().join(format!("vikram-mpv-{}.log", Uuid::new_v4()));
    let log_file = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&log_path)
        .ok();

    let mut cmd = StdCommand::new(mpv);
    cmd.args([
        "--no-video",
        "--force-window=no",
        "--no-terminal",
        "--really-quiet",
        url,
    ]);

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }

    cmd.stdin(Stdio::null());
    if let Some(file) = log_file {
        let stderr = file
            .try_clone()
            .map(Stdio::from)
            .unwrap_or_else(|_| Stdio::null());
        cmd.stdout(Stdio::from(file)).stderr(stderr);
    } else {
        cmd.stdout(Stdio::null()).stderr(Stdio::null());
    }

    let child = cmd.spawn().map_err(|err| {
        let _ = std::fs::remove_file(&log_path);
        ToolError::ExecutionFailed(format!("cannot start `{}`: {err}", mpv.display()))
    })?;

    Ok((child, Some(log_path)))
}

fn read_log_tail(path: &Path) -> String {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return "the player log is empty".to_owned();
    }
    let start = trimmed.len().saturating_sub(400);
    let aligned = (start..trimmed.len())
        .find(|idx| trimmed.is_char_boundary(*idx))
        .unwrap_or(trimmed.len());
    trimmed[aligned..].to_owned()
}

#[cfg(unix)]
fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .map(|m| m.is_file() && (m.permissions().mode() & 0o111 != 0))
        .unwrap_or(false)
}

#[cfg(not(unix))]
fn is_executable_file(path: &Path) -> bool {
    path.is_file()
}

fn find_on_path(program: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    std::env::split_paths(&path_var)
        .map(|dir| dir.join(program))
        .find(|candidate| is_executable_file(candidate))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;
    use vikram_kernel::{CapabilityLease, KernelStore};
    use vikram_loop::{FileStampTracker, PathLockTable};

    async fn make_ctx(ws: &TempDir, allow_network: bool, pre_approved: bool) -> ToolContext {
        let store = KernelStore::open_in_memory().await.unwrap();
        let lease = CapabilityLease::new_root(
            0,
            u64::MAX,
            None,
            vec![ws.path().to_path_buf()],
            allow_network,
            2,
        );
        ToolContext {
            session_id: "test-media".to_owned(),
            step_seq: 1,
            workspace_root: ws.path().to_path_buf(),
            cancel: CancellationToken::new(),
            store,
            locks: Arc::new(PathLockTable::new()),
            stamps: Arc::new(FileStampTracker::new()),
            lease,
            pre_approved,
        }
    }

    #[tokio::test]
    async fn media_play_rejects_missing_or_invalid_args() {
        let ws = TempDir::new().unwrap();
        let mgr = Arc::new(MediaPlayerManager::default());
        let play = MediaPlayTool::new(mgr);
        let ctx = make_ctx(&ws, true, true).await;

        assert_eq!(play.effect_class(&json!({})), ToolEffectClass::Mutating);

        for bad in [
            json!({}),
            json!({ "query": "   " }),
            json!({ "url": "" }),
            json!({ "url": "file:///etc/passwd" }),
            json!({ "url": "-o /tmp/evil" }),
        ] {
            let err = play.execute(bad, ctx.clone()).await.unwrap_err();
            assert!(
                matches!(err, ToolError::InvalidArguments(_)),
                "expected InvalidArguments, got {err:?}"
            );
        }
    }

    #[tokio::test]
    async fn media_play_denies_when_network_disabled_and_gates_approval() {
        let ws = TempDir::new().unwrap();
        let mgr = Arc::new(MediaPlayerManager::default());
        let play = MediaPlayTool::new(mgr);

        let no_net_ctx = make_ctx(&ws, false, true).await;
        let net_err = play
            .execute(json!({ "query": "lofi beats" }), no_net_ctx)
            .await
            .unwrap_err();
        assert!(
            matches!(net_err, ToolError::CapabilityDenied(_)),
            "expected CapabilityDenied, got {net_err:?}"
        );

        let unapproved_ctx = make_ctx(&ws, true, false).await;
        let approval_err = play
            .execute(
                json!({ "url": "https://example.com/audio.mp3" }),
                unapproved_ctx,
            )
            .await
            .unwrap_err();
        assert!(
            matches!(approval_err, ToolError::ApprovalRequired { .. }),
            "expected ApprovalRequired, got {approval_err:?}"
        );
    }

    #[tokio::test]
    async fn media_status_and_stop_handle_idle_state_cleanly() {
        let ws = TempDir::new().unwrap();
        let mgr = Arc::new(MediaPlayerManager::default());
        let status = MediaStatusTool::new(Arc::clone(&mgr));
        let stop = MediaStopTool::new(mgr);
        let ctx = make_ctx(&ws, false, false).await;

        assert_eq!(status.effect_class(&json!({})), ToolEffectClass::PureRead);
        assert_eq!(stop.effect_class(&json!({})), ToolEffectClass::Mutating);

        let status_out = status.execute(json!({}), ctx.clone()).await.unwrap();
        assert!(!status_out.is_error);
        let status_json: Value = serde_json::from_str(&status_out.text).unwrap();
        assert_eq!(status_json["status"], "idle");
        assert_eq!(status_json["playing"], false);

        let stop_out = stop.execute(json!({}), ctx).await.unwrap();
        assert!(!stop_out.is_error);
        let stop_json: Value = serde_json::from_str(&stop_out.text).unwrap();
        assert_eq!(stop_json["stopped"], false);
        assert_eq!(stop_json["status"], "idle");
    }

    #[test]
    fn video_id_parser_accepts_only_eleven_char_ids() {
        assert_eq!(
            video_id_from_output("dQw4w9WgXcQ\n"),
            Some("dQw4w9WgXcQ".to_owned())
        );
        assert_eq!(video_id_from_output("[warn]\n"), None);
        assert_eq!(video_id_from_output("too-short"), None);
    }

    #[tokio::test]
    async fn media_probe_validates_args_escapes_missing_files_and_summarizes_json() {
        let ws = TempDir::new().unwrap();
        let ctx = make_ctx(&ws, false, false).await;
        let probe = MediaProbeTool;

        assert_eq!(probe.name(), "media.probe");
        assert_eq!(probe.effect_class(&json!({})), ToolEffectClass::PureRead);
        assert_eq!(
            probe
                .conflict_key(&json!({ "path": "./clip.mp4" }))
                .as_deref(),
            Some("clip.mp4")
        );

        for bad in [
            json!({}),
            json!({ "path": "" }),
            json!({ "path": "   " }),
            json!({ "path": "-show_streams" }),
            json!({ "path": "a\0b.mp4" }),
        ] {
            let err = probe.execute(bad, ctx.clone()).await.unwrap_err();
            assert!(
                matches!(err, ToolError::InvalidArguments(_)),
                "expected InvalidArguments, got {err:?}"
            );
        }

        // Relative escape outside workspace must be denied.
        let escape_err = probe
            .execute(json!({ "path": "../secret.mp3" }), ctx.clone())
            .await
            .unwrap_err();
        assert!(matches!(escape_err, ToolError::CapabilityDenied(_)));

        // Protected file inside workspace must be denied.
        std::fs::write(ws.path().join(".env"), "SECRET=1\n").unwrap();
        let protected_err = probe
            .execute(json!({ "path": ".env" }), ctx.clone())
            .await
            .unwrap_err();
        assert!(matches!(protected_err, ToolError::CapabilityDenied(_)));

        // Missing file inside workspace returns NotFound.
        let missing_err = probe
            .execute(json!({ "path": "missing.mp4" }), ctx.clone())
            .await
            .unwrap_err();
        assert!(matches!(missing_err, ToolError::NotFound(_)));

        // Directory is rejected as InvalidArguments.
        std::fs::create_dir_all(ws.path().join("media_dir")).unwrap();
        let dir_err = probe
            .execute(json!({ "path": "media_dir" }), ctx)
            .await
            .unwrap_err();
        assert!(matches!(dir_err, ToolError::InvalidArguments(_)));

        // Summary parser extracts format_name, duration, size, streams cleanly.
        let raw = json!({
            "format": {
                "format_name": "mov,mp4,m4a,3gp,3g2,mj2",
                "duration": "12.500000",
                "size": "1048576"
            },
            "streams": [
                { "index": 0, "codec_type": "video", "codec_name": "h264", "width": 1920, "height": 1080 },
                { "index": 1, "codec_type": "audio", "codec_name": "aac", "sample_rate": "48000", "channels": 2 }
            ]
        });
        let summary = summarize_ffprobe_json(&raw, Path::new("/tmp/clip.mp4"), 999);
        assert_eq!(summary["format_name"], "mov,mp4,m4a,3gp,3g2,mj2");
        assert_eq!(summary["duration"], 12.5);
        assert_eq!(summary["size"], 1_048_576);
        assert_eq!(summary["streams"].as_array().unwrap().len(), 2);
        assert_eq!(summary["streams"][0]["codec_name"], "h264");
        assert_eq!(summary["streams"][1]["channels"], 2);
    }
}
