//! Deterministic ~1ms local grammar for instant desktop/browser commands.
//!
//! [`parse_instant_command`] matches a narrow, strictly-validated set of
//! unambiguous commands (`scroll up/down`, `next/prev tab`, `zoom in/out/reset`,
//! `back/forward/reload`, `open <url/app>`, local time/date, media/volume,
//! `lock screen`, and exact `stop`) so they can execute without a model
//! round-trip. Any compound, ambiguous, or invalid phrase returns `None` so the
//! normal planner handles it.

use serde::{Deserialize, Serialize};

/// Default number of scroll notches when no amount is specified.
pub const DEFAULT_SCROLL_NOTCHES: u32 = 3;
/// Maximum number of scroll notches accepted by the instant grammar.
pub const MAX_SCROLL_NOTCHES: u32 = 30;
/// Maximum number of pages accepted by the instant grammar.
pub const MAX_SCROLL_PAGES: u32 = 10;
/// Maximum length of an `open <app>` target name.
pub const MAX_OPEN_APP_CHARS: usize = 60;
/// Maximum length of an `open <url>` target.
pub const MAX_OPEN_URL_CHARS: usize = 2048;
/// Maximum volume percentage accepted by [`InstantAction::SetVolume`].
pub const MAX_VOLUME_PERCENT: u8 = 100;
/// Step size (percentage points) used by [`InstantAction::VolumeUp`] and
/// [`InstantAction::VolumeDown`].
pub const VOLUME_STEP_PERCENT: u8 = 5;

/// Direction for [`InstantAction::Scroll`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScrollDirection {
    Up,
    Down,
}

/// Amount for [`InstantAction::Scroll`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum ScrollAmount {
    Notches(u32),
    Pages(u32),
    HalfPage,
}

/// Strictly validated target for [`InstantAction::Open`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "target", rename_all = "snake_case")]
pub enum OpenTarget {
    Url(String),
    App(String),
}

/// Deterministic action produced by [`parse_instant_command`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum InstantAction {
    Scroll {
        direction: ScrollDirection,
        amount: ScrollAmount,
    },
    NextTab,
    PrevTab,
    ZoomIn,
    ZoomOut,
    ZoomReset,
    Back,
    Forward,
    Reload,
    Open(OpenTarget),
    /// Local clock query, answered without touching desktop state.
    Time,
    /// Local date query, answered without touching desktop state.
    Date,
    /// Raise the default audio sink by [`VOLUME_STEP_PERCENT`].
    VolumeUp,
    /// Lower the default audio sink by [`VOLUME_STEP_PERCENT`].
    VolumeDown,
    /// Set the default audio sink to an absolute percentage (`0..=100`).
    SetVolume {
        level: u8,
    },
    /// Mute the default audio sink.
    Mute,
    /// Unmute the default audio sink.
    Unmute,
    /// Toggle play/pause for the active media player.
    PlayPause,
    /// Pause the active media player.
    Pause,
    /// Resume the active media player.
    Resume,
    /// Skip to the next media track.
    NextTrack,
    /// Go back to the previous media track.
    PreviousTrack,
    /// Lock the current desktop session.
    Lock,
    /// Stop voice listening; only matched for the exact conservative phrases.
    StopListening,
}

/// Parses `text` against the deterministic local instant-command grammar.
///
/// Returns `None` for empty inputs, multi-clause tasks, shell/URL injection
/// attempts, or anything outside the supported command set.
pub fn parse_instant_command(text: &str) -> Option<InstantAction> {
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_OPEN_URL_CHARS + 16 {
        return None;
    }

    // Reject control characters and obvious multi-clause / shell punctuation
    // early (except ':' which is allowed in http/https URLs, and a trailing
    // '?' which is stripped with the other sentence punctuation below).
    if trimmed.chars().any(|c| {
        c.is_control()
            || matches!(
                c,
                ';' | ',' | '`' | '$' | '|' | '>' | '<' | '{' | '}' | '[' | ']'
            )
    }) {
        return None;
    }

    let normalized = trimmed.replace('\u{2019}', "'");
    let cleaned = strip_polite_affixes(&normalized);
    if cleaned.is_empty() {
        return None;
    }

    let lower = cleaned.to_ascii_lowercase();

    // `open <url/app>` preserves original casing of the target.
    if let Some(rest) = strip_ci_prefix(cleaned, "open ") {
        return parse_open(rest).map(InstantAction::Open);
    }

    if let Some(action) = parse_scroll(&lower) {
        return Some(action);
    }
    if let Some(action) = parse_tab(&lower) {
        return Some(action);
    }
    if let Some(action) = parse_zoom(&lower) {
        return Some(action);
    }
    if let Some(action) = parse_nav(&lower) {
        return Some(action);
    }
    if let Some(action) = parse_time_date(&lower) {
        return Some(action);
    }
    if let Some(action) = parse_volume(&lower) {
        return Some(action);
    }
    if let Some(action) = parse_media(&lower) {
        return Some(action);
    }
    if let Some(action) = parse_lock_and_stop(&lower) {
        return Some(action);
    }

    None
}

fn strip_polite_affixes(s: &str) -> &str {
    let mut cur = s.trim();
    loop {
        let next = if let Some(rest) = strip_ci_prefix(cur, "please ") {
            rest.trim_start()
        } else if let Some(rest) = strip_ci_prefix(cur, "can you ") {
            rest.trim_start()
        } else if let Some(rest) = strip_ci_prefix(cur, "could you ") {
            rest.trim_start()
        } else {
            break;
        };
        cur = next;
    }

    cur = cur.trim_end_matches(['.', '!', '?']).trim_end();
    if let Some(head) = strip_ci_suffix(cur, " please") {
        cur = head.trim_end();
    }
    cur
}

fn strip_ci_prefix<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    if s.len() < prefix.len() || !s.is_char_boundary(prefix.len()) {
        return None;
    }
    let (head, tail) = s.split_at(prefix.len());
    if head.eq_ignore_ascii_case(prefix) {
        Some(tail)
    } else {
        None
    }
}

fn strip_ci_suffix<'a>(s: &'a str, suffix: &str) -> Option<&'a str> {
    if s.len() < suffix.len() {
        return None;
    }
    let split_at = s.len() - suffix.len();
    if !s.is_char_boundary(split_at) {
        return None;
    }
    let (head, tail) = s.split_at(split_at);
    if tail.eq_ignore_ascii_case(suffix) {
        Some(head)
    } else {
        None
    }
}

fn contains_tasky_connector(lower: &str) -> bool {
    lower.split_whitespace().any(|word| {
        matches!(
            word,
            "and"
                | "then"
                | "in"
                | "into"
                | "on"
                | "onto"
                | "with"
                | "for"
                | "from"
                | "at"
                | "about"
                | "after"
                | "before"
                | "until"
                | "so"
                | "that"
                | "which"
                | "if"
                | "or"
        )
    })
}

