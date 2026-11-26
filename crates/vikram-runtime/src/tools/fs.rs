use serde_json::{Value, json};
use vikram_contracts::{ActionKind, PermissionRequest, SideEffect, ToolCall, Trust, VikramError};

use crate::tools::*;
use crate::types::ApprovalPreview;

/// Largest payload `fs.write`/`fs.edit` will put on disk in one call. Bigger content is refused
/// before anything is touched — a tool call is not a file-transfer channel.
const MAX_WRITE_BYTES: usize = 4 * 1024 * 1024;

/// Lines of each side of an approval preview. The cut is announced with its size, so a shortened
/// preview can never be mistaken for a small change.
const PREVIEW_LINES: usize = 200;

/// Unchanged lines kept around an edit's hunk. The point of the preview is the change, so a
/// whole-file before/after would show the head of a large file and hide the line being edited.
const PREVIEW_CONTEXT: usize = 3;

/// Changed lines an edit reports back to the model before eliding the rest.
const RESULT_CHANGED_LINES: usize = 10;

/// One side of a preview, capped at [`PREVIEW_LINES`] with the remainder counted out loud.
fn capped(side: &str) -> String {
    let total = side.lines().count();
    if total <= PREVIEW_LINES {
        return side.to_owned();
    }
    let mut out: String = side
        .lines()
        .take(PREVIEW_LINES)
        .map(|line| format!("{line}\n"))
        .collect();
    out.push_str(&format!(
        "… [{PREVIEW_LINES} of {total} lines shown, {} cut]",
        total - PREVIEW_LINES
    ));
    out
}

/// Join unchanged context around the replaced text into one side of a diff.
fn hunk_side(head: &[&str], middle: &str, tail: &[&str]) -> String {
    let mut out = String::new();
    for line in head {
        out.push_str(line);
        out.push('\n');
    }
    out.push_str(middle);
    if !middle.is_empty() && !middle.ends_with('\n') && !tail.is_empty() {
        out.push('\n');
    }
    for line in tail {
        out.push_str(line);
        out.push('\n');
    }
    out
}

/// The window one edit changes: the matched text plus a few unchanged lines either side.
fn edit_hunk(content: &str, old: &str, new: &str) -> Option<(String, String)> {
    let start = content.find(old)?;
    let end = start + old.len();
    let prefix: Vec<&str> = content[..start].lines().collect();
    let head = &prefix[prefix.len().saturating_sub(PREVIEW_CONTEXT)..];
    let suffix = content[end..].strip_prefix('\n').unwrap_or(&content[end..]);
    let tail: Vec<&str> = suffix.lines().take(PREVIEW_CONTEXT).collect();
    Some((hunk_side(head, old, &tail), hunk_side(head, new, &tail)))
}

/// The first `limit` changed lines, removals then additions, with the rest counted.
fn changed_lines(old: &str, new: &str, limit: usize) -> String {
    let mut lines: Vec<String> = old
        .lines()
        .map(|line| format!("- {line}"))
        .chain(new.lines().map(|line| format!("+ {line}")))
        .collect();
    let total = lines.len();
    let mut out = lines
        .drain(..limit.min(total))
        .collect::<Vec<_>>()
        .join("\n");
    if total > limit {
        out.push_str(&format!("\n… [{} more changed lines]", total - limit));
    }
    out
}

/// Lines `fs.read` returns when the caller does not page. A whole-file dump of a large source file
/// costs the whole context for every call, and the rest is one `offset` away.
const READ_DEFAULT_LINES: usize = 2000;

/// Width the line number is right-aligned to before the `|` separator, so the column is stable and
/// `file:line` citations paste back into the file.
const READ_NUMBER_WIDTH: usize = 5;

/// Room kept free for the trailing range announcement, so the announcement itself can never push a
/// read of a file that fits the byte cap over it.
const READ_NOTE_BYTES: usize = 128;

/// Optional integer argument. Absent means the tool's default; a present non-integer is an error
/// rather than a silently ignored page request.
fn arg_count(args: &Value, key: &str) -> Result<Option<usize>, VikramError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => {
            let count = value.as_u64().ok_or_else(|| {
                VikramError::ProviderRejected(format!("`{key}` must be a non-negative integer"))
            })?;
            Ok(Some(usize::try_from(count).unwrap_or(usize::MAX)))
        }
    }
}

