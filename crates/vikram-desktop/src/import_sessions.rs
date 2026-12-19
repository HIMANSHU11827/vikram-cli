//! Discovery and preview of external agent sessions on this computer
//! (Claude Code under `~/.claude/projects`, Codex under `~/.codex/sessions`).
//!
//! Host-local filesystem reads only: these files live on the desktop machine,
//! never on a remote hub. All parsing is defensive — malformed lines are
//! skipped, oversized files are refused, and nothing here panics on input.

use serde::{Deserialize, Serialize};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

/// Files larger than this are skipped during discovery and refused on parse.
pub const MAX_FILE_BYTES: u64 = 8 * 1024 * 1024;
/// Newest sessions kept per source.
pub const MAX_PER_SOURCE: usize = 50;
/// Messages kept for the preview pane / import transcript.
pub const MAX_PREVIEW_MESSAGES: usize = 200;
/// Per-message text cap in previews.
pub const MAX_MESSAGE_CHARS: usize = 4_000;
/// Total transcript budget when starting a new session from an import
/// (well under the link server's 2 MiB request-body ceiling).
pub const MAX_IMPORT_CHARS: usize = 120_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ExternalSource {
    ClaudeCode,
    Codex,
}

impl ExternalSource {
    pub fn label(self) -> &'static str {
        match self {
            Self::ClaudeCode => "Claude Code",
            Self::Codex => "Codex",
        }
    }
}

/// One discovered external session (list row).
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExternalSession {
    pub source: ExternalSource,
    pub path: PathBuf,
    pub title: String,
    /// Flattened first user message, for the list subtitle.
    pub preview: String,
    pub message_count: usize,
    pub updated_ms: u64,
}

/// Outcome of a discovery sweep, including the honest skip count.
#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Discovery {
    pub sessions: Vec<ExternalSession>,
    pub skipped_huge: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ExternalRole {
    User,
    Assistant,
    Tool,
}

impl ExternalRole {
    pub fn label(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Assistant => "assistant",
            Self::Tool => "tool",
        }
    }
}

/// One previewable message: a role and flattened-or-verbatim text.
#[derive(Clone, Debug, Serialize)]
pub struct PreviewMessage {
    pub role: ExternalRole,
    pub text: String,
}

/// A parsed external session: capped previews plus the true total count.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ParsedSession {
    pub messages: Vec<PreviewMessage>,
    pub total_count: usize,
    /// Explicit title from the file (Claude `custom-title`/`ai-title`).
    pub title: Option<String>,
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("USERPROFILE").map(PathBuf::from))
}

/// Discover external sessions under `home` (`~/.claude/projects` and
/// `~/.codex/sessions`). Missing directories simply yield no sessions.
pub fn discover_home() -> Discovery {
    let Some(home) = home_dir() else {
        return Discovery::default();
    };
    discover_at(
        &home.join(".claude").join("projects"),
        &home.join(".codex").join("sessions"),
    )
}

/// Discover under explicit roots (the seam unit tests drive).
pub fn discover_at(claude_projects: &Path, codex_sessions: &Path) -> Discovery {
    let (mut sessions, mut skipped_huge) =
        discover_source(claude_projects, ExternalSource::ClaudeCode, 2);
    let (codex, codex_skipped) = discover_source(codex_sessions, ExternalSource::Codex, 5);
    sessions.extend(codex);
    skipped_huge += codex_skipped;
    sessions.sort_by(|a, b| b.updated_ms.cmp(&a.updated_ms).then(a.path.cmp(&b.path)));
    Discovery {
        sessions,
        skipped_huge,
    }
}