fn parse_scroll(lower: &str) -> Option<InstantAction> {
    let tokens: Vec<&str> = lower.split_whitespace().collect();
    match tokens.as_slice() {
        ["page", "up"] => {
            return Some(InstantAction::Scroll {
                direction: ScrollDirection::Up,
                amount: ScrollAmount::Pages(1),
            });
        }
        ["page", "down"] => {
            return Some(InstantAction::Scroll {
                direction: ScrollDirection::Down,
                amount: ScrollAmount::Pages(1),
            });
        }
        _ => {}
    }

    if tokens.first().copied() != Some("scroll") {
        return None;
    }

    let direction = match tokens.get(1).copied()? {
        "up" => ScrollDirection::Up,
        "down" => ScrollDirection::Down,
        _ => return None,
    };

    let mut rest = &tokens[2..];
    if rest.first().copied() == Some("by") {
        rest = &rest[1..];
    }

    let amount = match rest {
        [] => ScrollAmount::Notches(DEFAULT_SCROLL_NOTCHES),
        ["a", "bit"] | ["a", "little"] | ["a", "little", "bit"] => ScrollAmount::Notches(1),
        ["a", "lot"] | ["more"] => ScrollAmount::Notches(6),
        ["half", "page"] | ["half", "a", "page"] => ScrollAmount::HalfPage,
        ["a", "page"] | ["a", "full", "page"] | ["one", "page"] => ScrollAmount::Pages(1),
        [n] => {
            let count = parse_small_count(n)?;
            ScrollAmount::Notches(count.clamp(1, MAX_SCROLL_NOTCHES))
        }
        [n, unit]
            if matches!(
                *unit,
                "times" | "notches" | "notch" | "steps" | "step" | "lines" | "line"
            ) =>
        {
            let count = parse_small_count(n)?;
            ScrollAmount::Notches(count.clamp(1, MAX_SCROLL_NOTCHES))
        }
        [n, unit] if matches!(*unit, "page" | "pages" | "screen" | "screens") => {
            let count = parse_small_count(n)?;
            ScrollAmount::Pages(count.clamp(1, MAX_SCROLL_PAGES))
        }
        _ => return None,
    };

    Some(InstantAction::Scroll { direction, amount })
}

fn parse_small_count(token: &str) -> Option<u32> {
    match token {
        "a" | "one" => Some(1),
        "two" => Some(2),
        "three" => Some(3),
        "four" => Some(4),
        "five" => Some(5),
        _ => token.parse::<u32>().ok().filter(|&n| n > 0),
    }
}

fn parse_tab(lower: &str) -> Option<InstantAction> {
    let tokens: Vec<&str> = lower.split_whitespace().collect();
    let rest = match tokens.as_slice() {
        ["next", "tab"]
        | ["switch", "to", "next", "tab"]
        | ["go", "to", "next", "tab"]
        | ["switch", "to", "the", "next", "tab"]
        | ["go", "to", "the", "next", "tab"] => {
            return Some(InstantAction::NextTab);
        }
        ["prev", "tab"]
        | ["previous", "tab"]
        | ["switch", "to", "prev", "tab"]
        | ["switch", "to", "previous", "tab"]
        | ["go", "to", "prev", "tab"]
        | ["go", "to", "previous", "tab"]
        | ["switch", "to", "the", "prev", "tab"]
        | ["switch", "to", "the", "previous", "tab"]
        | ["go", "to", "the", "prev", "tab"]
        | ["go", "to", "the", "previous", "tab"] => {
            return Some(InstantAction::PrevTab);
        }
        _ => None,
    };
    rest
}

fn parse_zoom(lower: &str) -> Option<InstantAction> {
    match lower.split_whitespace().collect::<Vec<_>>().as_slice() {
        ["zoom", "in"] => Some(InstantAction::ZoomIn),
        ["zoom", "out"] => Some(InstantAction::ZoomOut),
        ["zoom", "reset"] | ["reset", "zoom"] => Some(InstantAction::ZoomReset),
        _ => None,
    }
}

fn parse_nav(lower: &str) -> Option<InstantAction> {
    match lower.split_whitespace().collect::<Vec<_>>().as_slice() {
        ["back"] | ["go", "back"] => Some(InstantAction::Back),
        ["forward"] | ["go", "forward"] => Some(InstantAction::Forward),
        ["reload"]
        | ["refresh"]
        | ["reload", "page"]
        | ["reload", "the", "page"]
        | ["reload", "this", "page"]
        | ["refresh", "page"]
        | ["refresh", "the", "page"]
        | ["refresh", "this", "page"] => Some(InstantAction::Reload),
        _ => None,
    }
}

fn parse_time_date(lower: &str) -> Option<InstantAction> {
    let tokens: Vec<&str> = lower.split_whitespace().collect();
    match tokens.as_slice() {
        ["time"]
        | ["what", "time"]
        | ["what", "time", "is", "it"]
        | ["what", "time", "is", "it", "now"]
        | ["what", "is", "the", "time"]
        | ["what's", "the", "time"]
        | ["what", "is", "the", "time", "now"]
        | ["what's", "the", "time", "now"]
        | ["current", "time"]
        | ["tell", "me", "the", "time"] => Some(InstantAction::Time),
        ["date"]
        | ["today's", "date"]
        | ["todays", "date"]
        | ["date", "today"]
        | ["current", "date"]
        | ["what's", "the", "date"]
        | ["what", "is", "the", "date"]
        | ["what's", "the", "date", "today"]
        | ["what", "is", "the", "date", "today"]
        | ["what", "date", "is", "it"]
        | ["what", "date", "is", "it", "today"]
        | ["what", "day", "is", "it"]
        | ["what", "day", "is", "today"]
        | ["what's", "today's", "date"]
        | ["what", "is", "today's", "date"]
        | ["what's", "todays", "date"]
        | ["what", "is", "todays", "date"]
        | ["tell", "me", "the", "date"]
        | ["tell", "me", "today's", "date"]
        | ["tell", "me", "todays", "date"]
        | ["tell", "me", "the", "date", "today"] => Some(InstantAction::Date),
        _ => None,
    }
}

fn parse_volume_token(token: &str) -> Option<u8> {
    let digits = token.strip_suffix('%').unwrap_or(token);
    if digits.is_empty() || !digits.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let level = digits.parse::<u8>().ok()?;
    (level <= MAX_VOLUME_PERCENT).then_some(level)
}

fn parse_volume_level(tokens: &[&str]) -> Option<u8> {
    let tokens = match tokens.first().copied() {
        Some("to") | Some("at") => &tokens[1..],
        _ => tokens,
    };
    match tokens {
        [level] => parse_volume_token(level),
        [level, "percent" | "%"] => parse_volume_token(level),
        _ => None,
    }
}

fn parse_volume(lower: &str) -> Option<InstantAction> {
    let tokens: Vec<&str> = lower.split_whitespace().collect();
    match tokens.as_slice() {
        ["volume", "up"]
        | ["turn", "volume", "up"]
        | ["turn", "the", "volume", "up"]
        | ["increase", "volume"]
        | ["increase", "the", "volume"]
        | ["raise", "volume"]
        | ["raise", "the", "volume"] => return Some(InstantAction::VolumeUp),
        ["volume", "down"]
        | ["turn", "volume", "down"]
        | ["turn", "the", "volume", "down"]
        | ["decrease", "volume"]
        | ["decrease", "the", "volume"]
        | ["lower", "volume"]
        | ["lower", "the", "volume"]
        | ["reduce", "volume"]
        | ["reduce", "the", "volume"] => return Some(InstantAction::VolumeDown),
        ["mute"]
        | ["mute", "sound"]
        | ["mute", "audio"]
        | ["mute", "volume"]
        | ["mute", "it"]
        | ["mute", "the", "sound"]
        | ["mute", "the", "audio"]
        | ["mute", "the", "volume"] => return Some(InstantAction::Mute),
        ["unmute"]
        | ["unmute", "sound"]
        | ["unmute", "audio"]
        | ["unmute", "volume"]
        | ["unmute", "it"]
        | ["unmute", "the", "sound"]
        | ["unmute", "the", "audio"]
        | ["unmute", "the", "volume"] => return Some(InstantAction::Unmute),
        _ => {}
    }

    let rest = match tokens.as_slice() {
        ["set", "volume", tail @ ..] => tail,
        ["set", "the", "volume", tail @ ..] => tail,
        ["volume", tail @ ..] if !tail.is_empty() => tail,
        _ => return None,
    };
    let level = parse_volume_level(rest)?;
    Some(InstantAction::SetVolume { level })
}

