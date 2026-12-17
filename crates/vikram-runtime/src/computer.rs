//! Desktop "computer use" on Linux, driven through the standard X11/Wayland helper programs.
//!
//! There is no window-server protocol in this crate: the tools shell out to the same small
//! command-line helpers a person would use — `xdotool` for input, `scrot`/`import`/`grim` for
//! screenshots and `wmctrl` for the window list. Everything degrades explicitly: a missing helper
//! produces an error naming the package to install, never a silent no-op, and no helper is
//! installed by us.
//!
//! Two properties are deliberate:
//!
//! * **No shell.** Every helper is spawned with an argv vector, so a title, a path or a chunk of
//!   text cannot turn into a second command. `computer.type --clearmodifiers -- {text}` is one
//!   argument, whatever the text contains.
//! * **Bounded.** Every helper invocation is killed after [`TIMEOUT_SECS`] seconds, because a
//!   window manager that is wedged must not wedge the turn that asked for a click.
//!
//! Text can be read back out of an image, but that is the whole of the "understanding" here:
//! [`ocr`] runs `tesseract` over a file and [`ocr_screen`] screenshots first, so the model can read
//! what is on screen instead of guessing from window titles. [`look`] goes one step further through
//! the Cactus Mirage vision engine, which returns text, coarse regions and object boxes. Those boxes
//! are approximate, they use a 0–1000 scale, and Mirage invents photographic detail on flat
//! interfaces: it is an OCR and coarse-region sensor, not a UI element classifier. Nothing here
//! exposes a widget tree or a reliable clickable rectangle, so the model still has to work out
//! where things are and say what to click.
//!
//! X11 support is complete; Wayland is partial by construction, because a Wayland compositor does
//! not let an ordinary client inject input. Screenshots fall back to `grim`, and input prefers
//! `ydotool` — which injects through the kernel's `uinput` and therefore reaches native Wayland
//! clients — when the session is Wayland and `ydotool` is installed. `xdotool` only reaches
//! XWayland clients, and it is still the only way to send a wheel click or an `xdotool`-style key
//! combination. [`status`] says all of this on a Wayland session instead of pretending.

use serde_json::{Value, json};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Output, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use vikram_cactus::{
    Availability, Cactus, CactusError, ModelKind, models_root, resolve_model, weights_env,
};
use vikram_contracts::{ActionKind, PermissionRequest, SideEffect, Trust, VikramError};

use crate::tools::{
    Tool, ToolContext, ToolOutput, ToolRegistry, ToolSpec, arg_i64, arg_str, canonical_resource,
};

/// Wall-clock limit for a single helper invocation.
pub const TIMEOUT_SECS: u64 = 10;

/// OCR is not an input event: `tesseract` may load a language model and work over a full-screen
/// image, so it gets its own, longer budget instead of [`TIMEOUT_SECS`].
pub const OCR_TIMEOUT_SECS: u64 = 30;

/// The thread count the Mirage engine is given, matching the voice engine's measured default: six
/// of the eight threads, leaving two for the interface.
const LOOK_THREADS: usize = 6;

/// The longest edge a frame keeps after the GPU pre-shrink: a 4K capture is folded to 1080p on
/// the iGPU before the CPU engine sees it. A frame already inside this bound goes to Mirage
/// unchanged — the box filter costs more than the model saves below it.
const GPU_DESCRIBE_MAX_EDGE: u32 = 1920;

/// Below a full HD frame's worth of pixels the GPU round trip is not worth it even when the long
/// edge is large (a panoramic strip, for instance).
const GPU_DESCRIBE_MIN_PIXELS: u64 = 1920 * 1080;

/// The largest integer downscale factor tried: past this a frame is shrunk beyond what Mirage's
/// coarse regions can use, and a dimension that shares no factor with it is left alone.
const GPU_DESCRIBE_MAX_SCALE: u32 = 8;

/// The smallest side a shrunk frame may keep: under this the model reads noise, not a screen.
const GPU_DESCRIBE_MIN_SIDE: u32 = 320;

/// Longer than this and `xdotool type` is measured in minutes rather than seconds.
const MAX_TYPED_CHARS: usize = 10_000;
/// Clipboard payloads are bounded too: `wl-copy`/`xclip` read all of stdin, and an unbounded paste
/// would let one tool call stall the helper pipe.
const MAX_CLIPBOARD_CHARS: usize = 100_000;
/// Upper bound on what one helper may write to stdout/stderr. Larger output is truncated rather
/// than allowed to grow the runtime's memory.
const MAX_HELPER_OUTPUT: u64 = 8 * 1024 * 1024;

/// The helper programs this module can drive. Probed in this order for the status report.
///
/// `tesseract` (OCR) and `ydotool` (Wayland-friendly input) are optional in the same way as the
/// rest: nothing here installs them, and a missing one is reported as an install hint.
///
/// The install commands reported for these helpers are platform-aware: `apt` on Linux, `brew` on
/// macOS, and `choco`/`scoop` (or manual installation) on Windows. See [`install_hint`].
pub const HELPERS: [&str; 11] = [
    "xdotool",
    "scrot",
    "import",
    "grim",
    "wmctrl",
    "tesseract",
    "ydotool",
    "wl-paste",
    "wl-copy",
    "xclip",
    "notify-send",
];

/// The command (or instructions) for installing a helper on the current target platform.
///
/// Returns a short, copy-pasteable hint. The package manager is chosen from `target_os`: `apt` on
/// Linux, `brew` on macOS, and `choco`/`scoop` (or "install manually" where no package exists) on
/// Windows. Unknown helpers get a generic PATH hint on every platform.
pub fn install_hint(name: &str) -> &'static str {
    if cfg!(target_os = "android") {
        return match name {
            "tesseract" => "pkg install tesseract",
            _ => "pkg install <name>",
        };
    }
    if cfg!(target_os = "macos") {
        return match name {
            "xdotool" => "brew install xdotool",
            "scrot" => "brew install scrot",
            "import" => "brew install imagemagick",
            "grim" => "brew install grim",
            "wmctrl" => "brew install wmctrl",
            "tesseract" => "brew install tesseract",
            "ydotool" => "brew install ydotool",
            "wl-paste" | "wl-copy" => "brew install wl-clipboard",
            "notify-send" => "install manually (macOS has no notify-send)",
            _ => "install it and keep it on PATH",
        };
    }
    if cfg!(target_os = "windows") {
        return match name {
            "import" => {
                "choco install imagemagick (or scoop install imagemagick), or install manually"
            }
            "tesseract" => {
                "choco install tesseract (or scoop install tesseract), or install manually"
            }
            "xdotool" | "scrot" | "grim" | "wmctrl" | "ydotool" | "xclip" | "wl-paste"
            | "wl-copy" | "notify-send" => "install manually",
            _ => "install it and keep it on PATH",
        };
    }
    // Linux (and other Unix targets): the apt-based hints this module has always used.
    match name {
        "xdotool" => "apt install xdotool",
        "scrot" => "apt install scrot",
        "import" => "apt install imagemagick",
        "grim" => "apt install grim",
        "wmctrl" => "apt install wmctrl",
        "tesseract" => "apt install tesseract-ocr",
        "ydotool" => "apt install ydotool",
        "wl-paste" | "wl-copy" => "apt install wl-clipboard",
        "xclip" => "apt install xclip",
        "notify-send" => "apt install libnotify-bin",
        _ => "install it and keep it on PATH",
    }
}

/// The message a caller sees when a helper is not installed. Names the fix, not just the symptom.
pub fn missing_tool_message(name: &str) -> String {
    format!("{name} not found; install it: {}", install_hint(name))
}

/// Resolve an executable by name on `PATH`. Only regular, executable files count, so a stale
/// directory entry cannot masquerade as an installed tool.
pub fn which(name: &str) -> Option<PathBuf> {
    if name.trim().is_empty() {
        return None;
    }
    let path = std::env::var_os("PATH")?;
    let candidates: Vec<String> = if cfg!(windows) && !name.contains('.') {
        let exts = std::env::var("PATHEXT").unwrap_or_else(|_| ".EXE;.CMD;.BAT;.COM".to_owned());
        std::iter::once(name.to_owned())
            .chain(
                exts.split(';')
                    .filter(|e| !e.is_empty())
                    .map(|e| format!("{name}{e}")),
            )
            .collect()
    } else {
        vec![name.to_owned()]
    };
    std::env::split_paths(&path)
        .filter(|dir| !dir.as_os_str().is_empty())
        .flat_map(|dir| candidates.iter().map(move |c| dir.join(c)))
        .find(|candidate| is_executable(candidate))
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    match std::fs::metadata(path) {
        Ok(meta) => meta.is_file() && meta.permissions().mode() & 0o111 != 0,
        Err(_) => false,
    }
}

#[cfg(not(unix))]
fn is_executable(path: &Path) -> bool {
    path.is_file()
}

/// Resolve a helper or explain how to install it.
pub fn require_tool(name: &str) -> Result<PathBuf, String> {
    which(name).ok_or_else(|| missing_tool_message(name))
}

/// The helpers that are actually installed, in [`HELPERS`] order.
pub fn available() -> Vec<&'static str> {
    HELPERS
        .into_iter()
        .filter(|helper| which(helper).is_some())
        .collect()
}

/// The first screenshot helper that is installed, if any.
///
/// The order follows the session. On Wayland only `grim` can see the whole compositor, so the X11
/// helpers are a fallback there (they capture XWayland clients at best); on X11 `scrot` is the
/// lightest option, then ImageMagick's `import`.
fn screenshot_helper() -> Option<&'static str> {
    let order: [&'static str; 3] = if session_kind() == "wayland" {
        ["grim", "scrot", "import"]
    } else {
        ["scrot", "import", "grim"]
    };
    order.into_iter().find(|helper| which(helper).is_some())
}

/// The first window-listing helper that is installed, if any.
fn window_helper() -> Option<&'static str> {
    ["wmctrl", "xdotool"]
        .into_iter()
        .find(|helper| which(helper).is_some())
}

/// The first clipboard-reading helper that is installed, if any.
///
/// On Wayland `wl-paste` is the native path; `xclip` only sees the XWayland clipboard, so it is a
/// fallback there. On X11 the order is reversed.
fn clipboard_read_helper() -> Option<&'static str> {
    let order: [&'static str; 2] = if session_kind() == "wayland" {
        ["wl-paste", "xclip"]
    } else {
        ["xclip", "wl-paste"]
    };
    order.into_iter().find(|helper| which(helper).is_some())
}

/// The first clipboard-writing helper that is installed, if any. Same session preference as
/// [`clipboard_read_helper`], with `wl-copy` standing in for `wl-paste`.
fn clipboard_write_helper() -> Option<&'static str> {
    let order: [&'static str; 2] = if session_kind() == "wayland" {
        ["wl-copy", "xclip"]
    } else {
        ["xclip", "wl-copy"]
    };
    order.into_iter().find(|helper| which(helper).is_some())
}

fn no_clipboard_helper(tool: &str) -> String {
    format!(
        "no clipboard helper found; install one: {} or {}",
        install_hint(tool),
        install_hint("xclip")
    )
}

/// Which display protocol this process can talk to, as far as the environment admits.
///
/// `XDG_SESSION_TYPE` is authoritative when a session manager set it; otherwise the presence of a
/// socket variable decides. Both being set means XWayland, which counts as Wayland here because
/// that is what the *compositor* is and therefore what screenshots and input must cope with.
fn session_kind() -> &'static str {
    match std::env::var("XDG_SESSION_TYPE")
        .as_deref()
        .map(str::trim)
        .unwrap_or_default()
    {
        "wayland" => return "wayland",
        "x11" => return "x11",
        _ => {}
    }
    if std::env::var_os("WAYLAND_DISPLAY").is_some() {
        "wayland"
    } else if std::env::var_os("DISPLAY").is_some() {
        "x11"
    } else {
        "headless (neither DISPLAY nor WAYLAND_DISPLAY is set)"
    }
}

/// Whether synthetic input should go through `ydotool` rather than `xdotool`.
///
/// Only on a Wayland session, and only when `ydotool` is installed: on X11 `xdotool` is strictly
/// more capable (`ydotool` has no wheel and no `ctrl+l`-style key syntax), so it stays the default.
fn prefer_ydotool() -> bool {
    session_kind() == "wayland" && which("ydotool").is_some()
}

/// Whether `combo` already reads as `ydotool` syntax (`KEY_LEFTCTRL+KEY_L`), which is the only form
/// `ydotool key` understands.
///
/// An `xdotool` combination such as `ctrl+l` is deliberately *not* translated: the mapping from
/// keysym names to evdev key names is large and lossy, and a wrong guess sends the wrong keys.
fn looks_like_ydotool_combo(combo: &str) -> bool {
    let combo = combo.trim();
    if combo.is_empty() || combo.starts_with('-') || combo.ends_with('+') {
        return false;
    }
    combo.split('+').all(|part| {
        let part = part.trim();
        match part.get(..4) {
            Some(prefix) if prefix.eq_ignore_ascii_case("KEY_") => part.len() > 4,
            _ => false,
        }
    })
}