fn discover_source(
    root: &Path,
    source: ExternalSource,
    max_depth: usize,
) -> (Vec<ExternalSession>, usize) {
    let mut candidates: Vec<(PathBuf, u64)> = Vec::new();
    let mut skipped_huge = 0usize;
    for path in collect_jsonl(root, max_depth) {
        let Ok(metadata) = std::fs::metadata(&path) else {
            continue;
        };
        if !metadata.is_file() {
            continue;
        }
        if metadata.len() > MAX_FILE_BYTES {
            skipped_huge += 1;
            continue;
        }
        candidates.push((path, modified_ms(&metadata)));
    }
    candidates.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    candidates.truncate(MAX_PER_SOURCE);

    let mut sessions = Vec::new();
    for (path, updated_ms) in candidates {
        let Ok(parsed) = parse_session_full(&path, source) else {
            continue;
        };
        if parsed.total_count == 0 {
            continue;
        }
        let first_user = parsed
            .messages
            .iter()
            .find(|message| message.role == ExternalRole::User)
            .map(|message| flatten(&message.text, 160));
        let title = parsed
            .title
            .as_deref()
            .map(|title| flatten(title, 80))
            .filter(|title| !title.is_empty())
            .or_else(|| first_user.clone().map(|text| flatten(&text, 80)))
            .unwrap_or_else(|| {
                path.file_stem()
                    .map(|stem| stem.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "Untitled session".to_owned())
            });
        sessions.push(ExternalSession {
            source,
            path,
            title,
            preview: first_user.unwrap_or_default(),
            message_count: parsed.total_count,
            updated_ms,
        });
    }
    (sessions, skipped_huge)
}

fn collect_jsonl(root: &Path, max_depth: usize) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut stack: Vec<(PathBuf, usize)> = vec![(root.to_path_buf(), 0)];
    while let Some((dir, depth)) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                if depth < max_depth {
                    stack.push((path, depth + 1));
                }
            } else if path
                .extension()
                .map(|ext| ext.eq_ignore_ascii_case("jsonl"))
                .unwrap_or(false)
            {
                found.push(path);
            }
        }
    }
    found
}

fn modified_ms(metadata: &std::fs::Metadata) -> u64 {
    metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

/// Parse one external session file into capped message previews.
/// Oversized files are refused with an error, never read whole.
#[cfg(test)]
pub fn parse_session(path: &Path, source: ExternalSource) -> Result<Vec<PreviewMessage>, String> {
    parse_session_full(path, source).map(|parsed| parsed.messages)
}

pub fn parse_session_full(path: &Path, source: ExternalSource) -> Result<ParsedSession, String> {
    let metadata = std::fs::metadata(path)
        .map_err(|error| format!("cannot stat {}: {error}", path.display()))?;
    if metadata.len() > MAX_FILE_BYTES {
        return Err(format!(
            "{} is {} (max {} MiB)",
            path.display(),
            fmt_size(metadata.len()),
            MAX_FILE_BYTES / (1024 * 1024)
        ));
    }
    let file = std::fs::File::open(path)
        .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
    let mut scan = Scan::default();
    let mut line = String::new();
    let mut reader = BufReader::new(file);
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {}
            Err(error) => return Err(format!("cannot read {}: {error}", path.display())),
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(value) = serde_json::from_str::<serde_json::Value>(trimmed) else {
            continue;
        };
        match source {
            ExternalSource::ClaudeCode => scan_claude_line(&value, &mut scan),
            ExternalSource::Codex => scan_codex_line(&value, &mut scan),
        }
    }
    // Codex rollout files carry both `response_item` messages and duplicate
    // `event_msg` UI events; prefer the items, fall back to the events only
    // when a file has no items at all.
    if scan.messages.is_empty() && scan.total_count == 0 && !scan.fallback.is_empty() {
        scan.messages = scan.fallback;
        scan.total_count = scan.fallback_total;
    }
    Ok(ParsedSession {
        messages: scan.messages,
        total_count: scan.total_count,
        title: scan.custom_title.or(scan.ai_title),
    })
}

#[derive(Default)]
struct Scan {
    messages: Vec<PreviewMessage>,
    total_count: usize,
    fallback: Vec<PreviewMessage>,
    fallback_total: usize,
    custom_title: Option<String>,
    ai_title: Option<String>,
}

