//! Headless Chromium CDP browser automation tools with SSRF protection,
//! capability-lease enforcement, approval gating, and live viewport streaming.

use crate::hands_guard::{credential_field_hint, is_risky_click_label};
use crate::viewport::{publish_viewport_closed, publish_viewport_frame};
use crate::web::{build_rustls_client_config, validate_public_url};
use async_trait::async_trait;
use reqwest::Url;
use serde_json::{Value, json};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};
use tokio::io::AsyncReadExt;
use tokio::process::{Child, Command};
use tokio::sync::Mutex;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::debug;
use tungstenite::stream::MaybeTlsStream;
use tungstenite::{Message, WebSocket};
use uuid::Uuid;
use vikram_kernel::EventBus;
use vikram_loop::{Tool, ToolContext, ToolEffectClass, ToolError, ToolOutput};

const BROWSER_ENV_VAR: &str = "VIKRAM_BROWSER";
const BROWSER_CANDIDATES: &[&str] = &[
    "google-chrome-stable",
    "google-chrome",
    "chromium",
    "chromium-browser",
    "brave-browser",
    "brave",
    "microsoft-edge",
];
const BROWSER_ABSOLUTE_CANDIDATES: &[&str] = &[
    "/usr/bin/google-chrome-stable",
    "/usr/bin/google-chrome",
    "/usr/bin/chromium",
    "/usr/bin/chromium-browser",
    "/usr/bin/brave-browser",
    "/usr/bin/brave",
    "/usr/bin/microsoft-edge",
    "/snap/bin/chromium",
    "/opt/google/chrome/google-chrome",
    "/opt/microsoft/msedge/msedge",
];

const STARTUP_TIMEOUT: Duration = Duration::from_secs(20);
const CDP_IO_TIMEOUT: Duration = Duration::from_secs(20);
const PAGE_LOAD_TIMEOUT: Duration = Duration::from_secs(10);
const POLL_INTERVAL: Duration = Duration::from_millis(50);
const MAX_PAGE_TEXT_CHARS: usize = 8_000;
const MAX_TYPED_CHARS: usize = 10_000;
const MAX_CDP_REPLY_BYTES: usize = 16 * 1024 * 1024;
const DEFAULT_SCROLL_STEP: i64 = 600;
const MAX_LINKS_COUNT: usize = 100;
const DEFAULT_DOM_MAX_CHARS: usize = 8_000;
const MAX_DOM_CHARS: usize = 32_000;

/// Discovers an installed Chromium-family browser binary.
///
/// Checks `VIKRAM_BROWSER` first, then searches `PATH` and standard system
/// locations for `google-chrome-stable`, `google-chrome`, `chromium`,
/// `chromium-browser`, `brave-browser`, `brave`, and `microsoft-edge`.
pub fn discover_browser_binary() -> Option<PathBuf> {
    discover_browser_binary_with(
        |key| std::env::var(key).ok(),
        find_on_path,
        is_executable_file,
    )
}

fn discover_browser_binary_with(
    env: impl Fn(&str) -> Option<String>,
    on_path: impl Fn(&str) -> Option<PathBuf>,
    is_exec: impl Fn(&Path) -> bool,
) -> Option<PathBuf> {
    if let Some(raw) = env(BROWSER_ENV_VAR) {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            let candidate = PathBuf::from(trimmed);
            if candidate.is_absolute() || trimmed.contains('/') || trimmed.contains('\\') {
                if is_exec(&candidate) {
                    return Some(candidate);
                }
            } else if let Some(found) = on_path(trimmed) {
                return Some(found);
            }
        }
    }

    for name in BROWSER_CANDIDATES {
        if let Some(found) = on_path(name) {
            return Some(found);
        }
    }

    for abs in BROWSER_ABSOLUTE_CANDIDATES {
        let path = PathBuf::from(abs);
        if is_exec(&path) {
            return Some(path);
        }
    }

    None
}

fn find_on_path(name: &str) -> Option<PathBuf> {
    if name.trim().is_empty() {
        return None;
    }
    let path_env = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_env) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        let candidate = dir.join(name);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    None
}

#[cfg(unix)]
fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    match std::fs::metadata(path) {
        Ok(meta) => meta.is_file() && (meta.permissions().mode() & 0o111 != 0),
        Err(_) => false,
    }
}

#[cfg(not(unix))]
fn is_executable_file(path: &Path) -> bool {
    path.is_file()
}

/// Pure-Rust base64 decoder used for CDP `Page.captureScreenshot` payloads.
///
/// Ignores ASCII whitespace, validates `=` padding, and rejects invalid characters.
pub fn decode_base64(input: &str) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(input.len() * 3 / 4);
    let mut buffer = 0u32;
    let mut bits = 0u32;
    let mut saw_padding = false;
    let mut padding_count = 0u32;

    for byte in input.bytes() {
        if byte.is_ascii_whitespace() {
            continue;
        }
        if byte == b'=' {
            saw_padding = true;
            padding_count += 1;
            if padding_count > 2 {
                return Err("invalid base64 padding".to_owned());
            }
            continue;
        }
        if saw_padding {
            return Err("unexpected data after base64 padding".to_owned());
        }
        let val = match byte {
            b'A'..=b'Z' => u32::from(byte - b'A'),
            b'a'..=b'z' => u32::from(byte - b'a' + 26),
            b'0'..=b'9' => u32::from(byte - b'0' + 52),
            b'+' => 62,
            b'/' => 63,
            other => {
                return Err(format!("invalid base64 byte 0x{other:02x}"));
            }
        };

        buffer = (buffer << 6) | val;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buffer >> bits) & 0xff) as u8);
        }
    }

    if bits == 6 {
        return Err("truncated base64 quantum".to_owned());
    }
    if padding_count > 0 && (bits == 0 || ((padding_count == 2) != (bits == 4))) {
        return Err("mismatched base64 padding".to_owned());
    }

    Ok(out)
}

#[derive(Debug)]
struct TempProfileDir(PathBuf);

impl TempProfileDir {
    fn create() -> Result<Self, ToolError> {
        let dir = std::env::temp_dir().join(format!(
            "vikram-browser-{}-{}",
            std::process::id(),
            Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).map_err(|err| {
            ToolError::ExecutionFailed(format!(
                "failed to create browser profile directory `{}`: {err}",
                dir.display()
            ))
        })?;
        Ok(Self(dir))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempProfileDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[derive(Debug)]
enum CdpError {
    Transport(String),
    Protocol(String),
    Timeout(String),
}

impl CdpError {
    fn into_tool_error(self) -> ToolError {
        match self {
            Self::Transport(msg) | Self::Protocol(msg) | Self::Timeout(msg) => {
                ToolError::ExecutionFailed(msg)
            }
        }
    }

    fn is_transport(&self) -> bool {
        matches!(self, Self::Transport(_))
    }
}

/// Waits until the page reports `document.readyState == "complete"`.
///
/// Returns an explicit timeout error when the page never completes instead of
/// reporting a silent success, so a stalled navigation cannot be mistaken for
/// a loaded page.
fn wait_for_ready_state(
    mut eval: impl FnMut() -> Result<Value, CdpError>,
    timeout: Duration,
    poll: Duration,
) -> Result<(), CdpError> {
    let deadline = Instant::now() + timeout;
    loop {
        match eval() {
            Ok(Value::String(state)) if state == "complete" => return Ok(()),
            Ok(_) => {}
            Err(err) if err.is_transport() => return Err(err),
            Err(_) => return Ok(()),
        }
        if Instant::now() >= deadline {
            return Err(CdpError::Timeout(format!(
                "page did not reach `complete` within {}s",
                timeout.as_secs()
            )));
        }
        if !poll.is_zero() {
            std::thread::sleep(poll);
        }
    }
}

struct CdpClient {
    socket: WebSocket<MaybeTlsStream<TcpStream>>,
    next_id: u64,
}

impl std::fmt::Debug for CdpClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CdpClient")
            .field("next_id", &self.next_id)
            .finish_non_exhaustive()
    }
}

impl CdpClient {
    fn connect(ws_url: &str) -> Result<Self, CdpError> {
        let (mut socket, _) = tungstenite::connect(ws_url)
            .map_err(|err| CdpError::Transport(format!("CDP WebSocket connect failed: {err}")))?;

        if let MaybeTlsStream::Plain(tcp) = socket.get_mut() {
            let _ = tcp.set_read_timeout(Some(CDP_IO_TIMEOUT));
            let _ = tcp.set_write_timeout(Some(CDP_IO_TIMEOUT));
        }

        let mut client = Self { socket, next_id: 0 };
        client.call("Page.enable", json!({}))?;
        Ok(client)
    }