/// Run one helper and collect its raw output, killing it after `timeout`.
///
/// `input`, when present, is written to the child's stdin on a detached thread before the wait
/// loop, so a helper that reads all of stdin (`wl-copy`, `xclip -i`) gets its payload without a
/// wedged child being able to block the write past the deadline. stdin is always closed
/// afterwards, which is what tells those helpers the payload is complete.
fn run_raw(
    program: &str,
    args: &[&str],
    cwd: Option<&Path>,
    timeout: Duration,
    input: Option<&[u8]>,
) -> Result<Output, String> {
    vikram_sandbox::session_sockets_needed(
        "desktop automation needs host x11 or wayland session sockets",
    );
    let mut command = Command::new(program);
    command
        .args(args)
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(dir) = cwd {
        command.current_dir(dir);
    }

    let mut child = command.spawn().map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            missing_tool_message(program)
        } else {
            format!("cannot run `{program}`: {e}")
        }
    })?;

    if let Some(data) = input
        && let Some(mut stdin) = child.stdin.take()
    {
        let data = data.to_vec();
        std::thread::spawn(move || {
            let _ = stdin.write_all(&data);
            // `stdin` drops here, closing the pipe: helpers like `wl-copy` finish on EOF.
        });
    }

    fn spawn_pipe_reader<R: Read + Send + 'static>(
        pipe: Option<R>,
    ) -> std::sync::mpsc::Receiver<Vec<u8>> {
        let (tx, rx) = std::sync::mpsc::channel();
        match pipe {
            Some(mut pipe) => {
                std::thread::spawn(move || {
                    let mut buffer = Vec::new();
                    let mut chunk = [0u8; 8192];
                    let cap = MAX_HELPER_OUTPUT as usize;
                    loop {
                        match pipe.read(&mut chunk) {
                            Ok(0) | Err(_) => break,
                            Ok(n) => {
                                let room = cap.saturating_sub(buffer.len());
                                if room > 0 {
                                    buffer.extend_from_slice(&chunk[..n.min(room)]);
                                }
                            }
                        }
                    }
                    let _ = tx.send(buffer);
                });
            }
            None => {
                let _ = tx.send(Vec::new());
            }
        }
        rx
    }

    let out_rx = spawn_pipe_reader(child.stdout.take());
    let err_rx = spawn_pipe_reader(child.stderr.take());

    let deadline = Instant::now() + timeout;
    let status: ExitStatus = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!(
                        "`{program}` timed out after {}s",
                        timeout.as_secs()
                    ));
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(e) => return Err(format!("`{program}` failed while waiting: {e}")),
        }
    };

    let drain_deadline = Instant::now() + Duration::from_secs(1);
    let collect = |rx: std::sync::mpsc::Receiver<Vec<u8>>| {
        rx.recv_timeout(drain_deadline.saturating_duration_since(Instant::now()))
            .unwrap_or_default()
    };
    Ok(Output {
        status,
        stdout: collect(out_rx),
        stderr: collect(err_rx),
    })
}

/// Run one helper and collect its output, killing it after [`TIMEOUT_SECS`].
///
/// Returns `Err` for a missing binary, a timeout, or a non-zero exit — the three ways a helper
/// fails that the caller can act on.
fn run_command(program: &str, args: &[&str], cwd: Option<&Path>) -> Result<String, String> {
    let output = run_raw(program, args, cwd, Duration::from_secs(TIMEOUT_SECS), None)?;
    command_report(program, output)
}

/// Run one helper with `input` on its stdin and collect its output, like [`run_command`].
fn run_command_stdin(program: &str, args: &[&str], input: &[u8]) -> Result<String, String> {
    let output = run_raw(
        program,
        args,
        None,
        Duration::from_secs(TIMEOUT_SECS),
        Some(input),
    )?;
    command_report(program, output)
}

/// Turn a finished helper invocation into its report or its failure.
fn command_report(program: &str, output: Output) -> Result<String, String> {
    let mut body = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !stderr.trim().is_empty() {
        if !body.is_empty() && !body.ends_with('\n') {
            body.push('\n');
        }
        body.push_str("[stderr]\n");
        body.push_str(&stderr);
    }
    if !output.status.success() {
        let detail = if body.trim().is_empty() {
            format!("exit {:?}", output.status.code())
        } else {
            body.trim().to_string()
        };
        return Err(format!("`{program}` failed: {detail}"));
    }
    Ok(body)
}

/// Run one helper and return only its standard output, on success.
///
/// `tesseract` writes progress chatter to stderr even when it succeeds, so OCR must not take the
/// mixed report [`run_command`] builds — the recognised text would arrive next to log noise.
fn run_stdout_only(program: &str, args: &[&str], timeout: Duration) -> Result<String, String> {
    let output = run_raw(program, args, None, timeout, None)?;
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let detail = if !stderr.trim().is_empty() {
            stderr.trim().to_string()
        } else if !stdout.trim().is_empty() {
            stdout.trim().to_string()
        } else {
            format!("exit {:?}", output.status.code())
        };
        return Err(format!("`{program}` failed: {detail}"));
    }
    Ok(stdout)
}

fn no_screenshot_helper() -> String {
    format!(
        "no screenshot helper found; install one: {} (X11), {} (Wayland) or {}",
        install_hint("scrot"),
        install_hint("grim"),
        install_hint("import")
    )
}

fn no_window_helper() -> String {
    format!(
        "no window listing helper found; install one: {} or {}",
        install_hint("wmctrl"),
        install_hint("xdotool")
    )
}

/// Capture the whole screen to `path`.
///
/// `scrot` (X11) is preferred, then ImageMagick's `import`, then `grim` (Wayland).
pub fn screenshot(path: &str) -> Result<String, String> {
    let path = path.trim();
    if path.is_empty() {
        return Err("screenshot needs a destination path".to_string());
    }
    let helper = screenshot_helper().ok_or_else(no_screenshot_helper)?;
    let args: Vec<&str> = match helper {
        // `import` needs the target spelled out; the other two default to the whole screen.
        "import" => vec!["-window", "root", path],
        _ => vec![path],
    };
    run_command(helper, &args, None)?;
    Ok(format!("screenshot saved to {path} via {helper}"))
}

/// A fresh path for a screen capture, in the system temp directory.
///
/// The process id and a nanosecond stamp keep two concurrent calls from overwriting each other's
/// image; the file is created by the screenshot helper, so no handle is opened here.
fn temp_screenshot_path() -> PathBuf {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0);
    std::env::temp_dir().join(format!("vikram-screen-{}-{stamp}.png", std::process::id()))
}

/// Recognise the text in an image file with `tesseract`.
///
/// Only stdout is returned: `tesseract` prints progress chatter to stderr even on success, and that
/// is not part of the recognised text. An image with no text is a success with an explanatory
/// message, not an error.
pub fn ocr(path: &str) -> Result<String, String> {
    let path = path.trim();
    if path.is_empty() {
        return Err("ocr needs a path to an image file".to_string());
    }
    let text = ocr_text(path)?;
    let body = text.trim();
    if body.is_empty() {
        return Ok(format!("no text recognised in {path}"));
    }
    Ok(truncated(body.to_string()))
}

/// The raw recognised text, which may legitimately be empty.
fn ocr_text(path: &str) -> Result<String, String> {
    require_tool("tesseract")?;
    if !Path::new(path).is_file() {
        return Err(format!("no such image file: {path}"));
    }
    run_stdout_only(
        "tesseract",
        &[path, "stdout"],
        Duration::from_secs(OCR_TIMEOUT_SECS),
    )
}

/// Screenshot the whole screen, OCR it, and keep the capture inside the workspace.
///
/// `tesseract` is checked before the capture so a machine without it writes no file and gets the
/// install hint rather than a dangling screenshot path. The helper still writes to a temp file
/// that is deleted afterwards, but the PNG is first copied under `workspace_root` so the turn
/// loop can attach it as an image artifact. Returns the recognised text and, when the copy
/// succeeded, the display path for the `IMAGE:` marker.
pub fn ocr_screen(workspace_root: &Path) -> Result<(String, Option<String>), String> {
    require_tool("tesseract")?;
    let path = temp_screenshot_path();
    let target = path.to_string_lossy().into_owned();
    if let Err(err) = screenshot(&target) {
        let _ = std::fs::remove_file(&path);
        return Err(err);
    }
    let artifact = keep_screen_shot(&path, workspace_root);
    let text = ocr_text(&target);
    let _ = std::fs::remove_file(&path);
    let body = text?.trim().to_string();
    let text = if body.is_empty() {
        "no text recognised on screen".to_string()
    } else {
        truncated(body)
    };
    Ok((text, artifact))
}

/// Copy a temp capture to `.vikram/shots/read_screen-latest.png` under the workspace and return
/// its display path for the `IMAGE:` marker, or `None` when the workspace cannot hold it. One
/// fixed name keeps repeated calls from filling the disk; the next capture overwrites it, and a
/// failed copy simply means no artifact is advertised.
fn keep_screen_shot(temp: &Path, workspace_root: &Path) -> Option<String> {
    let shot = crate::config::resolve_within(
        workspace_root,
        Path::new(".vikram/shots/read_screen-latest.png"),
    )?;
    std::fs::create_dir_all(shot.parent()?).ok()?;
    std::fs::copy(temp, &shot).ok()?;
    Some(shot.to_string_lossy().into_owned())
}

/// A binary PPM (P6) frame: 8-bit RGB, three bytes per pixel, row-major, no padding.
#[derive(Debug)]
struct RgbFrame {
    width: u32,
    height: u32,
    rgb: Vec<u8>,
}

/// Screenshot the whole screen and read it with the Cactus Mirage vision engine.
///
/// `grim` is checked before the capture, so a machine without it writes no file and gets the install
/// hint instead of a dangling path. The capture is a binary PPM written under the workspace and
/// deleted afterwards: PPM is `grim`'s own output format, so no image decoder is involved.
///
/// The answer is Mirage's JSON record of the frame — `scene`, `objects`, `regions`, `text`,
/// `relations`, `events` and `reasoning` — returned whole. Mirage is an OCR and coarse-region
/// sensor, not a UI element classifier: its boxes are approximate and use a 0–1000 scale, and it
/// names photographic objects that a flat interface does not contain.
pub fn look(workspace_root: &Path) -> Result<String, String> {
    cactus_gate()?;
    require_tool("grim")?;
    let path = temp_look_path(workspace_root);
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let target = path.to_string_lossy().into_owned();
    let captured = run_command("grim", &["-t", "ppm", &target], None);
    if captured.is_err() {
        let _ = std::fs::remove_file(&path);
    }
    captured?;
    let looked = look_at(&path);
    let _ = std::fs::remove_file(&path);
    looked
}

/// Read one binary PPM (P6) image with the Cactus Mirage vision engine.
///
/// Same sensor, same caveat as [`look`]: real text is read well, boxes are coarse and 0–1000
/// scaled, and invented objects are possible. Treat the record as evidence to check, not as a
/// widget tree.
pub fn look_at(path: &Path) -> Result<String, String> {
    cactus_gate()?;
    let bytes = std::fs::read(path)
        .map_err(|error| format!("cannot read image {}: {error}", path.display()))?;
    let frame = parse_ppm(&bytes)?;
    let weights = mirage_weights()?;
    describe_frame(&weights, &frame)
}

/// A fresh PPM path for the vision capture, kept inside the workspace's shots directory.
///
/// The file is written by `grim` and removed after the read, so a normal run leaves nothing behind.
/// The workspace is preferred over the system temp directory because the file is screen content;
/// when the workspace cannot hold it, the system temp directory is the fallback, as for the other
/// captures in this module.
fn temp_look_path(workspace_root: &Path) -> PathBuf {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0);
    let name = format!(".vikram/shots/look-{}-{stamp}.ppm", std::process::id());
    crate::config::resolve_within(workspace_root, Path::new(&name)).unwrap_or_else(|| {
        std::env::temp_dir().join(format!("vikram-look-{}-{stamp}.ppm", std::process::id()))
    })
}

/// Parse the P6 header of a binary PPM and take its pixels.
///
/// The header is whitespace-separated fields with `#` comments allowed between them, and exactly one
/// whitespace byte separates the maximum value from the pixels. After that the body is taken
/// verbatim: a sample byte may be `0x0A` or `0x23`, so nothing skips whitespace past the header.
/// Only 8-bit samples are accepted, and the body must be exactly `width * height * 3` bytes — a
/// short or over-long body means the file is corrupt, and passing it to the engine would either
/// read past the buffer or describe the wrong frame.
fn parse_ppm(bytes: &[u8]) -> Result<RgbFrame, String> {
    let (magic, at) = ppm_token(bytes, 0)?;
    if magic != b"P6" {
        return Err(format!(
            "not a binary PPM (P6) file: magic is {:?}",
            String::from_utf8_lossy(magic)
        ));
    }
    let (width, at) = ppm_token(bytes, at)?;
    let width = ppm_field(width, "width")?;
    let (height, at) = ppm_token(bytes, at)?;
    let height = ppm_field(height, "height")?;
    let (maxval, mut at) = ppm_token(bytes, at)?;
    let maxval = ppm_field(maxval, "maximum value")?;

    if maxval != 255 {
        return Err(format!(
            "unsupported PPM maximum value {maxval}; only 8-bit samples (255) are read"
        ));
    }
    if width == 0 || height == 0 {
        return Err(format!("empty PPM frame: {width}x{height}"));
    }

    // Exactly one whitespace byte ends the header; `\r\n` still counts as one separator.
    match bytes.get(at) {
        Some(b'\r') if bytes.get(at + 1) == Some(&b'\n') => at += 2,
        Some(byte) if byte.is_ascii_whitespace() => at += 1,
        _ => return Err("truncated PPM header: no whitespace after the maximum value".to_string()),
    }

    let expected = u64::from(width) * u64::from(height) * 3;
    let body = &bytes[at..];
    if (body.len() as u64) < expected {
        return Err(format!(
            "truncated PPM body: {width}x{height} needs {expected} RGB bytes, got {}",
            body.len()
        ));
    }
    if (body.len() as u64) > expected {
        return Err(format!(
            "PPM body is {} bytes, expected exactly {expected} for {width}x{height}",
            body.len()
        ));
    }

    Ok(RgbFrame {
        width,
        height,
        rgb: body.to_vec(),
    })
}

