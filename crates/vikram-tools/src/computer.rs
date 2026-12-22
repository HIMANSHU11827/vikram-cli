//! Desktop computer-use tools supporting Wayland/Hyprland (`grim`, `hyprctl`,
//! `wtype`, `wlrctl`, `ydotool`) and X11 (`scrot`, `import`, `xdotool`, `wmctrl`)
//! with approval gating and live desktop viewport streaming.

use crate::viewport::publish_viewport_frame;
use async_trait::async_trait;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, SystemTime};
use tokio::process::Command;
use tokio::sync::Mutex;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use vikram_kernel::EventBus;
use vikram_loop::{Tool, ToolContext, ToolEffectClass, ToolError, ToolOutput};

const HELPER_TIMEOUT: Duration = Duration::from_secs(10);
const ACTIVE_WINDOW_PROBE_TIMEOUT: Duration = Duration::from_millis(25);
const MAX_TYPED_CHARS: usize = 10_000;
const MAX_SCROLL_CLICKS: u32 = 50;
const MAX_HELPER_OUTPUT_BYTES: usize = 8 * 1024 * 1024;
const MAX_SCREENSHOT_OUTPUT_BYTES: usize = 64 * 1024 * 1024;
const DESKTOP_STREAM_FPS: u32 = 4;
const DESKTOP_STREAM_IDLE_SECS: u64 = 20;
const DESKTOP_STREAM_HEARTBEAT_MS: u64 = 2000;
const DEFAULT_CHANGE_GATE_THRESHOLD: f32 = 1.5;
const CHANGE_GATE_WIDTH: usize = 96;
const CHANGE_GATE_HEIGHT: usize = 60;
const DEFAULT_POINTER_PREEMPT_THRESHOLD_PX: i32 = 48;
/// Default pre-click pointer settle window (in milliseconds) for [`CalmClickGuard`].
pub const DEFAULT_CALM_PRE_CLICK_MS: u64 = 300;

/// Verdict returned by [`ChangeGate::check`] indicating whether a frame should
/// be published downstream.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FrameGateVerdict {
    /// `true` when the frame should be published (either changed or heartbeat due).
    pub keep: bool,
    /// `true` when the frame difference met or exceeded the gate threshold.
    pub changed: bool,
    /// Mean absolute luma difference (`0.0..=255.0`) against the last kept frame.
    pub score: f32,
}

/// Lightweight frame-difference gate that skips unchanged desktop frames until
/// visual change exceeds `threshold` or `heartbeat_ms` elapses.
#[derive(Debug, Clone)]
pub struct ChangeGate {
    threshold: f32,
    heartbeat_ms: u64,
    last_luma: Option<Vec<u8>>,
    last_kept_ms: Option<u64>,
}

impl Default for ChangeGate {
    fn default() -> Self {
        Self::new(DEFAULT_CHANGE_GATE_THRESHOLD, DESKTOP_STREAM_HEARTBEAT_MS)
    }
}

impl ChangeGate {
    /// Creates a new [`ChangeGate`] with the given luma diff `threshold` and
    /// periodic `heartbeat_ms` keepalive interval.
    pub fn new(threshold: f32, heartbeat_ms: u64) -> Self {
        Self {
            threshold: threshold.max(0.0),
            heartbeat_ms,
            last_luma: None,
            last_kept_ms: None,
        }
    }

    /// Evaluates a `96x60` luma frame at `now_ms` and updates internal state if kept.
    pub fn check(&mut self, luma_96x60: &[u8], now_ms: u64) -> FrameGateVerdict {
        let score = diff_score_luma(self.last_luma.as_deref(), luma_96x60);
        let changed = score >= self.threshold;
        let heartbeat_due = self
            .last_kept_ms
            .is_none_or(|prev_ms| now_ms.saturating_sub(prev_ms) >= self.heartbeat_ms);
        let keep = changed || heartbeat_due;
        if keep {
            self.last_luma = Some(luma_96x60.to_vec());
            self.last_kept_ms = Some(now_ms);
        }
        FrameGateVerdict {
            keep,
            changed,
            score,
        }
    }
}

/// Fast integer nearest-neighbor downsampler converting tightly-packed RGBA
/// pixels into a `96x60` grayscale luma buffer (`5760` bytes).
/// Returns an empty `Vec` if dimensions are zero or `rgba.len()` does not match.
pub fn downsample_rgba_to_luma_96x60(rgba: &[u8], width: u32, height: u32) -> Vec<u8> {
    let w = width as usize;
    let h = height as usize;
    if w == 0 || h == 0 {
        return Vec::new();
    }
    let Some(expected_len) = w.checked_mul(h).and_then(|pixels| pixels.checked_mul(4)) else {
        return Vec::new();
    };
    if rgba.len() != expected_len {
        return Vec::new();
    }

    let mut out = Vec::with_capacity(CHANGE_GATE_WIDTH * CHANGE_GATE_HEIGHT);
    for dy in 0..CHANGE_GATE_HEIGHT {
        let sy = (dy * h) / CHANGE_GATE_HEIGHT;
        let row_offset = sy * w;
        for dx in 0..CHANGE_GATE_WIDTH {
            let sx = (dx * w) / CHANGE_GATE_WIDTH;
            let idx = (row_offset + sx) * 4;
            let r = u32::from(rgba[idx]);
            let g = u32::from(rgba[idx + 1]);
            let b = u32::from(rgba[idx + 2]);
            let luma = ((77 * r + 150 * g + 29 * b) >> 8) as u8;
            out.push(luma);
        }
    }
    out
}

/// Computes mean absolute luma difference (`0.0..=255.0`) between `prev` and `curr`.
/// Returns `255.0` if `prev` is `None`, `curr` is empty, or lengths differ.
pub fn diff_score_luma(prev: Option<&[u8]>, curr: &[u8]) -> f32 {
    let Some(prev) = prev else {
        return 255.0;
    };
    if curr.is_empty() || prev.len() != curr.len() {
        return 255.0;
    }
    let sum: u64 = prev
        .iter()
        .zip(curr.iter())
        .map(|(&a, &b)| u64::from(a.abs_diff(b)))
        .sum();
    sum as f32 / curr.len() as f32
}

fn decode_png_to_luma_96x60(png_bytes: &[u8]) -> Option<Vec<u8>> {
    if png_bytes.is_empty() {
        return None;
    }
    let mut decoder = png::Decoder::new(std::io::Cursor::new(png_bytes));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info().ok()?;
    let buf_size = reader.output_buffer_size()?;
    if buf_size > MAX_SCREENSHOT_OUTPUT_BYTES {
        return None;
    }
    let mut buf = vec![0u8; buf_size];
    let info = reader.next_frame(&mut buf).ok()?;
    let w = info.width as usize;
    let h = info.height as usize;
    if w == 0 || h == 0 {
        return None;
    }

    let rgba = match info.color_type {
        png::ColorType::Rgba => {
            let expected = w.checked_mul(h)?.checked_mul(4)?;
            if info.line_size == w * 4 && buf.len() >= expected {
                buf[..expected].to_vec()
            } else {
                let mut out = Vec::with_capacity(expected);
                for y in 0..h {
                    let row = &buf[y * info.line_size..y * info.line_size + w * 4];
                    out.extend_from_slice(row);
                }
                out
            }
        }
        png::ColorType::Rgb => {
            let mut out = Vec::with_capacity(w.checked_mul(h)?.checked_mul(4)?);
            for y in 0..h {
                let row = &buf[y * info.line_size..y * info.line_size + w * 3];
                for px in row.as_chunks::<3>().0 {
                    out.extend_from_slice(&[px[0], px[1], px[2], 255]);
                }
            }
            out
        }
        png::ColorType::Grayscale => {
            let mut out = Vec::with_capacity(w.checked_mul(h)?.checked_mul(4)?);
            for y in 0..h {
                let row = &buf[y * info.line_size..y * info.line_size + w];
                for &g in row {
                    out.extend_from_slice(&[g, g, g, 255]);
                }
            }
            out
        }
        png::ColorType::GrayscaleAlpha => {
            let mut out = Vec::with_capacity(w.checked_mul(h)?.checked_mul(4)?);
            for y in 0..h {
                let row = &buf[y * info.line_size..y * info.line_size + w * 2];
                for px in row.as_chunks::<2>().0 {
                    out.extend_from_slice(&[px[0], px[0], px[0], px[1]]);
                }
            }
            out
        }
        png::ColorType::Indexed => return None,
    };

    let luma = downsample_rgba_to_luma_96x60(&rgba, info.width, info.height);
    if luma.is_empty() { None } else { Some(luma) }
}

/// Execution mode governing whether [`ComputerController`] allows mutating
/// desktop input or restricts tools to read-only observation/guidance.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ComputerControlMode {
    /// Read-only simulation mode; mutating desktop actions are rejected.
    DryRun,
    /// Read-only guidance mode; `computer.guide` overlays are allowed, mutating input is blocked.
    Guide,
    /// Background execution mode; mutating actions are permitted.
    Background,
    /// Full interactive drive mode (default).
    #[default]
    Drive,
}

/// Visual guidance overlay primitive drawn on the desktop guide layer.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum GuideOverlayShape {
    /// Circular highlight ring centered at `(x, y)`.
    Ring {
        x: i32,
        y: i32,
        radius: u32,
        label: Option<String>,
    },
    /// Rectangular highlight box anchored at `(x, y)`.
    Rect {
        x: i32,
        y: i32,
        width: u32,
        height: u32,
        label: Option<String>,
    },
    /// Text callout anchored at `(x, y)`.
    Callout { x: i32, y: i32, text: String },
    /// Clears all active guide overlays.
    Clear,
}

/// Current set of active visual guidance overlays tracked by [`ComputerController`].
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct GuideOverlayState {
    pub shapes: Vec<GuideOverlayShape>,
    pub updated_ms: u64,
}

/// Thread-safe guard that pauses autonomous computer-use when human preemption
/// is detected (unexpected pointer jump or `Esc` preemption) until resumed.
#[derive(Debug, Default)]
pub struct TakeControlGuard {
    paused: AtomicBool,
    last_cursor: std::sync::Mutex<Option<(i32, i32)>>,
    last_preempt_reason: std::sync::Mutex<Option<String>>,
}

impl TakeControlGuard {
    /// Creates a new unpaused [`TakeControlGuard`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns `true` when autonomous computer-use is currently paused.
    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::SeqCst)
    }

    /// Returns the reason for the most recent preemption, if any.
    pub fn last_preempt_reason(&self) -> Option<String> {
        self.last_preempt_reason
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Manually triggers take-control preemption (e.g. on `Esc`), pausing
    /// autonomous computer-use until [`Self::resume_control`] is called.
    pub fn trigger_take_control(&self) {
        let mut reason = self
            .last_preempt_reason
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *reason = Some("esc_or_manual".to_owned());
        self.paused.store(true, Ordering::SeqCst);
    }

    /// Clears the paused state and resets the last observed cursor baseline so
    /// autonomous computer-use can resume cleanly.
    pub fn resume_control(&self) {
        let mut last = self
            .last_cursor
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *last = None;
        let mut reason = self
            .last_preempt_reason
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *reason = None;
        self.paused.store(false, Ordering::SeqCst);
    }

    /// Observes a cursor position update and pauses autonomous control if a
    /// non-agent-driven movement exceeds `threshold_px` on either axis.
    /// Returns `true` if the guard is paused after this observation.
    pub fn observe_cursor_delta(
        &self,
        pos: (i32, i32),
        agent_driven: bool,
        threshold_px: i32,
    ) -> bool {
        if self.is_paused() {
            return true;
        }

        let mut last = self
            .last_cursor
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let prev = *last;
        *last = Some(pos);

        if agent_driven {
            return false;
        }

        if let Some((prev_x, prev_y)) = prev {
            let dx = (pos.0 as i64 - prev_x as i64).abs();
            let dy = (pos.1 as i64 - prev_y as i64).abs();
            let limit = threshold_px.max(0) as i64;
            if dx.max(dy) > limit {
                let mut reason = self
                    .last_preempt_reason
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                *reason = Some("pointer_jump".to_owned());
                self.paused.store(true, Ordering::SeqCst);
                return true;
            }
        }

        false
    }

    /// Triggers take-control pause if `key` represents an `Esc` preemption key.
    /// Returns `true` if preemption was triggered.
    pub fn observe_key_preempt(&self, key: &str) -> bool {
        let norm = key.trim();
        if norm.eq_ignore_ascii_case("esc") || norm.eq_ignore_ascii_case("escape") {
            self.trigger_take_control();
            return true;
        }
        false
    }
}

/// Pre-click pointer settle guard inspired by DeskDive: tracks recent pointer
/// activity so autonomous clicks can wait until the pointer has been calm for
/// `calm_window_ms` (default [`DEFAULT_CALM_PRE_CLICK_MS`]).
#[derive(Debug)]
pub struct CalmClickGuard {
    last_pointer_activity_ms: AtomicU64,
    calm_window_ms: u64,
}

impl Default for CalmClickGuard {
    fn default() -> Self {
        Self::new(DEFAULT_CALM_PRE_CLICK_MS)
    }
}

impl CalmClickGuard {
    /// Creates a new [`CalmClickGuard`] with the given `calm_window_ms`.
    pub fn new(calm_window_ms: u64) -> Self {
        Self {
            last_pointer_activity_ms: AtomicU64::new(0),
            calm_window_ms,
        }
    }