fn parse_media(lower: &str) -> Option<InstantAction> {
    let tokens: Vec<&str> = lower.split_whitespace().collect();
    match tokens.as_slice() {
        ["play"]
        | ["play/pause"]
        | ["play", "pause"]
        | ["play", "or", "pause"]
        | ["toggle", "playback"]
        | ["toggle", "play/pause"] => Some(InstantAction::PlayPause),
        ["pause"]
        | ["pause", "it"]
        | ["pause", "this"]
        | ["pause", "that"]
        | ["pause", "music"]
        | ["pause", "song"]
        | ["pause", "video"]
        | ["pause", "media"]
        | ["pause", "playback"]
        | ["pause", "the", "music"]
        | ["pause", "the", "song"]
        | ["pause", "the", "video"]
        | ["pause", "the", "media"]
        | ["pause", "the", "playback"] => Some(InstantAction::Pause),
        ["resume"]
        | ["resume", "it"]
        | ["resume", "music"]
        | ["resume", "song"]
        | ["resume", "video"]
        | ["resume", "media"]
        | ["resume", "playback"]
        | ["resume", "the", "music"]
        | ["resume", "the", "song"]
        | ["resume", "the", "video"]
        | ["resume", "the", "media"]
        | ["resume", "the", "playback"]
        | ["unpause"]
        | ["continue", "playing"] => Some(InstantAction::Resume),
        ["next", "track"]
        | ["next", "song"]
        | ["next", "video"]
        | ["next", "media"]
        | ["skip", "track"]
        | ["skip", "song"]
        | ["skip", "video"]
        | ["skip", "media"] => Some(InstantAction::NextTrack),
        ["previous", "track"]
        | ["previous", "song"]
        | ["previous", "video"]
        | ["previous", "media"]
        | ["prev", "track"]
        | ["prev", "song"]
        | ["prev", "video"]
        | ["prev", "media"]
        | ["last", "track"]
        | ["last", "song"] => Some(InstantAction::PreviousTrack),
        _ => None,
    }
}

fn parse_lock_and_stop(lower: &str) -> Option<InstantAction> {
    match lower.split_whitespace().collect::<Vec<_>>().as_slice() {
        ["lock", "screen"]
        | ["lock", "the", "screen"]
        | ["lock", "my", "screen"]
        | ["lock", "computer"]
        | ["lock", "the", "computer"]
        | ["lock", "my", "computer"]
        | ["lock", "pc"]
        | ["lock", "the", "pc"]
        | ["lock", "my", "pc"]
        | ["lock", "system"]
        | ["lock", "the", "system"]
        | ["lock", "my", "system"] => Some(InstantAction::Lock),
        ["stop"] | ["stop", "listening"] => Some(InstantAction::StopListening),
        _ => None,
    }
}

fn parse_open(raw_target: &str) -> Option<OpenTarget> {
    let target = raw_target.trim();
    if target.is_empty() {
        return None;
    }

    // Reject shell/URL injection characters and embedded whitespace in URLs.
    if target
        .chars()
        .any(|c| matches!(c, '&' | '(' | ')' | '"' | '\'' | '\\'))
    {
        return None;
    }

    // Explicit scheme check: only http:// and https:// are allowed.
    if target.contains("://") {
        if validate_http_url(target) {
            return Some(OpenTarget::Url(target.to_string()));
        }
        return None;
    }

    // Reject any other colon-prefixed scheme like `javascript:`, `file:`, `data:`.
    if target.contains(':') {
        return None;
    }

    // Bare domain/URL like `github.com` or `docs.rs/tokio` (no spaces).
    if !target.contains(char::is_whitespace) && looks_like_bare_url(target) {
        let candidate = format!("https://{target}");
        if validate_http_url(&candidate) {
            return Some(OpenTarget::Url(candidate));
        }
        return None;
    }

    // Otherwise treat as an application name, strictly validated.
    let app = strip_leading_article(target).trim();
    if app.is_empty() || app.len() > MAX_OPEN_APP_CHARS {
        return None;
    }
    let normalized_app = app.split_whitespace().collect::<Vec<_>>().join(" ");
    if !normalized_app
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphanumeric())
    {
        return None;
    }
    let app_lower = normalized_app.to_ascii_lowercase();
    if contains_tasky_connector(&app_lower) || app_lower.split_whitespace().any(|w| w == "to") {
        return None;
    }
    if !normalized_app
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, ' ' | '.' | '-' | '_' | '+'))
    {
        return None;
    }

    Some(OpenTarget::App(normalized_app))
}

fn strip_leading_article(s: &str) -> &str {
    for article in ["the ", "a ", "an ", "my "] {
        if let Some(rest) = strip_ci_prefix(s, article) {
            return rest;
        }
    }
    s
}

fn looks_like_bare_url(s: &str) -> bool {
    let host_part = s.split('/').next().unwrap_or(s);
    if host_part.is_empty() || host_part.starts_with('.') || host_part.ends_with('.') {
        return false;
    }
    let Some((_prefix, tld)) = host_part.rsplit_once('.') else {
        return false;
    };
    // Do not turn `.app` or `.exe` into https:// URLs.
    if tld.eq_ignore_ascii_case("app") || tld.eq_ignore_ascii_case("exe") {
        return false;
    }
    (2..=24).contains(&tld.len()) && tld.chars().all(|c| c.is_ascii_alphabetic())
}

fn validate_http_url(url: &str) -> bool {
    if url.len() > MAX_OPEN_URL_CHARS || url.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return false;
    }

    let rest = if let Some(r) = strip_ci_prefix(url, "https://") {
        r
    } else if let Some(r) = strip_ci_prefix(url, "http://") {
        r
    } else {
        return false;
    };

    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') {
        return false;
    }

    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) => {
            if p.is_empty() || !p.chars().all(|c| c.is_ascii_digit()) {
                return false;
            }
            if p.parse::<u16>().ok().filter(|&n| n > 0).is_none() {
                return false;
            }
            (h, Some(p))
        }
        None => (authority, None),
    };
    let _ = port;

    if host.is_empty() || host.starts_with('.') || host.ends_with('.') || host.contains("..") {
        return false;
    }

    host.split('.').all(|label| {
        !label.is_empty()
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
    })
}