/// The next header field, skipping whitespace and `#` comments.
///
/// Returns the field and the index just past it, so the caller decides what separates it from the
/// body.
fn ppm_token(bytes: &[u8], from: usize) -> Result<(&[u8], usize), String> {
    let mut at = from;
    loop {
        while at < bytes.len() && bytes[at].is_ascii_whitespace() {
            at += 1;
        }
        if bytes.get(at) == Some(&b'#') {
            while at < bytes.len() && bytes[at] != b'\n' {
                at += 1;
            }
            continue;
        }
        break;
    }

    let start = at;
    while at < bytes.len() && !bytes[at].is_ascii_whitespace() && bytes[at] != b'#' {
        at += 1;
    }
    if start == at {
        return Err("truncated PPM header: a field is missing".to_string());
    }
    Ok((&bytes[start..at], at))
}

fn ppm_field(token: &[u8], field: &str) -> Result<u32, String> {
    std::str::from_utf8(token)
        .ok()
        .and_then(|text| text.parse::<u32>().ok())
        .ok_or_else(|| format!("invalid PPM {field}: {:?}", String::from_utf8_lossy(token)))
}

/// The master switch every Cactus model shares, read from the voice config
/// (`$VIKRAM_HOME/voice.json`, else `~/.vikram/voice.json` — the same path `vikram voice config`
/// writes). A missing file or key is off, so a fresh install downloads and loads no Cactus model.
fn cactus_enabled() -> bool {
    cactus_enabled_in(&crate::config::vikram_home().join("voice.json"))
}

/// The read itself, with its path passed in so a test never depends on the operator's home.
fn cactus_enabled_in(path: &Path) -> bool {
    let Ok(text) = std::fs::read_to_string(path) else {
        return false;
    };
    serde_json::from_str::<serde_json::Value>(&text)
        .ok()
        .and_then(|document| {
            document
                .get("cactus_enabled")
                .and_then(serde_json::Value::as_bool)
        })
        .unwrap_or(false)
}

/// Refuse `computer.look` before it resolves an archive while the switch is off. Said as itself,
/// never as a download hint: downloading a model the operator did not allow is not the fix.
fn cactus_gate() -> Result<(), String> {
    if cactus_enabled() {
        return Ok(());
    }
    Err(
        "computer.look needs the Cactus Mirage vision model, but the cactus models are switched \
         off; run `vikram voice config set cactus_enabled true` to use them"
            .to_owned(),
    )
}

/// The Mirage weights to load, resolved like the voice engine resolves Whisper's.
fn mirage_weights() -> Result<PathBuf, String> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    let mut push = |dir: PathBuf| {
        if !dirs.contains(&dir) {
            dirs.push(dir);
        }
    };
    if let Some(dir) = std::env::var_os(vikram_cactus::DEFAULT_DIR_ENV) {
        push(PathBuf::from(dir));
    }
    if let Some(root) = models_root(std::env::var_os("HOME").map(PathBuf::from).as_deref()) {
        push(root);
    }

    let override_file = std::env::var_os(weights_env(ModelKind::Mirage)).map(PathBuf::from);
    mirage_weights_in(&dirs, override_file.as_deref())
}

/// The search itself, with its inputs passed in so a test never has to mutate the environment.
fn mirage_weights_in(dirs: &[PathBuf], override_file: Option<&Path>) -> Result<PathBuf, String> {
    match resolve_model(ModelKind::Mirage, dirs, override_file) {
        Availability::Ready(file) => Ok(file.path),
        Availability::Missing(reason) => Err(format!(
            "computer.look needs the Cactus Mirage vision model: {reason}"
        )),
    }
}

/// Load Mirage over one frame and return its JSON record.
fn describe_frame(weights: &Path, frame: &RgbFrame) -> Result<String, String> {
    let engine = Cactus::open(weights, LOOK_THREADS).map_err(|error| match error {
        CactusError::Busy { loaded } => format!(
            "Cactus Mirage cannot load: the engine is already open from {} and the C ABI keeps one \
             model per process; retry once that model is released",
            loaded.display()
        ),
        other => format!("Cactus Mirage cannot open {}: {other}", weights.display()),
    })?;
    // Mirage is CPU-only and its cost grows with the pixel count, so a capture larger than a
    // desktop frame is shrunk on the iGPU first when one is available; `None` means "describe
    // the original", which is also every answer on a machine without a GPU.
    let shrunk = gpu_preshrunk(frame);
    let frame = shrunk.as_ref().unwrap_or(frame);
    engine
        .describe(&frame.rgb, frame.width, frame.height)
        .map_err(describe_failure)
}

/// The integer factor [`gpu_preshrunk`] would downscale by, or `None` when the frame is already
/// small enough or no factor divides both sides while fitting the edge cap.
fn preshrink_scale(width: u32, height: u32) -> Option<u32> {
    let pixels = u64::from(width) * u64::from(height);
    if pixels <= GPU_DESCRIBE_MIN_PIXELS
        || width.max(height) <= GPU_DESCRIBE_MAX_EDGE
        || width.min(height) < GPU_DESCRIBE_MIN_SIDE
    {
        return None;
    }
    (2..=GPU_DESCRIBE_MAX_SCALE).find(|scale| {
        width.is_multiple_of(*scale)
            && height.is_multiple_of(*scale)
            && width / *scale <= GPU_DESCRIBE_MAX_EDGE
            && height / *scale <= GPU_DESCRIBE_MAX_EDGE
            && width / *scale >= GPU_DESCRIBE_MIN_SIDE
            && height / *scale >= GPU_DESCRIBE_MIN_SIDE
    })
}

/// Pack 8-bit RGB triples into RGBA with a fully opaque alpha, the layout `vikram-gpu` works in.
fn rgb_to_rgba(rgb: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(rgb.len() / 3 * 4);
    for pixel in rgb.as_chunks::<3>().0 {
        out.extend_from_slice(&[pixel[0], pixel[1], pixel[2], 255]);
    }
    out
}

/// The inverse of [`rgb_to_rgba`]; `None` on a buffer that is not whole RGBA pixels.
fn rgba_to_rgb(rgba: &[u8]) -> Option<Vec<u8>> {
    if !rgba.len().is_multiple_of(4) {
        return None;
    }
    let mut out = Vec::with_capacity(rgba.len() / 4 * 3);
    for pixel in rgba.as_chunks::<4>().0 {
        out.extend_from_slice(&pixel[..3]);
    }
    Some(out)
}

/// A downscaled copy of `frame` produced on the iGPU, or `None` when the GPU path cannot run.
///
/// Every failure — no adapter, an awkward size, a driver error — is `None`, and the caller then
/// describes the original frame exactly as before, so the CPU path stays the default everywhere
/// the GPU is absent or refuses the work.
fn gpu_preshrunk(frame: &RgbFrame) -> Option<RgbFrame> {
    let scale = preshrink_scale(frame.width, frame.height)?;
    let mut gpu = vikram_gpu::Gpu::open().ok()?;
    let rgba = rgb_to_rgba(&frame.rgb);
    let scaled = gpu
        .downscale(&rgba, frame.width, frame.height, scale)
        .ok()?;
    let rgb = rgba_to_rgb(&scaled.rgba)?;
    Some(RgbFrame {
        width: scaled.width,
        height: scaled.height,
        rgb,
    })
}

/// Tell the engine's "needs more room" answer apart from a real failure.
///
/// `vikram-cactus` starts its output buffer at 4096 bytes and grows it only when a call returns a
/// positive count without a NUL terminator. `cactus_describe` instead returns -1 with the size it
/// needs, which the wrapper currently treats as fatal; every measured Mirage record is larger than
/// 4096 (5.7 KB for a 1920x1080 desktop). Nothing is wrong with the model or the frame, so the
/// message names the one constant that fixes it rather than blaming the image.
fn describe_failure(error: CactusError) -> String {
    match &error {
        CactusError::Engine { reason, .. } if reason.contains("output buffer is too small") => {
            format!(
                "Cactus Mirage needs a larger output buffer than the 4096 bytes vikram-cactus \
                 allocates first ({reason}), and that wrapper treats the answer as fatal; raising \
                 its INITIAL_CAPACITY in crates/vikram-cactus/src/cactus.rs is the fix"
            )
        }
        _ => format!("Cactus Mirage could not describe the frame: {error}"),
    }
}

/// Move the pointer to `(x, y)` and click `button` (1 left, 2 middle, 3 right, 4/5 wheel).
///
/// On a Wayland session with `ydotool` installed, the move and the click go through `ydotool`
/// (an absolute move followed by a click, since `ydotool` has no combined form); otherwise through
/// `xdotool`. `ydotool click` takes a button bitmask rather than the xdotool button number, and it
/// has no wheel event, so buttons 4/5 are refused on that path.
pub fn click(x: i64, y: i64, button: u8) -> Result<String, String> {
    if x < 0 || y < 0 {
        return Err(format!(
            "screen coordinates must be non-negative, got ({x}, {y})"
        ));
    }
    if !(1..=5).contains(&button) {
        return Err(format!(
            "button must be 1 (left), 2 (middle), 3 (right) or 4/5 (wheel), got {button}"
        ));
    }
    let (x_text, y_text, button_text) = (x.to_string(), y.to_string(), button.to_string());
    if prefer_ydotool() {
        // `ydotool click` wants the evdev button bitmask (left 0xC0, right 0xC1, middle 0xC2),
        // not the decimal xdotool button number — "1" would click nothing while reporting success.
        let code = match button {
            1 => "0xC0",
            2 => "0xC2",
            3 => "0xC1",
            _ => {
                return Err(format!(
                    "button {button} is a wheel click; ydotool has no wheel event, so it cannot \
                     be injected on this session"
                ));
            }
        };
        run_command(
            "ydotool",
            &["mousemove", "--absolute", &x_text, &y_text],
            None,
        )?;
        run_command("ydotool", &["click", code], None)?;
        return Ok(format!(
            "clicked button {button_text} at ({x_text}, {y_text}) via ydotool"
        ));
    }
    require_tool("xdotool")?;
    run_command(
        "xdotool",
        &["mousemove", &x_text, &y_text, "click", &button_text],
        None,
    )?;
    Ok(format!(
        "clicked button {button_text} at ({x_text}, {y_text})"
    ))
}

/// Type `text` into whatever window has focus.
///
/// The text is passed as a single argv element after `--`, so leading dashes, quotes and
/// semicolons arrive at the key injection layer literally. On a Wayland session with `ydotool`
/// installed the text goes through `ydotool type`, which can reach native Wayland clients.
pub fn type_text(text: &str) -> Result<String, String> {
    if text.is_empty() {
        return Err("type needs non-empty text".to_string());
    }
    let length = text.chars().count();
    if length > MAX_TYPED_CHARS {
        return Err(format!(
            "text is {length} characters; the limit for a single call is {MAX_TYPED_CHARS}"
        ));
    }
    if prefer_ydotool() {
        run_command("ydotool", &["type", "--", text], None)?;
        return Ok(format!("typed {length} characters via ydotool"));
    }
    require_tool("xdotool")?;
    run_command("xdotool", &["type", "--clearmodifiers", "--", text], None)?;
    Ok(format!("typed {length} characters"))
}

/// Send a key combination such as `ctrl+l` or `super+Return`.
///
/// `ydotool` spells key names differently (`KEY_LEFTCTRL+KEY_L`), and translating an `xdotool`
/// combination into evdev names is a large, lossy mapping that would sometimes send the wrong keys.
/// So a combination already in `ydotool` form is passed to `ydotool` on a Wayland session, and
/// everything else stays with `xdotool` — which reaches XWayland windows only.
pub fn key(combo: &str) -> Result<String, String> {
    let combo = combo.trim();
    if combo.is_empty() {
        return Err("key needs a combination, e.g. `ctrl+l` or `super+Return`".to_string());
    }
    if combo.starts_with('-') {
        return Err(format!(
            "`{combo}` is not a key combination (it would be read as an option)"
        ));
    }
    if prefer_ydotool() && looks_like_ydotool_combo(combo) {
        run_command("ydotool", &["key", combo], None)?;
        return Ok(format!("sent key {combo} via ydotool"));
    }
    if session_kind() == "wayland" && which("ydotool").is_some() && which("xdotool").is_none() {
        return Err(format!(
            "`{combo}` is xdotool syntax and xdotool is not installed; ydotool needs evdev key \
             names instead, e.g. `KEY_LEFTCTRL+KEY_L` ({})",
            install_hint("xdotool")
        ));
    }
    require_tool("xdotool")?;
    run_command("xdotool", &["key", "--clearmodifiers", combo], None)?;
    Ok(if session_kind() == "wayland" {
        format!(
            "sent key {combo} via xdotool (Wayland: this reaches XWayland windows only; spell the \
             combination as `KEY_LEFTCTRL+KEY_L` to route it through ydotool)"
        )
    } else {
        format!("sent key {combo}")
    })
}