    /// Records pointer activity at `now_ms`.
    pub fn record_pointer_activity(&self, now_ms: u64) {
        self.last_pointer_activity_ms
            .store(now_ms, Ordering::SeqCst);
    }

    /// Returns how many milliseconds remain until the pointer is considered calm at `now_ms`.
    pub fn remaining_calm_ms(&self, now_ms: u64) -> u64 {
        let last = self.last_pointer_activity_ms.load(Ordering::SeqCst);
        if last == 0 {
            return 0;
        }
        let elapsed = now_ms.saturating_sub(last);
        self.calm_window_ms.saturating_sub(elapsed)
    }

    /// Returns `true` when the pointer has been calm for at least `calm_window_ms` at `now_ms`.
    pub fn is_calm(&self, now_ms: u64) -> bool {
        self.remaining_calm_ms(now_ms) == 0
    }
}

const SENSITIVE_WINDOW_PATTERNS: &[&str] = &[
    "1password",
    "bitwarden",
    "keepassxc",
    "keepass",
    "gnome-keyring",
    "pinentry",
    "polkit",
    "gpg-agent",
    "ssh-askpass",
];

fn normalize_reflex_modifier(token: &str) -> Option<&'static str> {
    match token.trim().to_ascii_lowercase().as_str() {
        "ctrl" | "control" => Some("ctrl"),
        "alt" | "mod1" => Some("alt"),
        "shift" => Some("shift"),
        "super" | "logo" | "mod4" | "win" | "meta" => Some("super"),
        _ => None,
    }
}

fn normalize_reflex_key(token: &str) -> String {
    match token.trim().to_ascii_lowercase().as_str() {
        "del" | "delete" => "delete".to_owned(),
        "bs" | "backspace" => "backspace".to_owned(),
        other => other.to_owned(),
    }
}

fn is_dangerous_key_chord(raw_key: &str) -> bool {
    let parts: Vec<&str> = raw_key
        .split('+')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if parts.len() < 2 {
        return false;
    }

    let Some((&last, mod_parts)) = parts.split_last() else {
        return false;
    };

    let mut mods: Vec<&'static str> = Vec::with_capacity(mod_parts.len());
    for part in mod_parts {
        let Some(norm_mod) = normalize_reflex_modifier(part) else {
            return false;
        };
        if !mods.contains(&norm_mod) {
            mods.push(norm_mod);
        }
    }
    mods.sort_unstable();

    let key = normalize_reflex_key(last);
    matches!(
        (mods.as_slice(), key.as_str()),
        (["alt", "ctrl"], "delete")
            | (["alt", "ctrl"], "backspace")
            | (["shift", "super"], "q")
            | (["super"], "m")
    )
}

/// Evaluates the VIKRAM v3 Layer-0 Subsumptive Reflex safety policy for desktop
/// computer-use actions before OS input injection.
pub fn evaluate_desktop_reflex(
    active_class: Option<&str>,
    active_title: Option<&str>,
    action_kind: &str,
    detail: Option<&str>,
) -> std::result::Result<(), String> {
    let action = action_kind.trim().to_ascii_lowercase();
    let is_mutating = matches!(action.as_str(), "click" | "type" | "key" | "scroll");

    if is_mutating {
        if let Some(class) = active_class
            && let Some(app_name) = crate::hands_guard::hands_off_app(class)
        {
            return Err(format!(
                "Layer-0 Reflex blocked automated `{action}` input over protected HANDS_OFF app `{app_name}`"
            ));
        }

        let class_lower = active_class.map(str::to_ascii_lowercase);
        let title_lower = active_title.map(str::to_ascii_lowercase);

        for pattern in SENSITIVE_WINDOW_PATTERNS {
            let class_hit = class_lower.as_deref().is_some_and(|c| c.contains(pattern));
            let title_hit = title_lower.as_deref().is_some_and(|t| t.contains(pattern));
            if class_hit || title_hit {
                return Err(format!(
                    "Layer-0 Reflex blocked automated `{action}` input over sensitive credential/auth window (matched `{pattern}`)"
                ));
            }
        }
    }

    if action == "key"
        && let Some(raw_key) = detail
        && is_dangerous_key_chord(raw_key)
    {
        return Err(format!(
            "Layer-0 Reflex blocked dangerous global key chord `{raw_key}`"
        ));
    }

    Ok(())
}

/// Detected graphical display backend and available desktop automation helpers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DisplayBackend {
    Wayland {
        has_hyprctl: bool,
        has_wtype: bool,
        has_ydotool: bool,
    },
    X11 {
        has_xdotool: bool,
        has_wmctrl: bool,
    },
}

impl DisplayBackend {
    fn name(self) -> &'static str {
        match self {
            Self::Wayland { .. } => "wayland",
            Self::X11 { .. } => "x11",
        }
    }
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

fn detect_display_backend_from(
    wayland_display: Option<&str>,
    display: Option<&str>,
    has_bin: impl Fn(&str) -> bool,
) -> Result<DisplayBackend, ToolError> {
    if wayland_display.is_some_and(|v| !v.trim().is_empty()) {
        return Ok(DisplayBackend::Wayland {
            has_hyprctl: has_bin("hyprctl"),
            has_wtype: has_bin("wtype"),
            has_ydotool: has_bin("ydotool"),
        });
    }
    if display.is_some_and(|v| !v.trim().is_empty()) {
        return Ok(DisplayBackend::X11 {
            has_xdotool: has_bin("xdotool"),
            has_wmctrl: has_bin("wmctrl"),
        });
    }
    Err(ToolError::ExecutionFailed(
        "no active graphical display detected (neither WAYLAND_DISPLAY nor DISPLAY is set)"
            .to_owned(),
    ))
}

#[derive(Debug)]
struct TempShotFile(PathBuf);

impl TempShotFile {
    fn new() -> Self {
        Self(std::env::temp_dir().join(format!(
            "vikram-desktop-{}-{}.png",
            std::process::id(),
            Uuid::new_v4()
        )))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempShotFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

#[cfg(unix)]
fn current_uid() -> Option<u32> {
    use std::os::unix::fs::MetadataExt;
    if let Ok(meta) = std::fs::metadata("/proc/self") {
        return Some(meta.uid());
    }
    std::env::var("UID")
        .ok()
        .and_then(|v| v.parse::<u32>().ok())
}

/// Discovers the active Hyprland instance signature given an optional
/// `HYPRLAND_INSTANCE_SIGNATURE` env value and runtime directory (typically `XDG_RUNTIME_DIR`).
pub fn discover_hyprland_signature_in(
    env_sig: Option<&str>,
    runtime_dir: Option<&Path>,
) -> Option<String> {
    if let Some(sig) = env_sig.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(sig.to_owned());
    }

    let hypr_dir = runtime_dir?.join("hypr");
    let entries = std::fs::read_dir(&hypr_dir).ok()?;
    let mut best: Option<(SystemTime, String)> = None;

    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        if std::fs::symlink_metadata(path.join(".socket.sock")).is_err() {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let mtime = entry
            .metadata()
            .and_then(|m| m.modified())
            .unwrap_or(SystemTime::UNIX_EPOCH);
        let replace = match &best {
            None => true,
            Some((best_mtime, best_name)) => {
                mtime > *best_mtime || (mtime == *best_mtime && name > *best_name)
            }
        };
        if replace {
            best = Some((mtime, name));
        }
    }

    best.map(|(_, name)| name)
}

/// Discovers the active Hyprland instance signature from `HYPRLAND_INSTANCE_SIGNATURE`,
/// `$XDG_RUNTIME_DIR/hypr`, or `/run/user/<uid>/hypr` without shelling out.
pub fn discover_hyprland_signature() -> Option<String> {
    let env_sig = std::env::var("HYPRLAND_INSTANCE_SIGNATURE").ok();
    let xdg_runtime = std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    if let Some(sig) = discover_hyprland_signature_in(env_sig.as_deref(), xdg_runtime.as_deref()) {
        return Some(sig);
    }

    #[cfg(unix)]
    if let Some(uid) = current_uid() {
        let fallback = PathBuf::from(format!("/run/user/{uid}"));
        if xdg_runtime.as_deref() != Some(fallback.as_path()) {
            return discover_hyprland_signature_in(None, Some(&fallback));
        }
    }

    None
}

async fn run_helper(
    program: &str,
    args: &[&str],
    cancel: &CancellationToken,
) -> Result<Vec<u8>, ToolError> {
    run_helper_with_limit(program, args, cancel, MAX_HELPER_OUTPUT_BYTES).await
}

async fn run_helper_with_limit(
    program: &str,
    args: &[&str],
    cancel: &CancellationToken,
    max_output_bytes: usize,
) -> Result<Vec<u8>, ToolError> {
    if cancel.is_cancelled() {
        return Err(ToolError::Cancelled);
    }

    // Input automation drives the operator's own X11/Wayland session by definition.
    vikram_sandbox::session_sockets_needed("input automation needs the host X11/Wayland session");
    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    if program == "hyprctl" {
        let has_env_sig = std::env::var("HYPRLAND_INSTANCE_SIGNATURE")
            .ok()
            .is_some_and(|v| !v.trim().is_empty());
        if !has_env_sig && let Some(sig) = discover_hyprland_signature() {
            cmd.env("HYPRLAND_INSTANCE_SIGNATURE", sig);
        }
    }

    let child = cmd
        .spawn()
        .map_err(|err| ToolError::ExecutionFailed(format!("failed to spawn `{program}`: {err}")))?;

    let output = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(ToolError::Cancelled),
        res = tokio::time::timeout(HELPER_TIMEOUT, child.wait_with_output()) => {
            match res {
                Ok(Ok(out)) => out,
                Ok(Err(err)) => {
                    return Err(ToolError::ExecutionFailed(format!(
                        "`{program}` execution failed: {err}"
                    )));
                }
                Err(_) => {
                    return Err(ToolError::ExecutionFailed(format!(
                        "`{program}` timed out after {}s",
                        HELPER_TIMEOUT.as_secs()
                    )));
                }
            }
        }
    };

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let detail = stderr.trim();
        return Err(ToolError::ExecutionFailed(if detail.is_empty() {
            format!("`{program}` exited with status {}", output.status)
        } else {
            format!("`{program}` failed: {detail}")
        }));
    }

    if output.stdout.len() > max_output_bytes {
        return Err(ToolError::ExecutionFailed(format!(
            "`{program}` output exceeded {max_output_bytes} byte limit"
        )));
    }

    Ok(output.stdout)
}

async fn run_helper_text(
    program: &str,
    args: &[&str],
    cancel: &CancellationToken,
) -> Result<String, ToolError> {
    let bytes = run_helper(program, args, cancel).await?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

#[derive(Debug)]
struct DesktopStreamHandle {
    id: Uuid,
    cancel: CancellationToken,
    task: JoinHandle<()>,
    session_id: String,
}

impl DesktopStreamHandle {
    async fn stop(mut self) {
        self.cancel.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(1), &mut self.task).await;
    }
}

impl Drop for DesktopStreamHandle {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

fn is_desktop_idle_expired(last_activity_ms: u64, now_ms: u64, idle_secs: u64) -> bool {
    now_ms.saturating_sub(last_activity_ms) > idle_secs.saturating_mul(1000)
}

fn grim_stdout_args() -> &'static [&'static str] {
    &["-c", "-l", "0", "-t", "png", "-"]
}

fn grim_file_args(path: &str) -> [&str; 4] {
    ["-c", "-l", "0", path]
}

async fn capture_screen_png_for(
    backend: DisplayBackend,
    cancel: &CancellationToken,
) -> Result<Vec<u8>, ToolError> {
    match backend {
        DisplayBackend::Wayland { .. } => {
            if find_on_path("grim").is_none() {
                return Err(ToolError::ExecutionFailed(
                    "Wayland screenshot requires `grim`; install `grim` and ensure it is on PATH"
                        .to_owned(),
                ));
            }
            match run_helper_with_limit(
                "grim",
                grim_stdout_args(),
                cancel,
                MAX_SCREENSHOT_OUTPUT_BYTES,
            )
            .await
            {
                Ok(bytes) if !bytes.is_empty() => Ok(bytes),
                Err(ToolError::Cancelled) => Err(ToolError::Cancelled),
                Ok(_) | Err(_) => {
                    let shot = TempShotFile::new();
                    let shot_str = shot.path().to_string_lossy().into_owned();
                    let args = grim_file_args(&shot_str);
                    let _ = run_helper("grim", &args, cancel).await?;
                    std::fs::read(shot.path()).map_err(|err| {
                        ToolError::ExecutionFailed(format!(
                            "failed reading `grim` screenshot `{}`: {err}",
                            shot.path().display()
                        ))
                    })
                }
            }
        }
        DisplayBackend::X11 { .. } => {
            if find_on_path("scrot").is_some() {
                let shot = TempShotFile::new();
                let shot_str = shot.path().to_string_lossy().into_owned();
                let _ = run_helper("scrot", &[&shot_str], cancel).await?;
                std::fs::read(shot.path()).map_err(|err| {
                    ToolError::ExecutionFailed(format!(
                        "failed reading `scrot` screenshot `{}`: {err}",
                        shot.path().display()
                    ))
                })
            } else if find_on_path("import").is_some() {
                run_helper_with_limit(
                    "import",
                    &["-window", "root", "png:-"],
                    cancel,
                    MAX_SCREENSHOT_OUTPUT_BYTES,
                )
                .await
            } else {
                Err(ToolError::ExecutionFailed(
                    "X11 screenshot requires `scrot` or ImageMagick `import` on PATH".to_owned(),
                ))
            }
        }
    }
}