/// One output line: a right-aligned 1-based number, `|`, then the line's text.
fn numbered_line(number: usize, text: &str) -> String {
    format!("{number:>width$}| {text}", width = READ_NUMBER_WIDTH)
}

/// The longest prefix of `text` that fits `max` bytes and does not split a character.
fn clip_bytes(text: &str, max: usize) -> &str {
    if text.len() <= max {
        return text;
    }
    let mut cut = max;
    while cut > 0 && !text.is_char_boundary(cut) {
        cut -= 1;
    }
    &text[..cut]
}

/// The window one `fs.read` call returns: lines numbered from `offset` (1-based), at most `limit` of
/// them, bounded by [`MAX_TOOL_OUTPUT`] so no single line can flood the context. A cut window says
/// which lines it holds and which offset continues it — the caller never has to guess where it is.
fn read_window(content: &str, offset: usize, limit: usize) -> String {
    let lines: Vec<&str> = content.lines().collect();
    let total = lines.len();
    let first = offset.max(1);
    if total == 0 {
        return "… the file is empty".to_owned();
    }
    if first > total {
        return format!("… no lines: offset {first} is past the last line of {total}");
    }
    let last = first.saturating_add(limit.max(1) - 1).min(total);
    let budget = MAX_TOOL_OUTPUT.saturating_sub(READ_NOTE_BYTES);
    let mut out = String::new();
    let mut shown_through = first.saturating_sub(1);
    for number in first..=last {
        let text = lines[number - 1];
        let rendered = numbered_line(number, text);
        if out.len() + rendered.len() + 1 > budget {
            if out.is_empty() {
                let room = budget.saturating_sub(numbered_line(number, "").len() + 1);
                out.push_str(&numbered_line(number, clip_bytes(text, room)));
                out.push_str(&format!(
                    "\n… [line {number} clipped at the {MAX_TOOL_OUTPUT}-byte read cap]"
                ));
                shown_through = number;
            }
            break;
        }
        out.push_str(&rendered);
        out.push('\n');
        shown_through = number;
    }
    if shown_through < total {
        if !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str(&format!(
            "… showing lines {first}-{shown_through} of {total}; call read with offset={}",
            shown_through + 1
        ));
    }
    out
}

pub(crate) struct ReadFile;

impl Tool for ReadFile {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "fs.read".into(),
            description: format!(
                "Read a text file from the workspace, one numbered line per line. Default: the first {READ_DEFAULT_LINES} lines; page with offset (1-based start line) and limit (line count)."
            ),
            schema: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string"},
                    "offset": {
                        "type": "integer",
                        "description": "1-based line to start from (default 1)"
                    },
                    "limit": {
                        "type": "integer",
                        "description": format!("maximum lines to return (default {READ_DEFAULT_LINES})")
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
            "fs.read",
            path,
            SideEffect::None,
            Trust::Model,
        ))
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let raw = arg_str(args, "path")?;
        let offset = arg_count(args, "offset")?.unwrap_or(1);
        let limit = arg_count(args, "limit")?.unwrap_or(READ_DEFAULT_LINES);
        let (path, _) = canonical_resource(&ctx.workspace_root, &raw)?;
        match std::fs::read_to_string(&path) {
            Ok(text) => Ok(ToolOutput {
                content: read_window(&text, offset, limit),
                ok: true,
            }),
            Err(e) => Ok(ToolOutput {
                content: format!("cannot read `{}`: {e}", path.display()),
                ok: false,
            }),
        }
    }
}

pub(crate) struct ListDir;

impl Tool for ListDir {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "fs.list".into(),
            description: "List a directory in the workspace.".into(),
            schema: json!({
                "type": "object",
                "properties": {"path": {"type": "string"}}
            }),
        }
    }

    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
        let path = args.get("path").and_then(Value::as_str).unwrap_or(".");
        Ok(PermissionRequest::new(
            ActionKind::Read,
            "fs.list",
            path,
            SideEffect::None,
            Trust::Model,
        ))
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let raw = args.get("path").and_then(Value::as_str).unwrap_or(".");
        let (path, _) = canonical_resource(&ctx.workspace_root, raw)?;
        let mut entries: Vec<String> = Vec::new();
        match std::fs::read_dir(&path) {
            Ok(iter) => {
                for entry in iter {
                    // A directory entry is still reported even when its OS-level
                    // metadata read fails or its name is not valid UTF-8: convert
                    // the name lossily (replacement chars mark the invalid bytes)
                    // instead of panicking on `.unwrap()` or silently skipping.
                    let entry = match entry {
                        Ok(entry) => entry,
                        Err(_) => continue,
                    };
                    let name = entry.file_name().to_string_lossy().into_owned();
                    if name == ".git" || name == "target" {
                        continue;
                    }
                    let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
                    entries.push(if is_dir { format!("{name}/") } else { name });
                }
            }
            Err(e) => {
                return Ok(ToolOutput {
                    content: format!("cannot list `{}`: {e}", path.display()),
                    ok: false,
                });
            }
        }
        entries.sort();
        Ok(ToolOutput {
            content: truncated(entries.join("\n")),
            ok: true,
        })
    }
}