    fn call(&mut self, method: &str, params: Value) -> Result<Value, CdpError> {
        self.next_id += 1;
        let id = self.next_id;
        let payload = serde_json::to_string(&json!({
            "id": id,
            "method": method,
            "params": params,
        }))
        .map_err(|err| CdpError::Protocol(format!("failed to serialize CDP `{method}`: {err}")))?;

        self.socket
            .send(Message::text(payload))
            .map_err(|err| CdpError::Transport(format!("CDP send `{method}` failed: {err}")))?;

        let deadline = Instant::now() + CDP_IO_TIMEOUT;
        loop {
            if Instant::now() >= deadline {
                return Err(CdpError::Transport(format!(
                    "CDP `{method}` timed out after {}s",
                    CDP_IO_TIMEOUT.as_secs()
                )));
            }

            let msg = self.socket.read().map_err(|err| {
                CdpError::Transport(format!("CDP read during `{method}` failed: {err}"))
            })?;

            let text = match msg {
                Message::Text(txt) => txt.to_string(),
                Message::Binary(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
                Message::Ping(data) => {
                    let _ = self.socket.send(Message::Pong(data));
                    continue;
                }
                Message::Pong(_) | Message::Frame(_) => continue,
                Message::Close(_) => {
                    return Err(CdpError::Transport(format!(
                        "browser closed CDP connection during `{method}`"
                    )));
                }
            };

            if text.len() > MAX_CDP_REPLY_BYTES {
                return Err(CdpError::Protocol(format!(
                    "CDP `{method}` reply exceeded {MAX_CDP_REPLY_BYTES} byte limit"
                )));
            }

            let Ok(val) = serde_json::from_str::<Value>(&text) else {
                continue;
            };
            if val.get("id").and_then(Value::as_u64) != Some(id) {
                continue;
            }
            if let Some(err_obj) = val.get("error") {
                let msg = err_obj
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown CDP error");
                return Err(CdpError::Protocol(format!("{method} failed: {msg}")));
            }
            return Ok(val.get("result").cloned().unwrap_or(Value::Null));
        }
    }

    fn eval(&mut self, expression: &str) -> Result<Value, CdpError> {
        let res = self.call(
            "Runtime.evaluate",
            json!({
                "expression": expression,
                "returnByValue": true,
                "awaitPromise": true,
                "userGesture": true,
            }),
        )?;
        if let Some(exc) = res.get("exceptionDetails") {
            let desc = exc
                .pointer("/exception/description")
                .or_else(|| exc.get("text"))
                .and_then(Value::as_str)
                .unwrap_or("uncaught JavaScript exception");
            return Err(CdpError::Protocol(format!(
                "JavaScript evaluation error: {desc}"
            )));
        }
        Ok(res.get("result").cloned().unwrap_or(Value::Null))
    }

    fn eval_value(&mut self, expression: &str) -> Result<Value, CdpError> {
        let obj = self.eval(expression)?;
        if let Some(val) = obj.get("value") {
            Ok(val.clone())
        } else if let Some(desc) = obj.get("description") {
            Ok(desc.clone())
        } else {
            Ok(Value::Null)
        }
    }

    fn wait_until_loaded(&mut self) -> Result<(), CdpError> {
        wait_for_ready_state(
            || self.eval_value("document.readyState"),
            PAGE_LOAD_TIMEOUT,
            POLL_INTERVAL,
        )
    }

    fn capture_screenshot_png(&mut self) -> Result<Vec<u8>, CdpError> {
        let res = self.call("Page.captureScreenshot", json!({ "format": "png" }))?;
        let data = res
            .get("data")
            .and_then(Value::as_str)
            .ok_or_else(|| CdpError::Protocol("screenshot reply missing `data`".to_owned()))?;
        decode_base64(data).map_err(CdpError::Protocol)
    }

    fn page_text_fields(&mut self) -> Result<(String, String, String), CdpError> {
        let val = self.eval_value(
            "(() => ({ \
                url: String(location.href || ''), \
                title: String(document.title || ''), \
                text: document.body ? String(document.body.innerText || '') : '' \
            }))()",
        )?;
        let url = val
            .get("url")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let title = val
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let text = val
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        Ok((url, title, text))
    }

    fn page_snapshot(&mut self) -> Result<PageSnapshot, CdpError> {
        let (url, title, text) = self.page_text_fields()?;
        let png = self.capture_screenshot_png()?;
        Ok(PageSnapshot {
            url,
            title,
            text,
            png,
        })
    }

    fn click_point(&mut self, x: f64, y: f64) -> Result<(), CdpError> {
        self.call(
            "Input.dispatchMouseEvent",
            json!({ "type": "mouseMoved", "x": x, "y": y }),
        )?;
        self.call(
            "Input.dispatchMouseEvent",
            json!({ "type": "mousePressed", "x": x, "y": y, "button": "left", "clickCount": 1 }),
        )?;
        self.call(
            "Input.dispatchMouseEvent",
            json!({ "type": "mouseReleased", "x": x, "y": y, "button": "left", "clickCount": 1 }),
        )?;
        Ok(())
    }

    fn selector_click_info(&mut self, selector: &str) -> Result<SelectorClickInfo, CdpError> {
        let sel_lit = serde_json::to_string(selector)
            .map_err(|err| CdpError::Protocol(format!("invalid selector: {err}")))?;
        let script = format!(
            "(() => {{ \
                const el = document.querySelector({sel_lit}); \
                if (!el) return null; \
                el.scrollIntoView({{ block: 'center', inline: 'center' }}); \
                const r = el.getBoundingClientRect(); \
                const label = [el.innerText, el.textContent, el.getAttribute('aria-label'), el.getAttribute('title'), el.value] \
                    .filter((v) => typeof v === 'string' && v.trim()) \
                    .join(' ').replace(/\\s+/g, ' ').trim().slice(0, 200); \
                return {{ x: r.left + r.width / 2, y: r.top + r.height / 2, w: r.width, h: r.height, label }}; \
            }})()"
        );
        let val = self.eval_value(&script)?;
        if val.is_null() {
            return Err(CdpError::Protocol(format!(
                "selector matched no element: `{selector}`"
            )));
        }
        let x = val.get("x").and_then(Value::as_f64);
        let y = val.get("y").and_then(Value::as_f64);
        let w = val.get("w").and_then(Value::as_f64).unwrap_or(0.0);
        let h = val.get("h").and_then(Value::as_f64).unwrap_or(0.0);
        let (Some(x), Some(y)) = (x, y) else {
            return Err(CdpError::Protocol(format!(
                "failed to measure element `{selector}`"
            )));
        };
        if w <= 0.0 || h <= 0.0 {
            return Err(CdpError::Protocol(format!(
                "element `{selector}` has zero area"
            )));
        }
        let label = val
            .get("label")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        Ok(SelectorClickInfo { x, y, label })
    }

    fn resolve_selector_center(&mut self, selector: &str) -> Result<(f64, f64), CdpError> {
        let info = self.selector_click_info(selector)?;
        Ok((info.x, info.y))
    }

    fn field_info(&mut self, selector: Option<&str>) -> Result<Option<BrowserFieldInfo>, CdpError> {
        let lookup = match selector {
            Some(sel) => {
                let sel_lit = serde_json::to_string(sel)
                    .map_err(|err| CdpError::Protocol(format!("invalid selector: {err}")))?;
                format!("document.querySelector({sel_lit})")
            }
            None => "document.activeElement".to_owned(),
        };
        let script = format!(
            "(() => {{ \
                const el = {lookup}; \
                if (!el || el === document.body || el === document.documentElement) return null; \
                return {{ \
                    tag: String(el.tagName || ''), \
                    type: String(el.type || el.getAttribute('type') || ''), \
                    name: String(el.name || el.getAttribute('name') || ''), \
                    id: String(el.id || ''), \
                    placeholder: String(el.placeholder || el.getAttribute('placeholder') || ''), \
                    autocomplete: String(el.autocomplete || el.getAttribute('autocomplete') || ''), \
                    aria_label: String(el.getAttribute('aria-label') || ''), \
                    title: String(el.title || el.getAttribute('title') || '') \
                }}; \
            }})()"
        );
        let val = self.eval_value(&script)?;
        Ok(BrowserFieldInfo::from_value(&val))
    }

    fn focus_selector(&mut self, selector: &str) -> Result<(), CdpError> {
        let sel_lit = serde_json::to_string(selector)
            .map_err(|err| CdpError::Protocol(format!("invalid selector: {err}")))?;
        let script = format!(
            "(() => {{ \
                const el = document.querySelector({sel_lit}); \
                if (!el) return false; \
                el.scrollIntoView({{ block: 'center', inline: 'center' }}); \
                el.focus(); \
                return true; \
            }})()"
        );
        match self.eval_value(&script)? {
            Value::Bool(true) => Ok(()),
            _ => Err(CdpError::Protocol(format!(
                "selector matched no element: `{selector}`"
            ))),
        }
    }

    fn insert_text(&mut self, text: &str, submit: bool) -> Result<(), CdpError> {
        if !text.is_empty() {
            self.call("Input.insertText", json!({ "text": text }))?;
        }
        if submit {
            self.call(
                "Input.dispatchKeyEvent",
                json!({
                    "type": "keyDown",
                    "key": "Enter",
                    "code": "Enter",
                    "windowsVirtualKeyCode": 13,
                    "nativeVirtualKeyCode": 13,
                    "text": "\r",
                }),
            )?;
            self.call(
                "Input.dispatchKeyEvent",
                json!({
                    "type": "keyUp",
                    "key": "Enter",
                    "code": "Enter",
                    "windowsVirtualKeyCode": 13,
                    "nativeVirtualKeyCode": 13,
                }),
            )?;
        }
        Ok(())
    }

    fn close(mut self) {
        let _ = self.socket.close(None);
        let _ = self.socket.flush();
    }
}

#[derive(Debug)]
struct PageSnapshot {
    url: String,
    title: String,
    text: String,
    png: Vec<u8>,
}

#[derive(Debug)]
struct BrowserSession {
    child: Child,
    _profile_dir: TempProfileDir,
    debug_port: u16,
    cdp: Option<CdpClient>,
}

impl BrowserSession {
    fn is_alive(&mut self) -> bool {
        if self.cdp.is_none() {
            return false;
        }
        match self.child.try_wait() {
            Ok(None) => true,
            Ok(Some(_)) | Err(_) => false,
        }
    }