/// Controller for desktop screenshot, window listing, and input injection tools
/// with optional live viewport streaming over [`EventBus`].
#[derive(Debug, Clone)]
pub struct ComputerController {
    bus: Option<EventBus>,
    stream: Arc<Mutex<Option<DesktopStreamHandle>>>,
    last_activity: Arc<AtomicU64>,
    current_action: Arc<std::sync::Mutex<String>>,
    take_control: Arc<TakeControlGuard>,
    calm_guard: Arc<CalmClickGuard>,
    hud_excluded: Arc<AtomicBool>,
    mode: Arc<std::sync::Mutex<ComputerControlMode>>,
    guide_overlays: Arc<std::sync::Mutex<GuideOverlayState>>,
    #[cfg(test)]
    forced_headless: bool,
}

impl Default for ComputerController {
    fn default() -> Self {
        Self::new(None)
    }
}

impl ComputerController {
    /// Creates a new desktop controller optionally publishing frames to `bus`.
    pub fn new(bus: Option<EventBus>) -> Self {
        Self {
            bus,
            stream: Arc::new(Mutex::new(None)),
            last_activity: Arc::new(AtomicU64::new(0)),
            current_action: Arc::new(std::sync::Mutex::new(String::new())),
            take_control: Arc::new(TakeControlGuard::new()),
            calm_guard: Arc::new(CalmClickGuard::default()),
            hud_excluded: Arc::new(AtomicBool::new(false)),
            mode: Arc::new(std::sync::Mutex::new(ComputerControlMode::default())),
            guide_overlays: Arc::new(std::sync::Mutex::new(GuideOverlayState::default())),
            #[cfg(test)]
            forced_headless: false,
        }
    }

    #[cfg(test)]
    fn headless_for_test(bus: Option<EventBus>) -> Self {
        Self {
            bus,
            stream: Arc::new(Mutex::new(None)),
            last_activity: Arc::new(AtomicU64::new(0)),
            current_action: Arc::new(std::sync::Mutex::new(String::new())),
            take_control: Arc::new(TakeControlGuard::new()),
            calm_guard: Arc::new(CalmClickGuard::default()),
            hud_excluded: Arc::new(AtomicBool::new(false)),
            mode: Arc::new(std::sync::Mutex::new(ComputerControlMode::default())),
            guide_overlays: Arc::new(std::sync::Mutex::new(GuideOverlayState::default())),
            forced_headless: true,
        }
    }

    /// Returns the current [`ComputerControlMode`].
    pub fn mode(&self) -> ComputerControlMode {
        *self
            .mode
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Sets the active [`ComputerControlMode`].
    pub fn set_mode(&self, mode: ComputerControlMode) {
        let mut guard = self
            .mode
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = mode;
    }

    /// Returns a snapshot of the current [`GuideOverlayState`].
    pub fn guide_overlays(&self) -> GuideOverlayState {
        self.guide_overlays
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Applies a [`GuideOverlayShape`] update (appending a shape or clearing all shapes).
    pub fn apply_guide_action(&self, shape: GuideOverlayShape) -> GuideOverlayState {
        let mut guard = self
            .guide_overlays
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match shape {
            GuideOverlayShape::Clear => guard.shapes.clear(),
            other => guard.shapes.push(other),
        }
        guard.updated_ms = vikram_kernel::now_ms();
        guard.clone()
    }

    /// Returns the shared [`TakeControlGuard`] for human-preemption tracking.
    pub fn take_control_guard(&self) -> &TakeControlGuard {
        &self.take_control
    }

    /// Returns the shared [`CalmClickGuard`] tracking pre-click pointer settle timing.
    pub fn calm_guard(&self) -> &Arc<CalmClickGuard> {
        &self.calm_guard
    }

    /// Sets whether `vikram-companion` HUD overlay exclusion is active for screenshots.
    pub fn set_hud_excluded(&self, excluded: bool) {
        self.hud_excluded.store(excluded, Ordering::SeqCst);
    }

    /// Returns `true` when `vikram-companion` HUD overlay exclusion is active.
    pub fn is_hud_excluded(&self) -> bool {
        self.hud_excluded.load(Ordering::SeqCst)
    }

    /// Manually pauses autonomous computer-use (e.g. on `Esc` preemption).
    pub fn trigger_take_control(&self) {
        self.take_control.trigger_take_control();
    }

    /// Resumes autonomous computer-use after a human-preemption pause.
    pub fn resume_control(&self) {
        self.take_control.resume_control();
    }

    /// Returns `true` when autonomous computer-use is currently paused.
    pub fn is_control_paused(&self) -> bool {
        self.take_control.is_paused()
    }

    fn ensure_control_active(&self) -> Result<(), ToolError> {
        match self.mode() {
            ComputerControlMode::Guide => {
                return Err(ToolError::ExecutionFailed(
                    "desktop mutating action blocked in `guide` mode (read-only); use `computer.guide` for overlays or switch to `drive` mode"
                        .to_owned(),
                ));
            }
            ComputerControlMode::DryRun => {
                return Err(ToolError::ExecutionFailed(
                    "desktop mutating action blocked in `dry_run` mode (read-only)".to_owned(),
                ));
            }
            ComputerControlMode::Background | ComputerControlMode::Drive => {}
        }
        if self.take_control.is_paused() {
            return Err(ToolError::ExecutionFailed(
                "autonomous computer-use paused by TakeControlGuard (human preemption); resume control before continuing"
                    .to_owned(),
            ));
        }
        Ok(())
    }

    /// Returns the optional kernel event bus associated with this controller.
    pub fn bus(&self) -> Option<&EventBus> {
        self.bus.as_ref()
    }

    fn detect_backend(&self) -> Result<DisplayBackend, ToolError> {
        #[cfg(test)]
        if self.forced_headless {
            return detect_display_backend_from(None, None, |_| false);
        }

        let wayland = std::env::var("WAYLAND_DISPLAY").ok();
        let x11 = std::env::var("DISPLAY").ok();
        detect_display_backend_from(wayland.as_deref(), x11.as_deref(), |bin| {
            find_on_path(bin).is_some()
        })
    }

    async fn capture_screen_png(
        &self,
        backend: DisplayBackend,
        cancel: &CancellationToken,
    ) -> Result<Vec<u8>, ToolError> {
        capture_screen_png_for(backend, cancel).await
    }

    /// Best-effort, non-blocking (`<25ms`) active-window probe returning `(class, title)`.
    /// Returns `(None, None)` on unsupported backends, headless environments, timeouts, or errors.
    pub async fn probe_active_window(
        &self,
        backend: DisplayBackend,
    ) -> (Option<String>, Option<String>) {
        let DisplayBackend::Wayland {
            has_hyprctl: true, ..
        } = backend
        else {
            return (None, None);
        };

        vikram_sandbox::session_sockets_needed(
            "active window probe needs the host Wayland session",
        );
        let mut cmd = Command::new("hyprctl");
        cmd.args(["activewindow", "-j"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);

        let has_env_sig = std::env::var("HYPRLAND_INSTANCE_SIGNATURE")
            .ok()
            .is_some_and(|v| !v.trim().is_empty());
        if !has_env_sig && let Some(sig) = discover_hyprland_signature() {
            cmd.env("HYPRLAND_INSTANCE_SIGNATURE", sig);
        }

        let Ok(child) = cmd.spawn() else {
            return (None, None);
        };

        let Ok(Ok(output)) =
            tokio::time::timeout(ACTIVE_WINDOW_PROBE_TIMEOUT, child.wait_with_output()).await
        else {
            return (None, None);
        };

        if !output.status.success() {
            return (None, None);
        }

        let Ok(val) = serde_json::from_slice::<Value>(&output.stdout) else {
            return (None, None);
        };

        let extract = |primary: &str, fallback: &str| -> Option<String> {
            val.get(primary)
                .or_else(|| val.get(fallback))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        };

        (
            extract("class", "initialClass"),
            extract("title", "initialTitle"),
        )
    }

    /// Detects the active display backend and captures the desktop screen as PNG bytes.
    pub async fn capture_desktop_png(
        &self,
        cancel: &CancellationToken,
    ) -> Result<Vec<u8>, ToolError> {
        let backend = self.detect_backend()?;
        self.capture_screen_png(backend, cancel).await
    }

    /// Refreshes desktop activity and ensures the 4 FPS live desktop viewport stream
    /// is running for `session_id` unless no event bus is attached.
    pub async fn ensure_live_stream(
        &self,
        session_id: String,
        backend: DisplayBackend,
        action: String,
    ) {
        self.last_activity
            .store(vikram_kernel::now_ms(), Ordering::Relaxed);
        if let Ok(mut guard) = self.current_action.lock() {
            *guard = action;
        }

        let Some(bus) = self.bus.clone() else {
            return;
        };

        let prev_handle = {
            let mut guard = self.stream.lock().await;
            if let Some(handle) = guard.as_ref() {
                if handle.task.is_finished() || handle.cancel.is_cancelled() {
                    guard.take();
                    None
                } else if handle.session_id == session_id {
                    return;
                } else {
                    guard.take()
                }
            } else {
                None
            }
        };

        if let Some(prev) = prev_handle {
            prev.stop().await;
        }

        let mut guard = self.stream.lock().await;
        if let Some(handle) = guard.as_ref() {
            if !handle.task.is_finished() && !handle.cancel.is_cancelled() {
                return;
            }
            guard.take();
        }

        let stream_id = Uuid::new_v4();
        let cancel = CancellationToken::new();
        let task_cancel = cancel.clone();
        let stream_weak = Arc::downgrade(&self.stream);
        let last_activity = Arc::clone(&self.last_activity);
        let current_action = Arc::clone(&self.current_action);
        let task_session_id = session_id.clone();
        let interval = Duration::from_millis(1000 / u64::from(DESKTOP_STREAM_FPS));

        let task = tokio::spawn(async move {
            let mut ticker = tokio::time::interval(interval);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let mut change_gate =
                ChangeGate::new(DEFAULT_CHANGE_GATE_THRESHOLD, DESKTOP_STREAM_HEARTBEAT_MS);

            loop {
                tokio::select! {
                    biased;
                    _ = task_cancel.cancelled() => break,
                    _ = ticker.tick() => {}
                }
                if task_cancel.is_cancelled() {
                    break;
                }
                if is_desktop_idle_expired(
                    last_activity.load(Ordering::Relaxed),
                    vikram_kernel::now_ms(),
                    DESKTOP_STREAM_IDLE_SECS,
                ) {
                    tracing::debug!(
                        session_id = %task_session_id,
                        "auto-stopping idle desktop viewport stream"
                    );
                    break;
                }

                match capture_screen_png_for(backend, &task_cancel).await {
                    Ok(png) => {
                        if let Some(luma) = decode_png_to_luma_96x60(&png) {
                            let verdict = change_gate.check(&luma, vikram_kernel::now_ms());
                            if !verdict.keep {
                                continue;
                            }
                        }
                        let action_label = current_action
                            .lock()
                            .map(|g| g.clone())
                            .unwrap_or_else(|_| "live".to_owned());
                        publish_viewport_frame(
                            Some(&bus),
                            &task_session_id,
                            "desktop",
                            "Desktop · LIVE",
                            &action_label,
                            &png,
                        )
                        .await;
                    }
                    Err(ToolError::Cancelled) => break,
                    Err(err) => {
                        tracing::debug!(error = %err, "skipping desktop live stream frame");
                    }
                }
            }

            if let Some(stream_arc) = stream_weak.upgrade()
                && let Ok(mut guard) = stream_arc.try_lock()
                && guard.as_ref().is_some_and(|h| h.id == stream_id)
            {
                guard.take();
            }
        });

        *guard = Some(DesktopStreamHandle {
            id: stream_id,
            cancel,
            task,
            session_id,
        });
    }

    /// Stops any active live desktop viewport stream cleanly.
    pub async fn stop_live_stream(&self) {
        let handle = {
            let mut guard = self.stream.lock().await;
            guard.take()
        };
        if let Some(handle) = handle {
            handle.stop().await;
        }
    }

    /// Returns `true` if a live desktop viewport stream task is currently active.
    pub async fn stream_is_active(&self) -> bool {
        let mut guard = self.stream.lock().await;
        if let Some(handle) = guard.as_ref() {
            if handle.task.is_finished() || handle.cancel.is_cancelled() {
                guard.take();
                return false;
            }
            return true;
        }
        false
    }

    async fn refresh_and_publish(
        &self,
        ctx: &ToolContext,
        backend: DisplayBackend,
        action: &str,
    ) -> Option<String> {
        let png = match self.capture_screen_png(backend, &ctx.cancel).await {
            Ok(bytes) => bytes,
            Err(err) => {
                tracing::debug!(error = %err, action, "skipping desktop viewport refresh");
                return None;
            }
        };

        let uri = match ctx.store.put_artifact(&png).await {
            Ok(uri) => uri,
            Err(err) => {
                tracing::debug!(error = %err, action, "failed storing desktop screenshot artifact");
                return None;
            }
        };

        publish_viewport_frame(
            self.bus.as_ref(),
            &ctx.session_id,
            "desktop",
            "Desktop Screen",
            action,
            &png,
        )
        .await;

        Some(uri)
    }
}

fn json_output(val: Value) -> ToolOutput {
    ToolOutput::ok(serde_json::to_string_pretty(&val).unwrap_or_else(|_| val.to_string()))
}

fn parse_click_button(raw: Option<&str>) -> Result<&'static str, ToolError> {
    match raw.unwrap_or("left").trim().to_ascii_lowercase().as_str() {
        "left" => Ok("left"),
        "right" => Ok("right"),
        "middle" => Ok("middle"),
        other => Err(ToolError::InvalidArguments(format!(
            "invalid mouse button `{other}`; expected `left`, `right`, or `middle`"
        ))),
    }
}

fn parse_scroll_direction(raw: &str) -> Result<&'static str, ToolError> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "up" => Ok("up"),
        "down" => Ok("down"),
        other => Err(ToolError::InvalidArguments(format!(
            "invalid scroll direction `{other}`; expected `up` or `down`"
        ))),
    }
}