/// Best-effort durable checkpoint of a workspace mutation, so an agent's edit is never the only
/// copy: the original bytes are spooled per-session and `restore_file` can bring them back. A no-op
/// outside a session (a direct CLI tool call), where there is no conversation to recover into.
fn checkpoint(ctx: &ToolContext, path: &std::path::Path, operation: &str, before: Option<&[u8]>) {
    let (Some(runtime), Some(session)) = (ctx.runtime.as_ref(), ctx.session.as_ref()) else {
        return;
    };
    let _ = runtime
        .workspace
        .record_file_change(session, None, path, operation, before);
}

pub(crate) struct WriteFile;

impl Tool for WriteFile {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "fs.write".into(),
            description: "Write a text file inside the workspace, creating parents.".into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string"},
                    "content": {"type": "string"}
                },
                "required": ["path", "content"]
            }),
        }
    }

    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
        let path = arg_str(args, "path")?;
        Ok(PermissionRequest::new(
            ActionKind::Write,
            "fs.write",
            path,
            SideEffect::LocalMutation,
            Trust::Model,
        ))
    }

    fn preview(&self, call: &ToolCall, ctx: &ToolContext) -> Option<ApprovalPreview> {
        let raw = call.arguments.get("path")?.as_str()?;
        let content = call.arguments.get("content")?.as_str()?;
        let (path, _) = canonical_resource(&ctx.workspace_root, raw).ok()?;
        let before = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            // A file that is not there yet is a create: its before side is genuinely empty.
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => String::new(),
            // Exists but is not readable text — a text diff would be a guess, so show none.
            Err(_) => return None,
        };
        Some(ApprovalPreview::Diff {
            path: raw.to_owned(),
            before: capped(&before),
            after: capped(content),
        })
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let raw = arg_str(args, "path")?;
        let content = arg_str(args, "content")?;
        if content.len() > MAX_WRITE_BYTES {
            return Ok(ToolOutput {
                content: format!(
                    "content is {} bytes, over the {MAX_WRITE_BYTES} byte write limit",
                    content.len()
                ),
                ok: false,
            });
        }
        let (path, _) = canonical_resource(&ctx.workspace_root, &raw)?;
        if let Some(parent) = path.parent()
            && let Err(e) = std::fs::create_dir_all(parent)
        {
            return Ok(ToolOutput {
                content: format!("cannot create `{}`: {e}", parent.display()),
                ok: false,
            });
        }
        let existed = path.is_file();
        let before = if existed {
            std::fs::read(&path).ok()
        } else {
            None
        };
        let bytes = content.len();
        match std::fs::write(&path, content) {
            Ok(()) => {
                checkpoint(
                    ctx,
                    &path,
                    if existed { "modify" } else { "create" },
                    before.as_deref(),
                );
                Ok(ToolOutput {
                    content: format!("wrote {} bytes to {}", bytes, path.display()),
                    ok: true,
                })
            }
            Err(e) => Ok(ToolOutput {
                content: format!("cannot write `{}`: {e}", path.display()),
                ok: false,
            }),
        }
    }
}

/// A line's byte span inside a file: `[start, end)` excludes the newline and any CR before it.
fn line_spans(content: &str) -> Vec<(usize, usize)> {
    let mut spans = Vec::new();
    let mut start = 0;
    for raw in content.split_inclusive('\n') {
        let body = raw.strip_suffix('\n').unwrap_or(raw);
        let body = body.strip_suffix('\r').unwrap_or(body);
        spans.push((start, start + body.len()));
        start += raw.len();
    }
    spans
}

/// Outcome of retrying a failed exact match line by line.
enum WhitespaceMatch {
    /// The one place it matches, as a byte span plus its 1-based line.
    Unique {
        start: usize,
        end: usize,
        line: usize,
    },
    /// Every 1-based line where it matches.
    Ambiguous(Vec<usize>),
    Absent,
}