    async fn shutdown(mut self) {
        if let Some(cdp) = self.cdp.take() {
            let _ = tokio::task::spawn_blocking(move || cdp.close()).await;
        }
        let _ = self.child.start_kill();
        let _ = tokio::time::timeout(Duration::from_secs(2), self.child.wait()).await;
    }
}

const DEFAULT_STREAM_FPS: u32 = 2;
const MIN_STREAM_FPS: u32 = 1;
const MAX_STREAM_FPS: u32 = 8;
const AUTO_STREAM_FPS: u32 = 4;
const AUTO_STREAM_IDLE_SECS: u64 = 60;

fn is_idle_expired(last_activity_ms: u64, now_ms: u64, idle_secs: u64) -> bool {
    now_ms.saturating_sub(last_activity_ms) > idle_secs.saturating_mul(1000)
}

fn format_live_viewport_title(title: &str) -> String {
    if title.ends_with("· LIVE") {
        title.to_owned()
    } else {
        format!("{title} · LIVE")
    }
}

#[derive(Debug)]
struct BrowserStreamHandle {
    id: Uuid,
    cancel: CancellationToken,
    task: JoinHandle<()>,
    fps: u32,
    session_id: String,
}

enum StreamFrameOutcome {
    Captured {
        url: String,
        title: String,
        png: Vec<u8>,
    },
    Skip,
    Stop,
}

async fn capture_stream_frame(
    session_arc: &Arc<Mutex<Option<BrowserSession>>>,
    cancel: &CancellationToken,
) -> StreamFrameOutcome {
    let mut guard = tokio::select! {
        biased;
        _ = cancel.cancelled() => return StreamFrameOutcome::Stop,
        g = session_arc.lock() => g,
    };

    let alive = guard.as_mut().is_some_and(BrowserSession::is_alive);
    if !alive {
        if let Some(dead) = guard.take() {
            drop(guard);
            dead.shutdown().await;
        }
        return StreamFrameOutcome::Stop;
    }

    let Some(session) = guard.as_mut() else {
        return StreamFrameOutcome::Stop;
    };
    let Some(mut cdp) = session.cdp.take() else {
        return StreamFrameOutcome::Skip;
    };

    let res = tokio::task::spawn_blocking(move || {
        let res = (|| -> Result<(String, String, Vec<u8>), CdpError> {
            let meta = cdp
                .eval_value(
                    "(() => ({ url: String(location.href || ''), title: String(document.title || '') }))()",
                )
                .unwrap_or(Value::Null);
            let url = meta
                .get("url")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let title = meta
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let png = cdp.capture_screenshot_png()?;
            Ok((url, title, png))
        })();
        (cdp, res)
    })
    .await;

    match res {
        Ok((cdp_back, Ok((url, title, png)))) => {
            if let Some(active) = guard.as_mut() {
                active.cdp = Some(cdp_back);
            }
            drop(guard);
            StreamFrameOutcome::Captured { url, title, png }
        }
        Ok((cdp_back, Err(err))) => {
            if err.is_transport() {
                let _ = tokio::task::spawn_blocking(move || cdp_back.close()).await;
                if let Some(dead) = guard.take() {
                    drop(guard);
                    dead.shutdown().await;
                }
                StreamFrameOutcome::Stop
            } else {
                if let Some(active) = guard.as_mut() {
                    active.cdp = Some(cdp_back);
                }
                StreamFrameOutcome::Skip
            }
        }
        Err(_) => {
            if let Some(dead) = guard.take() {
                drop(guard);
                dead.shutdown().await;
            }
            StreamFrameOutcome::Stop
        }
    }
}

/// Manages a lazily spawned headless Chromium CDP session and publishes live
/// viewport updates to `EventBus` when configured.
#[derive(Debug)]
pub struct BrowserManager {
    bus: Option<EventBus>,
    session: Arc<Mutex<Option<BrowserSession>>>,
    http: Option<reqwest::Client>,
    http_error: Option<String>,
    stream: Arc<Mutex<Option<BrowserStreamHandle>>>,
    last_activity: Arc<AtomicU64>,
    user_stopped_stream: Arc<AtomicBool>,
}

impl Default for BrowserManager {
    fn default() -> Self {
        Self::new(None)
    }
}

impl Drop for BrowserManager {
    fn drop(&mut self) {
        if let Ok(guard) = self.stream.try_lock()
            && let Some(handle) = guard.as_ref()
        {
            handle.cancel.cancel();
        }
    }
}

impl BrowserManager {
    /// Creates a new browser manager optionally publishing viewport frames to `bus`.
    pub fn new(bus: Option<EventBus>) -> Self {
        let tls = build_rustls_client_config();
        let (http, http_error) = match reqwest::Client::builder()
            .use_preconfigured_tls(tls)
            .no_proxy()
            .timeout(Duration::from_secs(5))
            .build()
        {
            Ok(client) => (Some(client), None),
            Err(err) => (None, Some(err.to_string())),
        };
        Self {
            bus,
            session: Arc::new(Mutex::new(None)),
            http,
            http_error,
            stream: Arc::new(Mutex::new(None)),
            last_activity: Arc::new(AtomicU64::new(0)),
            user_stopped_stream: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Returns the HTTP client used for CDP loopback calls.
    ///
    /// A client that could not be built is reported as a tool error instead of
    /// panicking the agent runtime.
    fn http_client(&self) -> Result<&reqwest::Client, ToolError> {
        match &self.http {
            Some(client) => Ok(client),
            None => Err(ToolError::ExecutionFailed(format!(
                "browser HTTP client unavailable: {}",
                self.http_error
                    .as_deref()
                    .unwrap_or("unknown client build failure")
            ))),
        }
    }

    #[cfg(test)]
    fn with_http_failure_for_test(reason: String) -> Self {
        Self {
            bus: None,
            session: Arc::new(Mutex::new(None)),
            http: None,
            http_error: Some(reason),
            stream: Arc::new(Mutex::new(None)),
            last_activity: Arc::new(AtomicU64::new(0)),
            user_stopped_stream: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Returns the optional kernel event bus associated with this manager.
    pub fn bus(&self) -> Option<&EventBus> {
        self.bus.as_ref()
    }

    /// Starts periodic live viewport streaming for the active browser session at `fps` (clamped to `1..=8`).
    pub async fn start_stream(&self, session_id: String, fps: u32) -> Result<u32, ToolError> {
        {
            let mut guard = self.session.lock().await;
            let alive = guard.as_mut().is_some_and(BrowserSession::is_alive);
            if !alive {
                if let Some(dead) = guard.take() {
                    dead.shutdown().await;
                }
                return Err(ToolError::ExecutionFailed(
                    "no active browser session; call `browser.navigate` first".to_owned(),
                ));
            }
        }

        self.user_stopped_stream.store(false, Ordering::Relaxed);
        self.last_activity
            .store(vikram_kernel::now_ms(), Ordering::Relaxed);

        let clamped_fps = fps.clamp(MIN_STREAM_FPS, MAX_STREAM_FPS);
        let _ = self.stop_stream().await;

        let stream_id = Uuid::new_v4();
        let cancel = CancellationToken::new();
        let task_cancel = cancel.clone();
        let session_arc = Arc::clone(&self.session);
        let stream_arc = Arc::clone(&self.stream);
        let last_activity = Arc::clone(&self.last_activity);
        let bus = self.bus.clone();
        let task_session_id = session_id.clone();
        let interval = Duration::from_millis(1000 / u64::from(clamped_fps));

        let task = tokio::spawn(async move {
            let mut ticker = tokio::time::interval(interval);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

            loop {
                tokio::select! {
                    biased;
                    _ = task_cancel.cancelled() => break,
                    _ = ticker.tick() => {}
                }
                if task_cancel.is_cancelled() {
                    break;
                }
                if is_idle_expired(
                    last_activity.load(Ordering::Relaxed),
                    vikram_kernel::now_ms(),
                    AUTO_STREAM_IDLE_SECS,
                ) {
                    debug!(
                        session_id = %task_session_id,
                        "auto-stopping idle browser viewport stream"
                    );
                    break;
                }

                match capture_stream_frame(&session_arc, &task_cancel).await {
                    StreamFrameOutcome::Captured { url, title, png } => {
                        let display_title =
                            format_live_viewport_title(&viewport_title(&title, &url));
                        publish_viewport_frame(
                            bus.as_ref(),
                            &task_session_id,
                            "browser",
                            &display_title,
                            &url,
                            &png,
                        )
                        .await;
                    }
                    StreamFrameOutcome::Skip => continue,
                    StreamFrameOutcome::Stop => break,
                }
            }

            if let Ok(mut guard) = stream_arc.try_lock()
                && guard.as_ref().is_some_and(|h| h.id == stream_id)
            {
                guard.take();
            }
        });

        let mut guard = self.stream.lock().await;
        *guard = Some(BrowserStreamHandle {
            id: stream_id,
            cancel,
            task,
            fps: clamped_fps,
            session_id,
        });

        Ok(clamped_fps)
    }

    /// Refreshes browser activity and ensures the automatic 4 FPS live stream is running
    /// for `session_id` unless no event bus is configured or the user explicitly stopped it.
    pub async fn ensure_auto_stream(&self, session_id: String) {
        self.last_activity
            .store(vikram_kernel::now_ms(), Ordering::Relaxed);
        if self.bus.is_none() || self.user_stopped_stream.load(Ordering::Relaxed) {
            return;
        }
        {
            let mut guard = self.stream.lock().await;
            if let Some(handle) = guard.as_ref() {
                if handle.task.is_finished() || handle.cancel.is_cancelled() {
                    guard.take();
                } else if handle.session_id == session_id {
                    return;
                }
            }
        }
        let _ = self.start_stream(session_id, AUTO_STREAM_FPS).await;
    }

    /// Stops any active browser viewport stream, returning `true` if a stream was running.
    pub async fn stop_stream(&self) -> bool {
        let handle = {
            let mut guard = self.stream.lock().await;
            guard.take()
        };
        let Some(handle) = handle else {
            return false;
        };
        let was_active = !handle.task.is_finished();
        debug!(
            session_id = %handle.session_id,
            fps = handle.fps,
            "stopping browser viewport stream"
        );
        handle.cancel.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(1), handle.task).await;
        was_active
    }

    /// Returns `(is_streaming, Option<fps>)` for the browser viewport stream.
    pub async fn stream_status(&self) -> (bool, Option<u32>) {
        let mut guard = self.stream.lock().await;
        if let Some(handle) = guard.as_ref() {
            if handle.task.is_finished() || handle.cancel.is_cancelled() {
                guard.take();
                return (false, None);
            }
            return (true, Some(handle.fps));
        }
        (false, None)
    }

    /// Stops any active stream and closes the active browser session if one exists,
    /// returning `true` if a live session was terminated.
    pub async fn close_session(&self) -> bool {
        let _ = self.stop_stream().await;
        let existing = {
            let mut guard = self.session.lock().await;
            guard.take()
        };
        if let Some(session) = existing {
            session.shutdown().await;
            true
        } else {
            false
        }
    }

    /// Alias for [`Self::close_session`] that stops any active stream and closes the browser.
    pub async fn close(&self) -> bool {
        self.close_session().await
    }

    async fn active_debug_port(&self) -> Result<(reqwest::Client, u16), ToolError> {
        let mut guard = self.session.lock().await;
        let alive = guard.as_mut().is_some_and(BrowserSession::is_alive);
        if !alive {
            if let Some(dead) = guard.take() {
                dead.shutdown().await;
            }
            return Err(ToolError::ExecutionFailed(
                "no active browser session; call `browser.navigate` first".to_owned(),
            ));
        }
        let port = guard
            .as_ref()
            .map(|s| s.debug_port)
            .ok_or_else(|| ToolError::ExecutionFailed("no active browser session".to_owned()))?;
        Ok((self.http_client()?.clone(), port))
    }

    async fn with_cdp<T, F>(
        &self,
        spawn_if_missing: bool,
        cancel: &CancellationToken,
        op: F,
    ) -> Result<T, ToolError>
    where
        T: Send + 'static,
        F: FnOnce(&mut CdpClient) -> Result<T, CdpError> + Send + 'static,
    {
        let mut guard = self.session.lock().await;

        let alive = guard.as_mut().is_some_and(BrowserSession::is_alive);
        if !alive {
            if let Some(dead) = guard.take() {
                dead.shutdown().await;
            }
            if !spawn_if_missing {
                return Err(ToolError::ExecutionFailed(
                    "no active browser session; call `browser.navigate` first".to_owned(),
                ));
            }
            let http = self.http_client()?.clone();
            let spawned = spawn_browser_session(&http, cancel).await?;
            *guard = Some(spawned);
            self.user_stopped_stream.store(false, Ordering::Relaxed);
            self.last_activity
                .store(vikram_kernel::now_ms(), Ordering::Relaxed);
        }

        let session = guard.as_mut().expect("session checked above");
        let mut cdp = session.cdp.take().ok_or_else(|| {
            ToolError::ExecutionFailed("browser CDP socket unavailable".to_owned())
        })?;

        let (cdp_back, res) = tokio::task::spawn_blocking(move || {
            let res = op(&mut cdp);
            (cdp, res)
        })
        .await
        .map_err(|err| ToolError::ExecutionFailed(format!("CDP worker panicked: {err}")))?;

        match res {
            Ok(val) => {
                if let Some(active) = guard.as_mut() {
                    active.cdp = Some(cdp_back);
                }
                Ok(val)
            }
            Err(err) => {
                if err.is_transport() {
                    let _ = tokio::task::spawn_blocking(move || cdp_back.close()).await;
                    if let Some(dead) = guard.take() {
                        dead.shutdown().await;
                    }
                } else if let Some(active) = guard.as_mut() {
                    active.cdp = Some(cdp_back);
                }
                Err(err.into_tool_error())
            }
        }
    }
}

async fn spawn_browser_session(
    http: &reqwest::Client,
    cancel: &CancellationToken,
) -> Result<BrowserSession, ToolError> {
    // Chromium needs the display/DBus session, which `SandboxRules` cannot bind yet.
    vikram_sandbox::session_sockets_needed("Chromium needs the host display and DBus session");
    let bin = discover_browser_binary().ok_or_else(|| {
        ToolError::ExecutionFailed(format!(
            "no Chromium/Chrome binary found (checked {BROWSER_ENV_VAR} and {}); install chromium or set {BROWSER_ENV_VAR}",
            BROWSER_CANDIDATES.join(", ")
        ))
    })?;

    let profile_dir = TempProfileDir::create()?;
    let mut cmd = Command::new(&bin);
    cmd.arg("--headless=new")
        .arg("--disable-gpu")
        .arg("--remote-debugging-port=0")
        .arg("--no-first-run")
        .arg("--no-default-browser-check")
        .arg("--no-sandbox")
        .arg("--disable-background-networking")
        .arg("--disable-extensions")
        .arg("--disable-dev-shm-usage")
        .arg("--mute-audio")
        .arg(format!("--user-data-dir={}", profile_dir.path().display()))
        .arg("about:blank")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let mut child = cmd.spawn().map_err(|err| {
        ToolError::ExecutionFailed(format!(
            "failed to spawn browser `{}`: {err}",
            bin.display()
        ))
    })?;

    let stderr_pipe = child.stderr.take();
    let stderr_buf = Arc::new(Mutex::new(String::new()));
    let stderr_buf_writer = Arc::clone(&stderr_buf);
    let stderr_task = tokio::spawn(async move {
        if let Some(mut err_pipe) = stderr_pipe {
            let mut chunk = [0u8; 4096];
            loop {
                match err_pipe.read(&mut chunk).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let s = String::from_utf8_lossy(&chunk[..n]);
                        let mut guard = stderr_buf_writer.lock().await;
                        if guard.len() < 16 * 1024 {
                            guard.push_str(&s);
                        }
                    }
                }
            }
        }
    });

    let port_res = wait_for_debug_port(profile_dir.path(), &mut child, &stderr_buf, cancel).await;
    let port = match port_res {
        Ok(port) => port,
        Err(err) => {
            stderr_task.abort();
            let _ = child.start_kill();
            let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
            return Err(err);
        }
    };
    stderr_task.abort();

    let ws_url = match discover_page_ws_url(http, port, cancel).await {
        Ok(url) => url,
        Err(err) => {
            let _ = child.start_kill();
            let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
            return Err(err);
        }
    };

    let cdp_res = tokio::task::spawn_blocking(move || CdpClient::connect(&ws_url))
        .await
        .map_err(|err| ToolError::ExecutionFailed(format!("CDP connect task failed: {err}")));

    match cdp_res {
        Ok(Ok(cdp)) => Ok(BrowserSession {
            child,
            _profile_dir: profile_dir,
            debug_port: port,
            cdp: Some(cdp),
        }),
        Ok(Err(err)) => {
            let _ = child.start_kill();
            let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
            Err(err.into_tool_error())
        }
        Err(err) => {
            let _ = child.start_kill();
            let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
            Err(err)
        }
    }
}

async fn wait_for_debug_port(
    profile_dir: &Path,
    child: &mut Child,
    stderr_buf: &Mutex<String>,
    cancel: &CancellationToken,
) -> Result<u16, ToolError> {
    let active_port_path = profile_dir.join("DevToolsActivePort");
    let deadline = tokio::time::Instant::now() + STARTUP_TIMEOUT;

    loop {
        if cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }

        if let Ok(contents) = std::fs::read_to_string(&active_port_path)
            && let Some(port) = parse_devtools_active_port(&contents)
        {
            return Ok(port);
        }

        {
            let err_text = stderr_buf.lock().await;
            if let Some(port) = parse_devtools_listening_line(&err_text) {
                return Ok(port);
            }
        }

        if let Ok(Some(status)) = child.try_wait() {
            let err_tail = stderr_buf.lock().await.clone();
            let detail = err_tail.trim();
            return Err(ToolError::ExecutionFailed(if detail.is_empty() {
                format!("browser exited prematurely with status {status}")
            } else {
                format!("browser exited prematurely with status {status}: {detail}")
            }));
        }

        if tokio::time::Instant::now() >= deadline {
            let err_tail = stderr_buf.lock().await.clone();
            let detail = err_tail.trim();
            return Err(ToolError::ExecutionFailed(if detail.is_empty() {
                format!(
                    "browser did not expose DevTools port within {}s",
                    STARTUP_TIMEOUT.as_secs()
                )
            } else {
                format!(
                    "browser did not expose DevTools port within {}s: {detail}",
                    STARTUP_TIMEOUT.as_secs()
                )
            }));
        }

        tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(ToolError::Cancelled),
            _ = tokio::time::sleep(POLL_INTERVAL) => {}
        }
    }
}

fn parse_devtools_active_port(contents: &str) -> Option<u16> {
    contents
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .and_then(|line| line.parse::<u16>().ok())
        .filter(|&port| port > 0)
}

fn parse_devtools_listening_line(stderr: &str) -> Option<u16> {
    for line in stderr.lines() {
        let Some(pos) = line.find("ws://") else {
            continue;
        };
        let rest = &line[pos..];
        let ws = rest.split_whitespace().next().unwrap_or(rest);
        if let Ok(url) = Url::parse(ws)
            && let Some(port) = url.port()
        {
            return Some(port);
        }
    }
    None
}

async fn discover_page_ws_url(
    http: &reqwest::Client,
    port: u16,
    cancel: &CancellationToken,
) -> Result<String, ToolError> {
    let list_url = format!("http://127.0.0.1:{port}/json/list");
    let version_url = format!("http://127.0.0.1:{port}/json/version");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);

    loop {
        if cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }

        if let Ok(resp) = http.get(&list_url).send().await
            && resp.status().is_success()
            && let Ok(targets) = resp.json::<Value>().await
            && let Some(arr) = targets.as_array()
        {
            for target in arr {
                if target.get("type").and_then(Value::as_str) == Some("page")
                    && let Some(ws) = target.get("webSocketDebuggerUrl").and_then(Value::as_str)
                    && !ws.is_empty()
                {
                    return Ok(ws.to_owned());
                }
            }
        }