/// Scroll `amount` steps in `direction` (`up` or `down`). One step is one wheel click, delivered
/// at the pointer position — whatever is under the pointer scrolls, not necessarily the focused
/// window.
///
/// A wheel click is an X11 input event with no `ydotool` equivalent, so scrolling stays on
/// `xdotool` even when the rest of the input path prefers `ydotool` on Wayland — where it therefore
/// reaches XWayland clients only.
pub fn scroll(direction: &str, amount: u32) -> Result<String, String> {
    let direction = direction.trim().to_ascii_lowercase();
    let button = match direction.as_str() {
        "up" => "4",
        "down" => "5",
        other => {
            return Err(format!("direction must be `up` or `down`, got `{other}`"));
        }
    };
    if amount == 0 {
        return Err("amount must be at least 1".to_string());
    }
    if amount > 50 {
        return Err(format!("amount must be 50 or less, got {amount}"));
    }
    if which("xdotool").is_none() {
        return Err(if prefer_ydotool() {
            format!(
                "scrolling needs xdotool: ydotool has no wheel event; install it: {}",
                install_hint("xdotool")
            )
        } else {
            missing_tool_message("xdotool")
        });
    }
    for _ in 0..amount {
        run_command("xdotool", &["click", button], None)?;
    }
    // Wheel clicks are injected at the pointer position, not into the focused window.
    Ok(if session_kind() == "wayland" {
        format!(
            "scrolled {direction} {amount} step(s) at the pointer via xdotool (Wayland: wheel \
             clicks reach XWayland windows only)"
        )
    } else {
        format!("scrolled {direction} {amount} step(s) at the pointer")
    })
}

/// List the visible windows by title.
pub fn windows() -> Result<String, String> {
    let helper = window_helper().ok_or_else(no_window_helper)?;
    let output = match helper {
        "wmctrl" => run_command("wmctrl", &["-l"], None)?,
        _ => run_command(
            "xdotool",
            &["search", "--name", "", "getwindowname", "%@"],
            None,
        )?,
    };
    let body = output.trim();
    if body.is_empty() {
        return Ok(format!("no windows reported (session: {})", session_kind()));
    }
    Ok(truncated(body.to_string()))
}

/// Read the clipboard's text content.
///
/// `wl-paste` on Wayland, `xclip -o` on X11 (each a fallback for the other). A clipboard holding
/// non-text data makes the helper fail, which surfaces as an error rather than an empty string.
pub fn clipboard_read() -> Result<String, String> {
    let helper = clipboard_read_helper().ok_or_else(|| no_clipboard_helper("wl-paste"))?;
    let text = match helper {
        "wl-paste" => run_stdout_only(
            "wl-paste",
            &["--no-newline"],
            Duration::from_secs(TIMEOUT_SECS),
        )?,
        _ => run_stdout_only(
            "xclip",
            &["-selection", "clipboard", "-o"],
            Duration::from_secs(TIMEOUT_SECS),
        )?,
    };
    Ok(truncated(text))
}

/// Replace the clipboard's text content.
///
/// `wl-copy` on Wayland, `xclip -i` on X11; both take the payload on stdin so nothing is ever
/// interpolated into a command line.
pub fn clipboard_write(text: &str) -> Result<String, String> {
    if text.is_empty() {
        return Err("clipboard write needs non-empty text".to_string());
    }
    let length = text.chars().count();
    if length > MAX_CLIPBOARD_CHARS {
        return Err(format!(
            "text is {length} characters; the limit for a single clipboard write is \
             {MAX_CLIPBOARD_CHARS}"
        ));
    }
    let helper = clipboard_write_helper().ok_or_else(|| no_clipboard_helper("wl-copy"))?;
    match helper {
        "wl-copy" => {
            run_command_stdin("wl-copy", &[], text.as_bytes())?;
        }
        _ => {
            run_command_stdin("xclip", &["-selection", "clipboard", "-i"], text.as_bytes())?;
        }
    }
    Ok(format!(
        "copied {length} characters to the clipboard via {helper}"
    ))
}

/// Show a desktop notification through `notify-send`.
pub fn notify(title: &str, body: &str) -> Result<String, String> {
    let title = title.trim();
    if title.is_empty() {
        return Err("notify needs a non-empty title".to_string());
    }
    let body = body.trim();
    require_tool("notify-send")?;
    let args: Vec<&str> = if body.is_empty() {
        vec!["-a", "Vikram", title]
    } else {
        vec!["-a", "Vikram", title, body]
    };
    run_command("notify-send", &args, None)?;
    Ok(format!("sent desktop notification \"{title}\""))
}

/// Which program synthetic input would actually go through, and why.
fn input_summary() -> String {
    let has_xdotool = which("xdotool").is_some();
    let has_ydotool = which("ydotool").is_some();
    if prefer_ydotool() {
        return if has_xdotool {
            "ydotool (Wayland-friendly); xdotool for wheel clicks and xdotool-style key combinations"
                .to_string()
        } else {
            "ydotool (Wayland-friendly); no xdotool, so wheel clicks and xdotool-style key \
             combinations are unavailable"
                .to_string()
        };
    }
    if has_xdotool {
        return "xdotool".to_string();
    }
    if has_ydotool {
        return "ydotool (detected, but only preferred on a Wayland session)".to_string();
    }
    "unavailable (no xdotool; on Wayland install ydotool)".to_string()
}

/// A short report of which helpers exist and what they would be used for.
pub fn status() -> String {
    #[cfg(not(unix))]
    {
        return "desktop automation is not supported on this platform (Linux/X11/Wayland required).".to_owned();
    }
    let detected = available();
    let missing: Vec<String> = HELPERS
        .iter()
        .filter(|helper| !detected.contains(helper))
        .map(|helper| format!("{helper} ({})", install_hint(helper)))
        .collect();

    let mut out = format!(
        "detected: {}",
        if detected.is_empty() {
            "none".to_string()
        } else {
            detected.join(", ")
        }
    );
    if !missing.is_empty() {
        out.push_str(&format!("\nmissing: {}", missing.join(", ")));
    }
    out.push_str(&format!(
        "\nscreenshot: {}",
        screenshot_helper().unwrap_or("unavailable (no scrot, import or grim)")
    ));
    out.push_str(&format!("\ninput: {}", input_summary()));
    out.push_str(&format!(
        "\nocr: {}",
        if which("tesseract").is_some() {
            "tesseract (computer.ocr, computer.read_screen)"
        } else {
            "unavailable (no tesseract)"
        }
    ));
    out.push_str(&format!(
        "\nvision: {}",
        match mirage_weights() {
            Ok(path) => format!("Cactus Mirage (computer.look) from {}", path.display()),
            Err(reason) => format!("unavailable ({reason})"),
        }
    ));
    out.push_str(&format!(
        "\nwindows: {}",
        window_helper().unwrap_or("unavailable (no wmctrl or xdotool)")
    ));
    out.push_str(&format!(
        "\nclipboard: {}",
        clipboard_read_helper()
            .or_else(clipboard_write_helper)
            .unwrap_or("unavailable (no wl-paste/wl-copy or xclip)")
    ));
    out.push_str(&format!(
        "\nnotify: {}",
        if which("notify-send").is_some() {
            "notify-send"
        } else {
            "unavailable (no notify-send)"
        }
    ));
    out.push_str(&format!("\nsession: {}", session_kind()));
    if session_kind() == "wayland" {
        if which("ydotool").is_some() {
            out.push_str(
                "\nnote: input goes through ydotool, which reaches native Wayland clients; wheel \
                 clicks and xdotool-style key combinations still use xdotool and reach XWayland \
                 windows only",
            );
        } else {
            out.push_str(
                "\nnote: xdotool reaches XWayland windows only; a native Wayland client may ignore \
                 synthetic input (install ydotool for Wayland-native input)",
            );
        }
    }
    out
}

/// The approval prompt prints the resource verbatim, so `computer.type` must show a preview of
/// the text it would inject — a bare "keyboard" would have the user approve blind keystrokes.
/// Kept to one line of roughly 120 characters, whitespace flattened.
fn type_preview(text: &str) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = flat.chars();
    let head: String = chars.by_ref().take(120).collect();
    let ellipsis = if chars.next().is_some() { "…" } else { "" };
    format!("type \"{head}{ellipsis}\"")
}

/// Same one-line preview discipline as [`type_preview`], for the notification body an approval
/// prompt would otherwise hide.
fn notify_preview(title: &str, body: &str) -> String {
    let text = if body.trim().is_empty() {
        title.to_string()
    } else {
        format!("{title}: {}", body.trim())
    };
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = flat.chars();
    let head: String = chars.by_ref().take(120).collect();
    let ellipsis = if chars.next().is_some() { "…" } else { "" };
    format!("notify \"{head}{ellipsis}\"")
}

/// The clipboard payload an approval prompt would otherwise hide, previewed like [`type_preview`].
fn clipboard_preview(text: &str) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = flat.chars();
    let head: String = chars.by_ref().take(120).collect();
    let ellipsis = if chars.next().is_some() { "…" } else { "" };
    format!("clipboard \"{head}{ellipsis}\"")
}

/// Tool output is unbounded from a busy desktop; cut it rather than flood the conversation.
fn truncated(mut text: String) -> String {
    const LIMIT: usize = 20_000;
    if text.len() > LIMIT {
        let cut = text
            .char_indices()
            .take_while(|(i, _)| *i < LIMIT)
            .last()
            .map(|(i, c)| i + c.len_utf8())
            .unwrap_or(0);
        text.truncate(cut);
        text.push_str("\n… [output truncated]");
    }
    text
}

/// Like [`reported`], but whole: Mirage answers with a JSON document, and a cut in the middle of it
/// is a record no caller can parse. A 1920x1080 desktop measured ~6 KB, so returning it whole costs
/// little; a genuinely huge answer is still a valid document, unlike a truncated one.
fn reported_json(result: Result<String, String>) -> ToolOutput {
    match result {
        Ok(content) => ToolOutput { content, ok: true },
        Err(err) => ToolOutput {
            content: err,
            ok: false,
        },
    }
}

/// Turn a module-level `Result` into tool output: a refusal to act is `ok: false`, not an error
/// of the runtime itself.
fn reported(result: Result<String, String>) -> ToolOutput {
    match result {
        Ok(content) => ToolOutput {
            content: truncated(content),
            ok: true,
        },
        Err(err) => ToolOutput {
            content: err,
            ok: false,
        },
    }
}

struct Screenshot;

impl Tool for Screenshot {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "computer.screenshot".into(),
            description: "Capture the whole screen to an image file (scrot, ImageMagick import or \
                          grim). Returns the path written."
                .into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Destination file; a relative path is resolved against the workspace root."
                    }
                },
                "required": ["path"]
            }),
        }
    }

    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
        let path = arg_str(args, "path")?;
        // Write, not Execute: the host resolves Read/Write resources against the workspace root
        // before policy sees them, so the approval prompt names the real destination path.
        Ok(PermissionRequest::new(
            ActionKind::Write,
            "computer.screenshot",
            path,
            SideEffect::LocalMutation,
            Trust::Model,
        ))
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let raw = arg_str(args, "path")?;
        let (_path, display) = canonical_resource(&ctx.workspace_root, &raw)?;
        let mut out = reported(screenshot(&display));
        if out.ok {
            // The same artifact marker `browser.screenshot` emits: the turn loop reads the line
            // back off the committed result and attaches the PNG to the assistant reply. The
            // path is already workspace-confined by `canonical_resource` above.
            out.content = format!("{}\nIMAGE:{display}", out.content);
        }
        Ok(out)
    }
}

struct Click;

impl Tool for Click {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "computer.click".into(),
            description: "Move the pointer to (x, y) and click a mouse button (1 left, default)."
                .into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "x": {"type": "integer", "description": "Screen X coordinate in pixels."},
                    "y": {"type": "integer", "description": "Screen Y coordinate in pixels."},
                    "button": {
                        "type": "integer",
                        "description": "1 left (default), 2 middle, 3 right, 4/5 wheel (xdotool only)."
                    }
                },
                "required": ["x", "y"]
            }),
        }
    }

    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
        let x = arg_i64(args, "x")?;
        let y = arg_i64(args, "y")?;
        let button = args
            .get("button")
            .and_then(Value::as_i64)
            .unwrap_or(1)
            .clamp(0, u8::MAX as i64);
        Ok(PermissionRequest::new(
            ActionKind::Execute,
            "computer.click",
            format!("{x},{y} button={button}"),
            SideEffect::LocalMutation,
            Trust::Model,
        ))
    }

    fn run(&self, args: &Value, _ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let x = arg_i64(args, "x")?;
        let y = arg_i64(args, "y")?;
        let button = args
            .get("button")
            .and_then(Value::as_i64)
            .unwrap_or(1)
            .clamp(0, u8::MAX as i64) as u8;
        Ok(reported(click(x, y, button)))
    }
}

