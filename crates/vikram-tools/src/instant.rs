//! Deterministic ~1ms local grammar for instant desktop/browser commands.
//!
//! [`parse_instant_command`] matches a narrow, strictly-validated set of
//! unambiguous commands (`scroll up/down`, `next/prev tab`, `zoom in/out/reset`,
//! `back/forward/reload`, `open <url/app>`) so they can execute without a
//! model round-trip. Any compound, ambiguous, or invalid phrase returns `None`
//! so the normal planner handles it.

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
    // early (except ':' which is allowed in http/https URLs).
    if trimmed
        .chars()
        .any(|c| c.is_control() || matches!(c, ';' | ',' | '?' | '`' | '$' | '|' | '>' | '<' | '{' | '}' | '[' | ']'))
    {
        return None;
    }

    let cleaned = strip_polite_affixes(trimmed);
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

    cur = cur.trim_end_matches(['.', '!']).trim_end();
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
        [n, unit] if matches!(*unit, "times" | "notches" | "notch" | "steps" | "step" | "lines" | "line") => {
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
        ["next", "tab"] | ["switch", "to", "next", "tab"] | ["go", "to", "next", "tab"]
        | ["switch", "to", "the", "next", "tab"] | ["go", "to", "the", "next", "tab"] => {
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
            && label
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-')
    })
}

/// Best-effort synchronous probe of the active window's `(class, title)` for Layer-0 safety.
pub(crate) fn probe_active_window_sync() -> (Option<String>, Option<String>) {
    use std::process::{Command, Stdio};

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
        let win_id = String::from_utf8_lossy(&win_id_out.stdout).trim().to_owned();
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
        InstantAction::Open(_) => return Ok(()),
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

/// Executes a parsed [`InstantAction`] locally without an LLM round-trip.
pub fn execute_instant_action(action: &InstantAction) -> std::result::Result<String, String> {
    use std::process::{Command, Stdio};

    if !matches!(action, InstantAction::Open(_)) {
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

    let send_key = |wtype_args: &[&str], xdotool_combo: &str| -> std::result::Result<(), String> {
        if prefer_wayland {
            run_tool("wtype", wtype_args)
                .or_else(|_| run_tool("xdotool", &["key", xdotool_combo]))
        } else {
            run_tool("xdotool", &["key", xdotool_combo])
                .or_else(|_| run_tool("wtype", wtype_args))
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
            Ok(format!("Opened {url}"))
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
            Ok(format!("Opened {app}"))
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
            Ok(format!("Scrolled {direction:?}"))
        }
        InstantAction::NextTab => {
            send_key(&["-M", "ctrl", "-k", "Tab", "-m", "ctrl"], "ctrl+Tab")?;
            Ok("Switched to next tab".to_owned())
        }
        InstantAction::PrevTab => {
            send_key(
                &["-M", "ctrl", "-M", "shift", "-k", "Tab", "-m", "shift", "-m", "ctrl"],
                "ctrl+shift+Tab",
            )?;
            Ok("Switched to previous tab".to_owned())
        }
        InstantAction::ZoomIn => {
            send_key(&["-M", "ctrl", "-k", "equal", "-m", "ctrl"], "ctrl+equal")?;
            Ok("Zoomed in".to_owned())
        }
        InstantAction::ZoomOut => {
            send_key(&["-M", "ctrl", "-k", "minus", "-m", "ctrl"], "ctrl+minus")?;
            Ok("Zoomed out".to_owned())
        }
        InstantAction::ZoomReset => {
            send_key(&["-M", "ctrl", "-k", "0", "-m", "ctrl"], "ctrl+0")?;
            Ok("Reset zoom".to_owned())
        }
        InstantAction::Back => {
            send_key(&["-M", "alt", "-k", "Left", "-m", "alt"], "alt+Left")?;
            Ok("Navigated back".to_owned())
        }
        InstantAction::Forward => {
            send_key(&["-M", "alt", "-k", "Right", "-m", "alt"], "alt+Right")?;
            Ok("Navigated forward".to_owned())
        }
        InstantAction::Reload => {
            send_key(&["-M", "ctrl", "-k", "r", "-m", "ctrl"], "ctrl+r")?;
            Ok("Reloaded".to_owned())
        }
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
        assert_eq!(parse_instant_command("next tab"), Some(InstantAction::NextTab));
        assert_eq!(
            parse_instant_command("please switch to the previous tab"),
            Some(InstantAction::PrevTab)
        );
        assert_eq!(parse_instant_command("prev tab please!"), Some(InstantAction::PrevTab));

        assert_eq!(parse_instant_command("zoom in"), Some(InstantAction::ZoomIn));
        assert_eq!(parse_instant_command("zoom out"), Some(InstantAction::ZoomOut));
        assert_eq!(parse_instant_command("zoom reset"), Some(InstantAction::ZoomReset));
        assert_eq!(parse_instant_command("reset zoom"), Some(InstantAction::ZoomReset));

        assert_eq!(parse_instant_command("back"), Some(InstantAction::Back));
        assert_eq!(parse_instant_command("go back"), Some(InstantAction::Back));
        assert_eq!(parse_instant_command("forward"), Some(InstantAction::Forward));
        assert_eq!(parse_instant_command("go forward"), Some(InstantAction::Forward));
        assert_eq!(parse_instant_command("reload"), Some(InstantAction::Reload));
        assert_eq!(parse_instant_command("refresh the page"), Some(InstantAction::Reload));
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
        assert_eq!(parse_instant_command("open data:text/html,<h1>hi</h1>"), None);
        assert_eq!(parse_instant_command("open https://user:pass@evil.com"), None);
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
        assert_eq!(parse_instant_command("open settings and turn on dark mode"), None);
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
        assert_eq!(parse_instant_command("can you summarize this article?"), None);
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
    }
}