        if tokio::time::Instant::now() >= deadline {
            break;
        }
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(ToolError::Cancelled),
            _ = tokio::time::sleep(POLL_INTERVAL) => {}
        }
    }

    let resp = http.get(&version_url).send().await.map_err(|err| {
        ToolError::ExecutionFailed(format!("failed querying `{version_url}`: {err}"))
    })?;
    let val = resp.json::<Value>().await.map_err(|err| {
        ToolError::ExecutionFailed(format!("invalid JSON from `{version_url}`: {err}"))
    })?;
    val.get("webSocketDebuggerUrl")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| {
            ToolError::ExecutionFailed(
                "browser exposed no page or browser WebSocket URL".to_owned(),
            )
        })
}

fn require_browser_network(ctx: &ToolContext) -> Result<(), ToolError> {
    if !ctx.lease.allow_network {
        return Err(ToolError::CapabilityDenied(
            "capability lease denies network access for browser tools".to_owned(),
        ));
    }
    Ok(())
}

fn validate_browser_url(
    raw_url: &str,
    allow_local: bool,
    pre_approved: bool,
) -> Result<(), ToolError> {
    let trimmed = raw_url.trim();
    if trimmed.is_empty() {
        return Err(ToolError::InvalidArguments(
            "URL must not be empty".to_owned(),
        ));
    }
    let parsed = Url::parse(trimmed)
        .map_err(|err| ToolError::InvalidArguments(format!("invalid URL `{trimmed}`: {err}")))?;
    match parsed.scheme() {
        "http" | "https" => {}
        other => {
            return Err(ToolError::CapabilityDenied(format!(
                "unsupported URL scheme `{other}` (only http/https allowed)"
            )));
        }
    }

    if !allow_local {
        validate_public_url(trimmed).map_err(ToolError::CapabilityDenied)?;
    } else if !pre_approved {
        return Err(ToolError::ApprovalRequired {
            preview: format!("browser.navigate (allow_local=true): {trimmed}"),
        });
    }

    Ok(())
}

fn clip_chars(text: &str, max_chars: usize) -> String {
    if let Some((idx, _)) = text.char_indices().nth(max_chars) {
        format!("{}…", &text[..idx])
    } else {
        text.to_owned()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct BrowserFieldInfo {
    tag: String,
    input_type: String,
    name: String,
    id: String,
    placeholder: String,
    autocomplete: String,
    aria_label: String,
    title: String,
}

impl BrowserFieldInfo {
    fn from_value(value: &Value) -> Option<Self> {
        let obj = value.as_object()?;
        let field = |key: &str| {
            obj.get(key)
                .and_then(Value::as_str)
                .unwrap_or_default()
                .trim()
                .to_owned()
        };
        Some(Self {
            tag: field("tag"),
            input_type: field("type"),
            name: field("name"),
            id: field("id"),
            placeholder: field("placeholder"),
            autocomplete: field("autocomplete"),
            aria_label: field("aria_label"),
            title: field("title"),
        })
    }
}

#[derive(Debug, Clone, PartialEq)]
struct SelectorClickInfo {
    x: f64,
    y: f64,
    label: Option<String>,
}

fn credential_field_reason(
    selector: Option<&str>,
    info: Option<&BrowserFieldInfo>,
) -> Option<String> {
    if let Some(selector) = selector
        && let Some(hit) = credential_field_hint(selector)
    {
        return Some(format!("selector matched credential hint `{hit}`"));
    }
    let info = info?;
    if info.input_type.eq_ignore_ascii_case("password") {
        return Some("input type is `password`".to_owned());
    }
    for (field, value) in [
        ("type", info.input_type.as_str()),
        ("name", info.name.as_str()),
        ("id", info.id.as_str()),
        ("placeholder", info.placeholder.as_str()),
        ("autocomplete", info.autocomplete.as_str()),
        ("aria-label", info.aria_label.as_str()),
        ("title", info.title.as_str()),
    ] {
        if value.is_empty() {
            continue;
        }
        if let Some(hit) = credential_field_hint(value) {
            return Some(format!("{field} matched credential hint `{hit}`"));
        }
    }
    None
}

fn parse_optional_string_field(input: &Value, field: &str) -> Result<Option<String>, ToolError> {
    match input.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(raw)) => {
            let trimmed = raw.trim();
            Ok((!trimmed.is_empty()).then(|| trimmed.to_owned()))
        }
        Some(_) => Err(ToolError::InvalidArguments(format!(
            "`{field}` must be a string"
        ))),
    }
}

fn parse_confirm_risky_bool(input: &Value) -> Result<bool, ToolError> {
    match input.get("confirm_risky") {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(flag)) => Ok(*flag),
        Some(_) => Err(ToolError::InvalidArguments(
            "`confirm_risky` must be a boolean".to_owned(),
        )),
    }
}

fn viewport_title(title: &str, url: &str) -> String {
    let t = title.trim();
    if !t.is_empty() {
        t.to_owned()
    } else if !url.trim().is_empty() {
        url.trim().to_owned()
    } else {
        "Browser".to_owned()
    }
}

fn json_output(val: Value) -> ToolOutput {
    ToolOutput::ok(serde_json::to_string_pretty(&val).unwrap_or_else(|_| val.to_string()))
}

async fn record_screenshot_frame(
    bus: Option<&EventBus>,
    ctx: &ToolContext,
    snapshot: &PageSnapshot,
    action: &str,
) -> Result<String, ToolError> {
    let artifact_uri = ctx.store.put_artifact(&snapshot.png).await?;
    let title = viewport_title(&snapshot.title, &snapshot.url);
    publish_viewport_frame(
        bus,
        &ctx.session_id,
        "browser",
        &title,
        action,
        &snapshot.png,
    )
    .await;
    Ok(artifact_uri)
}

/// Navigates headless Chromium to a URL, reads page text, captures a screenshot,
/// and streams a live viewport frame.
#[derive(Debug, Clone)]
pub struct BrowserNavigateTool {
    manager: Arc<BrowserManager>,
}

impl BrowserNavigateTool {
    /// Creates a `browser.navigate` tool backed by `manager`.
    pub fn new(manager: Arc<BrowserManager>) -> Self {
        Self { manager }
    }
}

#[async_trait]
impl Tool for BrowserNavigateTool {
    fn name(&self) -> &str {
        "browser.navigate"
    }

    fn description(&self) -> &str {
        "Open an http(s) URL in headless Chromium (spawning the browser on first use), wait for load, and return url, title, bounded visible text, and a PNG screenshot artifact while streaming to the live viewport. Use when starting browser work or moving to a new page; it must run before any browser.* tool that needs an active session. Skip when a plain HTTP read suffices, use web.fetch instead; `allow_local` permits localhost/private targets but requires approval."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "url": { "type": "string", "description": "HTTP(S) URL to open" },
                "allow_local": { "type": "boolean", "description": "Allow localhost/private URLs (requires approval)", "default": false }
            },
            "required": ["url"]
        })
    }

    fn effect_class(&self, _input: &Value) -> ToolEffectClass {
        ToolEffectClass::Mutating
    }

    fn conflict_key(&self, _input: &Value) -> Option<String> {
        Some("browser".to_owned())
    }

    async fn execute(&self, input: Value, ctx: ToolContext) -> Result<ToolOutput, ToolError> {
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        require_browser_network(&ctx)?;

        let url = input
            .get("url")
            .and_then(Value::as_str)
            .ok_or_else(|| ToolError::InvalidArguments("missing string field `url`".to_owned()))?
            .trim()
            .to_owned();
        let allow_local = input
            .get("allow_local")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        validate_browser_url(&url, allow_local, ctx.pre_approved)?;

        let target_url = url.clone();
        let snapshot = self
            .manager
            .with_cdp(true, &ctx.cancel, move |cdp| {
                let nav = cdp.call("Page.navigate", json!({ "url": target_url }))?;
                if let Some(err_text) = nav.get("errorText").and_then(Value::as_str) {
                    return Err(CdpError::Protocol(format!("navigation failed: {err_text}")));
                }
                cdp.wait_until_loaded()?;
                let snap = cdp.page_snapshot()?;
                if !allow_local && !snap.url.is_empty() && snap.url != "about:blank" {
                    validate_public_url(&snap.url).map_err(|reason| {
                        CdpError::Protocol(format!(
                            "redirected to disallowed URL `{}`: {reason}",
                            snap.url
                        ))
                    })?;
                }
                Ok(snap)
            })
            .await?;

        let artifact_uri = ctx.store.put_artifact(&snapshot.png).await?;
        let title = viewport_title(&snapshot.title, &snapshot.url);
        publish_viewport_frame(
            self.manager.bus(),
            &ctx.session_id,
            "browser",
            &title,
            &format!("navigate {}", snapshot.url),
            &snapshot.png,
        )
        .await;
        self.manager
            .ensure_auto_stream(ctx.session_id.clone())
            .await;

        Ok(json_output(json!({
            "url": snapshot.url,
            "title": snapshot.title,
            "artifact_uri": artifact_uri,
            "screenshot_bytes": snapshot.png.len(),
            "text": clip_chars(&snapshot.text, MAX_PAGE_TEXT_CHARS),
        })))
    }
}

/// Clicks a CSS selector or `(x, y)` coordinate in the active headless browser page.
#[derive(Debug, Clone)]
pub struct BrowserClickTool {
    manager: Arc<BrowserManager>,
}

impl BrowserClickTool {
    /// Creates a `browser.click` tool backed by `manager`.
    pub fn new(manager: Arc<BrowserManager>) -> Self {
        Self { manager }
    }
}

#[async_trait]
impl Tool for BrowserClickTool {
    fn name(&self) -> &str {
        "browser.click"
    }

    fn description(&self) -> &str {
        "Click an element by CSS selector (scrolled into view first) or by viewport (x, y) CSS-pixel coordinates in the active browser page, returning the click position, url, title, and a fresh screenshot artifact. Requires an active session from browser.navigate and approval; use browser.dom or browser.text to check the result. Skip when you only want to observe the page, use browser.screenshot or browser.text instead."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "selector": { "type": "string", "description": "CSS selector to click" },
                "x": { "type": "number", "minimum": 0, "description": "X coordinate in CSS pixels" },
                "y": { "type": "number", "minimum": 0, "description": "Y coordinate in CSS pixels" },
                "label": { "type": "string", "description": "Human-readable target control label/text used for risky-action checks" },
                "confirm_risky": { "type": "boolean", "default": false, "description": "Explicitly confirm clicking a destructive/financial/auth control" }
            }
        })
    }

    fn effect_class(&self, _input: &Value) -> ToolEffectClass {
        ToolEffectClass::Mutating
    }

    fn conflict_key(&self, _input: &Value) -> Option<String> {
        Some("browser".to_owned())
    }

    async fn execute(&self, input: Value, ctx: ToolContext) -> Result<ToolOutput, ToolError> {
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        require_browser_network(&ctx)?;

        let selector = input
            .get("selector")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let x = input.get("x").and_then(Value::as_f64);
        let y = input.get("y").and_then(Value::as_f64);

        if selector.is_none() {
            match (x, y) {
                (Some(xv), Some(yv))
                    if xv.is_finite() && yv.is_finite() && xv >= 0.0 && yv >= 0.0 => {}
                _ => {
                    return Err(ToolError::InvalidArguments(
                        "provide either a non-empty `selector` or finite non-negative `x` and `y` coordinates".to_owned(),
                    ));
                }
            }
        }

        let label = match parse_optional_string_field(&input, "label")? {
            Some(label) => Some(label),
            None => parse_optional_string_field(&input, "text")?,
        };
        let confirm_risky = parse_confirm_risky_bool(&input)?;
        let target_desc = match (&selector, x, y) {
            (Some(sel), _, _) => format!("selector `{sel}`"),
            (None, Some(xv), Some(yv)) => format!("({xv}, {yv})"),
            _ => "target".to_owned(),
        };
        if let Some(risky_label) = label
            .as_deref()
            .filter(|target| is_risky_click_label(target))
            && !confirm_risky
        {
            return Err(ToolError::ApprovalRequired {
                preview: format!(
                    "browser.click {target_desc} targets risky control \"{risky_label}\" — WARNING: destructive/financial/auth action requires explicit confirmation; set confirm_risky=true to proceed"
                ),
            });
        }

        if !ctx.pre_approved {
            let mut desc = target_desc.clone();
            if let Some(target) = &label {
                desc.push_str(&format!(" label \"{target}\""));
            }
            return Err(ToolError::ApprovalRequired {
                preview: format!("browser.click {desc}"),
            });
        }

        let pre_info = if let Some(sel) = selector.clone()
            && !confirm_risky
        {
            let info = self
                .manager
                .with_cdp(false, &ctx.cancel, move |cdp| cdp.selector_click_info(&sel))
                .await?;
            if let Some(dom_label) = info.label.as_deref()
                && is_risky_click_label(dom_label)
            {
                return Err(ToolError::ApprovalRequired {
                    preview: format!(
                        "browser.click selector `{}` targets risky control \"{dom_label}\" — WARNING: destructive/financial/auth action requires explicit confirmation; set confirm_risky=true to proceed",
                        selector.as_deref().unwrap_or("")
                    ),
                });
            }
            Some(info)
        } else {
            None
        };

        let (clicked_x, clicked_y, snapshot) = if let Some(info) = pre_info {
            let (cx, cy) = (info.x, info.y);
            let snapshot = self
                .manager
                .with_cdp(false, &ctx.cancel, move |cdp| {
                    cdp.click_point(cx, cy)?;
                    cdp.page_snapshot()
                })
                .await?;
            (cx, cy, snapshot)
        } else {
            let sel_clone = selector.clone();
            self.manager
                .with_cdp(false, &ctx.cancel, move |cdp| {
                    let (cx, cy) = if let Some(ref sel) = sel_clone {
                        cdp.resolve_selector_center(sel)?
                    } else {
                        (x.unwrap_or(0.0), y.unwrap_or(0.0))
                    };
                    cdp.click_point(cx, cy)?;
                    let snap = cdp.page_snapshot()?;
                    Ok((cx, cy, snap))
                })
                .await?
        };

        let artifact_uri = ctx.store.put_artifact(&snapshot.png).await?;
        let title = viewport_title(&snapshot.title, &snapshot.url);
        let action = match &selector {
            Some(sel) => format!("click {sel}"),
            None => format!("click ({clicked_x:.0}, {clicked_y:.0})"),
        };
        publish_viewport_frame(
            self.manager.bus(),
            &ctx.session_id,
            "browser",
            &title,
            &action,
            &snapshot.png,
        )
        .await;
        self.manager
            .ensure_auto_stream(ctx.session_id.clone())
            .await;

        Ok(json_output(json!({
            "x": clicked_x,
            "y": clicked_y,
            "selector": selector,
            "url": snapshot.url,
            "title": snapshot.title,
            "artifact_uri": artifact_uri,
            "screenshot_bytes": snapshot.png.len(),
        })))
    }
}