/// Best-effort synchronous probe of the active window's `(class, title)` for Layer-0 safety.
pub(crate) fn probe_active_window_sync() -> (Option<String>, Option<String>) {
    use std::process::{Command, Stdio};
    vikram_sandbox::host_ui("desktop safety probe reads the host window manager");

    let has_wayland = std::env::var("WAYLAND_DISPLAY")
        .map(|s| !s.is_empty())
        .unwrap_or(false);
    let has_hypr_sig = std::env::var("HYPRLAND_INSTANCE_SIGNATURE")
        .map(|s| !s.is_empty())
        .unwrap_or(false);

    if (has_wayland || has_hypr_sig)
        && let Ok(output) = Command::new("hyprctl")
            .args(["activewindow", "-j"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .output()
        && output.status.success()
        && let Ok(val) = serde_json::from_slice::<serde_json::Value>(&output.stdout)
    {
        let extract = |primary: &str, fallback: &str| -> Option<String> {
            val.get(primary)
                .or_else(|| val.get(fallback))
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        };
        return (
            extract("class", "initialClass"),
            extract("title", "initialTitle"),
        );
    }

    if let Ok(win_id_out) = Command::new("xdotool")
        .arg("getactivewindow")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        && win_id_out.status.success()
    {
        let win_id = String::from_utf8_lossy(&win_id_out.stdout)
            .trim()
            .to_owned();
        if !win_id.is_empty() {
            let class = Command::new("xdotool")
                .args(["getwindowclassname", &win_id])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .output()
                .ok()
                .filter(|o| o.status.success())
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
                .filter(|s| !s.is_empty());
            let title = Command::new("xdotool")
                .args(["getwindowname", &win_id])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .output()
                .ok()
                .filter(|o| o.status.success())
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
                .filter(|s| !s.is_empty());
            return (class, title);
        }
    }

    (None, None)
}

/// Checks Layer-0 desktop reflex safety before synthetic keyboard/pointer input.
pub(crate) fn check_instant_action_safety(
    action: &InstantAction,
    active_class: Option<&str>,
    active_title: Option<&str>,
) -> std::result::Result<(), String> {
    let (action_kind, detail) = match action {
        InstantAction::Open(_)
        | InstantAction::Time
        | InstantAction::Date
        | InstantAction::VolumeUp
        | InstantAction::VolumeDown
        | InstantAction::SetVolume { .. }
        | InstantAction::Mute
        | InstantAction::Unmute
        | InstantAction::PlayPause
        | InstantAction::Pause
        | InstantAction::Resume
        | InstantAction::NextTrack
        | InstantAction::PreviousTrack
        | InstantAction::Lock
        | InstantAction::StopListening => return Ok(()),
        InstantAction::Scroll { .. } => ("scroll", None),
        InstantAction::NextTab => ("key", Some("ctrl+Tab")),
        InstantAction::PrevTab => ("key", Some("ctrl+shift+Tab")),
        InstantAction::ZoomIn => ("key", Some("ctrl+equal")),
        InstantAction::ZoomOut => ("key", Some("ctrl+minus")),
        InstantAction::ZoomReset => ("key", Some("ctrl+0")),
        InstantAction::Back => ("key", Some("alt+Left")),
        InstantAction::Forward => ("key", Some("alt+Right")),
        InstantAction::Reload => ("key", Some("ctrl+r")),
    };

    crate::computer::evaluate_desktop_reflex(active_class, active_title, action_kind, detail)
}

/// What an instant command produced: a locally computed text answer (time/date/stop)
/// or a desktop/system action that was executed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstantOutcome {
    Reply(String),
    Executed(String),
}

/// The host dispatch target an instant action needs, for callers that route system
/// actions themselves instead of executing them in-process.
pub fn instant_dispatch_target(action: &InstantAction) -> Option<&'static str> {
    match action {
        InstantAction::VolumeUp
        | InstantAction::VolumeDown
        | InstantAction::SetVolume { .. }
        | InstantAction::Mute
        | InstantAction::Unmute => Some("audio:wpctl|pactl|amixer"),
        InstantAction::PlayPause
        | InstantAction::Pause
        | InstantAction::Resume
        | InstantAction::NextTrack
        | InstantAction::PreviousTrack => Some("media:playerctl"),
        InstantAction::Lock => Some("session:loginctl|xdg-screensaver|dm-tool"),
        _ => None,
    }
}

fn action_requires_desktop_safety(action: &InstantAction) -> bool {
    matches!(
        action,
        InstantAction::Scroll { .. }
            | InstantAction::NextTab
            | InstantAction::PrevTab
            | InstantAction::ZoomIn
            | InstantAction::ZoomOut
            | InstantAction::ZoomReset
            | InstantAction::Back
            | InstantAction::Forward
            | InstantAction::Reload
    )
}

struct LocalClock {
    year: i64,
    month: u32,
    day: u32,
    hour: u32,
    minute: u32,
    weekday: &'static str,
}

fn month_name(month: u32) -> &'static str {
    match month {
        1 => "January",
        2 => "February",
        3 => "March",
        4 => "April",
        5 => "May",
        6 => "June",
        7 => "July",
        8 => "August",
        9 => "September",
        10 => "October",
        11 => "November",
        12 => "December",
        _ => "unknown",
    }
}

fn format_clock_reply(hour: u32, minute: u32) -> String {
    let (h12, suffix) = match hour {
        0 => (12, "AM"),
        1..=11 => (hour, "AM"),
        12 => (12, "PM"),
        _ => (hour - 12, "PM"),
    };
    format!("It's {h12}:{minute:02} {suffix}.")
}

fn format_date_reply(weekday: &str, day: u32, month: u32, year: i64) -> String {
    format!("Today is {weekday}, {day} {} {year}.", month_name(month))
}

fn local_now_parts() -> LocalClock {
    vikram_sandbox::host_ui("instant time/date reads the host local clock");
    use std::process::{Command, Stdio};

    let from_date = Command::new("date")
        .args(["+%Y|%m|%d|%H|%M|%u"])
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .ok()
        .filter(|out| out.status.success())
        .and_then(|out| {
            let text = String::from_utf8_lossy(&out.stdout);
            let parts: Vec<&str> = text.trim().split('|').collect();
            if parts.len() != 6 {
                return None;
            }
            let year = parts[0].parse::<i64>().ok()?;
            let month = parts[1].parse::<u32>().ok()?;
            let day = parts[2].parse::<u32>().ok()?;
            let hour = parts[3].parse::<u32>().ok()?;
            let minute = parts[4].parse::<u32>().ok()?;
            let weekday = match parts[5] {
                "1" => "Monday",
                "2" => "Tuesday",
                "3" => "Wednesday",
                "4" => "Thursday",
                "5" => "Friday",
                "6" => "Saturday",
                "7" => "Sunday",
                _ => return None,
            };
            ((1..=12).contains(&month) && (1..=31).contains(&day) && hour < 24 && minute < 60)
                .then_some(LocalClock {
                    year,
                    month,
                    day,
                    hour,
                    minute,
                    weekday,
                })
        });
    if let Some(clock) = from_date {
        return clock;
    }
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    let c = crate::time::utc_components_from_unix_secs(secs);
    LocalClock {
        year: c.year,
        month: c.month,
        day: c.day,
        hour: c.hour,
        minute: c.minute,
        weekday: c.weekday,
    }
}