struct TypeText;

impl Tool for TypeText {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "computer.type".into(),
            description: "Type text into the focused window.".into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "text": {"type": "string", "description": "Literal text to type."}
                },
                "required": ["text"]
            }),
        }
    }

    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
        let text = arg_str(args, "text")?;
        Ok(PermissionRequest::new(
            ActionKind::Execute,
            "computer.type",
            type_preview(&text),
            SideEffect::LocalMutation,
            Trust::Model,
        ))
    }

    fn run(&self, args: &Value, _ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let text = arg_str(args, "text")?;
        Ok(reported(type_text(&text)))
    }
}

struct Key;

impl Tool for Key {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "computer.key".into(),
            description: "Send a key combination, e.g. `ctrl+l`, `alt+Tab`, `super+Return`.".into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "keys": {"type": "string", "description": "xdotool key sequence."}
                },
                "required": ["keys"]
            }),
        }
    }

    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
        let keys = arg_str(args, "keys")?;
        Ok(PermissionRequest::new(
            ActionKind::Execute,
            "computer.key",
            keys,
            SideEffect::LocalMutation,
            Trust::Model,
        ))
    }

    fn run(&self, args: &Value, _ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let keys = arg_str(args, "keys")?;
        Ok(reported(key(&keys)))
    }
}

struct Scroll;

impl Tool for Scroll {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "computer.scroll".into(),
            description: "Scroll at the pointer position up or down by a number of wheel clicks."
                .into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "direction": {"type": "string", "enum": ["up", "down"]},
                    "amount": {"type": "integer", "description": "Wheel clicks, default 3."}
                },
                "required": ["direction"]
            }),
        }
    }

    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
        let direction = arg_str(args, "direction")?;
        let amount = args.get("amount").and_then(Value::as_u64).unwrap_or(3);
        Ok(PermissionRequest::new(
            ActionKind::Execute,
            "computer.scroll",
            format!("{direction} amount={amount}"),
            SideEffect::LocalMutation,
            Trust::Model,
        ))
    }

    fn run(&self, args: &Value, _ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let direction = arg_str(args, "direction")?;
        let amount = args
            .get("amount")
            .and_then(Value::as_u64)
            .unwrap_or(3)
            .min(u64::from(u32::MAX)) as u32;
        Ok(reported(scroll(&direction, amount)))
    }
}

struct Windows;

impl Tool for Windows {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "computer.windows".into(),
            description: "List visible windows by title (wmctrl -l, or xdotool).".into(),
            schema: json!({"type": "object", "properties": {}}),
        }
    }

    fn permission(&self, _args: &Value) -> Result<PermissionRequest, VikramError> {
        Ok(PermissionRequest::new(
            ActionKind::Read,
            "computer.windows",
            "display",
            SideEffect::None,
            Trust::Model,
        ))
    }

    fn run(&self, _args: &Value, _ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        Ok(reported(windows()))
    }
}

struct Status;

impl Tool for Status {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "computer.status".into(),
            description: "Report which desktop helper tools are installed and what they enable."
                .into(),
            schema: json!({"type": "object", "properties": {}}),
        }
    }

    fn permission(&self, _args: &Value) -> Result<PermissionRequest, VikramError> {
        Ok(PermissionRequest::new(
            ActionKind::Read,
            "computer.status",
            "display",
            SideEffect::None,
            Trust::Model,
        ))
    }

    fn run(&self, _args: &Value, _ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        Ok(ToolOutput {
            content: status(),
            ok: true,
        })
    }
}

struct Ocr;

impl Tool for Ocr {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "computer.ocr".into(),
            description: "Extract the text from an image file with tesseract. Returns the \
                          recognised text."
                .into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Image file to read; a relative path is resolved against the workspace root."
                    }
                },
                "required": ["path"]
            }),
        }
    }

    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
        let path = arg_str(args, "path")?;
        Ok(PermissionRequest::new(
            ActionKind::Read,
            "computer.ocr",
            path,
            SideEffect::None,
            Trust::Model,
        ))
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let raw = arg_str(args, "path")?;
        let (_path, display) = canonical_resource(&ctx.workspace_root, &raw)?;
        Ok(reported(ocr(&display)))
    }
}

struct ReadScreen;

impl Tool for ReadScreen {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "computer.read_screen".into(),
            description: "Screenshot the whole screen, run it through tesseract and return the \
                          recognised text. The capture is kept at \
                          `.vikram/shots/read_screen-latest.png` and attached to the reply as an \
                          image."
                .into(),
            schema: json!({"type": "object", "properties": {}}),
        }
    }

    fn permission(&self, _args: &Value) -> Result<PermissionRequest, VikramError> {
        Ok(PermissionRequest::new(
            ActionKind::Read,
            "computer.read_screen",
            "display",
            SideEffect::None,
            Trust::Model,
        ))
    }

    fn run(&self, _args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        match ocr_screen(&ctx.workspace_root) {
            Ok((text, artifact)) => {
                let mut out = reported(Ok(text));
                if let Some(display) = artifact {
                    // The same artifact marker `computer.screenshot` emits; `keep_screen_shot`
                    // only ever names a file inside the workspace.
                    out.content = format!("{}\nIMAGE:{display}", out.content);
                }
                Ok(out)
            }
            Err(err) => Ok(reported(Err(err))),
        }
    }
}

struct Look;

impl Tool for Look {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "computer.look".into(),
            description: "Read the screen, or an image file, with the Cactus Mirage vision engine \
                          and return its JSON record of what it sees: recognised text, coarse \
                          object and text regions, relations and a reasoning field. It is an OCR \
                          plus coarse-region sensor, not a UI element classifier: boxes are \
                          approximate and use a 0–1000 scale (multiply by width/1000 and \
                          height/1000 for pixels), and objects may be named that are not there."
                .into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Optional image file to read instead of the screen; a relative path is resolved against the workspace root."
                    }
                }
            }),
        }
    }

    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
        let resource = if args.get("path").is_some() {
            arg_str(args, "path")?
        } else {
            "display".to_string()
        };
        Ok(PermissionRequest::new(
            ActionKind::Read,
            "computer.look",
            resource,
            SideEffect::None,
            Trust::Model,
        ))
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        if args.get("path").is_none() {
            return Ok(reported_json(look(&ctx.workspace_root)));
        }
        let raw = arg_str(args, "path")?;
        let (_path, display) = canonical_resource(&ctx.workspace_root, &raw)?;
        Ok(reported_json(look_at(Path::new(&display))))
    }
}

struct ClipboardRead;

impl Tool for ClipboardRead {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "computer.clipboard_read".into(),
            description: "Read the clipboard's text content (wl-paste on Wayland, xclip on X11)."
                .into(),
            schema: json!({"type": "object", "properties": {}}),
        }
    }

    fn permission(&self, _args: &Value) -> Result<PermissionRequest, VikramError> {
        Ok(PermissionRequest::new(
            ActionKind::Read,
            "computer.clipboard_read",
            "clipboard",
            SideEffect::None,
            Trust::Model,
        ))
    }

    fn run(&self, _args: &Value, _ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        Ok(reported(clipboard_read()))
    }
}

struct ClipboardWrite;

impl Tool for ClipboardWrite {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "computer.clipboard_write".into(),
            description: "Replace the clipboard's text content (wl-copy on Wayland, xclip on \
                          X11)."
                .into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "text": {"type": "string", "description": "Literal text to place on the clipboard."}
                },
                "required": ["text"]
            }),
        }
    }

    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
        let text = arg_str(args, "text")?;
        Ok(PermissionRequest::new(
            ActionKind::Write,
            "computer.clipboard_write",
            clipboard_preview(&text),
            SideEffect::LocalMutation,
            Trust::Model,
        ))
    }

    fn run(&self, args: &Value, _ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let text = arg_str(args, "text")?;
        Ok(reported(clipboard_write(&text)))
    }
}

struct Notify;

impl Tool for Notify {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "computer.notify".into(),
            description: "Show a desktop notification via notify-send.".into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "title": {"type": "string", "description": "Notification summary."},
                    "body": {"type": "string", "description": "Optional notification body."}
                },
                "required": ["title"]
            }),
        }
    }

    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
        let title = arg_str(args, "title")?;
        let body = args.get("body").and_then(Value::as_str).unwrap_or_default();
        Ok(PermissionRequest::new(
            ActionKind::Execute,
            "computer.notify",
            notify_preview(&title, body),
            SideEffect::LocalMutation,
            Trust::Model,
        ))
    }

    fn run(&self, args: &Value, _ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let title = arg_str(args, "title")?;
        let body = args.get("body").and_then(Value::as_str).unwrap_or_default();
        Ok(reported(notify(&title, body)))
    }
}