/// Types text into the focused element (or a CSS selector) in the active browser page.
#[derive(Debug, Clone)]
pub struct BrowserTypeTool {
    manager: Arc<BrowserManager>,
}

impl BrowserTypeTool {
    /// Creates a `browser.type` tool backed by `manager`.
    pub fn new(manager: Arc<BrowserManager>) -> Self {
        Self { manager }
    }
}

#[async_trait]
impl Tool for BrowserTypeTool {
    fn name(&self) -> &str {
        "browser.type"
    }

    fn description(&self) -> &str {
        "Insert literal text into a CSS selector (focused and scrolled into view first) or the currently focused element, optionally pressing Enter, and return the typed character count plus a fresh screenshot artifact. Requires an active session from browser.navigate and approval, and text is capped at 10000 characters. Skip for clicks or key combinations, use browser.click or browser.eval instead."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "selector": { "type": "string", "description": "Optional CSS selector to focus before typing" },
                "text": { "type": "string", "description": "Text to insert" },
                "submit": { "type": "boolean", "description": "Press Enter after typing", "default": false }
            },
            "required": ["text"]
        })
    }

    fn effect_class(&self, _input: &Value) -> ToolEffectClass {
        ToolEffectClass::Mutating
    }

    fn conflict_key(&self, _input: &Value) -> Option<String> {
        Some("browser".to_owned())
    }

    async fn execute(&self, input: Value, ctx: ToolContext) -> Result<ToolOutput, ToolError> {
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        require_browser_network(&ctx)?;

        let text = input
            .get("text")
            .and_then(Value::as_str)
            .ok_or_else(|| ToolError::InvalidArguments("missing string field `text`".to_owned()))?
            .to_owned();
        let char_count = text.chars().count();
        if char_count > MAX_TYPED_CHARS {
            return Err(ToolError::InvalidArguments(format!(
                "text length ({char_count} chars) exceeds {MAX_TYPED_CHARS} char limit"
            )));
        }
        let selector = input
            .get("selector")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let submit = input
            .get("submit")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        if !ctx.pre_approved {
            let preview_text = clip_chars(&text, 60);
            return Err(ToolError::ApprovalRequired {
                preview: format!("browser.type \"{preview_text}\""),
            });
        }

        if let Some(reason) = credential_field_reason(selector.as_deref(), None) {
            return Err(ToolError::ExecutionFailed(format!(
                "refusing to type into password/credential/card field: {reason}"
            )));
        }

        let sel_clone = selector.clone();
        let snapshot = self
            .manager
            .with_cdp(false, &ctx.cancel, move |cdp| {
                let field_info = cdp.field_info(sel_clone.as_deref())?;
                if let Some(reason) =
                    credential_field_reason(sel_clone.as_deref(), field_info.as_ref())
                {
                    return Err(CdpError::Protocol(format!(
                        "refusing to type into password/credential/card field: {reason}"
                    )));
                }
                if let Some(ref sel) = sel_clone {
                    cdp.focus_selector(sel)?;
                }
                cdp.insert_text(&text, submit)?;
                cdp.page_snapshot()
            })
            .await?;

        let artifact_uri = ctx.store.put_artifact(&snapshot.png).await?;
        let title = viewport_title(&snapshot.title, &snapshot.url);
        publish_viewport_frame(
            self.manager.bus(),
            &ctx.session_id,
            "browser",
            &title,
            "type",
            &snapshot.png,
        )
        .await;
        self.manager
            .ensure_auto_stream(ctx.session_id.clone())
            .await;

        Ok(json_output(json!({
            "typed_chars": char_count,
            "selector": selector,
            "submitted": submit,
            "url": snapshot.url,
            "title": snapshot.title,
            "artifact_uri": artifact_uri,
            "screenshot_bytes": snapshot.png.len(),
        })))
    }
}

/// Captures a PNG screenshot of the active headless browser page.
#[derive(Debug, Clone)]
pub struct BrowserScreenshotTool {
    manager: Arc<BrowserManager>,
}

impl BrowserScreenshotTool {
    /// Creates a `browser.screenshot` tool backed by `manager`.
    pub fn new(manager: Arc<BrowserManager>) -> Self {
        Self { manager }
    }
}

#[async_trait]
impl Tool for BrowserScreenshotTool {
    fn name(&self) -> &str {
        "browser.screenshot"
    }

    fn description(&self) -> &str {
        "Capture a PNG screenshot artifact of the active browser page, returning url, title, artifact_uri, and screenshot_bytes while streaming the frame to the live viewport. Use when you need the visual layout or rendered state that text output cannot convey. Requires an active session from browser.navigate; skip when text or markup is enough, use browser.text or browser.dom instead."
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
        require_browser_network(&ctx)?;

        let snapshot = self
            .manager
            .with_cdp(false, &ctx.cancel, |cdp| cdp.page_snapshot())
            .await?;

        let artifact_uri = ctx.store.put_artifact(&snapshot.png).await?;
        let title = viewport_title(&snapshot.title, &snapshot.url);
        publish_viewport_frame(
            self.manager.bus(),
            &ctx.session_id,
            "browser",
            &title,
            "screenshot",
            &snapshot.png,
        )
        .await;

        Ok(json_output(json!({
            "url": snapshot.url,
            "title": snapshot.title,
            "artifact_uri": artifact_uri,
            "screenshot_bytes": snapshot.png.len(),
        })))
    }
}

/// Evaluates a JavaScript expression inside the active headless browser page.
#[derive(Debug, Clone)]
pub struct BrowserEvalTool {
    manager: Arc<BrowserManager>,
}

impl BrowserEvalTool {
    /// Creates a `browser.eval` tool backed by `manager`.
    pub fn new(manager: Arc<BrowserManager>) -> Self {
        Self { manager }
    }
}

#[async_trait]
impl Tool for BrowserEvalTool {
    fn name(&self) -> &str {
        "browser.eval"
    }

    fn description(&self) -> &str {
        "Evaluate a JavaScript expression in the active browser page and return its serialized value, awaiting promises and unwrapping the result value. Requires an active session from browser.navigate and approval; eval can mutate the page, so prefer browser.text, browser.links, or browser.dom for plain reading. Skip when a dedicated tool already covers the interaction."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "expression": { "type": "string", "description": "JavaScript expression to evaluate" }
            },
            "required": ["expression"]
        })
    }

    fn effect_class(&self, _input: &Value) -> ToolEffectClass {
        ToolEffectClass::Mutating
    }

    fn conflict_key(&self, _input: &Value) -> Option<String> {
        Some("browser".to_owned())
    }

    async fn execute(&self, input: Value, ctx: ToolContext) -> Result<ToolOutput, ToolError> {
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        require_browser_network(&ctx)?;

        let expression = input
            .get("expression")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                ToolError::InvalidArguments(
                    "missing non-empty string field `expression`".to_owned(),
                )
            })?
            .to_owned();

        if !ctx.pre_approved {
            let preview_expr = clip_chars(&expression, 80);
            return Err(ToolError::ApprovalRequired {
                preview: format!("browser.eval `{preview_expr}`"),
            });
        }

        let result = self
            .manager
            .with_cdp(false, &ctx.cancel, move |cdp| cdp.eval_value(&expression))
            .await?;
        self.manager
            .ensure_auto_stream(ctx.session_id.clone())
            .await;

        Ok(json_output(json!({ "result": result })))
    }
}

/// Closes the active headless Chromium process and clears the live viewport.
#[derive(Debug, Clone)]
pub struct BrowserCloseTool {
    manager: Arc<BrowserManager>,
}

impl BrowserCloseTool {
    /// Creates a `browser.close` tool backed by `manager`.
    pub fn new(manager: Arc<BrowserManager>) -> Self {
        Self { manager }
    }
}

#[async_trait]
impl Tool for BrowserCloseTool {
    fn name(&self) -> &str {
        "browser.close"
    }

    fn description(&self) -> &str {
        "Close the active headless Chromium session, stop any live viewport stream, clear the viewport, and report whether a session was closed. Use when finished with browser work so the Chromium process, temp profile, and stream are released. Skip while follow-up browser.* calls remain; calling it with no session is harmless."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {}
        })
    }

    fn effect_class(&self, _input: &Value) -> ToolEffectClass {
        ToolEffectClass::Mutating
    }

    fn conflict_key(&self, _input: &Value) -> Option<String> {
        Some("browser".to_owned())
    }

    async fn execute(&self, _input: Value, ctx: ToolContext) -> Result<ToolOutput, ToolError> {
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        let closed = self.manager.close_session().await;
        publish_viewport_closed(self.manager.bus(), &ctx.session_id).await;
        Ok(json_output(json!({ "closed": closed })))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScrollOp {
    Top,
    Bottom,
    By { dx: i64, dy: i64 },
}

fn parse_optional_i64(input: &Value, key: &str) -> Result<Option<i64>, ToolError> {
    match input.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_i64()
            .map(Some)
            .ok_or_else(|| ToolError::InvalidArguments(format!("`{key}` must be an integer"))),
    }
}

fn parse_scroll_op(input: &Value) -> Result<(ScrollOp, String), ToolError> {
    let dx = parse_optional_i64(input, "dx")?;
    let dy = parse_optional_i64(input, "dy")?;
    let direction = match input.get("direction") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => {
            let trimmed = s.trim().to_ascii_lowercase();
            match trimmed.as_str() {
                "up" | "down" | "top" | "bottom" => Some(trimmed),
                other => {
                    return Err(ToolError::InvalidArguments(format!(
                        "invalid scroll `direction` `{other}` (expected `up`, `down`, `top`, or `bottom`)"
                    )));
                }
            }
        }
        Some(_) => {
            return Err(ToolError::InvalidArguments(
                "`direction` must be a string".to_owned(),
            ));
        }
    };

    match direction.as_deref() {
        Some("top") => Ok((ScrollOp::Top, "scroll top".to_owned())),
        Some("bottom") => Ok((ScrollOp::Bottom, "scroll bottom".to_owned())),
        Some("up") => {
            let step_x = dx.unwrap_or(0);
            let step_y = dy.map(|v| -v.abs()).unwrap_or(-DEFAULT_SCROLL_STEP);
            Ok((
                ScrollOp::By {
                    dx: step_x,
                    dy: step_y,
                },
                format!("scroll ({step_x}, {step_y})"),
            ))
        }
        Some("down") => {
            let step_x = dx.unwrap_or(0);
            let step_y = dy.unwrap_or(DEFAULT_SCROLL_STEP);
            Ok((
                ScrollOp::By {
                    dx: step_x,
                    dy: step_y,
                },
                format!("scroll ({step_x}, {step_y})"),
            ))
        }
        None => {
            let step_x = dx.unwrap_or(0);
            let step_y = if dx.is_none() && dy.is_none() {
                DEFAULT_SCROLL_STEP
            } else {
                dy.unwrap_or(0)
            };
            Ok((
                ScrollOp::By {
                    dx: step_x,
                    dy: step_y,
                },
                format!("scroll ({step_x}, {step_y})"),
            ))
        }
        Some(_) => unreachable!("direction validated above"),
    }
}