/// Executes a parsed [`InstantAction`] and returns a structured outcome. Time, date
/// and stop are answered locally with no OS side effects; system actions run through
/// the safest available host helper and return an error naming their dispatch target
/// when no helper is installed.
pub fn execute_instant_reply(
    action: &InstantAction,
) -> std::result::Result<InstantOutcome, String> {
    use std::process::{Command, Stdio};

    match action {
        InstantAction::Time => {
            let clock = local_now_parts();
            return Ok(InstantOutcome::Reply(format_clock_reply(
                clock.hour,
                clock.minute,
            )));
        }
        InstantAction::Date => {
            let clock = local_now_parts();
            return Ok(InstantOutcome::Reply(format_date_reply(
                clock.weekday,
                clock.day,
                clock.month,
                clock.year,
            )));
        }
        InstantAction::StopListening => {
            return Ok(InstantOutcome::Reply("Stopped listening.".to_owned()));
        }
        _ => {}
    }

    vikram_sandbox::host_ui(
        "instant desktop/system actions need the host X11/Wayland/audio session",
    );

    if action_requires_desktop_safety(action) {
        let (active_class, active_title) = probe_active_window_sync();
        check_instant_action_safety(action, active_class.as_deref(), active_title.as_deref())?;
    }

    let prefer_wayland = std::env::var("WAYLAND_DISPLAY")
        .map(|s| !s.is_empty())
        .unwrap_or(false);

    let run_tool = |bin: &str, args: &[&str]| -> std::result::Result<(), String> {
        let status = Command::new(bin)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map_err(|e| format!("failed to run {bin}: {e}"))?;
        if status.success() {
            Ok(())
        } else {
            Err(format!("{bin} exited with {status}"))
        }
    };

    let run_first = |candidates: &[(&str, Vec<String>)]| -> std::result::Result<(), String> {
        let mut failures = Vec::new();
        for (bin, args) in candidates {
            let args: Vec<&str> = args.iter().map(String::as_str).collect();
            match run_tool(bin, &args) {
                Ok(()) => return Ok(()),
                Err(err) => failures.push(err),
            }
        }
        Err(failures.join("; "))
    };

    let host_error = |label: &str, failures: String| {
        let target = instant_dispatch_target(action).unwrap_or("none");
        format!("{label} failed ({failures}); dispatch target `{target}`")
    };

    let send_key = |wtype_args: &[&str], xdotool_combo: &str| -> std::result::Result<(), String> {
        if prefer_wayland {
            run_tool("wtype", wtype_args).or_else(|_| run_tool("xdotool", &["key", xdotool_combo]))
        } else {
            run_tool("xdotool", &["key", xdotool_combo]).or_else(|_| run_tool("wtype", wtype_args))
        }
    };

    match action {
        InstantAction::Open(OpenTarget::Url(url)) => {
            Command::new("xdg-open")
                .arg(url)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .map_err(|e| format!("failed to open {url}: {e}"))?;
            Ok(InstantOutcome::Executed(format!("Opened {url}")))
        }
        InstantAction::Open(OpenTarget::App(app)) => {
            let lower = app.to_ascii_lowercase();
            let try_gtk_launch = |name: &str| -> bool {
                Command::new("gtk-launch")
                    .arg("--")
                    .arg(name)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .is_ok_and(|s| s.success())
            };
            let try_spawn_bin = |name: &str| -> std::result::Result<(), std::io::Error> {
                Command::new(name)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                    .map(|_| ())
            };
            let launched = try_gtk_launch(app)
                || (lower != *app && try_gtk_launch(&lower))
                || try_spawn_bin(app).is_ok()
                || (lower != *app && try_spawn_bin(&lower).is_ok());
            if !launched {
                return Err(format!("failed to launch {app}"));
            }
            Ok(InstantOutcome::Executed(format!("Opened {app}")))
        }
        InstantAction::Scroll { direction, amount } => {
            let key = match (direction, amount) {
                (ScrollDirection::Down, ScrollAmount::Pages(_)) => "Page_Down",
                (ScrollDirection::Up, ScrollAmount::Pages(_)) => "Page_Up",
                (ScrollDirection::Down, _) => "Down",
                (ScrollDirection::Up, _) => "Up",
            };
            let repeat = match amount {
                ScrollAmount::Pages(p) => (*p as usize).clamp(1, MAX_SCROLL_PAGES as usize),
                ScrollAmount::HalfPage => 5,
                ScrollAmount::Notches(n) => (*n as usize).clamp(1, MAX_SCROLL_NOTCHES as usize),
            };
            for _ in 0..repeat {
                send_key(&["-k", key], key)?;
            }
            Ok(InstantOutcome::Executed(format!("Scrolled {direction:?}")))
        }
        InstantAction::NextTab => {
            send_key(&["-M", "ctrl", "-k", "Tab", "-m", "ctrl"], "ctrl+Tab")?;
            Ok(InstantOutcome::Executed("Switched to next tab".to_owned()))
        }
        InstantAction::PrevTab => {
            send_key(
                &[
                    "-M", "ctrl", "-M", "shift", "-k", "Tab", "-m", "shift", "-m", "ctrl",
                ],
                "ctrl+shift+Tab",
            )?;
            Ok(InstantOutcome::Executed(
                "Switched to previous tab".to_owned(),
            ))
        }
        InstantAction::ZoomIn => {
            send_key(&["-M", "ctrl", "-k", "equal", "-m", "ctrl"], "ctrl+equal")?;
            Ok(InstantOutcome::Executed("Zoomed in".to_owned()))
        }
        InstantAction::ZoomOut => {
            send_key(&["-M", "ctrl", "-k", "minus", "-m", "ctrl"], "ctrl+minus")?;
            Ok(InstantOutcome::Executed("Zoomed out".to_owned()))
        }
        InstantAction::ZoomReset => {
            send_key(&["-M", "ctrl", "-k", "0", "-m", "ctrl"], "ctrl+0")?;
            Ok(InstantOutcome::Executed("Reset zoom".to_owned()))
        }
        InstantAction::Back => {
            send_key(&["-M", "alt", "-k", "Left", "-m", "alt"], "alt+Left")?;
            Ok(InstantOutcome::Executed("Navigated back".to_owned()))
        }
        InstantAction::Forward => {
            send_key(&["-M", "alt", "-k", "Right", "-m", "alt"], "alt+Right")?;
            Ok(InstantOutcome::Executed("Navigated forward".to_owned()))
        }
        InstantAction::Reload => {
            send_key(&["-M", "ctrl", "-k", "r", "-m", "ctrl"], "ctrl+r")?;
            Ok(InstantOutcome::Executed("Reloaded".to_owned()))
        }
        InstantAction::VolumeUp => {
            let wpctl = format!("+{VOLUME_STEP_PERCENT}%");
            run_first(&[
                (
                    "wpctl",
                    vec![
                        "set-volume".into(),
                        "@DEFAULT_AUDIO_SINK@".into(),
                        format!("{VOLUME_STEP_PERCENT}%+"),
                    ],
                ),
                (
                    "pactl",
                    vec!["set-sink-volume".into(), "@DEFAULT_SINK@".into(), wpctl],
                ),
                (
                    "amixer",
                    vec![
                        "-q".into(),
                        "sset".into(),
                        "Master".into(),
                        format!("{VOLUME_STEP_PERCENT}%+"),
                    ],
                ),
            ])
            .map_err(|err| host_error("volume up", err))?;
            Ok(InstantOutcome::Executed("Volume up".to_owned()))
        }
        InstantAction::VolumeDown => {
            let pactl = format!("-{VOLUME_STEP_PERCENT}%");
            run_first(&[
                (
                    "wpctl",
                    vec![
                        "set-volume".into(),
                        "@DEFAULT_AUDIO_SINK@".into(),
                        format!("{VOLUME_STEP_PERCENT}%-"),
                    ],
                ),
                (
                    "pactl",
                    vec!["set-sink-volume".into(), "@DEFAULT_SINK@".into(), pactl],
                ),
                (
                    "amixer",
                    vec![
                        "-q".into(),
                        "sset".into(),
                        "Master".into(),
                        format!("{VOLUME_STEP_PERCENT}%-"),
                    ],
                ),
            ])
            .map_err(|err| host_error("volume down", err))?;
            Ok(InstantOutcome::Executed("Volume down".to_owned()))
        }
        InstantAction::SetVolume { level } => {
            let percent = format!("{level}%");
            let fraction = format!("{:.2}", f32::from(*level) / 100.0);
            run_first(&[
                (
                    "wpctl",
                    vec!["set-volume".into(), "@DEFAULT_AUDIO_SINK@".into(), fraction],
                ),
                (
                    "pactl",
                    vec![
                        "set-sink-volume".into(),
                        "@DEFAULT_SINK@".into(),
                        percent.clone(),
                    ],
                ),
                (
                    "amixer",
                    vec!["-q".into(), "sset".into(), "Master".into(), percent],
                ),
            ])
            .map_err(|err| host_error("set volume", err))?;
            Ok(InstantOutcome::Executed(format!("Volume set to {level}%")))
        }
        InstantAction::Mute => {
            run_first(&[
                (
                    "wpctl",
                    vec!["set-mute".into(), "@DEFAULT_AUDIO_SINK@".into(), "1".into()],
                ),
                (
                    "pactl",
                    vec!["set-sink-mute".into(), "@DEFAULT_SINK@".into(), "1".into()],
                ),
                (
                    "amixer",
                    vec!["-q".into(), "sset".into(), "Master".into(), "mute".into()],
                ),
            ])
            .map_err(|err| host_error("mute", err))?;
            Ok(InstantOutcome::Executed("Muted".to_owned()))
        }
        InstantAction::Unmute => {
            run_first(&[
                (
                    "wpctl",
                    vec!["set-mute".into(), "@DEFAULT_AUDIO_SINK@".into(), "0".into()],
                ),
                (
                    "pactl",
                    vec!["set-sink-mute".into(), "@DEFAULT_SINK@".into(), "0".into()],
                ),
                (
                    "amixer",
                    vec!["-q".into(), "sset".into(), "Master".into(), "unmute".into()],
                ),
            ])
            .map_err(|err| host_error("unmute", err))?;
            Ok(InstantOutcome::Executed("Unmuted".to_owned()))
        }
        InstantAction::PlayPause => {
            run_first(&[("playerctl", vec!["play-pause".into()])])
                .map_err(|err| host_error("play/pause", err))?;
            Ok(InstantOutcome::Executed("Toggled playback".to_owned()))
        }
        InstantAction::Pause => {
            run_first(&[("playerctl", vec!["pause".into()])])
                .map_err(|err| host_error("pause", err))?;
            Ok(InstantOutcome::Executed("Paused".to_owned()))
        }
        InstantAction::Resume => {
            run_first(&[("playerctl", vec!["play".into()])])
                .map_err(|err| host_error("resume", err))?;
            Ok(InstantOutcome::Executed("Resumed".to_owned()))
        }
        InstantAction::NextTrack => {
            run_first(&[("playerctl", vec!["next".into()])])
                .map_err(|err| host_error("next track", err))?;
            Ok(InstantOutcome::Executed("Next track".to_owned()))
        }
        InstantAction::PreviousTrack => {
            run_first(&[("playerctl", vec!["previous".into()])])
                .map_err(|err| host_error("previous track", err))?;
            Ok(InstantOutcome::Executed("Previous track".to_owned()))
        }
        InstantAction::Lock => {
            run_first(&[
                ("loginctl", vec!["lock-session".into()]),
                ("xdg-screensaver", vec!["lock".into()]),
                ("dm-tool", vec!["lock".into()]),
            ])
            .map_err(|err| host_error("lock screen", err))?;
            Ok(InstantOutcome::Executed("Screen locked".to_owned()))
        }
        InstantAction::Time | InstantAction::Date | InstantAction::StopListening => {
            unreachable!("handled before desktop safety")
        }
    }
}