impl Scan {
    fn push(&mut self, role: ExternalRole, text: String) {
        let text = text.trim().to_owned();
        if text.is_empty() || is_noise_text(&text) {
            return;
        }
        self.total_count += 1;
        if self.messages.len() < MAX_PREVIEW_MESSAGES {
            self.messages.push(PreviewMessage {
                role,
                text: cap_text(&text, MAX_MESSAGE_CHARS),
            });
        }
    }

    fn push_fallback(&mut self, role: ExternalRole, text: String) {
        let text = text.trim().to_owned();
        if text.is_empty() || is_noise_text(&text) {
            return;
        }
        self.fallback_total += 1;
        if self.fallback.len() < MAX_PREVIEW_MESSAGES {
            self.fallback.push(PreviewMessage {
                role,
                text: cap_text(&text, MAX_MESSAGE_CHARS),
            });
        }
    }
}

/// Claude Code harness noise injected as text blocks, not conversation.
fn is_noise_text(text: &str) -> bool {
    let trimmed = text.trim_start();
    trimmed.starts_with("<local-command-caveat>")
        || trimmed.starts_with("<system-reminder>")
        || trimmed.starts_with("<command-name>")
        || trimmed.starts_with("<ide_opened_file>")
}

/// Split a message `content` value (string or block array) into plain texts,
/// tool results, and tool calls.
fn classify_content(value: &serde_json::Value) -> (Vec<String>, Vec<String>, Vec<String>) {
    let mut texts = Vec::new();
    let mut results = Vec::new();
    let mut calls = Vec::new();
    match value {
        serde_json::Value::String(text) => texts.push(text.clone()),
        serde_json::Value::Array(blocks) => {
            for block in blocks {
                let kind = block
                    .get("type")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("");
                match kind {
                    "text" | "input_text" | "output_text" => {
                        if let Some(text) = block.get("text").and_then(serde_json::Value::as_str) {
                            texts.push(text.to_owned());
                        }
                    }
                    "tool_result" => {
                        if let Some(content) = block.get("content") {
                            let (nested, _, _) = classify_content(content);
                            results.extend(nested);
                        }
                    }
                    "tool_use" => {
                        let name = block
                            .get("name")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or("tool");
                        let input = block
                            .get("input")
                            .map(serde_json::Value::to_string)
                            .unwrap_or_default();
                        calls.push(cap_text(&format!("[tool] {name} {input}"), 600));
                    }
                    "thinking" => {}
                    _ => {
                        if let Some(text) = block.get("text").and_then(serde_json::Value::as_str) {
                            texts.push(text.to_owned());
                        }
                    }
                }
            }
        }
        _ => {}
    }
    (texts, results, calls)
}

fn scan_claude_line(value: &serde_json::Value, scan: &mut Scan) {
    let kind = value
        .get("type")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    match kind {
        "custom-title" => {
            if let Some(title) = value.get("customTitle").and_then(serde_json::Value::as_str)
                && !title.trim().is_empty()
            {
                scan.custom_title = Some(title.to_owned());
            }
        }
        "ai-title" => {
            if let Some(title) = value.get("aiTitle").and_then(serde_json::Value::as_str)
                && !title.trim().is_empty()
            {
                scan.ai_title = Some(title.to_owned());
            }
        }
        "user" => {
            let Some(content) = value
                .get("message")
                .and_then(|message| message.get("content"))
            else {
                return;
            };
            let (texts, results, _) = classify_content(content);
            let joined = texts.join("\n");
            if !joined.trim().is_empty() {
                scan.push(ExternalRole::User, joined);
            }
            for result in results {
                scan.push(ExternalRole::Tool, result);
            }
        }
        "assistant" => {
            let Some(content) = value
                .get("message")
                .and_then(|message| message.get("content"))
            else {
                return;
            };
            let (texts, _, calls) = classify_content(content);
            let joined = texts.join("\n");
            if !joined.trim().is_empty() {
                scan.push(ExternalRole::Assistant, joined);
            }
            for call in calls {
                scan.push(ExternalRole::Tool, call);
            }
        }
        _ => {}
    }
}