/// Scrolls the active browser page, captures a screenshot artifact, and updates the live viewport.
#[derive(Debug, Clone)]
pub struct BrowserScrollTool {
    manager: Arc<BrowserManager>,
}

impl BrowserScrollTool {
    /// Creates a `browser.scroll` tool backed by `manager`.
    pub fn new(manager: Arc<BrowserManager>) -> Self {
        Self { manager }
    }
}

#[async_trait]
impl Tool for BrowserScrollTool {
    fn name(&self) -> &str {
        "browser.scroll"
    }

    fn description(&self) -> &str {
        "Scroll the active browser page by (dx, dy) CSS pixels or a direction preset (`up`, `down`, `top`, `bottom`; with no arguments it scrolls down 600px), then return scroll_x, scroll_y, and a screenshot artifact streamed to the live viewport. Use to bring below-the-fold content into view before a screenshot or coordinate click. Requires an active session from browser.navigate; skip when you only need text or HTML, since browser.text and browser.dom read the whole document regardless of scroll."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "dx": { "type": "integer", "description": "Horizontal scroll delta in CSS pixels" },
                "dy": { "type": "integer", "description": "Vertical scroll delta in CSS pixels" },
                "direction": {
                    "type": "string",
                    "enum": ["up", "down", "top", "bottom"],
                    "description": "Scroll direction preset (defaults to `dy: 600` on `down`)"
                }
            }
        })
    }

    fn effect_class(&self, _input: &Value) -> ToolEffectClass {
        ToolEffectClass::Mutating
    }

    fn conflict_key(&self, _input: &Value) -> Option<String> {
        Some("browser".to_owned())
    }

    async fn execute(&self, input: Value, ctx: ToolContext) -> Result<ToolOutput, ToolError> {
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        require_browser_network(&ctx)?;
        let (op, action) = parse_scroll_op(&input)?;

        let (scroll_x, scroll_y, snapshot) = self
            .manager
            .with_cdp(false, &ctx.cancel, move |cdp| {
                let script = match op {
                    ScrollOp::Top => {
                        "(() => { window.scrollTo(0, 0); return { x: window.scrollX || 0, y: window.scrollY || 0 }; })()".to_owned()
                    }
                    ScrollOp::Bottom => {
                        "(() => { \
                            const h = Math.max(document.documentElement ? document.documentElement.scrollHeight : 0, document.body ? document.body.scrollHeight : 0); \
                            window.scrollTo(0, h); \
                            return { x: window.scrollX || 0, y: window.scrollY || 0 }; \
                        })()".to_owned()
                    }
                    ScrollOp::By { dx, dy } => {
                        format!(
                            "(() => {{ window.scrollBy({dx}, {dy}); return {{ x: window.scrollX || 0, y: window.scrollY || 0 }}; }})()"
                        )
                    }
                };
                let pos = cdp.eval_value(&script)?;
                let sx = pos.get("x").and_then(Value::as_f64).unwrap_or(0.0);
                let sy = pos.get("y").and_then(Value::as_f64).unwrap_or(0.0);
                let snap = cdp.page_snapshot()?;
                Ok((sx, sy, snap))
            })
            .await?;

        let artifact_uri =
            record_screenshot_frame(self.manager.bus(), &ctx, &snapshot, &action).await?;
        self.manager
            .ensure_auto_stream(ctx.session_id.clone())
            .await;

        Ok(json_output(json!({
            "url": snapshot.url,
            "title": snapshot.title,
            "scroll_x": scroll_x,
            "scroll_y": scroll_y,
            "artifact_uri": artifact_uri,
            "screenshot_bytes": snapshot.png.len(),
        })))
    }
}

/// Extracts URL, title, and bounded visible text from the active browser page (`browser.text`).
#[derive(Debug, Clone)]
pub struct BrowserTextTool {
    manager: Arc<BrowserManager>,
}

impl BrowserTextTool {
    /// Creates a `browser.text` tool backed by `manager`.
    pub fn new(manager: Arc<BrowserManager>) -> Self {
        Self { manager }
    }
}

#[async_trait]
impl Tool for BrowserTextTool {
    fn name(&self) -> &str {
        "browser.text"
    }

    fn description(&self) -> &str {
        "Return the active page's url, title, and visible innerText clipped to 8000 characters. Use for the readable content of a loaded page without an image; use browser.dom for raw HTML, browser.links for anchors, and browser.screenshot for visuals. Requires an active session from browser.navigate; skip it in favor of web.fetch when no browser session is needed."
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
        require_browser_network(&ctx)?;

        let (url, title, text) = self
            .manager
            .with_cdp(false, &ctx.cancel, |cdp| cdp.page_text_fields())
            .await?;

        Ok(json_output(json!({
            "url": url,
            "title": title,
            "text": clip_chars(&text, MAX_PAGE_TEXT_CHARS),
        })))
    }
}

/// Extracts up to 100 `{ text, href }` anchor links from the active browser page (`browser.links`).
#[derive(Debug, Clone)]
pub struct BrowserLinksTool {
    manager: Arc<BrowserManager>,
}

impl BrowserLinksTool {
    /// Creates a `browser.links` tool backed by `manager`.
    pub fn new(manager: Arc<BrowserManager>) -> Self {
        Self { manager }
    }
}

#[async_trait]
impl Tool for BrowserLinksTool {
    fn name(&self) -> &str {
        "browser.links"
    }

    fn description(&self) -> &str {
        "Extract up to 100 `{ text, href }` anchor links from the active browser page, with text trimmed and collapsed to 200 characters, plus the total count. Use to pick the next URL to open with browser.navigate. Requires an active session from browser.navigate; skip for non-anchor content, use browser.dom or browser.text instead."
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
        require_browser_network(&ctx)?;

        let links_script = format!(
            "(() => Array.from(document.querySelectorAll('a[href]'))\
                .slice(0, {MAX_LINKS_COUNT})\
                .map(a => ({{ \
                    text: String(a.innerText || a.textContent || '').trim().replace(/\\s+/g, ' ').slice(0, 200), \
                    href: String(a.href || '') \
                }})))()"
        );
        let links_val = self
            .manager
            .with_cdp(false, &ctx.cancel, move |cdp| cdp.eval_value(&links_script))
            .await?;
        let links = links_val.as_array().cloned().unwrap_or_default();

        Ok(json_output(json!({
            "links": links,
            "count": links.len(),
        })))
    }
}

/// Inspects truncated DOM HTML for a CSS selector in the active browser page (`browser.dom`).
#[derive(Debug, Clone)]
pub struct BrowserDomTool {
    manager: Arc<BrowserManager>,
}

impl BrowserDomTool {
    /// Creates a `browser.dom` tool backed by `manager`.
    pub fn new(manager: Arc<BrowserManager>) -> Self {
        Self { manager }
    }
}

#[async_trait]
impl Tool for BrowserDomTool {
    fn name(&self) -> &str {
        "browser.dom"
    }

    fn description(&self) -> &str {
        "Return the tag name and outerHTML (innerHTML fallback) of the first element matching a CSS selector (default `body`), clipped to max_chars (default 8000, cap 32000) with a truncated flag. Use to inspect markup, attributes, or form fields before interacting with them. Requires an active session from browser.navigate; skip when only readable text is needed, use browser.text instead."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "selector": {
                    "type": "string",
                    "default": "body",
                    "description": "CSS selector to inspect (default `body`)"
                },
                "max_chars": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": 32000,
                    "default": 8000,
                    "description": "Maximum characters to return (capped at 32000)"
                }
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
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        require_browser_network(&ctx)?;

        let selector = match input.get("selector") {
            None | Some(Value::Null) => "body".to_owned(),
            Some(Value::String(s)) => {
                let trimmed = s.trim();
                if trimmed.is_empty() {
                    return Err(ToolError::InvalidArguments(
                        "`selector` must not be empty".to_owned(),
                    ));
                }
                trimmed.to_owned()
            }
            Some(_) => {
                return Err(ToolError::InvalidArguments(
                    "`selector` must be a string".to_owned(),
                ));
            }
        };

        let max_chars = match input.get("max_chars") {
            None | Some(Value::Null) => DEFAULT_DOM_MAX_CHARS,
            Some(v) => {
                let n = v.as_u64().ok_or_else(|| {
                    ToolError::InvalidArguments("`max_chars` must be a positive integer".to_owned())
                })?;
                if n == 0 {
                    return Err(ToolError::InvalidArguments(
                        "`max_chars` must be at least 1".to_owned(),
                    ));
                }
                (n as usize).min(MAX_DOM_CHARS)
            }
        };

        let sel_clone = selector.clone();
        let (tag, html) = self
            .manager
            .with_cdp(false, &ctx.cancel, move |cdp| {
                let sel_lit = serde_json::to_string(&sel_clone)
                    .map_err(|err| CdpError::Protocol(format!("invalid selector: {err}")))?;
                let script = format!(
                    "(() => {{ \
                        const el = document.querySelector({sel_lit}); \
                        if (!el) return null; \
                        return {{ \
                            tag: String(el.tagName || '').toLowerCase(), \
                            html: String(el.outerHTML || el.innerHTML || '') \
                        }}; \
                    }})()"
                );
                let val = cdp.eval_value(&script)?;
                if val.is_null() {
                    return Err(CdpError::Protocol(format!(
                        "selector matched no element: `{sel_clone}`"
                    )));
                }
                let tag = val
                    .get("tag")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                let html = val
                    .get("html")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                Ok((tag, html))
            })
            .await?;

        let truncated = html.chars().count() > max_chars;
        let snippet = clip_chars(&html, max_chars);

        Ok(json_output(json!({
            "selector": selector,
            "tag": tag,
            "html": snippet,
            "truncated": truncated,
        })))
    }
}

/// Lists open targets/tabs from the active Chromium CDP HTTP `/json/list` endpoint (`browser.tabs`).
#[derive(Debug, Clone)]
pub struct BrowserTabsTool {
    manager: Arc<BrowserManager>,
}

impl BrowserTabsTool {
    /// Creates a `browser.tabs` tool backed by `manager`.
    pub fn new(manager: Arc<BrowserManager>) -> Self {
        Self { manager }
    }
}

#[async_trait]
impl Tool for BrowserTabsTool {
    fn name(&self) -> &str {
        "browser.tabs"
    }

    fn description(&self) -> &str {
        "List the open browser targets (`id`, `title`, `url`, `type`) reported by the active session's CDP /json/list endpoint, plus the count. Use to confirm which tabs or pages the headless browser has open. Requires an active session from browser.navigate; skip when you only need the current page, since browser.text already reports its url and title."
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
        require_browser_network(&ctx)?;

        let (http, port) = self.manager.active_debug_port().await?;
        let list_url = format!("http://127.0.0.1:{port}/json/list");

        let resp = tokio::select! {
            biased;
            _ = ctx.cancel.cancelled() => return Err(ToolError::Cancelled),
            res = http.get(&list_url).send() => res.map_err(|err| {
                ToolError::ExecutionFailed(format!("failed querying `{list_url}`: {err}"))
            })?,
        };
        if !resp.status().is_success() {
            return Err(ToolError::ExecutionFailed(format!(
                "CDP `{list_url}` returned HTTP {}",
                resp.status()
            )));
        }
        let targets = resp.json::<Value>().await.map_err(|err| {
            ToolError::ExecutionFailed(format!("invalid JSON from `{list_url}`: {err}"))
        })?;
        let tabs: Vec<Value> = targets
            .as_array()
            .into_iter()
            .flatten()
            .map(|target| {
                json!({
                    "id": target.get("id").and_then(Value::as_str).unwrap_or_default(),
                    "title": target.get("title").and_then(Value::as_str).unwrap_or_default(),
                    "url": target.get("url").and_then(Value::as_str).unwrap_or_default(),
                    "type": target.get("type").and_then(Value::as_str).unwrap_or_default(),
                })
            })
            .collect();

        Ok(json_output(json!({
            "tabs": tabs,
            "count": tabs.len(),
        })))
    }
}

const CONSOLE_LOGS_HOOK_JS: &str = r#"(() => {
    if (!window.__vikramConsoleLogs) {
        const rec = { entries: [], limit: 500 };
        window.__vikramConsoleLogs = rec;
        const push = (level, args) => {
            try {
                const text = args.map((a) => {
                    if (typeof a === 'string') return a;
                    try { return JSON.stringify(a); } catch (_) { return String(a); }
                }).join(' ');
                rec.entries.push({ level: level, at: Date.now(), text: text.slice(0, 2000) });
                if (rec.entries.length > rec.limit) rec.entries.shift();
            } catch (_) {}
        };
        ['log', 'info', 'warn', 'error', 'debug'].forEach((level) => {
            const orig = typeof console[level] === 'function' ? console[level].bind(console) : null;
            console[level] = (...args) => { push(level, args); if (orig) orig(...args); };
        });
        window.addEventListener('error', (e) => {
            push('uncaught', [String(e.message || 'error') + ' @ ' + String(e.filename || '?') + ':' + String(e.lineno || 0)]);
        });
        window.addEventListener('unhandledrejection', (e) => {
            push('unhandledrejection', [String(e.reason)]);
        });
    }
    const entries = window.__vikramConsoleLogs.entries.slice();
    if (__CLEAR__) {
        window.__vikramConsoleLogs.entries.length = 0;
    }
    return entries;
})()"#;