/// Retry a failed exact match ignoring leading/trailing whitespace and CRLF. Whole lines are
/// compared: an indentation difference is a match, a different expression on the same line is not.
fn whitespace_match(content: &str, old: &str) -> WhitespaceMatch {
    let spans = line_spans(content);
    let wanted: Vec<&str> = old.lines().map(str::trim).collect();
    if wanted.is_empty() || wanted.len() > spans.len() {
        return WhitespaceMatch::Absent;
    }
    let mut hits: Vec<usize> = Vec::new();
    for start in 0..=spans.len() - wanted.len() {
        let same = spans[start..start + wanted.len()]
            .iter()
            .zip(&wanted)
            .all(|((from, to), want)| content[*from..*to].trim() == *want);
        if same {
            hits.push(start);
        }
    }
    match hits.as_slice() {
        [] => WhitespaceMatch::Absent,
        [only] => WhitespaceMatch::Unique {
            start: spans[*only].0,
            end: spans[only + wanted.len() - 1].1,
            line: only + 1,
        },
        many => WhitespaceMatch::Ambiguous(many.iter().map(|start| start + 1).collect()),
    }
}

/// The alphanumeric tokens of a line, so two lines can be compared by what they say rather than by
/// how they are spaced.
fn tokens(line: &str) -> Vec<&str> {
    line.split(|c: char| !(c.is_alphanumeric() || c == '_'))
        .filter(|token| !token.is_empty())
        .collect()
}

/// The line sharing the most tokens with `old`'s first line, as a last resort when nothing matched:
/// a bare "not found" leaves the caller re-reading the whole file to find out where it was wrong.
fn closest_line<'a>(content: &'a str, old: &str) -> Option<(usize, &'a str)> {
    let wanted = tokens(old.lines().next().unwrap_or_default());
    if wanted.is_empty() {
        return None;
    }
    content
        .lines()
        .enumerate()
        .map(|(index, line)| {
            let have = tokens(line);
            let score = wanted.iter().filter(|token| have.contains(token)).count();
            (score, index, line)
        })
        .filter(|(score, _, _)| *score > 0)
        .max_by_key(|(score, index, _)| (*score, std::cmp::Reverse(*index)))
        .map(|(_, index, line)| (index + 1, line))
}

/// Why an edit found nothing, with the nearest region to re-read when one can be named.
fn not_found(content: &str, raw: &str, old: &str) -> String {
    let mut message = String::from("old_string not found in file");
    match closest_line(content, old) {
        Some((line, text)) => message.push_str(&format!(
            "; closest region is line {line}: `{}` — read it with fs.read path={raw} offset={line}",
            clip_bytes(text.trim(), 120)
        )),
        None => message.push_str("; no line in the file resembles its first line"),
    }
    message
}

pub(crate) struct EditFile;