fn scan_codex_line(value: &serde_json::Value, scan: &mut Scan) {
    let kind = value
        .get("type")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    let Some(payload) = value.get("payload") else {
        return;
    };
    match kind {
        "response_item" => {
            let payload_kind = payload
                .get("type")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            match payload_kind {
                "message" => {
                    // Developer/system injections are not conversation; skip.
                    let role = match payload.get("role").and_then(serde_json::Value::as_str) {
                        Some("user") => ExternalRole::User,
                        Some("assistant") => ExternalRole::Assistant,
                        _ => return,
                    };
                    let Some(content) = payload.get("content") else {
                        return;
                    };
                    let (texts, _, _) = classify_content(content);
                    let joined = texts.join("\n");
                    if !joined.trim().is_empty() {
                        scan.push(role, joined);
                    }
                }
                "function_call" => {
                    let name = payload
                        .get("name")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("tool");
                    let args = payload
                        .get("arguments")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("");
                    scan.push(
                        ExternalRole::Tool,
                        cap_text(&format!("[tool] {name} {args}"), 600),
                    );
                }
                "function_call_output" => {
                    if let Some(output) = payload.get("output").and_then(serde_json::Value::as_str)
                    {
                        scan.push(ExternalRole::Tool, output.to_owned());
                    }
                }
                "custom_tool_call" => {
                    let name = payload
                        .get("name")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("tool");
                    let input = payload
                        .get("input")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("");
                    scan.push(
                        ExternalRole::Tool,
                        cap_text(&format!("[tool] {name} {input}"), 600),
                    );
                }
                "custom_tool_call_output" => {
                    if let Some(output) = payload.get("output").and_then(serde_json::Value::as_str)
                    {
                        scan.push(ExternalRole::Tool, output.to_owned());
                    }
                }
                _ => {}
            }
        }
        "event_msg" => {
            let payload_kind = payload
                .get("type")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            let Some(message) = payload.get("message").and_then(serde_json::Value::as_str) else {
                return;
            };
            match payload_kind {
                "user_message" => scan.push_fallback(ExternalRole::User, message.to_owned()),
                "agent_message" => scan.push_fallback(ExternalRole::Assistant, message.to_owned()),
                _ => {}
            }
        }
        _ => {}
    }
}

/// Build the first user message for a session started from an import: a
/// clearly-headed quoted transcript, capped at [`MAX_IMPORT_CHARS`].
pub fn transcript_for_import(
    source: ExternalSource,
    path: &Path,
    title: &str,
    messages: &[PreviewMessage],
    total_count: usize,
) -> String {
    let mut out = format!(
        "Imported transcript from a {} session ({title}).\nSource file: {}\n\
         This is history imported from another app, carried as this session's first message \
         so we can continue from it here. Please treat what follows as context.\n",
        source.label(),
        path.display()
    );
    let mut truncated = false;
    for message in messages {
        let chunk = format!("\n--- {} ---\n{}\n", message.role.label(), message.text);
        if out.chars().count() + chunk.chars().count() > MAX_IMPORT_CHARS {
            truncated = true;
            break;
        }
        out.push_str(&chunk);
    }
    if truncated {
        out.push_str("\n… [transcript truncated for import]\n");
    }
    if total_count > messages.len() {
        out.push_str(&format!(
            "\n… [preview/import shows the first {} of {total_count} messages]\n",
            messages.len()
        ));
    }
    out
}

fn cap_text(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        text.to_owned()
    } else {
        let kept: String = text.chars().take(max_chars).collect();
        format!("{kept}\n… (truncated)")
    }
}

/// Collapse whitespace to single spaces and cap at `max_chars` (with `…`).
pub fn flatten(text: &str, max_chars: usize) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= max_chars {
        flat
    } else {
        let kept: String = flat.chars().take(max_chars).collect();
        format!("{kept}…")
    }
}