/// Reads captured console output and page errors from the active page (`browser.console`).
#[derive(Debug, Clone)]
pub struct BrowserConsoleTool {
    manager: Arc<BrowserManager>,
}

impl BrowserConsoleTool {
    /// Creates a `browser.console` tool backed by `manager`.
    pub fn new(manager: Arc<BrowserManager>) -> Self {
        Self { manager }
    }
}

#[async_trait]
impl Tool for BrowserConsoleTool {
    fn name(&self) -> &str {
        "browser.console"
    }

    fn description(&self) -> &str {
        "Install and read the window.__vikramConsoleLogs hook that buffers console log/info/warn/error/debug output plus uncaught errors and unhandled rejections (last 500 entries), optionally clearing the buffer with `clear`. Use to diagnose page errors or confirm script output after browser.navigate or browser.eval. Requires an active session from browser.navigate; skip when console output is irrelevant, and note the hook only captures output emitted after it was first installed."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "clear": {
                    "type": "boolean",
                    "default": false,
                    "description": "Clear buffered console logs after reading"
                }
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
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        require_browser_network(&ctx)?;

        let clear = match input.get("clear") {
            None | Some(Value::Null) => false,
            Some(v) => v.as_bool().ok_or_else(|| {
                ToolError::InvalidArguments("`clear` must be a boolean".to_owned())
            })?,
        };
        let script =
            CONSOLE_LOGS_HOOK_JS.replace("__CLEAR__", if clear { "true" } else { "false" });

        let val = self
            .manager
            .with_cdp(false, &ctx.cancel, move |cdp| cdp.eval_value(&script))
            .await?;
        let logs = val.as_array().cloned().unwrap_or_default();

        Ok(json_output(json!({
            "logs": logs,
            "count": logs.len(),
        })))
    }
}

/// Controls live periodic viewport streaming for the active browser session (`browser.stream`).
#[derive(Debug, Clone)]
pub struct BrowserStreamTool {
    manager: Arc<BrowserManager>,
}

impl BrowserStreamTool {
    /// Creates a `browser.stream` tool backed by `manager`.
    pub fn new(manager: Arc<BrowserManager>) -> Self {
        Self { manager }
    }
}

#[async_trait]
impl Tool for BrowserStreamTool {
    fn name(&self) -> &str {
        "browser.stream"
    }