/// Executes a parsed [`InstantAction`] locally without an LLM round-trip.
pub fn execute_instant_action(action: &InstantAction) -> std::result::Result<String, String> {
    match execute_instant_reply(action)? {
        InstantOutcome::Reply(text) | InstantOutcome::Executed(text) => Ok(text),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn parses_scroll_commands() {
        assert_eq!(
            parse_instant_command("scroll down"),
            Some(InstantAction::Scroll {
                direction: ScrollDirection::Down,
                amount: ScrollAmount::Notches(3),
            })
        );
        assert_eq!(
            parse_instant_command("Scroll Up 5 notches"),
            Some(InstantAction::Scroll {
                direction: ScrollDirection::Up,
                amount: ScrollAmount::Notches(5),
            })
        );
        assert_eq!(
            parse_instant_command("scroll down a page"),
            Some(InstantAction::Scroll {
                direction: ScrollDirection::Down,
                amount: ScrollAmount::Pages(1),
            })
        );
        assert_eq!(
            parse_instant_command("page up"),
            Some(InstantAction::Scroll {
                direction: ScrollDirection::Up,
                amount: ScrollAmount::Pages(1),
            })
        );
        assert_eq!(
            parse_instant_command("scroll down half a page"),
            Some(InstantAction::Scroll {
                direction: ScrollDirection::Down,
                amount: ScrollAmount::HalfPage,
            })
        );
        assert_eq!(
            parse_instant_command("scroll up 999"),
            Some(InstantAction::Scroll {
                direction: ScrollDirection::Up,
                amount: ScrollAmount::Notches(MAX_SCROLL_NOTCHES),
            })
        );
    }

    #[test]
    fn parses_tab_zoom_and_navigation_commands() {
        assert_eq!(
            parse_instant_command("next tab"),
            Some(InstantAction::NextTab)
        );
        assert_eq!(
            parse_instant_command("please switch to the previous tab"),
            Some(InstantAction::PrevTab)
        );
        assert_eq!(
            parse_instant_command("prev tab please!"),
            Some(InstantAction::PrevTab)
        );

        assert_eq!(
            parse_instant_command("zoom in"),
            Some(InstantAction::ZoomIn)
        );
        assert_eq!(
            parse_instant_command("zoom out"),
            Some(InstantAction::ZoomOut)
        );
        assert_eq!(
            parse_instant_command("zoom reset"),
            Some(InstantAction::ZoomReset)
        );
        assert_eq!(
            parse_instant_command("reset zoom"),
            Some(InstantAction::ZoomReset)
        );

        assert_eq!(parse_instant_command("back"), Some(InstantAction::Back));
        assert_eq!(parse_instant_command("go back"), Some(InstantAction::Back));
        assert_eq!(
            parse_instant_command("forward"),
            Some(InstantAction::Forward)
        );
        assert_eq!(
            parse_instant_command("go forward"),
            Some(InstantAction::Forward)
        );
        assert_eq!(parse_instant_command("reload"), Some(InstantAction::Reload));
        assert_eq!(
            parse_instant_command("refresh the page"),
            Some(InstantAction::Reload)
        );
    }

    #[test]
    fn parses_and_strictly_validates_open_commands() {
        assert_eq!(
            parse_instant_command("open https://example.com/docs"),
            Some(InstantAction::Open(OpenTarget::Url(
                "https://example.com/docs".to_string()
            )))
        );
        assert_eq!(
            parse_instant_command("open http://localhost:8080/health"),
            Some(InstantAction::Open(OpenTarget::Url(
                "http://localhost:8080/health".to_string()
            )))
        );
        assert_eq!(
            parse_instant_command("open github.com/rust-lang"),
            Some(InstantAction::Open(OpenTarget::Url(
                "https://github.com/rust-lang".to_string()
            )))
        );
        assert_eq!(
            parse_instant_command("open Firefox"),
            Some(InstantAction::Open(OpenTarget::App("Firefox".to_string())))
        );
        assert_eq!(
            parse_instant_command("open the terminal"),
            Some(InstantAction::Open(OpenTarget::App("terminal".to_string())))
        );

        // Dangerous or invalid URLs/apps are strictly rejected.
        assert_eq!(parse_instant_command("open javascript:alert(1)"), None);
        assert_eq!(parse_instant_command("open file:///etc/passwd"), None);
        assert_eq!(
            parse_instant_command("open data:text/html,<h1>hi</h1>"),
            None
        );
        assert_eq!(
            parse_instant_command("open https://user:pass@evil.com"),
            None
        );
        assert_eq!(parse_instant_command("open https://"), None);
        assert_eq!(parse_instant_command("open /usr/bin/bash"), None);
        assert_eq!(parse_instant_command("open -rf"), None);
        assert_eq!(parse_instant_command("open --help"), None);
        assert_eq!(parse_instant_command("open .."), None);
        assert_eq!(
            parse_instant_command("open  visual   studio  code"),
            Some(InstantAction::Open(OpenTarget::App(
                "visual studio code".to_string()
            )))
        );
        assert_eq!(parse_instant_command("open chrome; rm -rf /"), None);
        assert_eq!(
            parse_instant_command("open settings and turn on dark mode"),
            None
        );
    }

    #[test]
    fn execute_open_nonexistent_app_returns_error() {
        let action = InstantAction::Open(OpenTarget::App(
            "vikram_nonexistent_test_app_xyz_999".to_owned(),
        ));
        assert!(execute_instant_action(&action).is_err());
    }

    #[test]
    fn rejects_ambiguous_or_compound_phrases() {
        assert_eq!(parse_instant_command(""), None);
        assert_eq!(parse_instant_command("   "), None);
        assert_eq!(parse_instant_command("scroll down and click submit"), None);
        assert_eq!(parse_instant_command("go back to the inbox"), None);
        assert_eq!(parse_instant_command("zoom in on the chart"), None);
        assert_eq!(parse_instant_command("reload the page and wait"), None);
        assert_eq!(
            parse_instant_command("can you summarize this article?"),
            None
        );
    }

    #[test]
    fn parses_deterministically_within_one_millisecond() {
        let start = Instant::now();
        for _ in 0..1000 {
            let _ = parse_instant_command("scroll down 5 notches");
            let _ = parse_instant_command("open https://example.com/path");
            let _ = parse_instant_command("open settings and turn on dark mode");
        }
        let elapsed = start.elapsed();
        // 3000 parses should complete well under 50ms total (<< 1ms per call).
        assert!(
            elapsed.as_millis() < 100,
            "expected <100ms for 3000 parses, got {elapsed:?}"
        );
    }

    #[test]
    fn desktop_safety_gate_blocks_protected_apps_and_credentials() {
        let scroll = InstantAction::Scroll {
            direction: ScrollDirection::Down,
            amount: ScrollAmount::Notches(3),
        };
        assert!(check_instant_action_safety(&scroll, Some("Alacritty"), Some("bash")).is_err());
        assert!(
            check_instant_action_safety(
                &InstantAction::Reload,
                Some("org.keepassxc.keepassxc"),
                Some("Passwords.kdbx"),
            )
            .is_err()
        );
        assert!(
            check_instant_action_safety(
                &InstantAction::NextTab,
                Some("firefox"),
                Some("Sign in to 1Password"),
            )
            .is_err()
        );
        assert!(
            check_instant_action_safety(
                &InstantAction::NextTab,
                Some("firefox"),
                Some("Docs - Mozilla Firefox"),
            )
            .is_ok()
        );
        assert!(
            check_instant_action_safety(
                &InstantAction::Open(OpenTarget::App("Alacritty".to_owned())),
                Some("Alacritty"),
                Some("bash"),
            )
            .is_ok()
        );
        // System-wide actions do not synthesize input into the active window.
        for action in [
            InstantAction::Time,
            InstantAction::Date,
            InstantAction::VolumeUp,
            InstantAction::Mute,
            InstantAction::PlayPause,
            InstantAction::Lock,
            InstantAction::StopListening,
        ] {
            assert!(
                check_instant_action_safety(&action, Some("Alacritty"), Some("bash")).is_ok(),
                "{action:?} must not be blocked as window input"
            );
        }
    }

    #[test]
    fn parses_time_and_date_queries() {
        for phrase in [
            "what time is it",
            "what time is it?",
            "WHAT TIME IS IT",
            "what's the time",
            "what\u{2019}s the time please",
            "what is the time",
            "time please",
            "time?",
            "current time",
            "tell me the time",
            "what's the date",
            "what is the date",
            "what date is it",
            "today's date",
            "todays date",
            "what's today's date",
            "what day is it",
            "what day is today",
            "date please",
            "can you tell me the date?",
        ] {
            let expected = if phrase.to_ascii_lowercase().contains("date")
                || phrase.to_ascii_lowercase().contains("day")
            {
                InstantAction::Date
            } else {
                InstantAction::Time
            };
            assert_eq!(
                parse_instant_command(phrase),
                Some(expected),
                "phrase: {phrase}"
            );
        }

        for phrase in [
            "what time is it in Tokyo",
            "what's the date tomorrow",
            "what time is it and open terminal",
            "what time is it; rm -rf /",
            "what's the date? click ok",
            "time to sleep",
            "date night",
        ] {
            assert_eq!(parse_instant_command(phrase), None, "rejected: {phrase}");
        }
    }

    #[test]
    fn parses_volume_media_and_lock_commands() {
        assert_eq!(
            parse_instant_command("volume up"),
            Some(InstantAction::VolumeUp)
        );
        assert_eq!(
            parse_instant_command("turn the volume up please"),
            Some(InstantAction::VolumeUp)
        );
        assert_eq!(
            parse_instant_command("volume down"),
            Some(InstantAction::VolumeDown)
        );
        assert_eq!(
            parse_instant_command("lower the volume"),
            Some(InstantAction::VolumeDown)
        );
        assert_eq!(parse_instant_command("mute"), Some(InstantAction::Mute));
        assert_eq!(
            parse_instant_command("mute the audio"),
            Some(InstantAction::Mute)
        );
        assert_eq!(parse_instant_command("unmute"), Some(InstantAction::Unmute));

        for (phrase, level) in [
            ("set volume to 0", 0),
            ("set volume to 100", 100),
            ("set volume to 50%", 50),
            ("set volume to 50 percent", 50),
            ("set the volume at 37", 37),
            ("volume 42", 42),
        ] {
            assert_eq!(
                parse_instant_command(phrase),
                Some(InstantAction::SetVolume { level }),
                "phrase: {phrase}"
            );
        }

        for phrase in ["play/pause", "play pause", "play", "toggle playback"] {
            assert_eq!(
                parse_instant_command(phrase),
                Some(InstantAction::PlayPause),
                "phrase: {phrase}"
            );
        }
        assert_eq!(parse_instant_command("pause"), Some(InstantAction::Pause));
        assert_eq!(
            parse_instant_command("pause the music"),
            Some(InstantAction::Pause)
        );
        assert_eq!(parse_instant_command("resume"), Some(InstantAction::Resume));
        assert_eq!(
            parse_instant_command("unpause"),
            Some(InstantAction::Resume)
        );
        assert_eq!(
            parse_instant_command("next track"),
            Some(InstantAction::NextTrack)
        );
        assert_eq!(
            parse_instant_command("skip song"),
            Some(InstantAction::NextTrack)
        );
        assert_eq!(
            parse_instant_command("previous track"),
            Some(InstantAction::PreviousTrack)
        );
        assert_eq!(
            parse_instant_command("prev track"),
            Some(InstantAction::PreviousTrack)
        );

        for phrase in ["lock screen", "Lock the screen!", "lock my pc"] {
            assert_eq!(
                parse_instant_command(phrase),
                Some(InstantAction::Lock),
                "phrase: {phrase}"
            );
        }
        for phrase in ["stop", "stop listening", "stop listening please"] {
            assert_eq!(
                parse_instant_command(phrase),
                Some(InstantAction::StopListening),
                "phrase: {phrase}"
            );
        }
    }

    #[test]
    fn rejects_out_of_bounds_compound_and_injected_new_commands() {
        for phrase in [
            "set volume to 101",
            "set volume to 999",
            "set volume to -1",
            "set volume to abc",
            "set volume to 50.5",
            "set volume to 1e2",
            "set volume to 50 and mute",
            "volume up and click submit",
            "volume up; rm -rf /",
            "set volume to 50; lock screen",
            "set volume to 50 && rm -rf /",
            "mute; rm -rf /",
            "next track then stop",
            "play next track and lock screen",
            "pause the video and close it",
            "lock screen && rm -rf /",
            "lock screen and mute",
            "lock",
            "cancel",
            "stop the music",
            "stop everything",
            "what time is it $(date)",
            "what's the date `whoami`",
        ] {
            assert_eq!(parse_instant_command(phrase), None, "rejected: {phrase}");
        }
    }

    #[test]
    fn new_actions_keep_the_json_shape_and_backward_compatibility() {
        assert_eq!(
            serde_json::to_value(InstantAction::NextTab).unwrap(),
            serde_json::json!({"action": "next_tab"})
        );
        assert_eq!(
            serde_json::from_value::<InstantAction>(serde_json::json!({"action": "next_tab"}))
                .unwrap(),
            InstantAction::NextTab
        );
        assert_eq!(
            serde_json::to_value(InstantAction::Time).unwrap(),
            serde_json::json!({"action": "time"})
        );
        assert_eq!(
            serde_json::to_value(InstantAction::Date).unwrap(),
            serde_json::json!({"action": "date"})
        );
        assert_eq!(
            serde_json::to_value(InstantAction::Lock).unwrap(),
            serde_json::json!({"action": "lock"})
        );
        assert_eq!(
            serde_json::to_value(InstantAction::SetVolume { level: 42 }).unwrap(),
            serde_json::json!({"action": "set_volume", "level": 42})
        );
        assert_eq!(
            serde_json::from_value::<InstantAction>(
                serde_json::json!({"action": "set_volume", "level": 42})
            )
            .unwrap(),
            InstantAction::SetVolume { level: 42 }
        );
        let old_scroll = InstantAction::Scroll {
            direction: ScrollDirection::Down,
            amount: ScrollAmount::Notches(3),
        };
        let encoded = serde_json::to_value(&old_scroll).unwrap();
        assert_eq!(
            serde_json::from_value::<InstantAction>(encoded).unwrap(),
            old_scroll
        );
        for action in [
            InstantAction::VolumeUp,
            InstantAction::VolumeDown,
            InstantAction::Mute,
            InstantAction::Unmute,
            InstantAction::PlayPause,
            InstantAction::Pause,
            InstantAction::Resume,
            InstantAction::NextTrack,
            InstantAction::PreviousTrack,
            InstantAction::StopListening,
        ] {
            let value = serde_json::to_value(&action).unwrap();
            assert_eq!(
                serde_json::from_value::<InstantAction>(value).unwrap(),
                action
            );
        }
    }

    #[test]
    fn time_and_date_replies_format_deterministically_locally() {
        assert_eq!(format_clock_reply(0, 5), "It's 12:05 AM.");
        assert_eq!(format_clock_reply(12, 0), "It's 12:00 PM.");
        assert_eq!(format_clock_reply(13, 7), "It's 1:07 PM.");
        assert_eq!(
            format_date_reply("Wednesday", 30, 12, 2026),
            "Today is Wednesday, 30 December 2026."
        );

        let time = execute_instant_reply(&InstantAction::Time).expect("time reply");
        match time {
            InstantOutcome::Reply(text) => {
                assert!(text.starts_with("It's "), "{text}");
                assert!(text.ends_with('.'), "{text}");
            }
            other => panic!("expected a local reply, got {other:?}"),
        }
        let date = execute_instant_reply(&InstantAction::Date).expect("date reply");
        match date {
            InstantOutcome::Reply(text) => {
                assert!(text.starts_with("Today is "), "{text}");
                assert!(text.ends_with('.'), "{text}");
            }
            other => panic!("expected a local reply, got {other:?}"),
        }
        assert_eq!(
            execute_instant_reply(&InstantAction::StopListening).unwrap(),
            InstantOutcome::Reply("Stopped listening.".to_owned())
        );
        let wrapped = execute_instant_action(&InstantAction::Time).expect("wrapped time reply");
        assert!(wrapped.starts_with("It's "), "{wrapped}");
        assert!(wrapped.ends_with('.'), "{wrapped}");
    }

    #[test]
    fn dispatch_targets_name_the_host_helper() {
        for action in [
            InstantAction::VolumeUp,
            InstantAction::VolumeDown,
            InstantAction::SetVolume { level: 30 },
            InstantAction::Mute,
            InstantAction::Unmute,
        ] {
            assert_eq!(
                instant_dispatch_target(&action),
                Some("audio:wpctl|pactl|amixer")
            );
        }
        for action in [
            InstantAction::PlayPause,
            InstantAction::Pause,
            InstantAction::Resume,
            InstantAction::NextTrack,
            InstantAction::PreviousTrack,
        ] {
            assert_eq!(instant_dispatch_target(&action), Some("media:playerctl"));
        }
        assert_eq!(
            instant_dispatch_target(&InstantAction::Lock),
            Some("session:loginctl|xdg-screensaver|dm-tool")
        );
        for action in [
            InstantAction::Time,
            InstantAction::Date,
            InstantAction::NextTab,
        ] {
            assert_eq!(instant_dispatch_target(&action), None);
        }
    }
}