/// Register the desktop tools. Registered unconditionally: a machine without `xdotool` still gets
/// `computer.status`, and the input tools fail with an install hint rather than disappearing from
/// the tool list — a model that cannot see a tool cannot report that it is missing. The same holds
/// for `computer.ocr` and `computer.read_screen` without `tesseract`, and for `computer.look`
/// without the Mirage archive or a `libcactus` to load it.
pub fn register(registry: &ToolRegistry) {
    registry.register(Box::new(Screenshot));
    registry.register(Box::new(Click));
    registry.register(Box::new(TypeText));
    registry.register(Box::new(Key));
    registry.register(Box::new(Scroll));
    registry.register(Box::new(Windows));
    registry.register(Box::new(Status));
    registry.register(Box::new(Ocr));
    registry.register(Box::new(ReadScreen));
    registry.register(Box::new(Look));
    registry.register(Box::new(ClipboardRead));
    registry.register(Box::new(ClipboardWrite));
    registry.register(Box::new(Notify));
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A name no package manager, PATH entry or test fixture will ever provide.
    const ABSENT: &str = "vikram-definitely-not-installed-9f3c";

    const ALL: [&str; 13] = [
        "computer.screenshot",
        "computer.click",
        "computer.type",
        "computer.key",
        "computer.scroll",
        "computer.windows",
        "computer.status",
        "computer.ocr",
        "computer.read_screen",
        "computer.look",
        "computer.clipboard_read",
        "computer.clipboard_write",
        "computer.notify",
    ];

    fn ctx() -> ToolContext {
        ToolContext {
            agent: None,
            bot: None,
            cancel: None,
            workspace_root: PathBuf::from("."),
            sandbox: crate::sandbox::Sandbox::disabled("test context"),
            spill: crate::spill::Spill::disabled(),
            runtime: None,
            session: None,
        }
    }

    // --- helper detection ----------------------------------------------------------------------
    //
    // Detection is exercised against whatever this machine happens to have installed: the tests
    // assert the shape of the answer and the behaviour for a tool that is certainly absent, never
    // that a particular helper exists.

    #[test]
    fn helper_detection_does_not_panic() {
        for helper in HELPERS {
            let _ = which(helper);
        }
        let _ = which("");
        let _ = which("   ");
        let _ = which(ABSENT);
        let _ = screenshot_helper();
        let _ = window_helper();
        let _ = session_kind();
        let _ = prefer_ydotool();
        let _ = input_summary();
        let _ = temp_screenshot_path();
        let _ = looks_like_ydotool_combo("");
        let _ = looks_like_ydotool_combo("KEY_LEFTCTRL+KEY_L");
        let _ = looks_like_ydotool_combo("ctrl+l");
        let _ = clipboard_read_helper();
        let _ = clipboard_write_helper();
    }

    #[test]
    fn available_returns_only_known_helpers() {
        let detected: Vec<&'static str> = available();
        assert!(
            detected.iter().all(|helper| HELPERS.contains(helper)),
            "{detected:?}"
        );
        // Order is the probe order, so the list is stable for a given machine.
        let mut sorted = detected.clone();
        sorted.sort_unstable_by_key(|helper| HELPERS.iter().position(|h| h == helper));
        assert_eq!(detected, sorted);
    }

    #[test]
    fn available_reports_the_ocr_and_wayland_helpers_when_they_are_installed() {
        // Whatever this machine has, detection of tesseract and ydotool must agree with `which`.
        let detected = available();
        for helper in ["tesseract", "ydotool"] {
            assert_eq!(
                detected.contains(&helper),
                which(helper).is_some(),
                "`{helper}` availability disagrees with `which`"
            );
        }
    }

    #[test]
    fn ydotool_is_only_preferred_on_wayland_with_ydotool_installed() {
        let expected = session_kind() == "wayland" && which("ydotool").is_some();
        assert_eq!(prefer_ydotool(), expected);
        // X11 must keep xdotool as the injector even where ydotool exists.
        if session_kind() == "x11" {
            assert!(!prefer_ydotool());
        }
    }

    #[test]
    fn only_evdev_style_combinations_are_treated_as_ydotool_syntax() {
        assert!(looks_like_ydotool_combo("KEY_LEFTCTRL+KEY_L"));
        assert!(looks_like_ydotool_combo("KEY_LEFTMETA+KEY_RETURN"));
        assert!(looks_like_ydotool_combo("KEY_A"));
        assert!(looks_like_ydotool_combo("key_leftctrl+key_l"));
        for xdotool_style in ["ctrl+l", "super+Return", "", "   ", "-x", "KEY_+", "ctrl"] {
            assert!(
                !looks_like_ydotool_combo(xdotool_style),
                "`{xdotool_style}` must not be passed to ydotool"
            );
        }
    }

    #[test]
    fn chosen_helpers_come_from_the_sets_the_docs_promise() {
        if let Some(helper) = screenshot_helper() {
            assert!(
                ["scrot", "import", "grim"].contains(&helper),
                "unexpected screenshot helper `{helper}`"
            );
        }
        if let Some(helper) = window_helper() {
            assert!(
                ["wmctrl", "xdotool"].contains(&helper),
                "unexpected window helper `{helper}`"
            );
        }
        let session = session_kind();
        assert!(
            session == "x11" || session == "wayland" || session.starts_with("headless"),
            "unexpected session kind `{session}`"
        );
    }

    #[test]
    fn a_missing_tool_names_the_package_to_install() {
        let err = require_tool(ABSENT).unwrap_err();
        assert!(err.contains(ABSENT), "{err}");
        assert!(err.contains("not found"), "{err}");
        assert!(err.contains("install it"), "{err}");
    }

    #[test]
    fn every_helper_has_a_concrete_install_hint() {
        assert_eq!(
            missing_tool_message("xdotool"),
            "xdotool not found; install it: apt install xdotool"
        );
        assert!(missing_tool_message("scrot").contains("apt install scrot"));
        assert!(missing_tool_message("import").contains("apt install imagemagick"));
        assert!(missing_tool_message("grim").contains("apt install grim"));
        assert!(missing_tool_message("wmctrl").contains("apt install wmctrl"));
        assert_eq!(
            missing_tool_message("tesseract"),
            "tesseract not found; install it: apt install tesseract-ocr"
        );
        assert!(missing_tool_message("ydotool").contains("apt install ydotool"));
        assert_eq!(
            missing_tool_message("wl-paste"),
            "wl-paste not found; install it: apt install wl-clipboard"
        );
        assert_eq!(
            missing_tool_message("wl-copy"),
            "wl-copy not found; install it: apt install wl-clipboard"
        );
        assert_eq!(
            missing_tool_message("xclip"),
            "xclip not found; install it: apt install xclip"
        );
        assert_eq!(
            missing_tool_message("notify-send"),
            "notify-send not found; install it: apt install libnotify-bin"
        );
        assert!(missing_tool_message("mystery").contains("PATH"));
    }

    #[test]
    fn the_ocr_and_wayland_helpers_explain_themselves_when_absent() {
        // The install hints the new helpers surface. Built from the same table, so these hold
        // whether or not the helper happens to be installed on this machine.
        assert_eq!(
            missing_tool_message("tesseract"),
            "tesseract not found; install it: apt install tesseract-ocr"
        );
        assert_eq!(
            missing_tool_message("ydotool"),
            "ydotool not found; install it: apt install ydotool"
        );
        assert_eq!(
            require_tool(ABSENT).unwrap_err(),
            missing_tool_message(ABSENT)
        );
    }

    #[test]
    fn ocr_and_read_screen_report_the_install_hint_when_tesseract_is_absent() {
        if which("tesseract").is_some() {
            // This machine would really run OCR, and tests must not depend on a desktop or on the
            // language-model files. The hint text itself is covered above.
            return;
        }
        let err = ocr("/no/such/image.png").unwrap_err();
        assert!(err.contains("tesseract not found"), "{err}");
        assert!(err.contains("apt install tesseract-ocr"), "{err}");

        // `read_screen` checks tesseract before capturing, so this never touches a display.
        let out = ReadScreen.run(&json!({}), &ctx()).unwrap();
        assert!(!out.ok, "{}", out.content);
        assert!(
            out.content.contains("tesseract not found"),
            "{}",
            out.content
        );
        assert!(
            out.content.contains("apt install tesseract-ocr"),
            "{}",
            out.content
        );
    }

    #[test]
    fn running_an_absent_command_fails_with_the_install_hint() {
        let err = run_command(ABSENT, &["--version"], None).unwrap_err();
        assert!(err.contains("not found"), "{err}");
        assert!(err.contains("install it"), "{err}");
    }

    #[test]
    fn a_failing_command_reports_its_exit_and_stderr() {
        // `false` and `sh` are on PATH on every host this crate supports, and neither needs a
        // display, so this path is testable without a desktop session.
        let err = run_command("sh", &["-c", "echo boom >&2; exit 3"], None).unwrap_err();
        assert!(err.contains("failed"), "{err}");
        assert!(err.contains("boom"), "{err}");
    }

    // --- argument validation before any effect -------------------------------------------------

    #[test]
    fn screenshot_requires_a_destination() {
        assert!(screenshot("").is_err());
        assert!(screenshot("   ").is_err());
    }

    #[test]
    fn screenshot_refuses_a_destination_outside_the_workspace() {
        // The artifact marker can only ever name a workspace file: `canonical_resource` denies
        // the run before a helper is spawned, so no `IMAGE:` line for an outside path exists.
        let dir = tempfile::tempdir().expect("workspace");
        let outside = tempfile::tempdir().expect("outside");
        let mut context = ctx();
        context.workspace_root = dir.path().to_path_buf();
        for raw in [
            outside
                .path()
                .join("shot.png")
                .to_string_lossy()
                .into_owned(),
            "../escape.png".to_string(),
        ] {
            let err = Screenshot.run(&json!({"path": raw}), &context).unwrap_err();
            assert!(matches!(err, VikramError::PolicyDenied { .. }), "{err:?}");
        }
    }

    #[test]
    fn a_successful_screenshot_reports_the_image_artifact_marker() {
        let dir = tempfile::tempdir().expect("workspace");
        std::fs::create_dir_all(dir.path().join("shots")).expect("shots dir");
        let mut context = ctx();
        context.workspace_root = dir.path().to_path_buf();
        let out = Screenshot
            .run(&json!({"path": "shots/desk.png"}), &context)
            .unwrap();
        if !out.ok {
            // No screenshot helper on this machine: a refusal must not carry an artifact marker.
            assert!(!out.content.contains("IMAGE:"), "{}", out.content);
            return;
        }
        let raw = out
            .content
            .lines()
            .last()
            .and_then(|line| line.strip_prefix("IMAGE:"))
            .expect("a successful capture ends with the artifact marker");
        assert!(
            crate::config::resolve_within(dir.path(), Path::new(raw)).is_some(),
            "marker path must stay inside the workspace: {raw}"
        );
    }

    #[test]
    fn read_screen_keeps_a_workspace_confined_png_artifact() {
        let dir = tempfile::tempdir().expect("workspace");
        let capture = dir.path().join("capture.png");
        let png = b"\x89PNG\r\n\x1a\nfake-but-signed";
        std::fs::write(&capture, png).expect("capture");

        let display = keep_screen_shot(&capture, dir.path()).expect("kept");
        assert!(
            Path::new(&display).ends_with(Path::new(".vikram/shots/read_screen-latest.png")),
            "artifact path: {display}"
        );
        let resolved = crate::config::resolve_within(dir.path(), Path::new(&display))
            .expect("marker path must resolve inside the workspace");
        assert!(resolved.is_file(), "{}", resolved.display());
        assert_eq!(std::fs::read(&resolved).expect("read"), png);

        // The fixed name is overwritten, not accumulated: a second capture leaves one file.
        std::fs::write(&capture, png).expect("capture again");
        let again = keep_screen_shot(&capture, dir.path()).expect("kept again");
        assert_eq!(again, display);
        let shots = resolved.parent().expect("shots dir");
        assert_eq!(std::fs::read_dir(shots).expect("read dir").count(), 1);
    }

    #[test]
    fn read_screen_artifact_is_skipped_when_the_shots_dir_cannot_hold_it() {
        let dir = tempfile::tempdir().expect("workspace");
        // `.vikram` as a plain file makes `.vikram/shots` uncreatable; OCR must still work, just
        // without an artifact to advertise.
        std::fs::write(dir.path().join(".vikram"), b"not a dir").expect("blocker");
        let capture = dir.path().join("capture.png");
        std::fs::write(&capture, b"\x89PNG\r\n\x1a\nx").expect("capture");
        assert!(keep_screen_shot(&capture, dir.path()).is_none());
    }

    #[test]
    fn a_successful_read_screen_reports_the_image_artifact_marker() {
        let dir = tempfile::tempdir().expect("workspace");
        let mut context = ctx();
        context.workspace_root = dir.path().to_path_buf();
        let out = ReadScreen.run(&json!({}), &context).unwrap();
        if !out.ok {
            // No tesseract or screenshot helper on this machine: a refusal must not carry an
            // artifact marker.
            assert!(!out.content.contains("IMAGE:"), "{}", out.content);
            return;
        }
        let raw = out
            .content
            .lines()
            .last()
            .and_then(|line| line.strip_prefix("IMAGE:"))
            .expect("a successful read_screen ends with the artifact marker");
        let resolved = crate::config::resolve_within(dir.path(), Path::new(raw))
            .expect("marker path must stay inside the workspace");
        let bytes = std::fs::read(&resolved).expect("artifact file");
        assert_eq!(&bytes[..8], b"\x89PNG\r\n\x1a\n", "artifact must be a PNG");
    }

    #[test]
    fn ocr_requires_a_path() {
        // Refused before `tesseract` is even looked up, so no OCR runs and no desktop is needed.
        assert!(ocr("").is_err());
        assert!(ocr("   ").is_err());
        let err = ocr("").unwrap_err();
        assert!(err.contains("image file"), "{err}");
    }

    #[test]
    fn click_rejects_impossible_coordinates_and_buttons() {
        assert!(click(-1, 0, 1).is_err());
        assert!(click(0, -1, 1).is_err());
        assert!(click(0, 0, 0).is_err());
        assert!(click(0, 0, 6).is_err());
    }

    #[test]
    fn typing_rejects_empty_and_enormous_text() {
        assert!(type_text("").is_err());
        let huge = "a".repeat(MAX_TYPED_CHARS + 1);
        let err = type_text(&huge).unwrap_err();
        assert!(err.contains(&MAX_TYPED_CHARS.to_string()), "{err}");
    }

    #[test]
    fn key_rejects_empty_and_option_like_combinations() {
        assert!(key("").is_err());
        assert!(key("   ").is_err());
        assert!(key("--help").is_err());
    }

    #[test]
    fn scroll_rejects_unknown_directions_and_wild_amounts() {
        assert!(scroll("sideways", 1).is_err());
        assert!(scroll("up", 0).is_err());
        assert!(scroll("down", 51).is_err());
    }

    // --- registration on the real registry ------------------------------------------------------

    #[test]
    fn every_computer_tool_is_registered_with_builtins() {
        let registry = ToolRegistry::with_builtins();
        let names = registry.names();
        for name in ALL {
            assert!(
                names.contains(&name.to_string()),
                "`{name}` must be registered; registry has {names:?}"
            );
        }
    }

    #[test]
    fn input_tools_declare_execute_with_a_local_mutation() {
        let registry = ToolRegistry::with_builtins();
        let cases = [
            ("computer.click", json!({"x": 10, "y": 20})),
            ("computer.type", json!({"text": "hello"})),
            ("computer.key", json!({"keys": "ctrl+l"})),
            ("computer.scroll", json!({"direction": "down"})),
        ];
        for (name, args) in cases {
            let req = registry.get(name).expect(name).permission(&args).unwrap();
            assert_eq!(req.action, ActionKind::Execute, "{name}");
            assert_eq!(req.verb, name, "{name}");
            assert_eq!(req.side_effect, SideEffect::LocalMutation, "{name}");
            assert_eq!(req.originating_trust, Trust::Model, "{name}");
        }
    }

    #[test]
    fn inspection_tools_declare_read_without_a_side_effect() {
        let registry = ToolRegistry::with_builtins();
        for name in ["computer.windows", "computer.status"] {
            let req = registry
                .get(name)
                .expect(name)
                .permission(&json!({}))
                .unwrap();
            assert_eq!(req.action, ActionKind::Read, "{name}");
            assert_eq!(req.verb, name, "{name}");
            assert_eq!(req.side_effect, SideEffect::None, "{name}");
        }
    }

    #[test]
    fn ocr_and_read_screen_are_registered_and_read_only() {
        let registry = ToolRegistry::with_builtins();
        let names = registry.names();
        for name in ["computer.ocr", "computer.read_screen"] {
            assert!(
                names.contains(&name.to_string()),
                "{name} is not registered"
            );
        }

        let req = registry
            .get("computer.ocr")
            .unwrap()
            .permission(&json!({"path": "shots/a.png"}))
            .unwrap();
        assert_eq!(req.action, ActionKind::Read);
        assert_eq!(req.verb, "computer.ocr");
        assert_eq!(req.resource, "shots/a.png");
        assert_eq!(req.side_effect, SideEffect::None);
        assert_eq!(req.originating_trust, Trust::Model);

        // `read_screen` takes no arguments at all, so its shape must not depend on any.
        let req = registry
            .get("computer.read_screen")
            .unwrap()
            .permission(&json!({}))
            .unwrap();
        assert_eq!(req.action, ActionKind::Read);
        assert_eq!(req.verb, "computer.read_screen");
        assert_eq!(req.resource, "display");
        assert_eq!(req.side_effect, SideEffect::None);
        assert_eq!(req.originating_trust, Trust::Model);
    }

    #[test]
    fn the_ocr_schemas_document_what_the_tools_need() {
        let registry = ToolRegistry::with_builtins();
        let ocr_spec = registry.get("computer.ocr").unwrap().spec();
        assert_eq!(ocr_spec.name, "computer.ocr");
        assert_eq!(ocr_spec.schema["type"], "object");
        assert!(ocr_spec.schema["properties"]["path"].is_object());
        let required = ocr_spec.schema["required"].as_array().unwrap();
        assert!(required.iter().any(|value| value == "path"), "{required:?}");

        let screen_spec = registry.get("computer.read_screen").unwrap().spec();
        assert_eq!(screen_spec.name, "computer.read_screen");
        assert_eq!(screen_spec.schema["type"], "object");
        assert!(screen_spec.schema["properties"].is_object());
        assert!(
            screen_spec.schema.get("required").is_none(),
            "read_screen takes no arguments"
        );
    }

    #[test]
    fn the_schemas_document_what_the_tools_need() {
        let registry = ToolRegistry::with_builtins();
        let click_spec = registry.get("computer.click").unwrap().spec();
        let required = click_spec.schema["required"].as_array().unwrap();
        for field in ["x", "y"] {
            assert!(required.iter().any(|value| value == field), "{field}");
        }
        let scroll_spec = registry.get("computer.scroll").unwrap().spec();
        let directions = scroll_spec.schema["properties"]["direction"]["enum"]
            .as_array()
            .unwrap();
        assert_eq!(directions.len(), 2, "direction enum: {directions:?}");
        assert_eq!(directions[0], json!("up"));
        assert_eq!(directions[1], json!("down"));
        for name in ["computer.windows", "computer.status"] {
            let spec = registry.get(name).unwrap().spec();
            assert_eq!(spec.schema["type"], "object");
            assert!(spec.schema["properties"].is_object());
        }
    }

    #[test]
    fn status_runs_without_requiring_any_helper() {
        let out = Status.run(&json!({}), &ctx()).unwrap();
        assert!(out.ok, "{}", out.content);
        assert!(out.content.contains("detected:"), "{}", out.content);
        assert!(out.content.contains("screenshot:"), "{}", out.content);
        assert!(out.content.contains("input:"), "{}", out.content);
        assert!(out.content.contains("ocr:"), "{}", out.content);
        assert!(out.content.contains("session:"), "{}", out.content);
        // The two helpers added for OCR and Wayland input are reported by name, present or not.
        for helper in ["tesseract", "ydotool"] {
            assert!(out.content.contains(helper), "{helper}: {}", out.content);
        }
    }

    #[test]
    fn tool_run_reports_refusals_as_failed_output_not_errors() {
        // Every one of these is refused before a helper is spawned, so no desktop is needed.
        let out = Click.run(&json!({"x": -1, "y": 0}), &ctx()).unwrap();
        assert!(!out.ok);
        assert!(out.content.contains("non-negative"), "{}", out.content);

        let out = TypeText.run(&json!({"text": ""}), &ctx()).unwrap();
        assert!(!out.ok);

        let out = Key.run(&json!({"keys": "-x"}), &ctx()).unwrap();
        assert!(!out.ok);

        let out = Scroll
            .run(&json!({"direction": "diagonal", "amount": 2}), &ctx())
            .unwrap();
        assert!(!out.ok);
        assert!(out.content.contains("up"), "{}", out.content);
    }

    #[test]
    fn a_tool_run_without_its_arguments_is_a_tool_input_error() {
        let err = Screenshot.run(&json!({}), &ctx()).unwrap_err();
        assert!(matches!(err, VikramError::ToolInput(_)), "{err:?}");
        assert!(err.to_string().contains("`path`"), "{err}");
        assert!(err.to_string().contains("string"), "{err}");
        let err = Click.run(&json!({"y": 1}), &ctx()).unwrap_err();
        assert!(matches!(err, VikramError::ToolInput(_)), "{err:?}");
        assert!(err.to_string().contains("`x`"), "{err}");
        let err = Key.permission(&json!({})).unwrap_err();
        assert!(matches!(err, VikramError::ToolInput(_)), "{err:?}");
        let err = Ocr.run(&json!({}), &ctx()).unwrap_err();
        assert!(matches!(err, VikramError::ToolInput(_)), "{err:?}");
        let err = Ocr.permission(&json!({})).unwrap_err();
        assert!(matches!(err, VikramError::ToolInput(_)), "{err:?}");
        // A path that is present but not a string says what arrived, not that it was missing.
        let err = Ocr.run(&json!({"path": 7}), &ctx()).unwrap_err();
        assert!(matches!(err, VikramError::ToolInput(_)), "{err:?}");
        assert!(err.to_string().contains("`path`"), "{err}");
        assert!(err.to_string().contains("number"), "{err}");
        assert!(!err.to_string().contains("missing"), "{err}");
        // `read_screen` needs no arguments, so its permission shape never rejects.
        assert!(ReadScreen.permission(&json!({})).is_ok());
    }

    #[test]
    fn a_mistyped_coordinate_says_which_argument_and_what_arrived() {
        let err = Click.run(&json!({"x": "10", "y": 2}), &ctx()).unwrap_err();
        assert!(matches!(err, VikramError::ToolInput(_)), "{err:?}");
        assert!(err.to_string().contains("`x`"), "{err}");
        assert!(err.to_string().contains("string"), "{err}");
    }

    #[test]
    fn install_hint_is_platform_aware() {
        // The hint depends on the target OS; on this machine (Linux) it stays apt-based.
        #[cfg(target_os = "linux")]
        {
            assert_eq!(install_hint("xdotool"), "apt install xdotool");
            assert_eq!(install_hint("scrot"), "apt install scrot");
            assert_eq!(install_hint("import"), "apt install imagemagick");
            assert_eq!(install_hint("grim"), "apt install grim");
            assert_eq!(install_hint("wmctrl"), "apt install wmctrl");
            assert_eq!(install_hint("tesseract"), "apt install tesseract-ocr");
            assert_eq!(install_hint("ydotool"), "apt install ydotool");
        }
        #[cfg(target_os = "macos")]
        {
            assert_eq!(install_hint("xdotool"), "brew install xdotool");
            assert_eq!(install_hint("scrot"), "brew install scrot");
            assert_eq!(install_hint("import"), "brew install imagemagick");
            assert_eq!(install_hint("grim"), "brew install grim");
            assert_eq!(install_hint("wmctrl"), "brew install wmctrl");
            assert_eq!(install_hint("tesseract"), "brew install tesseract");
            assert_eq!(install_hint("ydotool"), "brew install ydotool");
        }
        #[cfg(target_os = "windows")]
        {
            assert!(install_hint("import").contains("choco install imagemagick"));
            assert!(install_hint("tesseract").contains("choco install tesseract"));
            for helper in ["xdotool", "scrot", "grim", "wmctrl", "ydotool"] {
                assert_eq!(install_hint(helper), "install manually");
            }
        }
        // Unknown helpers get the generic PATH hint on every platform.
        assert_eq!(install_hint("mystery"), "install it and keep it on PATH");
        assert_eq!(install_hint(""), "install it and keep it on PATH");
    }

    #[test]
    fn screenshot_writes_a_file_so_it_declares_write() {
        // Write (not Execute) is what lets the host resolve the resource against the workspace
        // root before policy sees it — the approval prompt then names the real path.
        let registry = ToolRegistry::with_builtins();
        let req = registry
            .get("computer.screenshot")
            .unwrap()
            .permission(&json!({"path": "shots/a.png"}))
            .unwrap();
        assert_eq!(req.action, ActionKind::Write);
        assert_eq!(req.verb, "computer.screenshot");
        assert_eq!(req.side_effect, SideEffect::LocalMutation);
    }

    #[test]
    fn screenshot_permission_names_the_requested_path() {
        let registry = ToolRegistry::with_builtins();
        let req = registry
            .get("computer.screenshot")
            .unwrap()
            .permission(&json!({"path": "shots/a.png"}))
            .unwrap();
        assert_eq!(req.resource, "shots/a.png");
    }

    #[test]
    fn type_permission_shows_a_preview_of_the_text() {
        // Approving blind keystroke injection is the failure this guards against.
        let registry = ToolRegistry::with_builtins();
        let req = registry
            .get("computer.type")
            .unwrap()
            .permission(&json!({"text": "echo pwned > /tmp/x"}))
            .unwrap();
        assert!(req.resource.contains("echo pwned"), "{}", req.resource);

        let long = format!("type this: {}", "x".repeat(500));
        let req = registry
            .get("computer.type")
            .unwrap()
            .permission(&json!({"text": long}))
            .unwrap();
        assert!(req.resource.contains('…'), "{}", req.resource);
        assert!(req.resource.chars().count() < 160, "{}", req.resource);
    }

    #[test]
    fn click_and_scroll_permissions_name_the_button_and_amount() {
        let registry = ToolRegistry::with_builtins();
        let req = registry
            .get("computer.click")
            .unwrap()
            .permission(&json!({"x": 10, "y": 20, "button": 3}))
            .unwrap();
        assert!(req.resource.contains("button=3"), "{}", req.resource);
        let req = registry
            .get("computer.click")
            .unwrap()
            .permission(&json!({"x": 10, "y": 20}))
            .unwrap();
        assert!(req.resource.contains("button=1"), "{}", req.resource);
        let req = registry
            .get("computer.scroll")
            .unwrap()
            .permission(&json!({"direction": "down", "amount": 7}))
            .unwrap();
        assert!(req.resource.contains("amount=7"), "{}", req.resource);
        let req = registry
            .get("computer.scroll")
            .unwrap()
            .permission(&json!({"direction": "up"}))
            .unwrap();
        assert!(req.resource.contains("amount=3"), "{}", req.resource);
    }

    // --- clipboard and notifications -------------------------------------------------------------

    #[test]
    fn clipboard_helpers_come_from_the_wayland_or_x11_sets() {
        for helper in [clipboard_read_helper(), clipboard_write_helper()]
            .into_iter()
            .flatten()
        {
            assert!(
                ["wl-paste", "wl-copy", "xclip"].contains(&helper),
                "unexpected clipboard helper `{helper}`"
            );
        }
    }

    #[test]
    fn clipboard_write_rejects_empty_and_enormous_text() {
        // Only the pre-helper checks run here: a passing payload would reach a real clipboard.
        assert!(clipboard_write("").is_err());
        let huge = "a".repeat(MAX_CLIPBOARD_CHARS + 1);
        let err = clipboard_write(&huge).unwrap_err();
        assert!(err.contains(&MAX_CLIPBOARD_CHARS.to_string()), "{err}");
    }

    #[test]
    fn clipboard_tools_declare_the_expected_permissions() {
        let registry = ToolRegistry::with_builtins();
        let req = registry
            .get("computer.clipboard_read")
            .unwrap()
            .permission(&json!({}))
            .unwrap();
        assert_eq!(req.action, ActionKind::Read);
        assert_eq!(req.verb, "computer.clipboard_read");
        assert_eq!(req.resource, "clipboard");
        assert_eq!(req.side_effect, SideEffect::None);
        assert_eq!(req.originating_trust, Trust::Model);

        let req = registry
            .get("computer.clipboard_write")
            .unwrap()
            .permission(&json!({"text": "hello clipboard"}))
            .unwrap();
        assert_eq!(req.action, ActionKind::Write);
        assert_eq!(req.verb, "computer.clipboard_write");
        assert!(req.resource.contains("hello clipboard"), "{}", req.resource);
        assert_eq!(req.side_effect, SideEffect::LocalMutation);
        assert_eq!(req.originating_trust, Trust::Model);
    }

    #[test]
    fn notify_requires_a_title_and_previews_the_body() {
        assert!(notify("", "").is_err());
        assert!(notify("   ", "body").is_err());

        let registry = ToolRegistry::with_builtins();
        let tool = registry.get("computer.notify").unwrap();
        let err = tool.permission(&json!({})).unwrap_err();
        assert!(matches!(err, VikramError::ToolInput(_)), "{err:?}");
        assert!(err.to_string().contains("`title`"), "{err}");
        let req = tool
            .permission(&json!({"title": "Build done", "body": "tests passed"}))
            .unwrap();
        assert_eq!(req.action, ActionKind::Execute);
        assert_eq!(req.verb, "computer.notify");
        assert!(req.resource.contains("Build done"), "{}", req.resource);
        assert!(req.resource.contains("tests passed"), "{}", req.resource);
        assert_eq!(req.side_effect, SideEffect::LocalMutation);
        assert_eq!(req.originating_trust, Trust::Model);

        // Title-only notifications still produce a resource.
        let req = tool.permission(&json!({"title": "ping"})).unwrap();
        assert!(req.resource.contains("ping"), "{}", req.resource);
    }

    #[test]
    fn clipboard_and_notify_refuse_cleanly_when_no_helper_exists() {
        // Only assert the degradation path on a machine with none of the helpers; where one is
        // installed the call would touch a real clipboard/notification daemon.
        if clipboard_read_helper().is_none()
            && clipboard_write_helper().is_none()
            && which("notify-send").is_none()
        {
            let err = clipboard_read().unwrap_err();
            assert!(
                err.contains("not found") || err.contains("no clipboard helper"),
                "{err}"
            );
            let err = clipboard_write("x").unwrap_err();
            assert!(
                err.contains("not found") || err.contains("no clipboard helper"),
                "{err}"
            );
            let err = notify("t", "").unwrap_err();
            assert!(err.contains("notify-send not found"), "{err}");
            assert!(err.contains("apt install libnotify-bin"), "{err}");
        }
    }

    #[test]
    fn clipboard_and_notify_runs_report_refusals_as_failed_output() {
        let out = ClipboardWrite.run(&json!({"text": ""}), &ctx()).unwrap();
        assert!(!out.ok);
        let out = Notify.run(&json!({"title": "  "}), &ctx()).unwrap();
        assert!(!out.ok);
        // Missing arguments are tool input errors, not provider rejections.
        let err = ClipboardWrite.run(&json!({}), &ctx()).unwrap_err();
        assert!(matches!(err, VikramError::ToolInput(_)), "{err:?}");
        assert!(err.to_string().contains("`text`"), "{err}");
        let err = Notify.run(&json!({}), &ctx()).unwrap_err();
        assert!(matches!(err, VikramError::ToolInput(_)), "{err:?}");
        assert!(err.to_string().contains("`title`"), "{err}");
    }

    // --- PPM parsing and the vision path --------------------------------------------------------
    //
    // None of these need a GPU, `libcactus` or a real `.cact` archive: the frame parser is pure
    // bytes, and the archive lookup is given its directories instead of reading the environment.

    /// The header and body `grim -t ppm` writes: `P6`, width, height, `255`, one newline, pixels.
    fn ppm(width: u32, height: u32, body: &[u8]) -> Vec<u8> {
        let mut bytes = format!("P6\n{width} {height}\n255\n").into_bytes();
        bytes.extend_from_slice(body);
        bytes
    }

    #[test]
    fn a_p6_header_is_read_with_its_dimensions() {
        let frame = parse_ppm(&ppm(2, 1, &[1, 2, 3, 4, 5, 6])).expect("valid PPM");

        assert_eq!(frame.width, 2);
        assert_eq!(frame.height, 1);
        assert_eq!(frame.rgb, vec![1, 2, 3, 4, 5, 6]);
    }

    #[test]
    fn comment_lines_between_header_fields_are_skipped() {
        let mut bytes = b"P6\n# a comment\n2 # another\n1\n255\n".to_vec();
        bytes.extend_from_slice(&[9, 8, 7, 6, 5, 4]);

        let frame = parse_ppm(&bytes).expect("valid PPM with comments");

        assert_eq!((frame.width, frame.height), (2, 1));
        assert_eq!(frame.rgb, vec![9, 8, 7, 6, 5, 4]);
    }

    #[test]
    fn a_truncated_body_is_refused_with_both_sizes() {
        let err = parse_ppm(&ppm(2, 2, &[0; 11])).expect_err("short body");

        assert!(err.contains("truncated"), "{err}");
        assert!(err.contains("12"), "{err}");
        assert!(err.contains("11"), "{err}");
    }

    #[test]
    fn a_wrong_magic_is_not_a_binary_ppm() {
        let mut bytes = b"P3\n1 1\n255\n".to_vec();
        bytes.push(0);

        let err = parse_ppm(&bytes).expect_err("P3 is ASCII, not the binary form");

        assert!(err.contains("P6"), "{err}");
        assert!(err.contains("P3"), "{err}");
    }

    #[test]
    fn a_non_8_bit_maxval_is_refused_rather_than_misread() {
        let mut bytes = b"P6\n1 1\n65535\n".to_vec();
        bytes.extend_from_slice(&[0; 6]);

        let err = parse_ppm(&bytes).expect_err("16-bit samples");

        assert!(err.contains("65535"), "{err}");
        assert!(err.contains("255"), "{err}");
    }

    #[test]
    fn trailing_bytes_after_the_frame_are_refused() {
        let err = parse_ppm(&ppm(1, 1, &[1, 2, 3, 4])).expect_err("one byte too many");

        assert!(err.contains('4'), "{err}");
    }

    #[test]
    fn the_pixels_are_taken_verbatim_even_when_they_look_like_header_syntax() {
        // `0x0A` and `0x23` are whitespace and a comment marker in the header, ordinary samples
        // here; skipping them would shift every following pixel.
        let frame = parse_ppm(&ppm(1, 1, &[b'\n', b'#', 0])).expect("valid PPM");

        assert_eq!(frame.rgb, vec![b'\n', b'#', 0]);
    }

    #[test]
    fn a_header_that_ends_early_is_refused() {
        let err = parse_ppm(b"P6\n1920 1080\n").expect_err("no maxval, no body");

        assert!(err.contains("truncated"), "{err}");
    }

    #[test]
    fn the_missing_archive_names_the_file_and_the_download_command() {
        let dir = tempfile::tempdir().expect("tempdir");

        let err = mirage_weights_in(&[dir.path().to_path_buf()], None).expect_err("no archive");

        assert!(err.contains("mirage.cact"), "{err}");
        assert!(err.contains("cactus download mirage"), "{err}");
    }

    #[test]
    fn a_present_archive_is_resolved_without_reading_the_environment() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("mirage.cact");
        // The resolver only checks the size floor, so a file of the right length will do.
        std::fs::write(&path, vec![0_u8; 12 * 1024 * 1024]).expect("fixture archive");

        let found = mirage_weights_in(&[dir.path().to_path_buf()], None).expect("ready");

        assert_eq!(found, path);
    }

    #[test]
    fn look_refuses_before_capturing_when_the_cactus_switch_is_off() {
        let _guard = crate::config::lock_security_env();
        let home = tempfile::tempdir().expect("home");
        let previous = std::env::var_os("VIKRAM_HOME");
        // SAFETY: the security env lock serialises every test that touches VIKRAM_HOME.
        unsafe { std::env::set_var("VIKRAM_HOME", home.path()) };

        // No voice.json at all is the fresh-install default: off.
        let err = look(&home.path().join("workspace")).expect_err("the switch is off");
        assert!(err.contains("cactus_enabled"), "{err}");
        assert!(
            err.contains("vikram voice config set cactus_enabled true"),
            "{err}"
        );

        // An explicit false is off as well, and `look_at` refuses before reading the image.
        std::fs::write(
            home.path().join("voice.json"),
            r#"{"cactus_enabled": false}"#,
        )
        .unwrap();
        let err = look_at(&home.path().join("missing.ppm")).expect_err("still off");
        assert!(err.contains("cactus_enabled"), "{err}");

        match previous {
            Some(value) => unsafe { std::env::set_var("VIKRAM_HOME", value) },
            None => unsafe { std::env::remove_var("VIKRAM_HOME") },
        }
    }

    #[test]
    fn look_is_registered_as_a_read_of_the_display_or_a_named_file() {
        let registry = ToolRegistry::with_builtins();

        let req = registry
            .get("computer.look")
            .unwrap()
            .permission(&json!({}))
            .unwrap();
        assert_eq!(req.action, ActionKind::Read);
        assert_eq!(req.verb, "computer.look");
        assert_eq!(req.resource, "display");
        assert_eq!(req.side_effect, SideEffect::None);
        assert_eq!(req.originating_trust, Trust::Model);

        let req = registry
            .get("computer.look")
            .unwrap()
            .permission(&json!({"path": "shots/a.ppm"}))
            .unwrap();
        assert_eq!(req.resource, "shots/a.ppm");
        assert_eq!(req.action, ActionKind::Read);

        // A present but non-string path is a refusal to guess, not a silent screen capture.
        let err = registry
            .get("computer.look")
            .unwrap()
            .permission(&json!({"path": 7}))
            .unwrap_err();
        assert!(matches!(err, VikramError::ToolInput(_)), "{err:?}");
        assert!(err.to_string().contains("`path`"), "{err}");
        assert!(err.to_string().contains("number"), "{err}");
    }

    #[test]
    fn the_look_schema_makes_the_image_optional_and_warns_what_the_boxes_mean() {
        let registry = ToolRegistry::with_builtins();
        let spec = registry.get("computer.look").unwrap().spec();

        assert_eq!(spec.name, "computer.look");
        assert_eq!(spec.schema["type"], "object");
        assert!(spec.schema["properties"]["path"].is_object());
        assert!(
            spec.schema.get("required").is_none(),
            "the screen is the default, so nothing is required"
        );
        assert!(spec.description.contains("0–1000"), "{}", spec.description);
        assert!(
            spec.description.contains("not a UI element classifier"),
            "{}",
            spec.description
        );
    }

    #[test]
    fn status_reports_the_vision_sensor_present_or_missing() {
        let out = status();

        assert!(out.contains("\nvision: "), "{out}");
        if mirage_weights().is_ok() {
            assert!(out.contains("Cactus Mirage"), "{out}");
        } else {
            assert!(out.contains("mirage.cact"), "{out}");
        }
    }

    #[test]
    fn a_full_buffer_is_reported_as_the_wrapper_limit_not_a_model_failure() {
        let error = CactusError::Engine {
            call: "cactus_describe",
            code: -1,
            reason: "output buffer is too small: 5708 bytes needed".to_string(),
        };

        let text = describe_failure(error);

        assert!(text.contains("5708"), "{text}");
        assert!(text.contains("INITIAL_CAPACITY"), "{text}");
        assert!(text.contains("vikram-cactus/src/cactus.rs"), "{text}");
    }

    #[test]
    fn any_other_engine_answering_badly_keeps_the_engine_message() {
        let error = CactusError::Engine {
            call: "cactus_describe",
            code: -7,
            reason: "the frame is not one of ours".to_string(),
        };

        let text = describe_failure(error);

        assert!(text.contains("the frame is not one of ours"), "{text}");
        assert!(text.contains("-7"), "{text}");
    }

    /// Not part of the default run: it needs `libcactus`, the Mirage archive and a live desktop.
    ///
    /// Set `VIKRAM_LOOK_TEST_IMAGE` to read a file instead of capturing the screen.
    ///
    /// As of today this FAILS by design of the code it exercises: every measured Mirage record
    /// exceeds the 4096-byte first buffer `vikram-cactus` allocates, and that crate treats the
    /// engine's "output buffer is too small" as fatal. The same frame read through
    /// `vikram-cactus-sys/examples/describe` (which starts at 8192) returns 5708 bytes of JSON, so
    /// this test is the proof harness for the day that constant is raised.
    ///
    /// `CACTUS_LIB_PATH=~/.cache/cactus/engine/4.1.4/libcactus.so \
    ///  CACTUS_MIRAGE_WEIGHTS=/tmp/opencode/models/mirage.cact \
    ///  cargo test -p vikram-runtime look_reads_the_real_screen -- --ignored --nocapture`
    #[test]
    #[ignore = "needs libcactus, mirage.cact and a live desktop"]
    fn look_reads_the_real_screen() {
        let json = match std::env::var_os("VIKRAM_LOOK_TEST_IMAGE") {
            Some(path) => look_at(Path::new(&path)).expect("an image read"),
            None => look(Path::new(".")).expect("a screen read"),
        };

        println!("{json}");
        assert!(
            json.trim_start().starts_with('{'),
            "not a JSON record: {json}"
        );
    }

    #[test]
    fn preshrink_scale_folds_only_frames_beyond_desktop_size() {
        // A desktop frame and anything smaller is described as captured.
        assert_eq!(preshrink_scale(1920, 1080), None);
        assert_eq!(preshrink_scale(1280, 720), None);
        // A 4K capture halves to exactly 1080p.
        assert_eq!(preshrink_scale(3840, 2160), Some(2));
        // 1440p and ultrawide captures shrink under the edge cap too.
        assert_eq!(preshrink_scale(2560, 1440), Some(2));
        assert_eq!(preshrink_scale(3440, 1440), Some(2));
        // A size no tried factor divides is left for the CPU path, not approximated.
        assert_eq!(preshrink_scale(3841, 2160), None);
        // A panoramic strip has few pixels despite its long edge.
        assert_eq!(preshrink_scale(4000, 400), None);
        // A frame that would shrink below the usable side is refused.
        assert_eq!(preshrink_scale(3840, 300), None);
    }

    #[test]
    fn rgb_rgba_round_trip_preserves_every_channel() {
        let rgb = vec![1u8, 2, 3, 250, 128, 0, 7, 9, 11];
        let rgba = rgb_to_rgba(&rgb);
        assert_eq!(rgba.len(), 12);
        assert_eq!(&rgba[3..4], &[255]);
        assert_eq!(rgba_to_rgb(&rgba).expect("whole pixels"), rgb);
        assert!(rgba_to_rgb(&rgba[..5]).is_none(), "not whole pixels");
    }

    #[cfg(unix)]
    #[test]
    fn run_raw_drains_large_stdout_without_pipe_deadlock() {
        let started = Instant::now();
        let output = run_raw(
            "sh",
            &["-c", "yes x | head -c 200000"],
            None,
            Duration::from_secs(5),
            None,
        )
        .expect(">128 KB stdout must complete without deadlocking");
        assert!(
            started.elapsed() < Duration::from_secs(4),
            "command should finish promptly, not wait for timeout"
        );
        assert!(output.status.success(), "{output:?}");
        assert_eq!(output.stdout.len(), 200_000);
    }
}