impl Tool for EditFile {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "fs.edit".into(),
            description: "Edit a file by replacing an exact string; an exact match that is not found is retried ignoring leading/trailing whitespace and CRLF.".into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string"},
                    "old_string": {"type": "string"},
                    "new_string": {"type": "string"}
                },
                "required": ["path", "old_string", "new_string"]
            }),
        }
    }

    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
        let path = arg_str(args, "path")?;
        Ok(PermissionRequest::new(
            ActionKind::Write,
            "fs.edit",
            path,
            SideEffect::LocalMutation,
            Trust::Model,
        ))
    }

    fn preview(&self, call: &ToolCall, ctx: &ToolContext) -> Option<ApprovalPreview> {
        let raw = call.arguments.get("path")?.as_str()?;
        let old_string = call.arguments.get("old_string")?.as_str()?;
        let new_string = call.arguments.get("new_string")?.as_str()?;
        // Nothing changes, so there is no diff to show — an empty one would be a lie about effect.
        if old_string == new_string {
            return None;
        }
        let (path, _) = canonical_resource(&ctx.workspace_root, raw).ok()?;
        let content = std::fs::read_to_string(&path).ok()?;
        let (before, after) = edit_hunk(&content, old_string, new_string)?;
        Some(ApprovalPreview::Diff {
            path: raw.to_owned(),
            before: capped(&before),
            after: capped(&after),
        })
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let raw = arg_str(args, "path")?;
        let old_string = arg_str(args, "old_string")?;
        let new_string = arg_str(args, "new_string")?;
        let (path, _) = canonical_resource(&ctx.workspace_root, &raw)?;
        let content = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) => {
                return Ok(ToolOutput {
                    content: format!("cannot read `{}`: {e}", path.display()),
                    ok: false,
                });
            }
        };
        let count = content.matches(&old_string).count();
        let mut note = String::new();
        let new_content = match count {
            1 => content.replacen(&old_string, &new_string, 1),
            count if count > 1 => {
                return Ok(ToolOutput {
                    content: format!("old_string appears {count} times, must be unique"),
                    ok: false,
                });
            }
            _ => match whitespace_match(&content, &old_string) {
                WhitespaceMatch::Unique { start, end, line } => {
                    let mut replaced =
                        String::with_capacity(content.len().saturating_add(new_string.len()));
                    replaced.push_str(&content[..start]);
                    replaced.push_str(&new_string);
                    replaced.push_str(&content[end..]);
                    note = format!(" (whitespace-tolerant match at line {line})");
                    replaced
                }
                WhitespaceMatch::Ambiguous(lines) => {
                    let lines = lines
                        .iter()
                        .map(usize::to_string)
                        .collect::<Vec<_>>()
                        .join(", ");
                    return Ok(ToolOutput {
                        content: format!(
                            "old_string is ambiguous: it matches several places after ignoring whitespace, at lines {lines}; include more surrounding text to make it unique"
                        ),
                        ok: false,
                    });
                }
                WhitespaceMatch::Absent => {
                    return Ok(ToolOutput {
                        content: not_found(&content, &raw, &old_string),
                        ok: false,
                    });
                }
            },
        };
        // The requested state already holds. Reporting "edited ... bytes" here would claim a change
        // that did not happen, and an empty diff would read as one.
        if new_content == content {
            return Ok(ToolOutput {
                content: format!("no change: {raw} already holds the requested text"),
                ok: true,
            });
        }
        if new_content.len() > MAX_WRITE_BYTES {
            return Ok(ToolOutput {
                content: format!(
                    "result is {} bytes, over the {MAX_WRITE_BYTES} byte write limit",
                    new_content.len()
                ),
                ok: false,
            });
        }
        if let Some(parent) = path.parent()
            && let Err(e) = std::fs::create_dir_all(parent)
        {
            return Ok(ToolOutput {
                content: format!("cannot create `{}`: {e}", parent.display()),
                ok: false,
            });
        }
        match std::fs::write(&path, &new_content) {
            Ok(()) => {
                checkpoint(ctx, &path, "modify", Some(content.as_bytes()));
                Ok(ToolOutput {
                    content: truncated(format!(
                        "edited {raw}: {} -> {} lines{note}\n{}",
                        old_string.lines().count(),
                        new_string.lines().count(),
                        changed_lines(&old_string, &new_string, RESULT_CHANGED_LINES)
                    )),
                    ok: true,
                })
            }
            Err(e) => Ok(ToolOutput {
                content: format!("cannot write `{}`: {e}", path.display()),
                ok: false,
            }),
        }
    }
}

pub(crate) struct DeleteFile;