fn format_hyprctl_windows(raw_json: &str) -> Value {
    let Ok(Value::Array(clients)) = serde_json::from_str::<Value>(raw_json) else {
        return json!({ "raw": raw_json.trim() });
    };
    let summarized: Vec<Value> = clients
        .into_iter()
        .map(|c| {
            json!({
                "address": c.get("address").cloned().unwrap_or(Value::Null),
                "title": c.get("title").cloned().unwrap_or(Value::Null),
                "class": c.get("class").cloned().unwrap_or(Value::Null),
                "workspace": c.pointer("/workspace/name").cloned().unwrap_or(Value::Null),
                "at": c.get("at").cloned().unwrap_or(Value::Null),
                "size": c.get("size").cloned().unwrap_or(Value::Null),
            })
        })
        .collect();
    Value::Array(summarized)
}

/// Captures the full desktop screen as a PNG artifact and streams it to the live viewport.
#[derive(Debug, Clone)]
pub struct ComputerScreenshotTool {
    controller: Arc<ComputerController>,
}

impl ComputerScreenshotTool {
    /// Creates a `computer.screenshot` tool backed by `controller`.
    pub fn new(controller: Arc<ComputerController>) -> Self {
        Self { controller }
    }
}

#[async_trait]
impl Tool for ComputerScreenshotTool {
    fn name(&self) -> &str {
        "computer.screenshot"
    }

    fn description(&self) -> &str {
        "Capture the full desktop screen as a PNG artifact (grim on Wayland, scrot or ImageMagick import on X11), returning backend, artifact_uri, and size_bytes while streaming the frame to the live viewport. Use to see the operator's desktop, including before clicking, typing, or focusing windows. Skip when you want a web page instead, use browser.screenshot; a graphical display and the screenshot helper must be present."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "exclude_hud": {
                    "type": "boolean",
                    "description": "Whether to exclude the vikram-companion HUD overlay from the screenshot metadata/capture"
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
        let hud_excluded = input
            .get("exclude_hud")
            .and_then(Value::as_bool)
            .unwrap_or_else(|| self.controller.is_hud_excluded());
        let backend = self.controller.detect_backend()?;
        let png = self
            .controller
            .capture_screen_png(backend, &ctx.cancel)
            .await?;
        let artifact_uri = ctx.store.put_artifact(&png).await?;

        publish_viewport_frame(
            self.controller.bus(),
            &ctx.session_id,
            "desktop",
            "Desktop Screen",
            "screenshot",
            &png,
        )
        .await;

        let mut payload = json!({
            "backend": backend.name(),
            "artifact_uri": artifact_uri,
            "size_bytes": png.len(),
        });
        if hud_excluded {
            payload["hud_excluded"] = json!(true);
        }

        Ok(json_output(payload))
    }
}

/// Lists open desktop windows using `hyprctl clients -j` (Wayland/Hyprland) or `wmctrl -l` (X11).
#[derive(Debug, Clone)]
pub struct ComputerWindowsTool {
    controller: Arc<ComputerController>,
}

impl ComputerWindowsTool {
    /// Creates a `computer.windows` tool backed by `controller`.
    pub fn new(controller: Arc<ComputerController>) -> Self {
        Self { controller }
    }
}

#[async_trait]
impl Tool for ComputerWindowsTool {
    fn name(&self) -> &str {
        "computer.windows"
    }

    fn description(&self) -> &str {
        "List open desktop windows with the detected backend: hyprctl clients on Hyprland (address, title, class, workspace, at, size) or wmctrl/xdotool lines on X11. Use to find a window title, class, or address to pass to computer.focus before typing or keying into it. Skip when you only need pixels, use computer.screenshot instead."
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
        let backend = self.controller.detect_backend()?;

        let windows = match backend {
            DisplayBackend::Wayland { has_hyprctl, .. } => {
                if has_hyprctl {
                    let raw = run_helper_text("hyprctl", &["clients", "-j"], &ctx.cancel).await?;
                    format_hyprctl_windows(&raw)
                } else if find_on_path("wmctrl").is_some() {
                    let raw = run_helper_text("wmctrl", &["-l"], &ctx.cancel).await?;
                    let lines: Vec<&str> = raw.lines().filter(|l| !l.trim().is_empty()).collect();
                    json!(lines)
                } else {
                    return Err(ToolError::ExecutionFailed(
                        "window listing on Wayland requires `hyprctl` or `wmctrl` on PATH"
                            .to_owned(),
                    ));
                }
            }
            DisplayBackend::X11 {
                has_xdotool,
                has_wmctrl,
            } => {
                if has_wmctrl {
                    let raw = run_helper_text("wmctrl", &["-l"], &ctx.cancel).await?;
                    let lines: Vec<&str> = raw.lines().filter(|l| !l.trim().is_empty()).collect();
                    json!(lines)
                } else if has_xdotool {
                    let raw = run_helper_text(
                        "xdotool",
                        &["search", "--name", "", "getwindowname", "%@"],
                        &ctx.cancel,
                    )
                    .await?;
                    let lines: Vec<&str> = raw.lines().filter(|l| !l.trim().is_empty()).collect();
                    json!(lines)
                } else {
                    return Err(ToolError::ExecutionFailed(
                        "window listing on X11 requires `wmctrl` or `xdotool` on PATH".to_owned(),
                    ));
                }
            }
        };

        Ok(json_output(json!({
            "backend": backend.name(),
            "windows": windows,
        })))
    }
}

/// Moves the desktop pointer to `(x, y)` and clicks a mouse button.
#[derive(Debug, Clone)]
pub struct ComputerClickTool {
    controller: Arc<ComputerController>,
}

impl ComputerClickTool {
    /// Creates a `computer.click` tool backed by `controller`.
    pub fn new(controller: Arc<ComputerController>) -> Self {
        Self { controller }
    }
}

#[async_trait]
impl Tool for ComputerClickTool {
    fn name(&self) -> &str {
        "computer.click"
    }

    fn description(&self) -> &str {
        "Move the desktop cursor to screen pixel (x, y) and click left, right, or middle via ydotool/wlrctl/xdotool on Wayland or xdotool on X11, then refresh the desktop viewport artifact. Requires approval and a graphical display; take a computer.screenshot first to pick coordinates, and computer.focus if the target window is not focused. Skip for in-page clicks, use browser.click instead."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "x": { "type": "integer", "minimum": 0, "description": "Screen X coordinate in pixels" },
                "y": { "type": "integer", "minimum": 0, "description": "Screen Y coordinate in pixels" },
                "button": {
                    "type": "string",
                    "enum": ["left", "right", "middle"],
                    "default": "left"
                }
            },
            "required": ["x", "y"]
        })
    }

    fn effect_class(&self, _input: &Value) -> ToolEffectClass {
        ToolEffectClass::Mutating
    }

    fn conflict_key(&self, _input: &Value) -> Option<String> {
        Some("desktop".to_owned())
    }

    async fn execute(&self, input: Value, ctx: ToolContext) -> Result<ToolOutput, ToolError> {
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }

        let x = input
            .get("x")
            .and_then(Value::as_i64)
            .filter(|&v| v >= 0)
            .ok_or_else(|| {
                ToolError::InvalidArguments("missing non-negative integer field `x`".to_owned())
            })?;
        let y = input
            .get("y")
            .and_then(Value::as_i64)
            .filter(|&v| v >= 0)
            .ok_or_else(|| {
                ToolError::InvalidArguments("missing non-negative integer field `y`".to_owned())
            })?;
        let button = parse_click_button(input.get("button").and_then(Value::as_str))?;

        if !ctx.pre_approved {
            return Err(ToolError::ApprovalRequired {
                preview: format!("computer.click {button} at ({x}, {y})"),
            });
        }

        self.controller.ensure_control_active()?;
        let backend = self.controller.detect_backend()?;
        let (active_class, active_title) = self.controller.probe_active_window(backend).await;
        evaluate_desktop_reflex(
            active_class.as_deref(),
            active_title.as_deref(),
            "click",
            Some(button),
        )
        .map_err(ToolError::ExecutionFailed)?;

        if let (Ok(xi), Ok(yi)) = (i32::try_from(x), i32::try_from(y)) {
            self.controller.take_control.observe_cursor_delta(
                (xi, yi),
                true,
                DEFAULT_POINTER_PREEMPT_THRESHOLD_PX,
            );
        }

        let x_str = x.to_string();
        let y_str = y.to_string();

        match backend {
            DisplayBackend::Wayland {
                has_hyprctl,
                has_ydotool,
                ..
            } => {
                if has_ydotool {
                    let code = match button {
                        "left" => "0xC0",
                        "right" => "0xC1",
                        "middle" => "0xC2",
                        _ => unreachable!(),
                    };
                    run_helper(
                        "ydotool",
                        &["mousemove", "--absolute", &x_str, &y_str],
                        &ctx.cancel,
                    )
                    .await?;
                    run_helper("ydotool", &["click", code], &ctx.cancel).await?;
                } else if find_on_path("wlrctl").is_some() {
                    if has_hyprctl {
                        run_helper(
                            "hyprctl",
                            &["dispatch", "movecursor", &x_str, &y_str],
                            &ctx.cancel,
                        )
                        .await?;
                    }
                    run_helper("wlrctl", &["pointer", "click", button], &ctx.cancel).await?;
                } else if find_on_path("xdotool").is_some() {
                    let btn_num = match button {
                        "left" => "1",
                        "middle" => "2",
                        "right" => "3",
                        _ => unreachable!(),
                    };
                    run_helper(
                        "xdotool",
                        &["mousemove", &x_str, &y_str, "click", btn_num],
                        &ctx.cancel,
                    )
                    .await?;
                } else if has_hyprctl {
                    run_helper(
                        "hyprctl",
                        &["dispatch", "movecursor", &x_str, &y_str],
                        &ctx.cancel,
                    )
                    .await?;
                    return Err(ToolError::ExecutionFailed(format!(
                        "cursor was moved to ({x}, {y}) via `hyprctl`, but `ydotool` or `wlrctl` is required for synthetic Wayland pointer clicks"
                    )));
                } else {
                    return Err(ToolError::ExecutionFailed(
                        "Wayland pointer click requires `ydotool`, `wlrctl`, or `xdotool` on PATH"
                            .to_owned(),
                    ));
                }
            }
            DisplayBackend::X11 { has_xdotool, .. } => {
                if !has_xdotool {
                    return Err(ToolError::ExecutionFailed(
                        "X11 pointer click requires `xdotool` on PATH".to_owned(),
                    ));
                }
                let btn_num = match button {
                    "left" => "1",
                    "middle" => "2",
                    "right" => "3",
                    _ => unreachable!(),
                };
                run_helper(
                    "xdotool",
                    &["mousemove", &x_str, &y_str, "click", btn_num],
                    &ctx.cancel,
                )
                .await?;
            }
        }

        self.controller
            .calm_guard
            .record_pointer_activity(vikram_kernel::now_ms());

        let action = format!("click {button} ({x}, {y})");
        let artifact_uri = self
            .controller
            .refresh_and_publish(&ctx, backend, &action)
            .await;
        self.controller
            .ensure_live_stream(ctx.session_id.clone(), backend, action.clone())
            .await;

        Ok(json_output(json!({
            "backend": backend.name(),
            "x": x,
            "y": y,
            "button": button,
            "artifact_uri": artifact_uri,
        })))
    }
}

/// Types text into the currently focused desktop window.
#[derive(Debug, Clone)]
pub struct ComputerTypeTool {
    controller: Arc<ComputerController>,
}

impl ComputerTypeTool {
    /// Creates a `computer.type` tool backed by `controller`.
    pub fn new(controller: Arc<ComputerController>) -> Self {
        Self { controller }
    }
}

#[async_trait]
impl Tool for ComputerTypeTool {
    fn name(&self) -> &str {
        "computer.type"
    }