    fn description(&self) -> &str {
        "Control live periodic viewport streaming for the active browser session: `start` (fps clamped to 1..=8, default 2), `stop`, or `status`. Use to resume or pause frame publishing to the UI; each tick costs a CDP screenshot and the stream auto-stops after 60s idle. `start` requires an active session from browser.navigate; other browser actions already auto-start a 4 FPS stream unless you stop it here."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["start", "stop", "status"],
                    "description": "Stream control action: `start`, `stop`, or `status`"
                },
                "fps": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": 8,
                    "default": 2,
                    "description": "Target frames per second (1..=8, default 2)"
                }
            },
            "required": ["action"]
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
        require_browser_network(&ctx)?;

        let raw_action = input
            .get("action")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                ToolError::InvalidArguments("missing string field `action`".to_owned())
            })?;
        let action = raw_action.to_ascii_lowercase();
        if !matches!(action.as_str(), "start" | "stop" | "status") {
            return Err(ToolError::InvalidArguments(format!(
                "invalid `action` `{raw_action}`; expected `start`, `stop`, or `status`"
            )));
        }

        let fps = match input.get("fps") {
            None | Some(Value::Null) => DEFAULT_STREAM_FPS,
            Some(v) => {
                let raw = v.as_u64().ok_or_else(|| {
                    ToolError::InvalidArguments("`fps` must be an integer".to_owned())
                })?;
                (raw.min(u64::from(u32::MAX)) as u32).clamp(MIN_STREAM_FPS, MAX_STREAM_FPS)
            }
        };

        match action.as_str() {
            "start" => {
                self.manager
                    .user_stopped_stream
                    .store(false, Ordering::Relaxed);
                let active_fps = self
                    .manager
                    .start_stream(ctx.session_id.clone(), fps)
                    .await?;
                Ok(json_output(json!({
                    "action": "start",
                    "streaming": true,
                    "fps": active_fps,
                })))
            }
            "stop" => {
                self.manager
                    .user_stopped_stream
                    .store(true, Ordering::Relaxed);
                let stopped = self.manager.stop_stream().await;
                Ok(json_output(json!({
                    "action": "stop",
                    "streaming": false,
                    "stopped": stopped,
                })))
            }
            "status" => {
                let (streaming, active_fps) = self.manager.stream_status().await;
                Ok(json_output(json!({
                    "action": "status",
                    "streaming": streaming,
                    "fps": active_fps,
                })))
            }
            _ => unreachable!("action validated above"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;
    use vikram_kernel::{CapabilityLease, KernelStore};
    use vikram_loop::{FileStampTracker, PathLockTable};

    #[test]
    fn wait_for_ready_state_returns_ok_when_the_page_completes() {
        let mut calls = 0;
        let result = wait_for_ready_state(
            || {
                calls += 1;
                Ok(Value::String(if calls >= 2 {
                    "complete".to_owned()
                } else {
                    "loading".to_owned()
                }))
            },
            Duration::from_secs(1),
            Duration::ZERO,
        );
        assert!(result.is_ok(), "expected the page to be reported as loaded");
        assert_eq!(calls, 2);
    }

    #[test]
    fn wait_for_ready_state_times_out_with_an_explicit_error() {
        let result = wait_for_ready_state(
            || Ok(Value::String("loading".to_owned())),
            Duration::ZERO,
            Duration::ZERO,
        );
        let err = result.expect_err("expected a page-load timeout error");
        assert!(
            matches!(err, CdpError::Timeout(_)),
            "expected a timeout error, got {err:?}"
        );
    }

    #[test]
    fn wait_for_ready_state_propagates_transport_errors() {
        let result = wait_for_ready_state(
            || Err(CdpError::Transport("socket closed".to_owned())),
            Duration::from_secs(1),
            Duration::ZERO,
        );
        assert!(
            matches!(result, Err(CdpError::Transport(_))),
            "expected the transport error to propagate"
        );
    }

    #[test]
    fn browser_manager_surfaces_http_client_failures_instead_of_panicking() {
        let manager =
            BrowserManager::with_http_failure_for_test("invalid resolver config".to_owned());
        let err = manager
            .http_client()
            .expect_err("expected the client failure to surface");
        assert!(
            err.to_string().contains("invalid resolver config"),
            "expected the build failure reason, got {err}"
        );
    }

    #[test]
    fn browser_manager_builds_a_usable_http_client_by_default() {
        let manager = BrowserManager::default();
        assert!(manager.http_client().is_ok());
    }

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
            session_id: "test-browser".to_owned(),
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

    #[test]
    fn decode_base64_handles_standard_vectors_and_rejects_invalid() {
        assert_eq!(decode_base64("").unwrap(), b"");
        assert_eq!(decode_base64("Zg==").unwrap(), b"f");
        assert_eq!(decode_base64("Zm8=").unwrap(), b"fo");
        assert_eq!(decode_base64("Zm9v").unwrap(), b"foo");
        assert_eq!(decode_base64("Zm9v\nYg==").unwrap(), b"foob");
        assert_eq!(decode_base64("Zm9vYmFy").unwrap(), b"foobar");

        assert!(decode_base64("Z===").is_err());
        assert!(decode_base64("Zm9!").is_err());
        assert!(decode_base64("A").is_err());
        assert!(decode_base64("Zg==A").is_err());
    }

    #[test]
    fn discover_browser_binary_respects_override_and_candidate_order() {
        let found = discover_browser_binary_with(
            |key| (key == "VIKRAM_BROWSER").then(|| "/custom/chrome".to_owned()),
            |_| None,
            |p| p == Path::new("/custom/chrome"),
        );
        assert_eq!(found, Some(PathBuf::from("/custom/chrome")));

        let from_candidates = discover_browser_binary_with(
            |_| None,
            |name| (name == "chromium").then(|| PathBuf::from("/usr/bin/chromium")),
            |_| false,
        );
        assert_eq!(from_candidates, Some(PathBuf::from("/usr/bin/chromium")));

        let none_found = discover_browser_binary_with(|_| None, |_| None, |_| false);
        assert_eq!(none_found, None);
    }

    #[tokio::test]
    async fn browser_navigate_rejects_local_urls_without_approval() {
        let ws = TempDir::new().unwrap();
        let manager = Arc::new(BrowserManager::default());
        let nav = BrowserNavigateTool::new(manager);

        let ctx_no_approval = make_ctx(&ws, true, false).await;
        let err_ssrf = nav
            .execute(
                json!({ "url": "http://127.0.0.1:8080/health" }),
                ctx_no_approval.clone(),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(err_ssrf, ToolError::CapabilityDenied(_)),
            "expected CapabilityDenied for 127.0.0.1 when allow_local is false, got {err_ssrf:?}"
        );

        let err_approval = nav
            .execute(
                json!({ "url": "http://127.0.0.1:8080/health", "allow_local": true }),
                ctx_no_approval,
            )
            .await
            .unwrap_err();
        assert!(
            matches!(err_approval, ToolError::ApprovalRequired { .. }),
            "expected ApprovalRequired for allow_local without pre_approved, got {err_approval:?}"
        );
    }

    #[tokio::test]
    async fn browser_tools_deny_when_network_capability_is_false() {
        let ws = TempDir::new().unwrap();
        let manager = Arc::new(BrowserManager::default());
        let ctx = make_ctx(&ws, false, true).await;

        let nav = BrowserNavigateTool::new(Arc::clone(&manager));
        let click = BrowserClickTool::new(Arc::clone(&manager));
        let typ = BrowserTypeTool::new(Arc::clone(&manager));
        let shot = BrowserScreenshotTool::new(Arc::clone(&manager));
        let eval = BrowserEvalTool::new(Arc::clone(&manager));

        assert!(matches!(
            nav.execute(json!({ "url": "https://example.com" }), ctx.clone())
                .await
                .unwrap_err(),
            ToolError::CapabilityDenied(_)
        ));
        assert!(matches!(
            click
                .execute(json!({ "selector": "#btn" }), ctx.clone())
                .await
                .unwrap_err(),
            ToolError::CapabilityDenied(_)
        ));
        assert!(matches!(
            typ.execute(json!({ "text": "hello" }), ctx.clone())
                .await
                .unwrap_err(),
            ToolError::CapabilityDenied(_)
        ));
        assert!(matches!(
            shot.execute(json!({}), ctx.clone()).await.unwrap_err(),
            ToolError::CapabilityDenied(_)
        ));
        assert!(matches!(
            eval.execute(json!({ "expression": "1 + 1" }), ctx)
                .await
                .unwrap_err(),
            ToolError::CapabilityDenied(_)
        ));
    }

    #[tokio::test]
    async fn browser_mutating_tools_require_approval_when_not_pre_approved() {
        let ws = TempDir::new().unwrap();
        let manager = Arc::new(BrowserManager::default());
        let ctx = make_ctx(&ws, true, false).await;

        let click = BrowserClickTool::new(Arc::clone(&manager));
        let typ = BrowserTypeTool::new(Arc::clone(&manager));
        let eval = BrowserEvalTool::new(manager);

        assert!(matches!(
            click
                .execute(json!({ "selector": "button" }), ctx.clone())
                .await
                .unwrap_err(),
            ToolError::ApprovalRequired { .. }
        ));
        assert!(matches!(
            typ.execute(json!({ "text": "hello" }), ctx.clone())
                .await
                .unwrap_err(),
            ToolError::ApprovalRequired { .. }
        ));
        assert!(matches!(
            eval.execute(json!({ "expression": "document.title" }), ctx)
                .await
                .unwrap_err(),
            ToolError::ApprovalRequired { .. }
        ));
    }

    #[tokio::test]
    async fn browser_new_tools_specs_capability_and_validation() {
        let ws = TempDir::new().unwrap();
        let manager = Arc::new(BrowserManager::default());

        let scroll = BrowserScrollTool::new(Arc::clone(&manager));
        let text = BrowserTextTool::new(Arc::clone(&manager));
        let links = BrowserLinksTool::new(Arc::clone(&manager));
        let dom = BrowserDomTool::new(Arc::clone(&manager));
        let tabs = BrowserTabsTool::new(Arc::clone(&manager));
        let console = BrowserConsoleTool::new(Arc::clone(&manager));

        assert_eq!(scroll.name(), "browser.scroll");
        assert_eq!(scroll.effect_class(&json!({})), ToolEffectClass::Mutating);
        assert_eq!(scroll.conflict_key(&json!({})).as_deref(), Some("browser"));

        for (tool, expected_name) in [
            (&text as &dyn Tool, "browser.text"),
            (&links as &dyn Tool, "browser.links"),
            (&dom as &dyn Tool, "browser.dom"),
            (&tabs as &dyn Tool, "browser.tabs"),
            (&console as &dyn Tool, "browser.console"),
        ] {
            assert_eq!(tool.name(), expected_name);
            assert_eq!(tool.effect_class(&json!({})), ToolEffectClass::PureRead);
            assert_eq!(tool.conflict_key(&json!({})), None);
        }

        // Network capability disabled denies all 6 tools.
        let no_net = make_ctx(&ws, false, true).await;
        for tool in [
            &scroll as &dyn Tool,
            &text as &dyn Tool,
            &links as &dyn Tool,
            &dom as &dyn Tool,
            &tabs as &dyn Tool,
            &console as &dyn Tool,
        ] {
            let err = tool.execute(json!({}), no_net.clone()).await.unwrap_err();
            assert!(
                matches!(err, ToolError::CapabilityDenied(_)),
                "expected CapabilityDenied for {}, got {err:?}",
                tool.name()
            );
        }

        // Validation checks before touching CDP.
        let net_ctx = make_ctx(&ws, true, true).await;
        assert!(matches!(
            scroll
                .execute(json!({ "direction": "sideways" }), net_ctx.clone())
                .await
                .unwrap_err(),
            ToolError::InvalidArguments(_)
        ));
        assert!(matches!(
            dom.execute(json!({ "selector": "  " }), net_ctx.clone())
                .await
                .unwrap_err(),
            ToolError::InvalidArguments(_)
        ));
        assert!(matches!(
            dom.execute(json!({ "max_chars": 0 }), net_ctx.clone())
                .await
                .unwrap_err(),
            ToolError::InvalidArguments(_)
        ));
        assert!(matches!(
            console
                .execute(json!({ "clear": "yes" }), net_ctx.clone())
                .await
                .unwrap_err(),
            ToolError::InvalidArguments(_)
        ));

        // Without an active session, all 6 return a clear ExecutionFailed error.
        for tool in [
            &scroll as &dyn Tool,
            &text as &dyn Tool,
            &links as &dyn Tool,
            &dom as &dyn Tool,
            &tabs as &dyn Tool,
            &console as &dyn Tool,
        ] {
            let err = tool.execute(json!({}), net_ctx.clone()).await.unwrap_err();
            assert!(
                matches!(err, ToolError::ExecutionFailed(ref msg) if msg.contains("no active browser session")),
                "expected missing session error for {}, got {err:?}",
                tool.name()
            );
        }

        assert!(CONSOLE_LOGS_HOOK_JS.contains("window.__vikramConsoleLogs"));
    }

    #[test]
    fn parse_scroll_op_handles_directions_and_deltas() {
        assert_eq!(
            parse_scroll_op(&json!({})).unwrap().0,
            ScrollOp::By { dx: 0, dy: 600 }
        );
        assert_eq!(
            parse_scroll_op(&json!({ "direction": "down" })).unwrap().0,
            ScrollOp::By { dx: 0, dy: 600 }
        );
        assert_eq!(
            parse_scroll_op(&json!({ "direction": "up" })).unwrap().0,
            ScrollOp::By { dx: 0, dy: -600 }
        );
        assert_eq!(
            parse_scroll_op(&json!({ "direction": "top" })).unwrap().0,
            ScrollOp::Top
        );
        assert_eq!(
            parse_scroll_op(&json!({ "direction": "bottom" }))
                .unwrap()
                .0,
            ScrollOp::Bottom
        );
        assert_eq!(
            parse_scroll_op(&json!({ "dx": 40, "dy": -120 })).unwrap().0,
            ScrollOp::By { dx: 40, dy: -120 }
        );
    }

    #[tokio::test]
    async fn browser_stream_tool_status_stop_and_validation() {
        let ws = TempDir::new().unwrap();
        let manager = Arc::new(BrowserManager::default());
        let stream = BrowserStreamTool::new(Arc::clone(&manager));

        assert_eq!(stream.name(), "browser.stream");
        assert_eq!(stream.effect_class(&json!({})), ToolEffectClass::PureRead);
        assert_eq!(stream.conflict_key(&json!({})), None);

        let no_net = make_ctx(&ws, false, true).await;
        assert!(matches!(
            stream
                .execute(json!({ "action": "status" }), no_net)
                .await
                .unwrap_err(),
            ToolError::CapabilityDenied(_)
        ));

        let ctx = make_ctx(&ws, true, true).await;
        assert!(matches!(
            stream.execute(json!({}), ctx.clone()).await.unwrap_err(),
            ToolError::InvalidArguments(_)
        ));
        assert!(matches!(
            stream
                .execute(json!({ "action": "pause" }), ctx.clone())
                .await
                .unwrap_err(),
            ToolError::InvalidArguments(_)
        ));
        assert!(matches!(
            stream
                .execute(json!({ "action": "start", "fps": -1 }), ctx.clone())
                .await
                .unwrap_err(),
            ToolError::InvalidArguments(_)
        ));

        let status_out = stream
            .execute(json!({ "action": "status" }), ctx.clone())
            .await
            .unwrap();
        let status_json: Value = serde_json::from_str(&status_out.text).unwrap();
        assert_eq!(status_json["action"], "status");
        assert_eq!(status_json["streaming"], false);
        assert_eq!(status_json["fps"], Value::Null);

        let stop_out = stream
            .execute(json!({ "action": "stop" }), ctx.clone())
            .await
            .unwrap();
        let stop_json: Value = serde_json::from_str(&stop_out.text).unwrap();
        assert_eq!(stop_json["action"], "stop");
        assert_eq!(stop_json["streaming"], false);
        assert_eq!(stop_json["stopped"], false);

        // Starting without an active browser session fails cleanly.
        let err = stream
            .execute(json!({ "action": "start", "fps": 12 }), ctx)
            .await
            .unwrap_err();
        assert!(
            matches!(err, ToolError::ExecutionFailed(ref msg) if msg.contains("no active browser session")),
            "expected missing browser session error, got {err:?}"
        );
        assert_eq!(manager.stream_status().await, (false, None));
        assert!(!manager.close().await);
    }

    #[tokio::test]
    async fn browser_auto_stream_respects_bus_user_stop_and_idle_ttl() {
        assert!(!is_idle_expired(
            1_000,
            1_000 + AUTO_STREAM_IDLE_SECS * 1000,
            AUTO_STREAM_IDLE_SECS
        ));
        assert!(is_idle_expired(
            1_000,
            1_000 + AUTO_STREAM_IDLE_SECS * 1000 + 1,
            AUTO_STREAM_IDLE_SECS
        ));
        assert!(!is_idle_expired(5_000, 3_000, AUTO_STREAM_IDLE_SECS));

        assert_eq!(format_live_viewport_title("Docs"), "Docs · LIVE");
        assert_eq!(format_live_viewport_title("Docs · LIVE"), "Docs · LIVE");

        // Without an EventBus, ensure_auto_stream updates activity but does not start a stream.
        let headless_mgr = BrowserManager::new(None);
        headless_mgr
            .ensure_auto_stream("ses-no-bus".to_owned())
            .await;
        assert!(headless_mgr.last_activity.load(Ordering::Relaxed) > 0);
        assert_eq!(headless_mgr.stream_status().await, (false, None));

        // With an EventBus, explicit `browser.stream { action: "stop" }` blocks auto-start,
        // while `start` (or a new session) resets `user_stopped_stream`.
        let ws = TempDir::new().unwrap();
        let ctx = make_ctx(&ws, true, true).await;
        let bus = EventBus::new(ctx.store.clone());
        let mgr = Arc::new(BrowserManager::new(Some(bus)));
        let stream = BrowserStreamTool::new(Arc::clone(&mgr));

        mgr.ensure_auto_stream(ctx.session_id.clone()).await;
        assert!(mgr.last_activity.load(Ordering::Relaxed) > 0);
        assert!(!mgr.user_stopped_stream.load(Ordering::Relaxed));
        assert_eq!(mgr.stream_status().await, (false, None));

        stream
            .execute(json!({ "action": "stop" }), ctx.clone())
            .await
            .unwrap();
        assert!(mgr.user_stopped_stream.load(Ordering::Relaxed));

        mgr.ensure_auto_stream(ctx.session_id.clone()).await;
        assert!(mgr.user_stopped_stream.load(Ordering::Relaxed));
        assert_eq!(mgr.stream_status().await, (false, None));

        let err = stream
            .execute(json!({ "action": "start" }), ctx)
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::ExecutionFailed(_)));
        assert!(!mgr.user_stopped_stream.load(Ordering::Relaxed));
    }

    #[test]
    fn browser_credential_field_reason_detects_password_card_and_cvv_metadata() {
        let mut password = BrowserFieldInfo::default();
        password.input_type = "password".into();
        assert!(credential_field_reason(None, Some(&password)).is_some());

        let mut passcode = BrowserFieldInfo::default();
        passcode.name = "user_passcode".into();
        assert!(credential_field_reason(None, Some(&passcode)).is_some());

        let mut card = BrowserFieldInfo::default();
        card.placeholder = "Card number".into();
        assert!(credential_field_reason(None, Some(&card)).is_some());

        let mut otp = BrowserFieldInfo::default();
        otp.autocomplete = "one-time-code".into();
        assert!(credential_field_reason(None, Some(&otp)).is_some());

        let mut email = BrowserFieldInfo::default();
        email.input_type = "email".into();
        email.name = "email".into();
        email.placeholder = "you@example.com".into();
        assert!(credential_field_reason(Some("#email"), Some(&email)).is_none());
        assert!(credential_field_reason(Some("#password"), None).is_some());
        assert!(credential_field_reason(Some("input[type=password]"), None).is_some());
        assert!(credential_field_reason(Some("#btn"), None).is_none());
    }

    #[tokio::test]
    async fn browser_click_risky_label_requires_confirm_risky() {
        let ws = TempDir::new().unwrap();
        let manager = Arc::new(BrowserManager::default());
        let click = BrowserClickTool::new(Arc::clone(&manager));
        let schema = click.input_schema();
        assert!(schema.pointer("/properties/label").is_some());
        assert!(schema.pointer("/properties/confirm_risky").is_some());

        let approved = make_ctx(&ws, true, true).await;
        let err = click
            .execute(
                json!({ "selector": "#btn", "label": "Delete account" }),
                approved.clone(),
            )
            .await
            .unwrap_err();
        match err {
            ToolError::ApprovalRequired { preview } => {
                assert!(preview.contains("Delete account"));
                assert!(preview.contains("risky"));
                assert!(preview.contains("confirm_risky"));
            }
            other => panic!("expected risky click approval, got {other:?}"),
        }

        let unapproved = make_ctx(&ws, true, false).await;
        let err = click
            .execute(
                json!({ "selector": "#btn", "label": "Open settings" }),
                unapproved.clone(),
            )
            .await
            .unwrap_err();
        match err {
            ToolError::ApprovalRequired { preview } => {
                assert!(preview.contains("Open settings"));
            }
            other => panic!("expected approval preview, got {other:?}"),
        }

        let err = click
            .execute(
                json!({ "selector": "#btn", "label": "Delete account", "confirm_risky": true }),
                unapproved,
            )
            .await
            .unwrap_err();
        assert!(
            matches!(err, ToolError::ApprovalRequired { preview } if preview.contains("Delete account")),
            "confirmed risky click still requires pre_approved"
        );

        let err = click
            .execute(
                json!({ "selector": "#btn", "label": "Delete account", "confirm_risky": true }),
                approved,
            )
            .await
            .unwrap_err();
        assert!(
            matches!(err, ToolError::ExecutionFailed(ref msg) if msg.contains("no active browser session")),
            "confirmed risky click should reach session check, got {err:?}"
        );
    }

    #[tokio::test]
    async fn browser_type_refuses_credential_selectors_before_cdp() {
        let ws = TempDir::new().unwrap();
        let manager = Arc::new(BrowserManager::default());
        let typ = BrowserTypeTool::new(manager);
        let approved = make_ctx(&ws, true, true).await;

        for selector in [
            "input[type=password]",
            "input[name=card_number]",
            "input[placeholder='CVV']",
            "#passcode",
        ] {
            let err = typ
                .execute(
                    json!({ "selector": selector, "text": "hunter2" }),
                    approved.clone(),
                )
                .await
                .unwrap_err();
            assert!(
                matches!(err, ToolError::ExecutionFailed(ref msg) if msg.contains("refusing to type")),
                "expected credential refusal for `{selector}`, got {err:?}"
            );
        }

        let err = typ
            .execute(
                json!({ "selector": "#email", "text": "user@example.com" }),
                approved,
            )
            .await
            .unwrap_err();
        assert!(
            matches!(err, ToolError::ExecutionFailed(ref msg) if msg.contains("no active browser session")),
            "ordinary field should reach browser session check, got {err:?}"
        );
    }
}