impl Tool for DeleteFile {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "fs.delete".into(),
            description: "Delete a file inside the workspace.".into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string"}
                },
                "required": ["path"]
            }),
        }
    }

    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
        let path = arg_str(args, "path")?;
        Ok(PermissionRequest::new(
            ActionKind::Write,
            "fs.delete",
            path,
            SideEffect::Destructive,
            Trust::Model,
        ))
    }

    fn preview(&self, call: &ToolCall, ctx: &ToolContext) -> Option<ApprovalPreview> {
        let raw = call.arguments.get("path")?.as_str()?;
        let (path, _) = canonical_resource(&ctx.workspace_root, raw).ok()?;
        // Bytes, not text: a binary file has no readable diff, so it gets no preview.
        let before = std::fs::read_to_string(&path).ok()?;
        Some(ApprovalPreview::Diff {
            path: raw.to_owned(),
            before: capped(&before),
            after: String::new(),
        })
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let raw = arg_str(args, "path")?;
        let (path, _) = canonical_resource(&ctx.workspace_root, &raw)?;
        // Read bytes, not text: a binary file must still be deletable, and the checkpoint
        // already speaks bytes. The transcript shows a lossy rendering of whatever was there.
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(e) => {
                return Ok(ToolOutput {
                    content: format!("cannot read `{}`: {e}", path.display()),
                    ok: false,
                });
            }
        };
        match std::fs::remove_file(&path) {
            Ok(()) => {
                checkpoint(ctx, &path, "delete", Some(&bytes));
                let content = String::from_utf8_lossy(&bytes);
                Ok(ToolOutput {
                    content: truncated(format!(
                        "deleted {}\n--- deleted content ---\n{}",
                        raw, content
                    )),
                    ok: true,
                })
            }
            Err(e) => Ok(ToolOutput {
                content: format!("cannot delete `{}`: {e}", path.display()),
                ok: false,
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::ApprovalPreview;

    fn workspace_ctx(dir: &std::path::Path) -> ToolContext {
        ToolContext {
            workspace_root: dir.to_path_buf(),
            ..ToolContext::default()
        }
    }

    fn call(name: &str, arguments: Value) -> vikram_contracts::ToolCall {
        vikram_contracts::ToolCall::new(name, arguments)
    }

    fn diff(preview: Option<ApprovalPreview>) -> (String, String, String) {
        match preview {
            Some(ApprovalPreview::Diff {
                path,
                before,
                after,
            }) => (path, before, after),
            other => panic!("expected a diff preview, got {other:?}"),
        }
    }

    #[test]
    fn delete_removes_a_file_that_is_not_valid_utf8() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("blob.bin");
        std::fs::write(&path, [0xff, 0xfe, 0x00, 0x41]).unwrap();
        let ctx = workspace_ctx(dir.path());
        let out = DeleteFile.run(&json!({"path": "blob.bin"}), &ctx).unwrap();
        assert!(out.ok, "{}", out.content);
        assert!(!path.exists());
    }

    #[test]
    fn write_refuses_content_over_the_size_cap() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = workspace_ctx(dir.path());
        let huge = "x".repeat(MAX_WRITE_BYTES + 1);
        let out = WriteFile
            .run(&json!({"path": "big.txt", "content": huge}), &ctx)
            .unwrap();
        assert!(!out.ok, "{}", out.content);
        assert!(!dir.path().join("big.txt").exists());
    }

    #[test]
    fn edit_refuses_a_result_over_the_size_cap() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f.txt");
        std::fs::write(&path, "small").unwrap();
        let ctx = workspace_ctx(dir.path());
        let huge = "y".repeat(MAX_WRITE_BYTES + 1);
        let out = EditFile
            .run(
                &json!({"path": "f.txt", "old_string": "small", "new_string": huge}),
                &ctx,
            )
            .unwrap();
        assert!(!out.ok, "{}", out.content);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "small");
    }

    #[test]
    fn write_preview_shows_the_file_before_and_after() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "old line\n").unwrap();
        let ctx = workspace_ctx(dir.path());
        let preview = WriteFile.preview(
            &call(
                "fs.write",
                json!({"path": "a.txt", "content": "new line\n"}),
            ),
            &ctx,
        );
        let (path, before, after) = diff(preview);
        assert_eq!(path, "a.txt");
        assert_eq!(before, "old line\n");
        assert_eq!(after, "new line\n");
    }

    #[test]
    fn write_preview_of_a_new_file_shows_nothing_before() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = workspace_ctx(dir.path());
        let preview = WriteFile.preview(
            &call("fs.write", json!({"path": "new.txt", "content": "hello\n"})),
            &ctx,
        );
        let (_, before, after) = diff(preview);
        assert_eq!(
            before, "",
            "a file that does not exist yet has no before side"
        );
        assert_eq!(after, "hello\n");
    }

    #[test]
    fn edit_preview_is_a_diff_of_the_changed_hunk() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("f.txt"), "one\ntwo\nthree\n").unwrap();
        let ctx = workspace_ctx(dir.path());
        let preview = EditFile.preview(
            &call(
                "fs.edit",
                json!({"path": "f.txt", "old_string": "two", "new_string": "TWO"}),
            ),
            &ctx,
        );
        let (path, before, after) = diff(preview);
        assert_eq!(path, "f.txt");
        assert_eq!(before, "one\ntwo\nthree\n");
        assert_eq!(after, "one\nTWO\nthree\n");
    }

    #[test]
    fn edit_preview_keeps_the_change_visible_in_a_large_file() {
        let dir = tempfile::tempdir().unwrap();
        let body: String = (1..=400).map(|n| format!("line {n}\n")).collect();
        std::fs::write(dir.path().join("big.txt"), &body).unwrap();
        let ctx = workspace_ctx(dir.path());
        let preview = EditFile.preview(
            &call(
                "fs.edit",
                json!({"path": "big.txt", "old_string": "line 399", "new_string": "line 399 edited"}),
            ),
            &ctx,
        );
        let (_, before, after) = diff(preview);
        assert!(
            before.contains("line 399\n") && after.contains("line 399 edited\n"),
            "the changed line is the point of the preview:\nbefore={before}\nafter={after}"
        );
        assert!(
            !before.contains("line 1\n"),
            "the preview is the hunk, not the first 200 lines of the file"
        );
    }

    #[test]
    fn a_preview_longer_than_the_line_cap_is_cut_and_says_how_much() {
        let dir = tempfile::tempdir().unwrap();
        let body: String = (1..=300).map(|n| format!("line {n}\n")).collect();
        std::fs::write(dir.path().join("big.txt"), &body).unwrap();
        let ctx = workspace_ctx(dir.path());
        let preview = WriteFile.preview(
            &call(
                "fs.write",
                json!({"path": "big.txt", "content": "replaced\n"}),
            ),
            &ctx,
        );
        let (_, before, _) = diff(preview);
        assert_eq!(
            before.lines().count(),
            PREVIEW_LINES + 1,
            "the cap keeps exactly {PREVIEW_LINES} lines plus one announcement line: {before}"
        );
        assert!(
            before.contains("200 of 300") && before.contains("100 cut"),
            "the cut is announced with its size: {before}"
        );
    }

    #[test]
    fn delete_preview_shows_the_content_that_will_be_removed() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("gone.txt"), "bye\n").unwrap();
        let ctx = workspace_ctx(dir.path());
        let preview = DeleteFile.preview(&call("fs.delete", json!({"path": "gone.txt"})), &ctx);
        let (path, before, after) = diff(preview);
        assert_eq!(path, "gone.txt");
        assert_eq!(before, "bye\n");
        assert_eq!(after, "", "a delete leaves nothing behind");
    }

    #[test]
    fn an_edit_that_changes_nothing_reports_no_change_instead_of_an_empty_diff() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f.txt");
        std::fs::write(&path, "same\n").unwrap();
        let ctx = workspace_ctx(dir.path());
        let args = json!({"path": "f.txt", "old_string": "same", "new_string": "same"});
        let out = EditFile.run(&args, &ctx).unwrap();
        assert!(out.ok, "{}", out.content);
        assert!(
            out.content.contains("no change"),
            "the result says the file already holds the requested text: {}",
            out.content
        );
        assert!(
            EditFile.preview(&call("fs.edit", args), &ctx).is_none(),
            "an empty diff is not a preview"
        );
    }

    #[test]
    fn edit_result_names_the_first_changed_lines() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("f.txt"), "alpha\nbeta\ngamma\n").unwrap();
        let ctx = workspace_ctx(dir.path());
        let out = EditFile
            .run(
                &json!({"path": "f.txt", "old_string": "beta", "new_string": "BETA"}),
                &ctx,
            )
            .unwrap();
        assert!(out.ok, "{}", out.content);
        assert!(
            out.content.contains("- beta") && out.content.contains("+ BETA"),
            "the changed line is shown, not just byte counts: {}",
            out.content
        );
    }

    #[test]
    fn read_numbers_every_line_from_one() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("f.txt"), "alpha\nbeta\n").unwrap();
        let ctx = workspace_ctx(dir.path());
        let out = ReadFile.run(&json!({"path": "f.txt"}), &ctx).unwrap();
        assert!(out.ok, "{}", out.content);
        assert_eq!(
            out.content, "    1| alpha\n    2| beta\n",
            "each line carries its 1-based number so the model can cite file:line"
        );
    }

    #[test]
    fn read_slices_by_offset_and_limit() {
        let dir = tempfile::tempdir().unwrap();
        let body: String = (1..=10).map(|n| format!("line {n}\n")).collect();
        std::fs::write(dir.path().join("f.txt"), &body).unwrap();
        let ctx = workspace_ctx(dir.path());
        let out = ReadFile
            .run(&json!({"path": "f.txt", "offset": 3, "limit": 2}), &ctx)
            .unwrap();
        assert!(out.ok, "{}", out.content);
        assert!(
            out.content.starts_with("    3| line 3\n    4| line 4\n"),
            "the window starts at the 1-based offset: {}",
            out.content
        );
        assert!(
            !out.content.contains("line 2") && !out.content.contains("line 5"),
            "only the requested lines are returned: {}",
            out.content
        );
        assert!(
            out.content.contains("showing lines 3-4 of 10"),
            "the range is announced: {}",
            out.content
        );
    }

    #[test]
    fn read_stops_at_the_default_window_and_says_how_to_continue() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("f.txt"), "l\n".repeat(2500)).unwrap();
        let ctx = workspace_ctx(dir.path());
        let out = ReadFile.run(&json!({"path": "f.txt"}), &ctx).unwrap();
        assert!(out.ok, "{}", out.content);
        let lines: Vec<&str> = out.content.lines().collect();
        assert_eq!(lines.len(), 2001, "2000 lines plus one announcement line");
        assert!(
            lines[1999].starts_with(" 2000| "),
            "the last returned line is 2000: {}",
            lines[1999]
        );
        assert!(
            lines[2000].contains("showing lines 1-2000 of 2500")
                && lines[2000].contains("offset=2001"),
            "the cut says what was returned and how to continue: {}",
            lines[2000]
        );
    }

    #[test]
    fn read_clips_a_single_line_that_exceeds_the_byte_cap() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("one.txt"), "x".repeat(50_000)).unwrap();
        let ctx = workspace_ctx(dir.path());
        let out = ReadFile.run(&json!({"path": "one.txt"}), &ctx).unwrap();
        assert!(out.ok, "{}", out.content);
        assert!(
            out.content.len() <= 20_200,
            "one giant line cannot push the result past the 20k cap: {} bytes",
            out.content.len()
        );
        assert!(
            out.content.contains("clipped"),
            "the clip is announced: {}",
            out.content
        );
    }

    #[test]
    fn edit_tolerates_indentation_and_crlf_when_the_exact_text_is_absent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f.txt");
        std::fs::write(&path, "fn main() {\r\n    let x = 1;\r\n}\r\n").unwrap();
        let ctx = workspace_ctx(dir.path());
        let out = EditFile
            .run(
                &json!({
                    "path": "f.txt",
                    "old_string": "\t\tlet x = 1;",
                    "new_string": "    let x = 2;"
                }),
                &ctx,
            )
            .unwrap();
        assert!(out.ok, "{}", out.content);
        assert!(
            out.content.contains("whitespace-tolerant match at line 2"),
            "a whitespace-tolerant match says so and names the line: {}",
            out.content
        );
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "fn main() {\r\n    let x = 2;\r\n}\r\n",
            "the rest of the file, including its CRLF endings, is untouched"
        );
    }

    #[test]
    fn edit_that_matches_several_places_after_whitespace_lists_the_line_numbers() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f.txt");
        std::fs::write(&path, "\tfoo();\nintact\n    foo();\n").unwrap();
        let ctx = workspace_ctx(dir.path());
        let out = EditFile
            .run(
                &json!({"path": "f.txt", "old_string": "\t\tfoo();", "new_string": "bar();"}),
                &ctx,
            )
            .unwrap();
        assert!(!out.ok, "{}", out.content);
        assert!(
            out.content.contains("lines 1, 3"),
            "an ambiguous whitespace match names every candidate line: {}",
            out.content
        );
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "\tfoo();\nintact\n    foo();\n",
            "an ambiguous edit writes nothing"
        );
    }

    #[test]
    fn a_failed_edit_names_the_closest_line_to_read_again() {
        let dir = tempfile::tempdir().unwrap();
        let mut body: String = (1..=50).map(|n| format!("line {n}\n")).collect();
        body.push_str("fn main() {\n    run();\n}\n");
        std::fs::write(dir.path().join("f.txt"), &body).unwrap();
        let ctx = workspace_ctx(dir.path());
        let out = EditFile
            .run(
                &json!({
                    "path": "f.txt",
                    "old_string": "fn main() {\n    println!(\"hi\");\n}",
                    "new_string": "fn main() {}"
                }),
                &ctx,
            )
            .unwrap();
        assert!(!out.ok, "{}", out.content);
        assert!(
            out.content.contains("line 51") && out.content.contains("offset=51"),
            "the failure points at the region to re-read, not just 'not found': {}",
            out.content
        );
    }

    #[test]
    fn a_tool_that_does_not_opt_in_carries_no_preview() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("f.txt"), "text\n").unwrap();
        let ctx = workspace_ctx(dir.path());
        assert!(
            ReadFile
                .preview(&call("fs.read", json!({"path": "f.txt"})), &ctx)
                .is_none(),
            "reading has no effect to preview, and the default is no preview"
        );
    }
}