    fn description(&self) -> &str {
        "Type literal text into the currently focused desktop window via wtype or ydotool on Wayland or xdotool on X11, then refresh the desktop viewport artifact. Use after computer.focus or computer.click has put the caret in the target field; text must be non-empty and is capped at 10000 characters. Requires approval and a graphical display; for a known web page prefer browser.type, and for special keys use computer.key."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "text": { "type": "string", "description": "Text to type" }
            },
            "required": ["text"]
        })
    }

    fn effect_class(&self, _input: &Value) -> ToolEffectClass {
        ToolEffectClass::Mutating
    }

    fn conflict_key(&self, _input: &Value) -> Option<String> {
        Some("desktop".to_owned())
    }

    async fn execute(&self, input: Value, ctx: ToolContext) -> Result<ToolOutput, ToolError> {
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }

        let text = input
            .get("text")
            .and_then(Value::as_str)
            .ok_or_else(|| ToolError::InvalidArguments("missing string field `text`".to_owned()))?;
        if text.is_empty() {
            return Err(ToolError::InvalidArguments(
                "`text` must not be empty".to_owned(),
            ));
        }
        let char_count = text.chars().count();
        if char_count > MAX_TYPED_CHARS {
            return Err(ToolError::InvalidArguments(format!(
                "text length ({char_count} chars) exceeds {MAX_TYPED_CHARS} char limit"
            )));
        }

        if !ctx.pre_approved {
            let preview: String = text.chars().take(60).collect();
            return Err(ToolError::ApprovalRequired {
                preview: format!("computer.type \"{preview}\""),
            });
        }

        self.controller.ensure_control_active()?;
        let backend = self.controller.detect_backend()?;
        let (active_class, active_title) = self.controller.probe_active_window(backend).await;
        evaluate_desktop_reflex(
            active_class.as_deref(),
            active_title.as_deref(),
            "type",
            None,
        )
        .map_err(ToolError::ExecutionFailed)?;

        match backend {
            DisplayBackend::Wayland {
                has_wtype,
                has_ydotool,
                ..
            } => {
                if has_wtype {
                    run_helper("wtype", &["--", text], &ctx.cancel).await?;
                } else if has_ydotool {
                    run_helper("ydotool", &["type", "--", text], &ctx.cancel).await?;
                } else {
                    return Err(ToolError::ExecutionFailed(
                        "Wayland typing requires `wtype` or `ydotool` on PATH".to_owned(),
                    ));
                }
            }
            DisplayBackend::X11 { has_xdotool, .. } => {
                if !has_xdotool {
                    return Err(ToolError::ExecutionFailed(
                        "X11 typing requires `xdotool` on PATH".to_owned(),
                    ));
                }
                run_helper(
                    "xdotool",
                    &["type", "--clearmodifiers", "--", text],
                    &ctx.cancel,
                )
                .await?;
            }
        }

        let action = "type".to_owned();
        let artifact_uri = self
            .controller
            .refresh_and_publish(&ctx, backend, &action)
            .await;
        self.controller
            .ensure_live_stream(ctx.session_id.clone(), backend, action.clone())
            .await;

        Ok(json_output(json!({
            "backend": backend.name(),
            "typed_chars": char_count,
            "artifact_uri": artifact_uri,
        })))
    }
}

fn normalize_wtype_modifier(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "ctrl" | "control" => Some("ctrl"),
        "alt" | "mod1" => Some("alt"),
        "shift" => Some("shift"),
        "super" | "logo" | "mod4" | "win" | "meta" => Some("logo"),
        _ => None,
    }
}

fn normalize_hypr_modifier(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "ctrl" | "control" => Some("CTRL"),
        "alt" | "mod1" => Some("ALT"),
        "shift" => Some("SHIFT"),
        "super" | "logo" | "mod4" | "win" | "meta" => Some("SUPER"),
        _ => None,
    }
}

fn normalize_xkb_key(raw: &str) -> String {
    let trimmed = raw.trim();
    let lower = trimmed.to_ascii_lowercase();
    match lower.as_str() {
        "return" | "enter" => "Return".to_owned(),
        "escape" | "esc" => "Escape".to_owned(),
        "tab" => "Tab".to_owned(),
        "space" => "space".to_owned(),
        "backspace" | "bs" => "BackSpace".to_owned(),
        "delete" | "del" => "Delete".to_owned(),
        "insert" | "ins" => "Insert".to_owned(),
        "home" => "Home".to_owned(),
        "end" => "End".to_owned(),
        "pageup" | "page_up" | "pgup" => "Page_Up".to_owned(),
        "pagedown" | "page_down" | "pgdn" => "Page_Down".to_owned(),
        "up" => "Up".to_owned(),
        "down" => "Down".to_owned(),
        "left" => "Left".to_owned(),
        "right" => "Right".to_owned(),
        "super" | "logo" | "win" | "meta" => "Super_L".to_owned(),
        "ctrl" | "control" => "Control_L".to_owned(),
        "alt" => "Alt_L".to_owned(),
        "shift" => "Shift_L".to_owned(),
        "capslock" | "caps_lock" => "Caps_Lock".to_owned(),
        "print" | "printscreen" => "Print".to_owned(),
        "+" | "plus" => "plus".to_owned(),
        _ => {
            if let Some(num_str) = lower.strip_prefix('f')
                && let Ok(num) = num_str.parse::<u8>()
                && (1..=12).contains(&num)
            {
                return format!("F{num}");
            }
            trimmed.to_owned()
        }
    }
}

fn split_key_combo(key: &str) -> (Vec<&str>, &str) {
    let trimmed = key.trim();
    if trimmed == "+" {
        return (Vec::new(), "+");
    }
    if let Some(prefix) = trimmed.strip_suffix("++") {
        let mods: Vec<&str> = prefix
            .split('+')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect();
        return (mods, "+");
    }
    let parts: Vec<&str> = trimmed
        .split('+')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if parts.len() <= 1 {
        return (Vec::new(), parts.first().copied().unwrap_or(trimmed));
    }
    let (mods, last) = parts.split_at(parts.len() - 1);
    (mods.to_vec(), last[0])
}

/// Converts a key or modifier combo (e.g. `Return`, `ctrl+l`, `ctrl+shift+t`, `super+1`)
/// into `wtype` CLI arguments (`-M <mod> ... -k <key> -m <mod> ...`).
pub fn parse_wtype_key_args(key: &str) -> Vec<String> {
    let (raw_mods, raw_key) = split_key_combo(key);
    let mods: Vec<&'static str> = raw_mods
        .into_iter()
        .filter_map(normalize_wtype_modifier)
        .collect();
    let normalized_key = normalize_xkb_key(raw_key);

    let mut args = Vec::with_capacity(mods.len() * 4 + 2);
    for m in &mods {
        args.push("-M".to_owned());
        args.push((*m).to_owned());
    }
    args.push("-k".to_owned());
    args.push(normalized_key);
    for m in mods.iter().rev() {
        args.push("-m".to_owned());
        args.push((*m).to_owned());
    }
    args
}

/// Parses a WM/compositor shortcut involving `super`/`logo` or `alt+tab` into
/// `(MODS, KEY)` suitable for `hyprctl dispatch sendshortcut "<MODS>,<KEY>,"`.
/// Returns `None` for single keys and normal application shortcuts.
pub fn parse_hypr_shortcut(key: &str) -> Option<(String, String)> {
    let (raw_mods, raw_key) = split_key_combo(key);
    if raw_mods.is_empty() {
        return None;
    }

    let mut hypr_mods = Vec::with_capacity(raw_mods.len());
    for m in raw_mods {
        hypr_mods.push(normalize_hypr_modifier(m)?);
    }

    let normalized_key = normalize_xkb_key(raw_key);
    let has_super = hypr_mods.contains(&"SUPER");
    let is_alt_tab = hypr_mods.contains(&"ALT") && normalized_key == "Tab";
    if !has_super && !is_alt_tab {
        return None;
    }

    Some((hypr_mods.join(" "), normalized_key))
}

/// Dispatches a key or key combination to the focused desktop window.
#[derive(Debug, Clone)]
pub struct ComputerKeyTool {
    controller: Arc<ComputerController>,
}

impl ComputerKeyTool {
    /// Creates a `computer.key` tool backed by `controller`.
    pub fn new(controller: Arc<ComputerController>) -> Self {
        Self { controller }
    }
}

#[async_trait]
impl Tool for ComputerKeyTool {
    fn name(&self) -> &str {
        "computer.key"
    }

    fn description(&self) -> &str {
        "Send a single key or key combination such as Return, Escape, or ctrl+l via hyprctl shortcuts, wtype, or ydotool on Wayland or xdotool key on X11, then refresh the desktop viewport artifact. Requires approval and a graphical display; the key must not start with `-`. Skip when you only need to enter text, use computer.type instead."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "key": { "type": "string", "description": "Key name or combination (e.g. Return, Escape, ctrl+l)" }
            },
            "required": ["key"]
        })
    }

    fn effect_class(&self, _input: &Value) -> ToolEffectClass {
        ToolEffectClass::Mutating
    }

    fn conflict_key(&self, _input: &Value) -> Option<String> {
        Some("desktop".to_owned())
    }

    async fn execute(&self, input: Value, ctx: ToolContext) -> Result<ToolOutput, ToolError> {
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }

        let key = input
            .get("key")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                ToolError::InvalidArguments("missing non-empty string field `key`".to_owned())
            })?;
        if key.starts_with('-') {
            return Err(ToolError::InvalidArguments(format!(
                "invalid key `{key}` (must not start with `-`)"
            )));
        }

        if !ctx.pre_approved {
            return Err(ToolError::ApprovalRequired {
                preview: format!("computer.key `{key}`"),
            });
        }

        self.controller.ensure_control_active()?;
        let backend = self.controller.detect_backend()?;
        let (active_class, active_title) = self.controller.probe_active_window(backend).await;
        evaluate_desktop_reflex(
            active_class.as_deref(),
            active_title.as_deref(),
            "key",
            Some(key),
        )
        .map_err(ToolError::ExecutionFailed)?;

        match backend {
            DisplayBackend::Wayland {
                has_hyprctl,
                has_wtype,
                has_ydotool,
            } => {
                if has_hyprctl && let Some((mods, hypr_key)) = parse_hypr_shortcut(key) {
                    let shortcut_arg = format!("{mods},{hypr_key},");
                    run_helper(
                        "hyprctl",
                        &["dispatch", "sendshortcut", &shortcut_arg],
                        &ctx.cancel,
                    )
                    .await?;
                } else if has_wtype {
                    let wtype_args = parse_wtype_key_args(key);
                    let arg_refs: Vec<&str> = wtype_args.iter().map(String::as_str).collect();
                    run_helper("wtype", &arg_refs, &ctx.cancel).await?;
                } else if has_ydotool {
                    run_helper("ydotool", &["key", key], &ctx.cancel).await?;
                } else {
                    return Err(ToolError::ExecutionFailed(
                        "Wayland key dispatch requires `wtype` or `ydotool` on PATH".to_owned(),
                    ));
                }
            }
            DisplayBackend::X11 { has_xdotool, .. } => {
                if !has_xdotool {
                    return Err(ToolError::ExecutionFailed(
                        "X11 key dispatch requires `xdotool` on PATH".to_owned(),
                    ));
                }
                run_helper("xdotool", &["key", "--clearmodifiers", key], &ctx.cancel).await?;
            }
        }

        let action = format!("key {key}");
        let artifact_uri = self
            .controller
            .refresh_and_publish(&ctx, backend, &action)
            .await;
        self.controller
            .ensure_live_stream(ctx.session_id.clone(), backend, action.clone())
            .await;

        Ok(json_output(json!({
            "backend": backend.name(),
            "key": key,
            "artifact_uri": artifact_uri,
        })))
    }
}

/// Scrolls the desktop mouse wheel up or down by a number of clicks.
#[derive(Debug, Clone)]
pub struct ComputerScrollTool {
    controller: Arc<ComputerController>,
}

impl ComputerScrollTool {
    /// Creates a `computer.scroll` tool backed by `controller`.
    pub fn new(controller: Arc<ComputerController>) -> Self {
        Self { controller }
    }
}

#[async_trait]
impl Tool for ComputerScrollTool {
    fn name(&self) -> &str {
        "computer.scroll"
    }

    fn description(&self) -> &str {
        "Scroll the mouse wheel up or down by 1 to 50 clicks (default 3) at the current pointer position via ydotool or xdotool, then refresh the desktop viewport artifact. Use after computer.click has put the pointer inside the scrollable area. Requires approval and a graphical display; skip for scrolling inside a browser page, use browser.scroll instead."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "direction": { "type": "string", "enum": ["up", "down"] },
                "clicks": { "type": "integer", "minimum": 1, "maximum": 50, "default": 3 }
            },
            "required": ["direction"]
        })
    }

    fn effect_class(&self, _input: &Value) -> ToolEffectClass {
        ToolEffectClass::Mutating
    }

    fn conflict_key(&self, _input: &Value) -> Option<String> {
        Some("desktop".to_owned())
    }

    async fn execute(&self, input: Value, ctx: ToolContext) -> Result<ToolOutput, ToolError> {
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }

        let raw_dir = input
            .get("direction")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                ToolError::InvalidArguments("missing string field `direction`".to_owned())
            })?;
        let direction = parse_scroll_direction(raw_dir)?;

        let clicks = match input.get("clicks") {
            None | Some(Value::Null) => 3u32,
            Some(v) => {
                let raw = v.as_u64().ok_or_else(|| {
                    ToolError::InvalidArguments(
                        "`clicks` must be a positive integer between 1 and 50".to_owned(),
                    )
                })?;
                if raw == 0 || raw > u64::from(MAX_SCROLL_CLICKS) {
                    return Err(ToolError::InvalidArguments(format!(
                        "`clicks` must be between 1 and {MAX_SCROLL_CLICKS}, got {raw}"
                    )));
                }
                raw as u32
            }
        };

        if !ctx.pre_approved {
            return Err(ToolError::ApprovalRequired {
                preview: format!("computer.scroll {direction} {clicks} click(s)"),
            });
        }

        self.controller.ensure_control_active()?;
        let backend = self.controller.detect_backend()?;
        let (active_class, active_title) = self.controller.probe_active_window(backend).await;
        evaluate_desktop_reflex(
            active_class.as_deref(),
            active_title.as_deref(),
            "scroll",
            Some(direction),
        )
        .map_err(ToolError::ExecutionFailed)?;

        match backend {
            DisplayBackend::Wayland { has_ydotool, .. } => {
                if has_ydotool {
                    let signed = if direction == "up" {
                        clicks.to_string()
                    } else {
                        format!("-{clicks}")
                    };
                    run_helper(
                        "ydotool",
                        &["mousemove", "--wheel", "--", "0", &signed],
                        &ctx.cancel,
                    )
                    .await?;
                } else if find_on_path("xdotool").is_some() {
                    let button = if direction == "up" { "4" } else { "5" };
                    let count = clicks.to_string();
                    run_helper(
                        "xdotool",
                        &["click", "--repeat", &count, button],
                        &ctx.cancel,
                    )
                    .await?;
                } else {
                    return Err(ToolError::ExecutionFailed(
                        "Wayland scrolling requires `ydotool` (or `xdotool` for XWayland) on PATH"
                            .to_owned(),
                    ));
                }
            }
            DisplayBackend::X11 { has_xdotool, .. } => {
                if !has_xdotool {
                    return Err(ToolError::ExecutionFailed(
                        "X11 scrolling requires `xdotool` on PATH".to_owned(),
                    ));
                }
                let button = if direction == "up" { "4" } else { "5" };
                let count = clicks.to_string();
                run_helper(
                    "xdotool",
                    &["click", "--repeat", &count, button],
                    &ctx.cancel,
                )
                .await?;
            }
        }

        self.controller
            .calm_guard
            .record_pointer_activity(vikram_kernel::now_ms());

        let action = format!("scroll {direction} {clicks}");
        let artifact_uri = self
            .controller
            .refresh_and_publish(&ctx, backend, &action)
            .await;
        self.controller
            .ensure_live_stream(ctx.session_id.clone(), backend, action.clone())
            .await;

        Ok(json_output(json!({
            "backend": backend.name(),
            "direction": direction,
            "clicks": clicks,
            "artifact_uri": artifact_uri,
        })))
    }
}

