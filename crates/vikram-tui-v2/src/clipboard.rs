//! Pure-Rust OSC 52 + native external clipboard helper for Vikram TUI v2.

use std::io::Write;
use std::process::{Command, Stdio};

const BASE64_ALPHABET: &[u8; 64] =
    b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Encode arbitrary bytes as standard Base64 with `=` padding.
pub fn base64_encode(bytes: &[u8]) -> String {
    if bytes.is_empty() {
        return String::new();
    }
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let triple = (b0 << 16) | (b1 << 8) | b2;

        out.push(BASE64_ALPHABET[((triple >> 18) & 0x3f) as usize] as char);
        out.push(BASE64_ALPHABET[((triple >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(BASE64_ALPHABET[((triple >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(BASE64_ALPHABET[(triple & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

pub(crate) fn osc52_sequence_with_tmux(text: &str, in_tmux: bool) -> String {
    let encoded = base64_encode(text.as_bytes());
    if in_tmux {
        format!("\x1bPtmux;\x1b\x1b]52;c;{encoded}\x07\x1b\\")
    } else {
        format!("\x1b]52;c;{encoded}\x07")
    }
}

/// Build an OSC 52 clipboard escape sequence for `text` (wrapping in tmux DCS passthrough when `$TMUX` is set).
pub fn osc52_sequence(text: &str) -> String {
    osc52_sequence_with_tmux(text, std::env::var_os("TMUX").is_some())
}

fn try_spawn_clipboard_helper(program: &str, args: &[&str], data: &[u8]) -> bool {
    let Ok(mut child) = Command::new(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(data);
        let _ = stdin.flush();
    }
    let _ = child.wait();
    true
}

/// Copy `text` to the clipboard via OSC 52 stdout write and a non-blocking external helper thread.
///
/// Returns `false` when `text` is empty, otherwise `true`.
pub fn copy_to_clipboard(text: &str) -> bool {
    if text.is_empty() {
        return false;
    }

    let seq = osc52_sequence(text);
    {
        let mut out = std::io::stdout().lock();
        let _ = out.write_all(seq.as_bytes());
        let _ = out.flush();
    }

    let payload = text.as_bytes().to_vec();
    let _ = std::thread::spawn(move || {
        #[cfg(target_os = "macos")]
        {
            let _ = try_spawn_clipboard_helper("pbcopy", &[], &payload);
        }
        #[cfg(target_os = "linux")]
        {
            if std::env::var_os("WAYLAND_DISPLAY").is_some()
                && try_spawn_clipboard_helper("wl-copy", &[], &payload)
            {
                return;
            }
            if try_spawn_clipboard_helper("xclip", &["-selection", "clipboard"], &payload) {
                return;
            }
            let _ = try_spawn_clipboard_helper("xsel", &["--clipboard", "--input"], &payload);
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        {
            let _ = payload;
        }
    });

    true
}

/// Maximum image payload accepted from the system clipboard (20 MiB).
pub const MAX_CLIPBOARD_IMAGE_BYTES: usize = 20 * 1024 * 1024;

/// Image bytes and normalized metadata read from the system clipboard.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClipboardImage {
    pub media_type: String,
    pub extension: String,
    pub bytes: Vec<u8>,
}

const SUPPORTED_IMAGE_MIMES: &[(&str, &str, &str)] = &[
    ("image/png", "image/png", "png"),
    ("image/jpeg", "image/jpeg", "jpg"),
    ("image/jpg", "image/jpeg", "jpg"),
    ("image/webp", "image/webp", "webp"),
    ("image/gif", "image/gif", "gif"),
];

fn select_supported_image_mime_with_raw(
    types_output: &str,
) -> Option<(&'static str, &'static str, &'static str)> {
    SUPPORTED_IMAGE_MIMES.iter().copied().find(|(raw, _, _)| {
        types_output
            .split_whitespace()
            .any(|tok| tok.eq_ignore_ascii_case(raw))
    })
}

/// Select the highest-priority supported image MIME type from `wl-paste --list-types` or
/// `xclip -t TARGETS -o` output, returning `(normalized_media_type, file_extension)`.
pub fn select_supported_image_mime(types_output: &str) -> Option<(&'static str, &'static str)> {
    select_supported_image_mime_with_raw(types_output).map(|(_, media_type, ext)| (media_type, ext))
}

fn run_clipboard_read(program: &str, args: &[&str]) -> Option<Vec<u8>> {
    let output = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    Some(output.stdout)
}

#[cfg(target_os = "linux")]
fn read_linux_clipboard_image_with(
    list_program: &str,
    list_args: &[&str],
    read_program: &str,
    read_args_prefix: &[&str],
    read_args_suffix: &[&str],
) -> Option<ClipboardImage> {
    let types_bytes = run_clipboard_read(list_program, list_args)?;
    let types_str = String::from_utf8_lossy(&types_bytes);
    let (raw_mime, media_type, ext) = select_supported_image_mime_with_raw(&types_str)?;
    let mut args = Vec::with_capacity(read_args_prefix.len() + 1 + read_args_suffix.len());
    args.extend_from_slice(read_args_prefix);
    args.push(raw_mime);
    args.extend_from_slice(read_args_suffix);
    let bytes = run_clipboard_read(read_program, &args)?;
    if bytes.is_empty() || bytes.len() > MAX_CLIPBOARD_IMAGE_BYTES {
        return None;
    }
    Some(ClipboardImage {
        media_type: media_type.to_owned(),
        extension: ext.to_owned(),
        bytes,
    })
}

/// Read an image from the system clipboard (Wayland `wl-paste` or X11 `xclip`),
/// rejecting empty payloads or images larger than 20 MiB.
pub fn read_clipboard_image() -> Option<ClipboardImage> {
    #[cfg(target_os = "linux")]
    {
        if std::env::var_os("WAYLAND_DISPLAY").is_some()
            && let Some(img) = read_linux_clipboard_image_with(
                "wl-paste",
                &["--list-types"],
                "wl-paste",
                &["--type"],
                &[],
            )
        {
            return Some(img);
        }
        if let Some(img) = read_linux_clipboard_image_with(
            "xclip",
            &["-selection", "clipboard", "-t", "TARGETS", "-o"],
            "xclip",
            &["-selection", "clipboard", "-t"],
            &["-o"],
        ) {
            return Some(img);
        }
    }
    None
}

/// Read UTF-8 text from the system clipboard (`wl-paste`, `xclip`/`xsel`, or `pbpaste`).
pub fn read_clipboard_text() -> Option<String> {
    #[cfg(target_os = "macos")]
    {
        return run_clipboard_read("pbpaste", &[])
            .and_then(|b| String::from_utf8(b).ok())
            .filter(|s| !s.is_empty());
    }
    #[cfg(target_os = "linux")]
    {
        if std::env::var_os("WAYLAND_DISPLAY").is_some()
            && let Some(text) = run_clipboard_read("wl-paste", &["--no-newline"])
                .and_then(|b| String::from_utf8(b).ok())
                .filter(|s| !s.is_empty())
        {
            return Some(text);
        }
        if let Some(text) = run_clipboard_read("xclip", &["-selection", "clipboard", "-o"])
            .and_then(|b| String::from_utf8(b).ok())
            .filter(|s| !s.is_empty())
        {
            return Some(text);
        }
        if let Some(text) = run_clipboard_read("xsel", &["--clipboard", "--output"])
            .and_then(|b| String::from_utf8(b).ok())
            .filter(|s| !s.is_empty())
        {
            return Some(text);
        }
        None
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_encodes_empty_ascii_and_utf8() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"hello"), "aGVsbG8=");
        // Multi-byte UTF-8: "héllo 🦀" -> [68, c3, a9, 6c, 6c, 6f, 20, f0, 9f, a6, 80]
        assert_eq!(base64_encode("héllo 🦀".as_bytes()), "aMOpbGxvIPCfpoA=");
    }

    #[test]
    fn osc52_sequence_formats_plain_and_tmux_passthrough() {
        assert_eq!(
            osc52_sequence_with_tmux("hello", false),
            "\x1b]52;c;aGVsbG8=\x07"
        );
        assert_eq!(
            osc52_sequence_with_tmux("hello", true),
            "\x1bPtmux;\x1b\x1b]52;c;aGVsbG8=\x07\x1b\\"
        );
        let seq = osc52_sequence("hello");
        assert!(seq.contains("52;c;aGVsbG8="));
    }

    #[test]
    fn copy_to_clipboard_returns_false_on_empty() {
        assert!(!copy_to_clipboard(""));
    }
}