fn fmt_size(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{} KiB", bytes / 1024)
    } else {
        format!("{:.1} MiB", bytes as f64 / (1024.0 * 1024.0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn write_file(path: &Path, lines: &[String]) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        let mut file = std::fs::File::create(path).unwrap();
        for line in lines {
            writeln!(file, "{line}").unwrap();
        }
    }

    fn claude_fixture() -> Vec<String> {
        vec![
            r#"{"type":"custom-title","customTitle":"Fix the parser","sessionId":"s1"}"#.to_owned(),
            r#"{"type":"user","message":{"role":"user","content":"please fix the parser"},"timestamp":"2026-01-01T00:00:00Z"}"#.to_owned(),
            r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"looking into it"},{"type":"tool_use","name":"Bash","input":{"command":"ls"}}]}}"#.to_owned(),
            r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","content":"file.rs"}]}}"#.to_owned(),
            r#"{"type":"system","subtype":"turn_duration"}"#.to_owned(),
            "not json at all".to_owned(),
            r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"thinking","thinking":"secret"},{"type":"text","text":"done"}]}}"#.to_owned(),
        ]
    }

    fn codex_fixture() -> Vec<String> {
        vec![
            r#"{"timestamp":"2026-01-02T00:00:00Z","type":"session_meta","payload":{"id":"c1","cwd":"/work/demo"}}"#.to_owned(),
            r#"{"type":"response_item","payload":{"type":"message","role":"developer","content":[{"type":"input_text","text":"huge instructions"}]}}"#.to_owned(),
            r#"{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"write a haiku"}]}}"#.to_owned(),
            r#"{"type":"event_msg","payload":{"type":"user_message","message":"write a haiku"}}"#.to_owned(),
            r#"{"type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"code compiles"}]}}"#.to_owned(),
            r#"{"type":"response_item","payload":{"type":"function_call","name":"shell","arguments":"{\"command\":\"ls\"}"}}"#.to_owned(),
            r#"{"type":"event_msg","payload":{"type":"agent_message","message":"code compiles"}}"#.to_owned(),
        ]
    }

    #[test]
    fn parses_claude_code_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s1.jsonl");
        write_file(&path, &claude_fixture());
        let parsed = parse_session_full(&path, ExternalSource::ClaudeCode).unwrap();
        assert_eq!(parsed.title.as_deref(), Some("Fix the parser"));
        assert_eq!(parsed.total_count, 5, "{:?}", parsed.messages);
        assert_eq!(parsed.messages.len(), 5);
        assert_eq!(parsed.messages[0].role, ExternalRole::User);
        assert_eq!(parsed.messages[0].text, "please fix the parser");
        assert_eq!(parsed.messages[1].text, "looking into it");
        assert_eq!(parsed.messages[1].role, ExternalRole::Assistant);
        assert_eq!(parsed.messages[2].role, ExternalRole::Tool);
        assert!(
            parsed.messages[2].text.starts_with("[tool] Bash"),
            "{}",
            parsed.messages[2].text
        );
        assert_eq!(parsed.messages[3].text, "file.rs");
        assert_eq!(parsed.messages[4].text, "done");
        assert!(parsed.messages.iter().all(|m| !m.text.contains("secret")));
    }

    #[test]
    fn parses_codex_sessions_without_duplicating_events() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rollout-x.jsonl");
        write_file(&path, &codex_fixture());
        let parsed = parse_session_full(&path, ExternalSource::Codex).unwrap();
        // user + assistant + function_call; developer skipped, event_msg duplicates ignored.
        assert_eq!(parsed.total_count, 3, "{:?}", parsed.messages);
        assert_eq!(parsed.messages[0].text, "write a haiku");
        assert_eq!(parsed.messages[1].text, "code compiles");
        assert_eq!(parsed.messages[2].role, ExternalRole::Tool);
        assert!(
            parsed
                .messages
                .iter()
                .all(|m| !m.text.contains("huge instructions")),
            "{:?}",
            parsed.messages
        );
    }

    #[test]
    fn codex_event_only_files_still_parse() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("old.jsonl");
        write_file(
            &path,
            &[
                r#"{"type":"event_msg","payload":{"type":"user_message","message":"hello there"}}"#.to_owned(),
                r#"{"type":"event_msg","payload":{"type":"agent_message","message":"general kenobi"}}"#.to_owned(),
            ],
        );
        let parsed = parse_session_full(&path, ExternalSource::Codex).unwrap();
        assert_eq!(parsed.total_count, 2);
        assert_eq!(parsed.messages[0].text, "hello there");
    }

    #[test]
    fn discovery_walks_both_layouts_and_skips_huge_files() {
        let dir = tempfile::tempdir().unwrap();
        let claude = dir.path().join(".claude/projects/-work-demo");
        write_file(&claude.join("s1.jsonl"), &claude_fixture());
        let codex = dir.path().join(".codex/sessions/2026/01/02");
        write_file(&codex.join("rollout-y.jsonl"), &codex_fixture());

        let discovery = discover_at(
            &dir.path().join(".claude/projects"),
            &dir.path().join(".codex/sessions"),
        );
        assert_eq!(discovery.skipped_huge, 0);
        assert_eq!(discovery.sessions.len(), 2, "{:?}", discovery.sessions);
        let claude_row = discovery
            .sessions
            .iter()
            .find(|s| s.source == ExternalSource::ClaudeCode)
            .unwrap();
        assert_eq!(claude_row.title, "Fix the parser");
        assert_eq!(claude_row.message_count, 5);
        assert_eq!(claude_row.preview, "please fix the parser");
        let codex_row = discovery
            .sessions
            .iter()
            .find(|s| s.source == ExternalSource::Codex)
            .unwrap();
        assert_eq!(codex_row.title, "write a haiku");
        assert_eq!(codex_row.message_count, 3);

        // Oversized files are counted and excluded, and refused on parse.
        let huge = dir.path().join(".claude/projects/-work-demo/huge.jsonl");
        std::fs::write(&huge, vec![b'x'; (MAX_FILE_BYTES + 1) as usize]).unwrap();
        let discovery = discover_at(
            &dir.path().join(".claude/projects"),
            &dir.path().join(".codex/sessions"),
        );
        assert_eq!(discovery.skipped_huge, 1);
        assert_eq!(discovery.sessions.len(), 2);
        assert!(parse_session(&huge, ExternalSource::ClaudeCode).is_err());
    }

    #[test]
    fn discovery_with_missing_dirs_is_empty_not_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let discovery = discover_at(&dir.path().join("nope"), &dir.path().join("alsonope"));
        assert!(discovery.sessions.is_empty());
        assert_eq!(discovery.skipped_huge, 0);
    }

    #[test]
    fn transcript_is_headed_capped_and_notes_the_remainder() {
        let messages = vec![
            PreviewMessage {
                role: ExternalRole::User,
                text: "hello".to_owned(),
            },
            PreviewMessage {
                role: ExternalRole::Assistant,
                text: "world".to_owned(),
            },
        ];
        let text = transcript_for_import(
            ExternalSource::Codex,
            Path::new("/home/u/.codex/sessions/r.jsonl"),
            "write a haiku",
            &messages,
            2,
        );
        assert!(
            text.contains("Imported transcript from a Codex session"),
            "{text}"
        );
        assert!(text.contains("--- user ---"), "{text}");
        assert!(text.contains("--- assistant ---"), "{text}");

        let big = vec![PreviewMessage {
            role: ExternalRole::User,
            text: "x".repeat(MAX_IMPORT_CHARS),
        }];
        let text = transcript_for_import(
            ExternalSource::ClaudeCode,
            Path::new("/tmp/s.jsonl"),
            "t",
            &big,
            500,
        );
        assert!(
            text.chars().count() <= MAX_IMPORT_CHARS + 200,
            "{}",
            text.chars().count()
        );
        assert!(text.contains("truncated for import"), "{text}");
        assert!(text.contains("first 1 of 500"), "{text}");
    }

    #[test]
    fn noise_text_is_filtered() {
        assert!(is_noise_text(
            "<system-reminder>ignore me</system-reminder>"
        ));
        assert!(!is_noise_text("real question"));
    }
}