fn parse_optional_focus_field(input: &Value, field: &str) -> Result<Option<String>, ToolError> {
    match input.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(raw)) => {
            if raw.contains('\0') {
                return Err(ToolError::InvalidArguments(format!(
                    "`{field}` must not contain NUL bytes"
                )));
            }
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Ok(None);
            }
            if trimmed.starts_with('-') {
                return Err(ToolError::InvalidArguments(format!(
                    "invalid `{field}` `{trimmed}` (must not start with `-`)"
                )));
            }
            Ok(Some(trimmed.to_owned()))
        }
        Some(_) => Err(ToolError::InvalidArguments(format!(
            "`{field}` must be a string"
        ))),
    }
}

/// Focuses a desktop window by `title`, `class`, or `address`, or switches workspace (`computer.focus`).
#[derive(Debug, Clone)]
pub struct ComputerFocusTool {
    controller: Arc<ComputerController>,
}

impl ComputerFocusTool {
    /// Creates a `computer.focus` tool backed by `controller`.
    pub fn new(controller: Arc<ComputerController>) -> Self {
        Self { controller }
    }
}

#[async_trait]
impl Tool for ComputerFocusTool {
    fn name(&self) -> &str {
        "computer.focus"
    }

    fn description(&self) -> &str {
        "Focus a desktop window by title, class, or address, or switch to a workspace, providing at least one of those fields, via hyprctl on Wayland or wmctrl/xdotool on X11, then refresh the desktop viewport artifact. Use to raise the target window before computer.type or computer.key. Requires approval and the matching window-manager helper; skip when you only need a window list, use computer.windows instead."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "title": { "type": "string", "description": "Window title or substring to focus" },
                "class": { "type": "string", "description": "Window class name to focus" },
                "address": { "type": "string", "description": "Hyprland/X11 window address or ID" },
                "workspace": { "type": "string", "description": "Workspace name or number to switch to" }
            }
        })
    }

    fn effect_class(&self, _input: &Value) -> ToolEffectClass {
        ToolEffectClass::Mutating
    }

    fn conflict_key(&self, _input: &Value) -> Option<String> {
        Some("desktop".to_owned())
    }

    async fn execute(&self, input: Value, ctx: ToolContext) -> Result<ToolOutput, ToolError> {
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }

        let title = parse_optional_focus_field(&input, "title")?;
        let class = parse_optional_focus_field(&input, "class")?;
        let address = parse_optional_focus_field(&input, "address")?;
        let workspace = parse_optional_focus_field(&input, "workspace")?;

        if title.is_none() && class.is_none() && address.is_none() && workspace.is_none() {
            return Err(ToolError::InvalidArguments(
                "provide at least one non-empty `title`, `class`, `address`, or `workspace`"
                    .to_owned(),
            ));
        }

        let target_desc = [
            workspace.as_deref().map(|w| format!("workspace:{w}")),
            address.as_deref().map(|a| format!("address:{a}")),
            class.as_deref().map(|c| format!("class:{c}")),
            title.as_deref().map(|t| format!("title:{t}")),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" ");

        if !ctx.pre_approved {
            return Err(ToolError::ApprovalRequired {
                preview: format!("computer.focus {target_desc}"),
            });
        }

        self.controller.ensure_control_active()?;
        let backend = self.controller.detect_backend()?;
        match backend {
            DisplayBackend::Wayland { has_hyprctl, .. } => {
                if has_hyprctl {
                    if let Some(ref ws) = workspace {
                        run_helper("hyprctl", &["dispatch", "workspace", ws], &ctx.cancel).await?;
                    }
                    let window_sel = if let Some(ref addr) = address {
                        if addr.starts_with("address:") {
                            Some(addr.clone())
                        } else {
                            Some(format!("address:{addr}"))
                        }
                    } else if let Some(ref cls) = class {
                        Some(format!("class:{cls}"))
                    } else {
                        title.as_ref().map(|t| format!("title:{t}"))
                    };
                    if let Some(sel) = window_sel {
                        run_helper("hyprctl", &["dispatch", "focuswindow", &sel], &ctx.cancel)
                            .await?;
                    }
                } else if let Some(ref t) = title
                    && workspace.is_none()
                    && address.is_none()
                    && class.is_none()
                    && find_on_path("wmctrl").is_some()
                {
                    run_helper("wmctrl", &["-a", t], &ctx.cancel).await?;
                } else {
                    return Err(ToolError::ExecutionFailed(
                        "Wayland window focus requires `hyprctl` on PATH".to_owned(),
                    ));
                }
            }
            DisplayBackend::X11 {
                has_xdotool,
                has_wmctrl,
            } => {
                if has_wmctrl {
                    if let Some(ref ws) = workspace {
                        run_helper("wmctrl", &["-s", ws], &ctx.cancel).await?;
                    }
                    if let Some(ref t) = title {
                        run_helper("wmctrl", &["-a", t], &ctx.cancel).await?;
                    } else if let Some(ref c) = class {
                        run_helper("wmctrl", &["-x", "-a", c], &ctx.cancel).await?;
                    } else if let Some(ref addr) = address {
                        run_helper("wmctrl", &["-i", "-a", addr], &ctx.cancel).await?;
                    }
                } else if has_xdotool {
                    if let Some(ref ws) = workspace {
                        run_helper("xdotool", &["set_desktop", ws], &ctx.cancel).await?;
                    }
                    if let Some(ref t) = title {
                        run_helper(
                            "xdotool",
                            &["search", "--name", t, "windowactivate"],
                            &ctx.cancel,
                        )
                        .await?;
                    } else if let Some(ref c) = class {
                        run_helper(
                            "xdotool",
                            &["search", "--class", c, "windowactivate"],
                            &ctx.cancel,
                        )
                        .await?;
                    } else if let Some(ref addr) = address {
                        run_helper("xdotool", &["windowactivate", addr], &ctx.cancel).await?;
                    }
                } else {
                    return Err(ToolError::ExecutionFailed(
                        "X11 window focus requires `wmctrl` or `xdotool` on PATH".to_owned(),
                    ));
                }
            }
        }

        let action = format!("focus {target_desc}");
        let artifact_uri = self
            .controller
            .refresh_and_publish(&ctx, backend, &action)
            .await;
        self.controller
            .ensure_live_stream(ctx.session_id.clone(), backend, action.clone())
            .await;

        Ok(json_output(json!({
            "backend": backend.name(),
            "target": {
                "title": title,
                "class": class,
                "address": address,
                "workspace": workspace,
            },
            "artifact_uri": artifact_uri,
        })))
    }
}

/// Non-mutating tool that draws visual guidance overlays (`ring`, `rect`,
/// `callout`, or `clear`) on the desktop guide layer without injecting input.
#[derive(Debug, Clone)]
pub struct ComputerGuideTool {
    controller: Arc<ComputerController>,
}

impl ComputerGuideTool {
    /// Creates a `computer.guide` tool backed by `controller`.
    pub fn new(controller: Arc<ComputerController>) -> Self {
        Self { controller }
    }
}

fn parse_guide_i32(input: &Value, field: &str) -> Result<i32, ToolError> {
    let raw = input
        .get(field)
        .and_then(Value::as_i64)
        .ok_or_else(|| ToolError::InvalidArguments(format!("missing integer field `{field}`")))?;
    i32::try_from(raw)
        .map_err(|_| ToolError::InvalidArguments(format!("field `{field}` out of i32 range")))
}

fn parse_guide_pos_u32(input: &Value, field: &str) -> Result<u32, ToolError> {
    let raw = input
        .get(field)
        .and_then(Value::as_u64)
        .filter(|&v| v > 0)
        .ok_or_else(|| {
            ToolError::InvalidArguments(format!("missing positive integer field `{field}`"))
        })?;
    u32::try_from(raw)
        .map_err(|_| ToolError::InvalidArguments(format!("field `{field}` out of u32 range")))
}

#[async_trait]
impl Tool for ComputerGuideTool {
    fn name(&self) -> &str {
        "computer.guide"
    }

    fn description(&self) -> &str {
        "Draw or clear non-mutating visual guidance overlays (ring, rect, callout, or clear) on the desktop guide layer without injecting mouse or keyboard input. Safe to use in Guide or DryRun mode."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["ring", "rect", "callout", "clear"],
                    "description": "Overlay action to apply"
                },
                "x": { "type": "integer", "description": "Screen X coordinate in pixels" },
                "y": { "type": "integer", "description": "Screen Y coordinate in pixels" },
                "radius": { "type": "integer", "minimum": 1, "description": "Ring radius in pixels (for `ring`)" },
                "width": { "type": "integer", "minimum": 1, "description": "Rectangle width in pixels (for `rect`)" },
                "height": { "type": "integer", "minimum": 1, "description": "Rectangle height in pixels (for `rect`)" },
                "label": { "type": "string", "description": "Optional label for `ring` or `rect`" },
                "text": { "type": "string", "description": "Callout text (for `callout`)" }
            },
            "required": ["action"]
        })
    }

    fn effect_class(&self, _input: &Value) -> ToolEffectClass {
        ToolEffectClass::PureRead
    }

    fn conflict_key(&self, _input: &Value) -> Option<String> {
        Some("desktop".to_owned())
    }

    async fn execute(&self, input: Value, ctx: ToolContext) -> Result<ToolOutput, ToolError> {
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }

        let action = input
            .get("action")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                ToolError::InvalidArguments("missing non-empty string field `action`".to_owned())
            })?
            .to_ascii_lowercase();

        let optional_label = input
            .get("label")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);

        let shape = match action.as_str() {
            "ring" => GuideOverlayShape::Ring {
                x: parse_guide_i32(&input, "x")?,
                y: parse_guide_i32(&input, "y")?,
                radius: parse_guide_pos_u32(&input, "radius")?,
                label: optional_label,
            },
            "rect" => GuideOverlayShape::Rect {
                x: parse_guide_i32(&input, "x")?,
                y: parse_guide_i32(&input, "y")?,
                width: parse_guide_pos_u32(&input, "width")?,
                height: parse_guide_pos_u32(&input, "height")?,
                label: optional_label,
            },
            "callout" => {
                let text = input
                    .get("text")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .ok_or_else(|| {
                        ToolError::InvalidArguments(
                            "missing non-empty string field `text` for `callout`".to_owned(),
                        )
                    })?;
                GuideOverlayShape::Callout {
                    x: parse_guide_i32(&input, "x")?,
                    y: parse_guide_i32(&input, "y")?,
                    text,
                }
            }
            "clear" => GuideOverlayShape::Clear,
            other => {
                return Err(ToolError::InvalidArguments(format!(
                    "invalid `computer.guide` action `{other}`; expected `ring`, `rect`, `callout`, or `clear`"
                )));
            }
        };

        let state = self.controller.apply_guide_action(shape);
        Ok(json_output(json!({
            "action": action,
            "mode": self.controller.mode(),
            "overlay_count": state.shapes.len(),
            "overlays": state.shapes,
            "updated_ms": state.updated_ms,
        })))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;
    use vikram_kernel::{CapabilityLease, KernelStore};
    use vikram_loop::{FileStampTracker, PathLockTable};

    async fn make_ctx(ws: &TempDir, pre_approved: bool) -> ToolContext {
        let store = KernelStore::open_in_memory().await.unwrap();
        let lease =
            CapabilityLease::new_root(0, u64::MAX, None, vec![ws.path().to_path_buf()], true, 2);
        ToolContext {
            session_id: "test-computer".to_owned(),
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
    async fn mutating_computer_tools_require_approval_when_not_pre_approved() {
        let ws = TempDir::new().unwrap();
        let controller = Arc::new(ComputerController::headless_for_test(None));
        let ctx = make_ctx(&ws, false).await;

        let click = ComputerClickTool::new(Arc::clone(&controller));
        let typ = ComputerTypeTool::new(Arc::clone(&controller));
        let key = ComputerKeyTool::new(Arc::clone(&controller));
        let scroll = ComputerScrollTool::new(Arc::clone(&controller));
        let focus = ComputerFocusTool::new(controller);

        assert!(matches!(
            click
                .execute(json!({ "x": 100, "y": 200, "button": "left" }), ctx.clone())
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
            key.execute(json!({ "key": "Return" }), ctx.clone())
                .await
                .unwrap_err(),
            ToolError::ApprovalRequired { .. }
        ));
        assert!(matches!(
            scroll
                .execute(json!({ "direction": "down", "clicks": 3 }), ctx.clone())
                .await
                .unwrap_err(),
            ToolError::ApprovalRequired { .. }
        ));
        assert!(matches!(
            focus
                .execute(json!({ "title": "Firefox" }), ctx)
                .await
                .unwrap_err(),
            ToolError::ApprovalRequired { .. }
        ));
    }

    #[tokio::test]
    async fn validates_invalid_button_direction_and_arguments() {
        let ws = TempDir::new().unwrap();
        let controller = Arc::new(ComputerController::headless_for_test(None));
        let ctx = make_ctx(&ws, true).await;

        let click = ComputerClickTool::new(Arc::clone(&controller));
        assert!(matches!(
            click
                .execute(json!({ "x": 10, "y": 20, "button": "side" }), ctx.clone())
                .await
                .unwrap_err(),
            ToolError::InvalidArguments(_)
        ));
        assert!(matches!(
            click
                .execute(json!({ "x": -1, "y": 20 }), ctx.clone())
                .await
                .unwrap_err(),
            ToolError::InvalidArguments(_)
        ));

        let scroll = ComputerScrollTool::new(Arc::clone(&controller));
        assert!(matches!(
            scroll
                .execute(json!({ "direction": "left" }), ctx.clone())
                .await
                .unwrap_err(),
            ToolError::InvalidArguments(_)
        ));
        assert!(matches!(
            scroll
                .execute(json!({ "direction": "up", "clicks": 0 }), ctx.clone())
                .await
                .unwrap_err(),
            ToolError::InvalidArguments(_)
        ));
        assert!(matches!(
            scroll
                .execute(json!({ "direction": "up", "clicks": 99 }), ctx.clone())
                .await
                .unwrap_err(),
            ToolError::InvalidArguments(_)
        ));

        let typ = ComputerTypeTool::new(Arc::clone(&controller));
        assert!(matches!(
            typ.execute(json!({ "text": "" }), ctx.clone())
                .await
                .unwrap_err(),
            ToolError::InvalidArguments(_)
        ));

        let key = ComputerKeyTool::new(controller);
        assert!(matches!(
            key.execute(json!({ "key": "-rf" }), ctx).await.unwrap_err(),
            ToolError::InvalidArguments(_)
        ));
    }

    #[tokio::test]
    async fn headless_environment_returns_clean_error_without_panicking() {
        assert!(matches!(
            detect_display_backend_from(None, None, |_| false),
            Err(ToolError::ExecutionFailed(_))
        ));
        assert_eq!(
            detect_display_backend_from(Some("wayland-1"), None, |bin| bin == "hyprctl").unwrap(),
            DisplayBackend::Wayland {
                has_hyprctl: true,
                has_wtype: false,
                has_ydotool: false,
            }
        );
        assert_eq!(
            detect_display_backend_from(None, Some(":0"), |bin| bin == "xdotool").unwrap(),
            DisplayBackend::X11 {
                has_xdotool: true,
                has_wmctrl: false,
            }
        );

        let ws = TempDir::new().unwrap();
        let controller = Arc::new(ComputerController::headless_for_test(None));
        let ctx = make_ctx(&ws, true).await;

        let screenshot = ComputerScreenshotTool::new(Arc::clone(&controller));
        let windows = ComputerWindowsTool::new(Arc::clone(&controller));
        let click = ComputerClickTool::new(controller);

        assert!(matches!(
            screenshot
                .execute(json!({}), ctx.clone())
                .await
                .unwrap_err(),
            ToolError::ExecutionFailed(_)
        ));
        assert!(matches!(
            windows.execute(json!({}), ctx.clone()).await.unwrap_err(),
            ToolError::ExecutionFailed(_)
        ));
        assert!(matches!(
            click
                .execute(json!({ "x": 10, "y": 10 }), ctx)
                .await
                .unwrap_err(),
            ToolError::ExecutionFailed(_)
        ));
    }

    #[test]
    fn discover_hyprland_signature_in_prefers_env_and_picks_newest_socket_dir() {
        assert_eq!(
            discover_hyprland_signature_in(Some("  sig-from-env  "), None),
            Some("sig-from-env".to_owned())
        );

        let tmp = TempDir::new().unwrap();
        let hypr_dir = tmp.path().join("hypr");
        std::fs::create_dir_all(hypr_dir.join("no-socket")).unwrap();

        let older = hypr_dir.join("older-instance");
        std::fs::create_dir_all(&older).unwrap();
        std::fs::write(older.join(".socket.sock"), b"").unwrap();

        std::thread::sleep(Duration::from_millis(25));

        let newer = hypr_dir.join("newer-instance");
        std::fs::create_dir_all(&newer).unwrap();
        std::fs::write(newer.join(".socket.sock"), b"").unwrap();

        assert_eq!(
            discover_hyprland_signature_in(Some("   "), Some(tmp.path())),
            Some("newer-instance".to_owned())
        );
        assert_eq!(discover_hyprland_signature_in(None, None), None);
    }

    #[test]
    fn parse_wtype_key_args_handles_single_keys_aliases_and_modifiers() {
        assert_eq!(parse_wtype_key_args("Return"), vec!["-k", "Return"]);
        assert_eq!(parse_wtype_key_args("enter"), vec!["-k", "Return"]);
        assert_eq!(parse_wtype_key_args("esc"), vec!["-k", "Escape"]);
        assert_eq!(parse_wtype_key_args("tab"), vec!["-k", "Tab"]);
        assert_eq!(parse_wtype_key_args("space"), vec!["-k", "space"]);
        assert_eq!(parse_wtype_key_args("backspace"), vec!["-k", "BackSpace"]);
        assert_eq!(parse_wtype_key_args("f12"), vec!["-k", "F12"]);
        assert_eq!(parse_wtype_key_args("super"), vec!["-k", "Super_L"]);
        assert_eq!(
            parse_wtype_key_args("ctrl+l"),
            vec!["-M", "ctrl", "-k", "l", "-m", "ctrl"]
        );
        assert_eq!(
            parse_wtype_key_args("ctrl+shift+t"),
            vec![
                "-M", "ctrl", "-M", "shift", "-k", "t", "-m", "shift", "-m", "ctrl"
            ]
        );
        assert_eq!(
            parse_wtype_key_args("super+1"),
            vec!["-M", "logo", "-k", "1", "-m", "logo"]
        );
        assert_eq!(
            parse_wtype_key_args("alt+tab"),
            vec!["-M", "alt", "-k", "Tab", "-m", "alt"]
        );
    }

    #[test]
    fn parse_hypr_shortcut_extracts_wm_combos_and_skips_app_keys() {
        assert_eq!(
            parse_hypr_shortcut("super+1"),
            Some(("SUPER".to_owned(), "1".to_owned()))
        );
        assert_eq!(
            parse_hypr_shortcut("logo+shift+enter"),
            Some(("SUPER SHIFT".to_owned(), "Return".to_owned()))
        );
        assert_eq!(
            parse_hypr_shortcut("alt+tab"),
            Some(("ALT".to_owned(), "Tab".to_owned()))
        );
        assert_eq!(parse_hypr_shortcut("ctrl+l"), None);
        assert_eq!(parse_hypr_shortcut("ctrl+shift+t"), None);
        assert_eq!(parse_hypr_shortcut("Return"), None);
        assert_eq!(parse_hypr_shortcut("super"), None);
    }

    #[tokio::test]
    async fn computer_focus_validates_fields_rejects_flags_and_checks_approval() {
        let ws = TempDir::new().unwrap();
        let controller = Arc::new(ComputerController::headless_for_test(None));
        let focus = ComputerFocusTool::new(controller);

        assert_eq!(focus.name(), "computer.focus");
        assert_eq!(focus.effect_class(&json!({})), ToolEffectClass::Mutating);
        assert_eq!(focus.conflict_key(&json!({})).as_deref(), Some("desktop"));

        let ctx_approved = make_ctx(&ws, true).await;
        assert!(matches!(
            focus
                .execute(json!({}), ctx_approved.clone())
                .await
                .unwrap_err(),
            ToolError::InvalidArguments(_)
        ));
        assert!(matches!(
            focus
                .execute(json!({ "title": "   " }), ctx_approved.clone())
                .await
                .unwrap_err(),
            ToolError::InvalidArguments(_)
        ));
        assert!(matches!(
            focus
                .execute(json!({ "title": "-flag" }), ctx_approved.clone())
                .await
                .unwrap_err(),
            ToolError::InvalidArguments(_)
        ));
        assert!(matches!(
            focus
                .execute(json!({ "workspace": "--exec" }), ctx_approved.clone())
                .await
                .unwrap_err(),
            ToolError::InvalidArguments(_)
        ));
        assert!(matches!(
            focus
                .execute(json!({ "class": 123 }), ctx_approved.clone())
                .await
                .unwrap_err(),
            ToolError::InvalidArguments(_)
        ));
        assert!(matches!(
            focus
                .execute(json!({ "workspace": "2" }), ctx_approved)
                .await
                .unwrap_err(),
            ToolError::ExecutionFailed(_)
        ));

        let ctx_unapproved = make_ctx(&ws, false).await;
        assert!(matches!(
            focus
                .execute(json!({ "class": "kitty" }), ctx_unapproved)
                .await
                .unwrap_err(),
            ToolError::ApprovalRequired { .. }
        ));
    }

    #[tokio::test]
    async fn desktop_live_stream_noops_without_bus_and_cleans_up_state() {
        assert!(!is_desktop_idle_expired(
            1_000,
            1_000 + DESKTOP_STREAM_IDLE_SECS * 1000,
            DESKTOP_STREAM_IDLE_SECS
        ));
        assert!(is_desktop_idle_expired(
            1_000,
            1_000 + DESKTOP_STREAM_IDLE_SECS * 1000 + 1,
            DESKTOP_STREAM_IDLE_SECS
        ));
        assert!(!is_desktop_idle_expired(
            5_000,
            3_000,
            DESKTOP_STREAM_IDLE_SECS
        ));

        let controller = ComputerController::headless_for_test(None);
        assert!(!controller.stream_is_active().await);

        let wayland = DisplayBackend::Wayland {
            has_hyprctl: false,
            has_wtype: false,
            has_ydotool: false,
        };
        controller
            .ensure_live_stream(
                "ses-desktop".to_owned(),
                wayland,
                "click left (10, 20)".to_owned(),
            )
            .await;
        assert!(controller.last_activity.load(Ordering::Relaxed) > 0);
        assert_eq!(
            controller.current_action.lock().unwrap().as_str(),
            "click left (10, 20)"
        );
        assert!(!controller.stream_is_active().await);

        // stop_live_stream is a clean no-op when inactive.
        controller.stop_live_stream().await;
        assert!(!controller.stream_is_active().await);

        // Verify stop_live_stream and Drop cancellation without spawning real display binaries.
        let cancel = CancellationToken::new();
        let task_cancel = cancel.clone();
        let task = tokio::spawn(async move {
            task_cancel.cancelled().await;
        });
        {
            let mut guard = controller.stream.lock().await;
            *guard = Some(DesktopStreamHandle {
                id: Uuid::new_v4(),
                cancel: cancel.clone(),
                task,
                session_id: "ses-desktop".to_owned(),
            });
        }
        assert!(controller.stream_is_active().await);

        let cloned = controller.clone();
        drop(cloned);
        assert!(!cancel.is_cancelled());
        assert!(controller.stream_is_active().await);

        controller.stop_live_stream().await;
        assert!(cancel.is_cancelled());
        assert!(!controller.stream_is_active().await);

        // Dropping the last controller cancels any active handle via DesktopStreamHandle::drop.
        let cancel2 = CancellationToken::new();
        let task_cancel2 = cancel2.clone();
        let task2 = tokio::spawn(async move {
            task_cancel2.cancelled().await;
        });
        {
            let mut guard = controller.stream.lock().await;
            *guard = Some(DesktopStreamHandle {
                id: Uuid::new_v4(),
                cancel: cancel2.clone(),
                task: task2,
                session_id: "ses-desktop".to_owned(),
            });
        }
        drop(controller);
        assert!(cancel2.is_cancelled());
    }

    #[test]
    fn layer0_reflex_blocks_credential_and_auth_windows() {
        let sensitive = [
            "1password",
            "bitwarden",
            "keepassxc",
            "pinentry",
            "polkit",
            "gnome-keyring",
            "gpg-agent",
            "ssh-askpass",
        ];

        for app in sensitive {
            for action in ["click", "type", "key", "scroll"] {
                let by_class = evaluate_desktop_reflex(Some(app), Some("Main"), action, None);
                assert!(
                    by_class.is_err(),
                    "expected `{action}` to be blocked for class `{app}`"
                );

                let upper = app.to_ascii_uppercase();
                let by_title = evaluate_desktop_reflex(
                    Some("dialog"),
                    Some(&format!("Unlock {upper}")),
                    action,
                    None,
                );
                assert!(
                    by_title.is_err(),
                    "expected `{action}` to be blocked for title containing `{upper}`"
                );
            }
        }
    }

    #[test]
    fn layer0_reflex_blocks_dangerous_global_key_chords() {
        let blocked = [
            "ctrl+alt+delete",
            "Ctrl+Alt+Delete",
            "alt+ctrl+del",
            "ctrl+alt+backspace",
            "super+shift+q",
            "Super+Shift+Q",
            "super+m",
            "SUPER+M",
        ];

        for chord in blocked {
            let res = evaluate_desktop_reflex(Some("chromium"), Some("Docs"), "key", Some(chord));
            assert!(res.is_err(), "expected key chord `{chord}` to be blocked");
        }
    }

    #[test]
    fn layer0_reflex_blocks_terminals() {
        for (class, title) in [
            ("foot", "himanshu@arch:~"),
            ("kitty", "Terminal"),
            ("Alacritty", "Terminal"),
        ] {
            for action in ["click", "type", "key", "scroll"] {
                let res = evaluate_desktop_reflex(Some(class), Some(title), action, None);
                assert!(
                    res.is_err(),
                    "expected `{action}` on terminal `{class}` to be blocked"
                );
            }
        }
    }

    #[test]
    fn layer0_reflex_allows_normal_windows_and_safe_keys() {
        for (class, title) in [
            ("chromium", "Vikram Docs - Chromium"),
            ("code", "computer.rs - Visual Studio Code"),
        ] {
            for action in ["click", "type", "scroll"] {
                assert!(
                    evaluate_desktop_reflex(Some(class), Some(title), action, None).is_ok(),
                    "expected `{action}` on `{class}` to be allowed"
                );
            }
            for safe_key in ["Return", "ctrl+l", "Escape", "ctrl+c"] {
                assert!(
                    evaluate_desktop_reflex(Some(class), Some(title), "key", Some(safe_key))
                        .is_ok(),
                    "expected key `{safe_key}` on `{class}` to be allowed"
                );
            }
        }

        // Unknown/headless active window allows safe keys.
        assert!(evaluate_desktop_reflex(None, None, "key", Some("Return")).is_ok());
        // Unknown/headless active window still blocks dangerous global key chords.
        assert!(evaluate_desktop_reflex(None, None, "key", Some("ctrl+alt+delete")).is_err());
    }

    #[tokio::test]
    async fn probe_active_window_returns_none_gracefully_without_hyprctl() {
        let controller = ComputerController::headless_for_test(None);
        let x11 = DisplayBackend::X11 {
            has_xdotool: false,
            has_wmctrl: false,
        };
        assert_eq!(controller.probe_active_window(x11).await, (None, None));

        let wayland_no_hypr = DisplayBackend::Wayland {
            has_hyprctl: false,
            has_wtype: false,
            has_ydotool: false,
        };
        assert_eq!(
            controller.probe_active_window(wayland_no_hypr).await,
            (None, None)
        );
    }

    #[test]
    fn grim_args_helpers_include_uncompressed_level_zero() {
        let stdout_args = grim_stdout_args();
        assert!(
            stdout_args.windows(2).any(|pair| pair == ["-l", "0"]),
            "expected `-l 0` in grim stdout args: {stdout_args:?}"
        );

        let file_args = grim_file_args("/tmp/shot.png");
        assert!(
            file_args.windows(2).any(|pair| pair == ["-l", "0"]),
            "expected `-l 0` in grim file args: {file_args:?}"
        );
        assert_eq!(file_args.last().copied(), Some("/tmp/shot.png"));
    }

    #[test]
    fn take_control_guard_pauses_on_unexpected_jump_and_clears_on_resume() {
        let guard = TakeControlGuard::new();
        assert!(!guard.is_paused());

        // Initial cursor observation sets baseline without pausing.
        assert!(!guard.observe_cursor_delta((100, 100), false, 48));
        assert!(!guard.is_paused());

        // Small human jitter within threshold does not pause.
        assert!(!guard.observe_cursor_delta((120, 130), false, 48));
        assert!(!guard.is_paused());

        // Large jump driven by an active agent click does not pause.
        assert!(!guard.observe_cursor_delta((800, 600), true, 48));
        assert!(!guard.is_paused());

        // Unexpected human pointer jump > threshold pauses autonomous control.
        assert!(guard.observe_cursor_delta((950, 600), false, 48));
        assert!(guard.is_paused());
        assert_eq!(guard.last_preempt_reason().as_deref(), Some("pointer_jump"));

        // Resume clears paused state and resets baseline so new position is accepted.
        guard.resume_control();
        assert!(!guard.is_paused());
        assert_eq!(guard.last_preempt_reason(), None);
        assert!(!guard.observe_cursor_delta((10, 10), false, 48));
        assert!(!guard.is_paused());
    }

    #[test]
    fn take_control_guard_pauses_on_manual_and_esc_preemption() {
        let guard = TakeControlGuard::new();
        assert!(!guard.is_paused());
        assert_eq!(guard.last_preempt_reason(), None);

        // Non-Esc key does not preempt.
        assert!(!guard.observe_key_preempt("Return"));
        assert!(!guard.is_paused());
        assert_eq!(guard.last_preempt_reason(), None);

        // Esc key preempts and pauses.
        assert!(guard.observe_key_preempt("Esc"));
        assert!(guard.is_paused());
        assert_eq!(
            guard.last_preempt_reason().as_deref(),
            Some("esc_or_manual")
        );

        guard.resume_control();
        assert!(!guard.is_paused());
        assert_eq!(guard.last_preempt_reason(), None);

        // Manual trigger also pauses until resumed.
        guard.trigger_take_control();
        assert!(guard.is_paused());
        assert_eq!(
            guard.last_preempt_reason().as_deref(),
            Some("esc_or_manual")
        );

        guard.resume_control();
        assert!(!guard.is_paused());
        assert_eq!(guard.last_preempt_reason(), None);
    }

    #[test]
    fn calm_click_guard_tracks_pre_click_settle_window() {
        assert_eq!(DEFAULT_CALM_PRE_CLICK_MS, 300);

        let guard = CalmClickGuard::default();
        assert!(guard.is_calm(1_000));
        assert_eq!(guard.remaining_calm_ms(1_000), 0);

        guard.record_pointer_activity(1_000);
        assert!(!guard.is_calm(1_000));
        assert_eq!(guard.remaining_calm_ms(1_000), 300);

        assert!(!guard.is_calm(1_250));
        assert_eq!(guard.remaining_calm_ms(1_250), 50);

        assert!(guard.is_calm(1_300));
        assert_eq!(guard.remaining_calm_ms(1_300), 0);

        let controller = ComputerController::headless_for_test(None);
        assert!(controller.calm_guard().is_calm(500));
        controller.calm_guard().record_pointer_activity(500);
        assert!(!controller.calm_guard().is_calm(600));
        assert_eq!(controller.calm_guard().remaining_calm_ms(600), 200);
        assert!(controller.calm_guard().is_calm(800));
    }

    #[test]
    fn computer_controller_blocks_mutating_tools_when_take_control_paused() {
        let controller = ComputerController::headless_for_test(None);
        assert!(controller.ensure_control_active().is_ok());

        controller.trigger_take_control();
        assert!(controller.is_control_paused());

        let err = controller.ensure_control_active().unwrap_err();
        assert!(
            matches!(err, ToolError::ExecutionFailed(ref msg) if msg.contains("TakeControlGuard")),
            "expected TakeControlGuard pause error, got: {err:?}"
        );

        controller.resume_control();
        assert!(!controller.is_control_paused());
        assert!(controller.ensure_control_active().is_ok());
    }

    #[test]
    fn change_gate_downsamples_and_gates_unchanged_frames_until_heartbeat() {
        // Invalid dimensions or mismatched lengths return an empty buffer.
        assert!(downsample_rgba_to_luma_96x60(&[0u8; 16], 0, 2).is_empty());
        assert!(downsample_rgba_to_luma_96x60(&[0u8; 16], 2, 0).is_empty());
        assert!(downsample_rgba_to_luma_96x60(&[0u8; 12], 2, 2).is_empty());

        // Uniform 192x120 solid gray frame downsamples to 96x60 (5760 bytes).
        let rgba_dark = vec![30u8; 192 * 120 * 4];
        let luma_dark = downsample_rgba_to_luma_96x60(&rgba_dark, 192, 120);
        assert_eq!(luma_dark.len(), 96 * 60);
        assert_eq!(diff_score_luma(None, &luma_dark), 255.0);
        assert_eq!(diff_score_luma(Some(&[1, 2]), &luma_dark), 255.0);

        let mut gate = ChangeGate::new(2.0, 2000);

        // First frame is always kept and marked changed.
        let v1 = gate.check(&luma_dark, 1000);
        assert!(v1.keep);
        assert!(v1.changed);
        assert_eq!(v1.score, 255.0);

        // Identical frame within heartbeat is skipped.
        let v2 = gate.check(&luma_dark, 1500);
        assert!(!v2.keep);
        assert!(!v2.changed);
        assert_eq!(v2.score, 0.0);

        // Identical frame at heartbeat boundary (1000 + 2000 = 3000) is kept as heartbeat.
        let v3 = gate.check(&luma_dark, 3000);
        assert!(v3.keep);
        assert!(!v3.changed);
        assert_eq!(v3.score, 0.0);

        // Visually changed frame is kept immediately even within heartbeat.
        let rgba_bright = vec![220u8; 192 * 120 * 4];
        let luma_bright = downsample_rgba_to_luma_96x60(&rgba_bright, 192, 120);
        let v4 = gate.check(&luma_bright, 3250);
        assert!(v4.keep);
        assert!(v4.changed);
        assert!(v4.score >= 2.0);
    }

    #[tokio::test]
    async fn computer_control_mode_defaults_to_drive_and_enforces_readonly_safety() {
        let controller = Arc::new(ComputerController::headless_for_test(None));
        assert_eq!(controller.mode(), ComputerControlMode::Drive);
        assert!(controller.ensure_control_active().is_ok());

        let ws = TempDir::new().unwrap();
        let ctx = make_ctx(&ws, true).await;
        let click = ComputerClickTool::new(Arc::clone(&controller));
        let focus = ComputerFocusTool::new(Arc::clone(&controller));

        // Guide mode blocks mutating tools before spawning any display helper.
        controller.set_mode(ComputerControlMode::Guide);
        assert_eq!(controller.mode(), ComputerControlMode::Guide);
        let click_err = click
            .execute(json!({ "x": 10, "y": 20 }), ctx.clone())
            .await
            .unwrap_err();
        assert!(
            matches!(click_err, ToolError::ExecutionFailed(ref msg) if msg.contains("guide")),
            "expected guide mode error, got: {click_err:?}"
        );

        // DryRun mode also blocks mutating tools.
        controller.set_mode(ComputerControlMode::DryRun);
        assert_eq!(controller.mode(), ComputerControlMode::DryRun);
        let focus_err = focus
            .execute(json!({ "title": "Terminal" }), ctx)
            .await
            .unwrap_err();
        assert!(
            matches!(focus_err, ToolError::ExecutionFailed(ref msg) if msg.contains("dry_run")),
            "expected dry_run mode error, got: {focus_err:?}"
        );

        // Background and Drive modes allow mutating control checks to pass.
        controller.set_mode(ComputerControlMode::Background);
        assert!(controller.ensure_control_active().is_ok());
        controller.set_mode(ComputerControlMode::Drive);
        assert!(controller.ensure_control_active().is_ok());
    }

    #[tokio::test]
    async fn computer_guide_tool_applies_and_clears_overlays_as_read_only() {
        let controller = Arc::new(ComputerController::headless_for_test(None));
        controller.set_mode(ComputerControlMode::Guide);

        let guide = ComputerGuideTool::new(Arc::clone(&controller));
        assert_eq!(guide.name(), "computer.guide");
        assert_eq!(guide.effect_class(&json!({})), ToolEffectClass::PureRead);

        let ws = TempDir::new().unwrap();
        let ctx = make_ctx(&ws, false).await;

        let res1 = guide
            .execute(
                json!({ "action": "ring", "x": 100, "y": 200, "radius": 24, "label": "Click here" }),
                ctx.clone(),
            )
            .await
            .unwrap();
        let v1: Value = serde_json::from_str(&res1.text).unwrap();
        assert_eq!(v1["overlay_count"], 1);
        assert_eq!(v1["mode"], "guide");

        guide
            .execute(
                json!({ "action": "rect", "x": 10, "y": 20, "width": 300, "height": 120 }),
                ctx.clone(),
            )
            .await
            .unwrap();
        guide
            .execute(
                json!({ "action": "callout", "x": 400, "y": 50, "text": "Target window" }),
                ctx.clone(),
            )
            .await
            .unwrap();

        let snapshot = controller.guide_overlays();
        assert_eq!(snapshot.shapes.len(), 3);
        assert_eq!(
            snapshot.shapes[0],
            GuideOverlayShape::Ring {
                x: 100,
                y: 200,
                radius: 24,
                label: Some("Click here".to_owned()),
            }
        );

        let cleared = guide
            .execute(json!({ "action": "clear" }), ctx)
            .await
            .unwrap();
        let v_clear: Value = serde_json::from_str(&cleared.text).unwrap();
        assert_eq!(v_clear["overlay_count"], 0);
        assert!(controller.guide_overlays().shapes.is_empty());
    }
}
