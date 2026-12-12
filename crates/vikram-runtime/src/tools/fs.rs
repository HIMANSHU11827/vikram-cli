use ignore::{Match, WalkBuilder};
use serde_json::{Value, json};
use std::io::Write;
use std::path::Path;
use std::time::SystemTime;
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

/// Paths `fs.glob` returns when the caller does not cap them, and the ceiling its cap is clamped
/// to. A listing is a map of the tree rather than a copy of it, which is what lets discovery ride
/// the always-on surface.
const GLOB_DEFAULT_RESULTS: usize = 200;
const GLOB_HARD_RESULTS: usize = 1000;

/// Matches one walk collects before it stops counting. A pattern this broad is a mistake, and
/// "narrow the pattern" is the honest answer rather than a hundred thousand lines.
const GLOB_WALK_CEILING: usize = 20_000;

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

/// Room kept free for the leading continuation announcement, so the announcement itself can never
/// push a read of a file that fits the byte cap over it. A longer path widens the reservation.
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

/// Optional boolean argument. Absent means false; a present non-boolean is an error, so a
/// `recursive: "true"` typo cannot be mistaken for a deliberate `false` on a call that removes
/// or copies a whole tree.
fn arg_flag(args: &Value, key: &str) -> Result<bool, VikramError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(flag)) => Ok(*flag),
        Some(_) => Err(VikramError::ToolInput(format!("`{key}` must be a boolean"))),
    }
}

/// A tool refusal: one sentence saying what did not happen, with `ok` false so the caller cannot
/// read it as a success.
fn refused(content: String) -> ToolOutput {
    ToolOutput { content, ok: false }
}

/// Whether `session` has seen `path` this process lifetime. A call with no session — a direct
/// tool invocation outside a turn — has no ledger to check, so the read-before-edit guard does
/// not apply to it.
fn file_seen(ctx: &ToolContext, path: &Path) -> bool {
    match (ctx.runtime.as_ref(), ctx.session.as_ref()) {
        (Some(runtime), Some(session)) => runtime.tools.file_seen(session, path),
        _ => true,
    }
}

/// Record `path` as seen by this call's session: a successful `fs.read`, or a write the session
/// just made itself — the model cannot unknow what it wrote, so its own writes count as seeing.
fn note_file_seen(ctx: &ToolContext, path: &Path) {
    if let (Some(runtime), Some(session)) = (ctx.runtime.as_ref(), ctx.session.as_ref()) {
        runtime.tools.note_file_seen(session, path);
    }
}

/// The refusal an edit or an overwrite of an unseen file gets: name the file, name the read that
/// fixes it, and say why the guard exists so the model does not route around it.
fn unread_refusal(raw: &str) -> ToolOutput {
    refused(format!(
        "`{raw}` exists but this session has not read it; call fs.read on it first (a bounded \
         region is enough) so the change is not made against content you have not seen"
    ))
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
/// them, or the last `limit` lines when `tail` is set. Bounded by [`MAX_TOOL_OUTPUT`] so no single
/// line can flood the context. A cut window leads with the exact call that continues it — the caller
/// never has to guess where it is.
fn read_window(content: &str, offset: usize, limit: usize, raw_path: &str, tail: bool) -> String {
    let lines: Vec<&str> = content.lines().collect();
    let total = lines.len();
    if total == 0 {
        return "… the file is empty".to_owned();
    }
    let first = if tail {
        total.saturating_sub(limit.max(1) - 1).max(1)
    } else {
        let first = offset.max(1);
        if first > total {
            return format!("… no lines: offset {first} is past the last line of {total}");
        }
        first
    };
    let last = if tail {
        total
    } else {
        first.saturating_add(limit.max(1) - 1).min(total)
    };
    // Reserve the longest continuation line this window could need, so a long path cannot push
    // the numbered content past the tool-output cap.
    let resume = last.saturating_add(1);
    let reservation = [
        format!(
            "… cut: showing lines {first}-{last} of {total}; continue with fs.read path={raw_path} offset={resume}"
        ),
        format!(
            "… cut: showing lines {first}-{last} of {total}; earlier lines omitted (tail read)"
        ),
        format!(
            "… cut at the {MAX_TOOL_OUTPUT}-byte read cap: line {last} of {total}; continue with \
             fs.read path={raw_path} offset={resume}"
        ),
    ]
    .into_iter()
    .map(|note| note.len() + 1)
    .max()
    .unwrap_or(0)
    .max(READ_NOTE_BYTES);
    let budget = MAX_TOOL_OUTPUT.saturating_sub(reservation);
    let mut out = String::new();
    let mut shown_through = first.saturating_sub(1);
    let mut clipped = false;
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
                clipped = true;
            }
            break;
        }
        out.push_str(&rendered);
        out.push('\n');
        shown_through = number;
    }
    if shown_through < total || clipped {
        let next = shown_through + 1;
        let note = if clipped && shown_through >= total {
            format!(
                "… cut at the {MAX_TOOL_OUTPUT}-byte read cap: line {shown_through} of {total}; \
                 continue with fs.read path={raw_path} offset={next}"
            )
        } else {
            format!(
                "… cut: showing lines {first}-{shown_through} of {total}; continue with \
                 fs.read path={raw_path} offset={next}"
            )
        };
        return format!("{note}\n{out}");
    }
    if tail && first > 1 {
        return format!(
            "… cut: showing lines {first}-{shown_through} of {total}; earlier lines omitted \
             (tail read)\n{out}"
        );
    }
    out
}

pub(crate) struct ReadFile;

impl Tool for ReadFile {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "fs.read".into(),
            description: format!(
                "Read a text file from the workspace, one numbered line per line. Default: the first {READ_DEFAULT_LINES} lines; page with offset (1-based start line) and limit (line count). Set tail to read the last limit lines instead; tail and offset are mutually exclusive."
            ),
            schema: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string"},
                    "offset": {
                        "type": "integer",
                        "description": "1-based line to start from (default 1); not with `tail`"
                    },
                    "limit": {
                        "type": "integer",
                        "description": format!("maximum lines to return (default {READ_DEFAULT_LINES})")
                    },
                    "tail": {
                        "type": "boolean",
                        "description": "last `limit` lines"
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
        let tail = arg_flag(args, "tail")?;
        if tail && matches!(args.get("offset"), Some(value) if !value.is_null()) {
            return Ok(refused(
                "`tail` and `offset` are mutually exclusive: a tail read names the last `limit` \
                 lines, so it has no starting offset"
                    .into(),
            ));
        }
        let offset = arg_count(args, "offset")?.unwrap_or(1);
        let limit = arg_count(args, "limit")?.unwrap_or(READ_DEFAULT_LINES);
        let (path, _) = canonical_resource(&ctx.workspace_root, &raw)?;
        match std::fs::read_to_string(&path) {
            Ok(text) => {
                note_file_seen(ctx, &path);
                Ok(ToolOutput {
                    content: read_window(&text, offset, limit, &raw, tail),
                    ok: true,
                })
            }
            Err(e) => Ok(ToolOutput {
                content: format!("cannot read `{}`: {e}", path.display()),
                ok: false,
            }),
        }
    }
}

pub(crate) struct StatEntry;

/// Resolve `raw` without following a symlink in its final component, so `fs.stat` can report the
/// link itself. The parent still goes through [`canonical_resource`], so a path whose parent
/// escapes the workspace is refused exactly as an ordinary read would be.
fn stat_target(ctx: &ToolContext, raw: &str) -> Result<std::path::PathBuf, VikramError> {
    let candidate = Path::new(raw);
    match candidate.file_name() {
        Some(name) => {
            let parent = candidate
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
                .unwrap_or(Path::new("."));
            let (parent, _) = canonical_resource(&ctx.workspace_root, &parent.to_string_lossy())?;
            Ok(parent.join(name))
        }
        None => canonical_resource(&ctx.workspace_root, raw).map(|(path, _)| path),
    }
}

fn modified_ms(meta: &std::fs::Metadata) -> Option<u64> {
    meta.modified()
        .ok()?
        .duration_since(SystemTime::UNIX_EPOCH)
        .ok()
        .map(|elapsed| elapsed.as_millis() as u64)
}

impl Tool for StatEntry {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "fs.stat".into(),
            description: "Describe one path in the workspace: whether it is a file, directory or \
                          symlink, its size in bytes, its modification time in milliseconds, its \
                          line count when it is a file, and its target when it is a symlink."
                .into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "Path to describe."}
                },
                "required": ["path"]
            }),
        }
    }

    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
        let path = arg_str(args, "path")?;
        Ok(PermissionRequest::new(
            ActionKind::Read,
            "fs.stat",
            path,
            SideEffect::None,
            Trust::Model,
        ))
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let raw = arg_str(args, "path")?;
        let path = stat_target(ctx, &raw)?;
        let meta = match std::fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(e) => return Ok(refused(format!("cannot stat `{raw}`: {e}"))),
        };
        let file_type = meta.file_type();
        let kind = if file_type.is_symlink() {
            "symlink"
        } else if file_type.is_dir() {
            "dir"
        } else if file_type.is_file() {
            "file"
        } else {
            "other"
        };
        let mut info = json!({
            "path": raw,
            "type": kind,
            "size_bytes": meta.len(),
            "modified_ms": modified_ms(&meta),
        });
        if file_type.is_file()
            && let Ok(bytes) = std::fs::read(&path)
        {
            info["lines"] = json!(String::from_utf8_lossy(&bytes).lines().count());
        }
        if file_type.is_symlink()
            && let Ok(target) = std::fs::read_link(&path)
        {
            info["target"] = json!(target.to_string_lossy());
        }
        Ok(ToolOutput {
            content: serde_json::to_string_pretty(&info).unwrap_or_else(|_| info.to_string()),
            ok: true,
        })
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
            content: carried(entries.join("\n"), ctx),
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
        let bytes = content.len();
        // The stamp check and the write are one critical section: without the path lock, two
        // concurrent writers can both pass `file_changed` against the same stamp and then
        // interleave their truncate+write. The lock is released before `note_file_seen` and the
        // checkpoint below, neither of which another writer's check depends on.
        let (existed, before, written) = {
            let _lock = lock_path(&path);
            // Creating a file needs no read; overwriting one this session has never seen does,
            // because whatever the write omits is deleted sight unseen.
            let existed = path.is_file();
            if existed && !file_seen(ctx, &path) {
                return Ok(unread_refusal(&raw));
            }
            if existed && file_changed(ctx, &path) {
                return Ok(stale_refusal(&raw));
            }
            if let Some(parent) = path.parent()
                && let Err(e) = std::fs::create_dir_all(parent)
            {
                return Ok(ToolOutput {
                    content: format!("cannot create `{}`: {e}", parent.display()),
                    ok: false,
                });
            }
            let before = if existed {
                std::fs::read(&path).ok()
            } else {
                None
            };
            let written = std::fs::write(&path, content);
            (existed, before, written)
        };
        match written {
            Ok(()) => {
                note_file_seen(ctx, &path);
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

/// The leading whitespace of a line: the indentation an edit must keep when it splices text into a
/// whitespace-tolerant match.
fn indent_of(line: &str) -> &str {
    let end = line
        .char_indices()
        .find(|(_, ch)| !ch.is_whitespace())
        .map(|(index, _)| index)
        .unwrap_or(line.len());
    &line[..end]
}

/// Re-indent `new` from the indentation the caller wrote (`from`) to the indentation the file
/// actually uses (`to`). The old path spliced `new` verbatim, so an unindented replacement inside
/// an indented block landed at column 0 and produced code that did not compile.
fn reindent(new: &str, from: &str, to: &str) -> String {
    if from == to || indent_of(new.lines().next().unwrap_or_default()) == to {
        return new.to_owned();
    }
    let mut out = String::with_capacity(new.len() + to.len());
    for piece in new.split_inclusive('\n') {
        let (line, newline) = match piece.strip_suffix('\n') {
            Some(line) => (line, "\n"),
            None => (piece, ""),
        };
        if line.is_empty() {
            out.push_str(newline);
            continue;
        }
        let body = line.strip_prefix(from).unwrap_or(line);
        out.push_str(to);
        out.push_str(body);
        out.push_str(newline);
    }
    out
}

/// The refusal an edit gets when the file changed after this session read it.
fn stale_refusal(raw: &str) -> ToolOutput {
    refused(format!(
        "`{raw}` changed on disk since this session read it; read it again with fs.read and \
         retry the edit against the current content"
    ))
}

/// Whether a file this session already saw has since been written by someone else.
fn file_changed(ctx: &ToolContext, path: &Path) -> bool {
    match (ctx.runtime.as_ref(), ctx.session.as_ref()) {
        (Some(runtime), Some(session)) => !runtime.tools.file_unchanged(session, path),
        _ => false,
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
            description: "Edit a file by replacing an exact string; an exact match that is not found is retried ignoring leading/trailing whitespace and CRLF. Set replace_all to replace every occurrence instead of requiring a unique one.".into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string"},
                    "old_string": {"type": "string"},
                    "new_string": {"type": "string"},
                    "replace_all": {
                        "type": "boolean",
                        "description": "replace all exact matches"
                    }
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
        let replace_all = arg_flag(args, "replace_all")?;
        let (path, _) = canonical_resource(&ctx.workspace_root, &raw)?;
        // The stamp check, the read that feeds the edit, and the write are one critical section:
        // a stamp re-checked only at write time would still let a concurrent writer slip between
        // the read and the write and have its change overwritten by a result computed from the
        // older bytes. The lock is released before `note_file_seen` and the checkpoint below.
        let (content, note, written) = {
            let _lock = lock_path(&path);
            // An edit changes part of a file, so the file must have been seen this session:
            // `old_string` matched against stale context is how the wrong hunk gets replaced.
            if path.is_file() && !file_seen(ctx, &path) {
                return Ok(unread_refusal(&raw));
            }
            if path.is_file() && file_changed(ctx, &path) {
                return Ok(stale_refusal(&raw));
            }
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
            let new_content = if replace_all {
                if count == 0 {
                    return Ok(refused(not_found(&content, &raw, &old_string)));
                }
                note = format!(" (replaced {count} occurrences)");
                content.replace(&old_string, &new_string)
            } else {
                match count {
                    1 => content.replacen(&old_string, &new_string, 1),
                    count if count > 1 => {
                        return Ok(ToolOutput {
                            content: format!("old_string appears {count} times, must be unique"),
                            ok: false,
                        });
                    }
                    _ => match whitespace_match(&content, &old_string) {
                        WhitespaceMatch::Unique { start, end, line } => {
                            let from = indent_of(old_string.lines().next().unwrap_or_default());
                            let to = indent_of(content[start..].lines().next().unwrap_or_default());
                            let replacement = reindent(&new_string, from, to);
                            let mut replaced = String::with_capacity(
                                content.len().saturating_add(replacement.len()),
                            );
                            replaced.push_str(&content[..start]);
                            replaced.push_str(&replacement);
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
                }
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
            let written = std::fs::write(&path, &new_content);
            (content, note, written)
        };
        match written {
            Ok(()) => {
                note_file_seen(ctx, &path);
                checkpoint(ctx, &path, "modify", Some(content.as_bytes()));
                Ok(ToolOutput {
                    content: carried(
                        format!(
                            "edited {raw}: {} -> {} lines{note}\n{}",
                            old_string.lines().count(),
                            new_string.lines().count(),
                            changed_lines(&old_string, &new_string, RESULT_CHANGED_LINES)
                        ),
                        ctx,
                    ),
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
            description: "Delete a file or a directory from the workspace. A directory that is \
                          not empty needs `recursive: true`; without it the call is refused with \
                          the number of entries it would remove. Use this instead of \
                          `shell.run rm`."
                .into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string"},
                    "recursive": {
                        "type": "boolean",
                        "description": "Required to delete a directory that is not empty; a file or an empty directory never needs it.",
                        "default": false
                    }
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
        if let Ok(meta) = std::fs::symlink_metadata(&path)
            && meta.is_dir()
        {
            return Some(ApprovalPreview::Body {
                title: format!("delete {raw}"),
                text: directory_delete_summary(&path, raw, count_entries(&path)),
            });
        }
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
        let recursive = arg_flag(args, "recursive")?;
        let (path, _) = canonical_resource(&ctx.workspace_root, &raw)?;
        match std::fs::symlink_metadata(&path) {
            Ok(meta) if meta.is_dir() => {
                return Ok(delete_directory(ctx, &path, &raw, recursive));
            }
            Ok(_) => {}
            Err(e) => return Ok(refused(format!("cannot read `{}`: {e}", path.display()))),
        }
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
                    content: carried(
                        format!("deleted {}\n--- deleted content ---\n{}", raw, content),
                        ctx,
                    ),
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

/// How many paths a directory holds at every depth, counting each subdirectory itself and never
/// following a symlink: the number a refusal quotes is the number of entries the walk would take
/// out, so it can be checked against `ls -R` before the flag is passed.
fn count_entries(path: &Path) -> usize {
    let Ok(entries) = std::fs::read_dir(path) else {
        return 0;
    };
    entries
        .filter_map(Result::ok)
        .map(|entry| {
            let child = entry.path();
            match std::fs::symlink_metadata(&child) {
                Ok(meta) if meta.is_dir() => 1 + count_entries(&child),
                _ => 1,
            }
        })
        .sum()
}

/// The top-level names a directory delete would remove, sorted, truncated to `limit`, with the
/// untruncated count so the caller can say how many were left out.
fn top_level_entries(path: &Path, limit: usize) -> (usize, Vec<String>) {
    let Ok(entries) = std::fs::read_dir(path) else {
        return (0, Vec::new());
    };
    let mut names: Vec<String> = entries
        .filter_map(Result::ok)
        .map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            if entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false) {
                format!("{name}/")
            } else {
                name
            }
        })
        .collect();
    names.sort();
    let total = names.len();
    names.truncate(limit);
    (total, names)
}

/// What a directory delete takes out: the recursive entry count, then up to five top-level names
/// (a fifth is enough to recognise the tree without spilling the whole listing into the prompt).
fn directory_delete_summary(path: &Path, raw: &str, entries: usize) -> String {
    if entries == 0 {
        return format!(
            "`{raw}` is a directory holding 0 entries; deleting it removes nothing inside"
        );
    }
    let (top_total, names) = top_level_entries(path, 5);
    let mut text =
        format!("`{raw}` is a directory holding {entries} entries; deleting it removes:");
    for name in &names {
        text.push_str(&format!("\n  {name}"));
    }
    if top_total > names.len() {
        text.push_str(&format!(
            "\n  … and {} more top-level entries",
            top_total - names.len()
        ));
    }
    text
}

/// Remove a path and everything under it. The recursion reads each entry's own metadata, so a
/// symlink is removed as a link and never walked: a link planted inside the workspace cannot turn
/// a delete into a write somewhere else.
fn remove_tree(path: &Path) -> std::io::Result<()> {
    if !std::fs::symlink_metadata(path)?.is_dir() {
        return std::fs::remove_file(path);
    }
    for entry in std::fs::read_dir(path)? {
        remove_tree(&entry?.path())?;
    }
    std::fs::remove_dir(path)
}

/// Copy a path, creating directories as they are needed. A symlink is skipped rather than followed
/// three ways at once: it would pull bytes from outside the workspace into it, a loop of links
/// would never end, and a link is not what "copy this tree" asked for. The count of skipped links
/// comes back so the result can say so instead of quietly losing them.
fn copy_tree(from: &Path, to: &Path) -> std::io::Result<usize> {
    let meta = std::fs::symlink_metadata(from)?;
    if meta.file_type().is_symlink() {
        return Ok(1);
    }
    if meta.is_dir() {
        std::fs::create_dir_all(to)?;
        let mut skipped = 0;
        for entry in std::fs::read_dir(from)? {
            let entry = entry?;
            skipped += copy_tree(&entry.path(), &to.join(entry.file_name()))?;
        }
        return Ok(skipped);
    }
    std::fs::copy(from, to)?;
    Ok(0)
}

/// Delete a directory, after refusing an unasked-for recursive delete by naming its size.
fn delete_directory(ctx: &ToolContext, path: &Path, raw: &str, recursive: bool) -> ToolOutput {
    let entries = count_entries(path);
    if entries > 0 && !recursive {
        return refused(format!(
            "{}\npass recursive=true to delete it and everything inside",
            directory_delete_summary(path, raw, entries)
        ));
    }
    match remove_tree(path) {
        Ok(()) => {
            checkpoint(ctx, path, "delete", None);
            ToolOutput {
                content: if entries == 0 {
                    format!("deleted {raw} (an empty directory)")
                } else {
                    format!("deleted {raw} and its {entries} entries")
                },
                ok: true,
            }
        }
        Err(e) => refused(format!("cannot delete `{}`: {e}", path.display())),
    }
}

/// A path relative to the workspace root. Every path reaching here went through
/// [`canonical_resource`], so the prefix always matches; rendering it relative keeps a listing
/// from telling the model where on the disk the workspace lives.
fn workspace_relative(workspace: &Path, path: &Path) -> String {
    path.strip_prefix(workspace)
        .unwrap_or(path)
        .to_string_lossy()
        .into_owned()
}

/// Where a move or copy lands: an existing directory keeps the source's own name, anything else is
/// the destination itself.
fn destination_for(from: &Path, to: &Path) -> std::path::PathBuf {
    match from.file_name() {
        Some(name) if to.is_dir() => to.join(name),
        _ => to.to_path_buf(),
    }
}

pub(crate) struct GlobFiles;

/// Which entry types `fs.glob` returns. Absent `kind` keeps the old behaviour of both.
#[derive(Clone, Copy)]
enum GlobKind {
    Any,
    File,
    Dir,
}

impl GlobKind {
    fn accepts(self, is_dir: bool) -> bool {
        match self {
            GlobKind::Any => true,
            GlobKind::File => !is_dir,
            GlobKind::Dir => is_dir,
        }
    }
}

impl Tool for GlobFiles {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "fs.glob".into(),
            description: "Find paths by name. `pattern` is a gitignore-style glob relative to \
                          `path`: `**` spans directories, a bare name matches at any depth, and a \
                          leading `!` excludes. Respects `.gitignore`; skips `.git`, `target`, \
                          `node_modules`; newest first. Use this instead of `shell.run find`, then \
                          `fs.read` the hits."
                .into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "pattern": {
                        "type": "string",
                        "description": "Glob to match, e.g. `**/*.rs` or `src/**/test_*.rs`."
                    },
                    "path": {
                        "type": "string",
                        "description": "directory under the root"
                    },
                    "max_results": {
                        "type": "integer",
                        "description": "max paths (default 200, cap 1000)"
                    },
                    "sort": {
                        "type": "string",
                        "description": "mtime or path",
                        "enum": ["mtime", "path"]
                    },
                    "kind": {
                        "type": "string",
                        "description": "file or dir",
                        "enum": ["file", "dir"]
                    },
                    "max_depth": {
                        "type": "integer",
                        "description": "depth (1 = children)"
                    }
                },
                "required": ["pattern"]
            }),
        }
    }

    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
        let resource = args
            .get("pattern")
            .and_then(Value::as_str)
            .or_else(|| args.get("path").and_then(Value::as_str))
            .unwrap_or(".");
        Ok(PermissionRequest::new(
            ActionKind::Read,
            "fs.glob",
            resource,
            SideEffect::None,
            Trust::Model,
        ))
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let pattern = arg_str(args, "pattern")?;
        if pattern.trim().is_empty() {
            return Ok(refused(
                "`pattern` is empty: name what to find, e.g. `**/*.rs`".into(),
            ));
        }
        let limit = match arg_count(args, "max_results")? {
            Some(n) => Some(n),
            None => arg_count(args, "limit")?,
        }
        .unwrap_or(GLOB_DEFAULT_RESULTS)
        .clamp(1, GLOB_HARD_RESULTS);
        let by_mtime = match args.get("sort").and_then(Value::as_str).unwrap_or("mtime") {
            "mtime" => true,
            "path" => false,
            other => {
                return Ok(refused(format!(
                    "`{other}` is not a sort order: use `mtime` (newest first) or `path`"
                )));
            }
        };
        let kind = match args.get("kind") {
            None | Some(Value::Null) => GlobKind::Any,
            Some(Value::String(kind)) => match kind.as_str() {
                "file" => GlobKind::File,
                "dir" => GlobKind::Dir,
                other => {
                    return Ok(refused(format!(
                        "`{other}` is not a kind: use `file` or `dir`"
                    )));
                }
            },
            Some(other) => {
                return Ok(refused(format!(
                    "`kind` must be `file` or `dir`, not {}",
                    match other {
                        Value::Bool(_) => "a boolean",
                        Value::Number(_) => "a number",
                        Value::Array(_) => "an array",
                        Value::Object(_) => "an object",
                        _ => "null",
                    }
                )));
            }
        };
        let max_depth = arg_count(args, "max_depth")?.map(|depth| depth.min(MAX_DEPTH));
        let raw = args.get("path").and_then(Value::as_str).unwrap_or(".");
        let (root, _) = canonical_resource(&ctx.workspace_root, raw)?;
        if !root.is_dir() {
            return Ok(refused(format!(
                "cannot search `{}`: it is not a directory",
                root.display()
            )));
        }
        // The same matcher `search.text` filters its candidates with, so a glob that finds a file
        // here finds the same one there. It is applied to each entry below rather than handed to
        // the walker, because the walker yields every directory it descends into, matched or not.
        let overrides = build_overrides(&root, &pattern)?;
        // A pattern with no positive glob (`!docs/**`) filters nothing in: without one to match
        // against, every path the pattern does not exclude is a hit.
        let positive = !pattern.trim_start().starts_with('!');
        let mut builder = WalkBuilder::new(&root);
        builder
            .max_depth(Some(max_depth.unwrap_or(MAX_DEPTH)))
            .follow_links(false)
            .hidden(false)
            .require_git(false);
        builder.filter_entry(|entry| {
            let name = entry.file_name().to_string_lossy();
            !SKIP_DIRS.contains(&name.as_ref())
        });
        let workspace = ctx
            .workspace_root
            .canonicalize()
            .unwrap_or_else(|_| ctx.workspace_root.clone());
        let mut hits: Vec<(String, Option<SystemTime>)> = Vec::new();
        let mut ceiling_hit = false;
        for entry in builder.build().flatten() {
            // The directory being searched is not a result of searching inside it.
            if entry.depth() == 0 {
                continue;
            }
            // A symlink is neither listed nor walked, so a link planted inside the workspace cannot
            // put a path outside it into a listing the model then reads or deletes.
            let Some(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_symlink() || (!file_type.is_file() && !file_type.is_dir()) {
                continue;
            }
            if !kind.accepts(file_type.is_dir()) {
                continue;
            }
            let include = match overrides.matched(entry.path(), file_type.is_dir()) {
                Match::Whitelist(_) => true,
                Match::None => !positive,
                Match::Ignore(_) => false,
            };
            if !include {
                continue;
            }
            if hits.len() >= GLOB_WALK_CEILING {
                ceiling_hit = true;
                break;
            }
            let mut rel = workspace_relative(&workspace, entry.path());
            if rel.is_empty() {
                continue;
            }
            if file_type.is_dir() {
                rel.push('/');
            }
            let mtime = entry.metadata().ok().and_then(|meta| meta.modified().ok());
            hits.push((rel, mtime));
        }
        let total = hits.len();
        if by_mtime {
            // A path with no readable mtime sorts last rather than first: unknown age is not youth.
            hits.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        } else {
            hits.sort_by(|a, b| a.0.cmp(&b.0));
        }
        let shown = total.min(limit);
        let mut lines: Vec<String> = hits.into_iter().take(shown).map(|(rel, _)| rel).collect();
        if lines.is_empty() {
            return Ok(ToolOutput {
                content: format!("no paths match `{pattern}` under `{raw}`"),
                ok: true,
            });
        }
        if ceiling_hit {
            lines.push(format!(
                "… stopped after {GLOB_WALK_CEILING} matches; narrow the pattern"
            ));
        } else if total > shown {
            lines.push(format!(
                "… {shown} of {total} matches shown; raise max_results (hard cap \
                 {GLOB_HARD_RESULTS}) or narrow the pattern"
            ));
        }
        Ok(ToolOutput {
            content: carried(lines.join("\n"), ctx),
            ok: true,
        })
    }
}

pub(crate) struct MoveEntry;

impl Tool for MoveEntry {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "fs.move".into(),
            description: "Move or rename a file or directory inside the workspace. Naming an \
                          existing directory as `to` moves the source inside it under its own \
                          name. An existing destination is refused rather than overwritten, and a \
                          cross-filesystem move is refused with the copy-then-delete route. Use \
                          this instead of `shell.run mv`."
                .into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "Source file or directory."},
                    "to": {
                        "type": "string",
                        "description": "Destination path, or an existing directory to move the source into."
                    }
                },
                "required": ["path", "to"]
            }),
        }
    }

    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
        // The write happens at `to`: naming the source let a scoped worker move
        // a file outside its file_scope, and told the operator the wrong path.
        let to = arg_str(args, "to")?;
        Ok(PermissionRequest::new(
            ActionKind::Write,
            "fs.move",
            to,
            SideEffect::LocalMutation,
            Trust::Model,
        ))
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let raw = arg_str(args, "path")?;
        let to_raw = arg_str(args, "to")?;
        let (from, from_display) = canonical_resource(&ctx.workspace_root, &raw)?;
        let (to, to_display) = canonical_resource(&ctx.workspace_root, &to_raw)?;
        if !from.exists() {
            return Ok(refused(format!(
                "cannot move `{from_display}`: it does not exist"
            )));
        }
        let destination = destination_for(&from, &to);
        if destination.starts_with(&from) {
            return Ok(refused(format!(
                "refusing to move `{from_display}` into itself: `{to_display}` is inside it"
            )));
        }
        let workspace = ctx
            .workspace_root
            .canonicalize()
            .unwrap_or_else(|_| ctx.workspace_root.clone());
        if destination.exists() {
            return Ok(refused(format!(
                "`{}` already exists; move needs a destination that does not, and will not \
                 overwrite one",
                workspace_relative(&workspace, &destination)
            )));
        }
        if let Some(parent) = destination.parent()
            && let Err(e) = std::fs::create_dir_all(parent)
        {
            return Ok(refused(format!(
                "cannot create `{}`: {e}",
                parent.display()
            )));
        }
        match std::fs::rename(&from, &destination) {
            Ok(()) => Ok(ToolOutput {
                content: format!(
                    "moved {raw} -> {}",
                    workspace_relative(&workspace, &destination)
                ),
                ok: true,
            }),
            Err(e) if e.kind() == std::io::ErrorKind::CrossesDevices => Ok(refused(format!(
                "cannot move `{from_display}` across filesystems: use fs.copy then fs.delete"
            ))),
            Err(e) => Ok(refused(format!("cannot move `{}`: {e}", from.display()))),
        }
    }
}

pub(crate) struct CopyEntry;

impl Tool for CopyEntry {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "fs.copy".into(),
            description: "Copy a file, or a directory with `recursive: true`, to another path \
                          inside the workspace. Naming an existing directory as `to` copies into \
                          it; an existing destination is refused rather than overwritten. \
                          Symlinks are skipped, never followed. Use this instead of `shell.run cp`."
                .into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "Source file or directory."},
                    "to": {
                        "type": "string",
                        "description": "Destination path, or an existing directory to copy the source into."
                    },
                    "recursive": {
                        "type": "boolean",
                        "description": "Required to copy a directory that is not empty.",
                        "default": false
                    }
                },
                "required": ["path", "to"]
            }),
        }
    }

    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
        // The write happens at `to`, not at the copied source.
        let to = arg_str(args, "to")?;
        Ok(PermissionRequest::new(
            ActionKind::Write,
            "fs.copy",
            to,
            SideEffect::LocalMutation,
            Trust::Model,
        ))
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let raw = arg_str(args, "path")?;
        let to_raw = arg_str(args, "to")?;
        let recursive = arg_flag(args, "recursive")?;
        let (from, from_display) = canonical_resource(&ctx.workspace_root, &raw)?;
        let (to, to_display) = canonical_resource(&ctx.workspace_root, &to_raw)?;
        let meta = match std::fs::symlink_metadata(&from) {
            Ok(meta) => meta,
            Err(e) => {
                return Ok(refused(format!("cannot read `{from_display}`: {e}")));
            }
        };
        let destination = destination_for(&from, &to);
        if destination.starts_with(&from) {
            return Ok(refused(format!(
                "refusing to copy `{from_display}` into itself: `{to_display}` is inside it"
            )));
        }
        let workspace = ctx
            .workspace_root
            .canonicalize()
            .unwrap_or_else(|_| ctx.workspace_root.clone());
        if destination.exists() {
            return Ok(refused(format!(
                "`{}` already exists; copy needs a destination that does not, and will not \
                 overwrite one",
                workspace_relative(&workspace, &destination)
            )));
        }
        if meta.is_dir() {
            let entries = count_entries(&from);
            if entries > 0 && !recursive {
                return Ok(refused(format!(
                    "`{raw}` is a directory holding {entries} entries; pass recursive=true to copy it and everything inside"
                )));
            }
        }
        if let Some(parent) = destination.parent()
            && let Err(e) = std::fs::create_dir_all(parent)
        {
            return Ok(refused(format!(
                "cannot create `{}`: {e}",
                parent.display()
            )));
        }
        match copy_tree(&from, &destination) {
            Ok(skipped) => {
                let mut content = format!(
                    "copied {raw} -> {}",
                    workspace_relative(&workspace, &destination)
                );
                if skipped > 0 {
                    content.push_str(&format!(" ({skipped} symlinks skipped, not followed)"));
                }
                Ok(ToolOutput { content, ok: true })
            }
            Err(e) => Ok(refused(format!("cannot copy `{}`: {e}", from.display()))),
        }
    }
}

pub(crate) struct AppendFile;

impl Tool for AppendFile {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "fs.append".into(),
            description: format!(
                "Append text to a file inside the workspace, creating the file and its parents \
                 when they are absent. One call adds up to {MAX_WRITE_BYTES} bytes and the file \
                 may grow past that across calls, which is how a long result is written in \
                 chunks. `fs.write` replaces a whole file, so use this rather than `shell.run` \
                 to add to one."
            ),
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
            "fs.append",
            path,
            SideEffect::LocalMutation,
            Trust::Model,
        ))
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let raw = arg_str(args, "path")?;
        let content = arg_str(args, "content")?;
        if content.len() > MAX_WRITE_BYTES {
            return Ok(refused(format!(
                "content is {} bytes, over the {MAX_WRITE_BYTES} byte append limit; append it in \
                 more than one call",
                content.len()
            )));
        }
        let (path, _) = canonical_resource(&ctx.workspace_root, &raw)?;
        let existed = path.is_file();
        // The checkpoint is what makes an append undoable, and it keeps at most one call's worth of
        // bytes: a file already larger than that is appended to without being read into memory.
        let before = match std::fs::metadata(&path) {
            Ok(meta) if meta.is_file() && meta.len() <= MAX_WRITE_BYTES as u64 => {
                std::fs::read(&path).ok()
            }
            _ => None,
        };
        if let Some(parent) = path.parent()
            && let Err(e) = std::fs::create_dir_all(parent)
        {
            return Ok(refused(format!(
                "cannot create `{}`: {e}",
                parent.display()
            )));
        }
        let appended = content.len();
        let written = std::fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(&path)
            .and_then(|mut file| file.write_all(content.as_bytes()));
        match written {
            Ok(()) => {
                checkpoint(
                    ctx,
                    &path,
                    if existed { "modify" } else { "create" },
                    before.as_deref(),
                );
                let total = std::fs::metadata(&path)
                    .map(|meta| meta.len())
                    .unwrap_or_default();
                Ok(ToolOutput {
                    content: format!("appended {appended} bytes to {raw} (now {total} bytes)"),
                    ok: true,
                })
            }
            Err(e) => Ok(refused(format!(
                "cannot append to `{}`: {e}",
                path.display()
            ))),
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
    fn a_whitespace_tolerant_edit_keeps_the_files_indentation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f.rs");
        std::fs::write(&path, "fn main() {\n    let value = 1;\n}\n").unwrap();
        let ctx = workspace_ctx(dir.path());
        let out = EditFile
            .run(
                &json!({"path": "f.rs", "old_string": "let value = 1;", "new_string": "let value = 2;"}),
                &ctx,
            )
            .unwrap();
        assert!(out.ok, "{}", out.content);
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "fn main() {\n    let value = 2;\n}\n",
            "the replacement keeps the indentation of the line it replaces"
        );
    }

    #[test]
    fn a_whitespace_tolerant_edit_rebases_the_callers_indentation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f.rs");
        std::fs::write(&path, "        x();\n").unwrap();
        let ctx = workspace_ctx(dir.path());
        let out = EditFile
            .run(
                &json!({"path": "f.rs", "old_string": "    x();", "new_string": "    y();"}),
                &ctx,
            )
            .unwrap();
        assert!(out.ok, "{}", out.content);
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "        y();\n",
            "the caller's four spaces become the file's eight"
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
    fn edit_replace_all_replaces_every_exact_occurrence_and_reports_the_count() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f.txt");
        std::fs::write(&path, "red green red blue red\n").unwrap();
        let ctx = workspace_ctx(dir.path());
        let out = EditFile
            .run(
                &json!({
                    "path": "f.txt",
                    "old_string": "red",
                    "new_string": "RED",
                    "replace_all": true
                }),
                &ctx,
            )
            .unwrap();
        assert!(out.ok, "{}", out.content);
        assert!(
            out.content.contains("replaced 3 occurrences"),
            "the result names how many were replaced: {}",
            out.content
        );
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "RED green RED blue RED\n"
        );
    }

    #[test]
    fn edit_replace_all_still_reports_one_occurrence_as_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f.txt");
        std::fs::write(&path, "alpha beta\n").unwrap();
        let ctx = workspace_ctx(dir.path());
        let out = EditFile
            .run(
                &json!({
                    "path": "f.txt",
                    "old_string": "beta",
                    "new_string": "BETA",
                    "replace_all": true
                }),
                &ctx,
            )
            .unwrap();
        assert!(out.ok, "{}", out.content);
        assert!(
            out.content.contains("replaced 1 occurrences"),
            "{}",
            out.content
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "alpha BETA\n");
    }

    #[test]
    fn edit_replace_all_with_no_match_fails_and_touches_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f.txt");
        std::fs::write(&path, "alpha\n").unwrap();
        let ctx = workspace_ctx(dir.path());
        let out = EditFile
            .run(
                &json!({
                    "path": "f.txt",
                    "old_string": "missing",
                    "new_string": "BETA",
                    "replace_all": true
                }),
                &ctx,
            )
            .unwrap();
        assert!(!out.ok, "{}", out.content);
        assert!(out.content.contains("not found"), "{}", out.content);
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "alpha\n",
            "a zero-match replace_all writes nothing"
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
            out.content.starts_with(
                "… cut: showing lines 3-4 of 10; continue with fs.read path=f.txt offset=5\n"
            ),
            "the cut is announced first with the exact continuation call: {}",
            out.content
        );
        assert!(
            out.content.contains("\n    3| line 3\n    4| line 4\n"),
            "the content follows the announcement: {}",
            out.content
        );
        assert!(
            !out.content.contains("line 2") && !out.content.contains("line 5"),
            "only the requested lines are returned: {}",
            out.content
        );
    }

    #[test]
    fn read_tail_returns_the_last_limit_lines_and_names_the_range() {
        let dir = tempfile::tempdir().unwrap();
        let body: String = (1..=10).map(|n| format!("line {n}\n")).collect();
        std::fs::write(dir.path().join("f.txt"), &body).unwrap();
        let ctx = workspace_ctx(dir.path());
        let out = ReadFile
            .run(&json!({"path": "f.txt", "tail": true, "limit": 3}), &ctx)
            .unwrap();
        assert!(out.ok, "{}", out.content);
        assert!(
            out.content.starts_with(
                "… cut: showing lines 8-10 of 10; earlier lines omitted (tail read)\n"
            ),
            "a tail cut names the range it returned: {}",
            out.content
        );
        assert!(
            out.content
                .contains("    8| line 8\n    9| line 9\n   10| line 10\n"),
            "the last three lines are returned: {}",
            out.content
        );
        assert!(
            !out.content.contains("line 7"),
            "lines before the tail window are not returned: {}",
            out.content
        );
    }

    #[test]
    fn read_tail_of_a_short_file_returns_all_of_it_without_a_cut_notice() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("f.txt"), "alpha\nbeta\n").unwrap();
        let ctx = workspace_ctx(dir.path());
        let out = ReadFile
            .run(&json!({"path": "f.txt", "tail": true, "limit": 10}), &ctx)
            .unwrap();
        assert!(out.ok, "{}", out.content);
        assert_eq!(out.content, "    1| alpha\n    2| beta\n");
    }

    #[test]
    fn read_refuses_tail_together_with_offset() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("f.txt"), "alpha\nbeta\n").unwrap();
        let ctx = workspace_ctx(dir.path());
        let out = ReadFile
            .run(
                &json!({"path": "f.txt", "tail": true, "offset": 1, "limit": 3}),
                &ctx,
            )
            .unwrap();
        assert!(!out.ok, "{}", out.content);
        assert!(
            out.content.contains("mutually exclusive"),
            "the refusal names the conflict: {}",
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
        assert_eq!(
            lines.len(),
            2001,
            "one announcement line plus 2000 content lines"
        );
        assert!(
            lines[0].contains("cut") && lines[0].contains("fs.read path=f.txt offset=2001"),
            "the first line says it was cut and how to continue: {}",
            lines[0]
        );
        assert!(
            lines[2000].starts_with(" 2000| "),
            "the last returned line is 2000: {}",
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

    fn write(dir: &Path, rel: &str, body: &str) {
        let path = dir.join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, body).unwrap();
    }

    /// Stamp a file's modification time, so an mtime ordering is a fact and not a race between two
    /// writes that happened in the same millisecond.
    fn touched(path: &Path, seconds: u64) {
        let file = std::fs::OpenOptions::new().write(true).open(path).unwrap();
        let time = std::time::UNIX_EPOCH + std::time::Duration::from_secs(seconds);
        file.set_times(std::fs::FileTimes::new().set_modified(time))
            .unwrap();
    }

    #[test]
    fn stat_reports_a_files_type_size_lines_and_modified_time() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("f.txt"), "alpha\nbeta\n").unwrap();
        let ctx = workspace_ctx(dir.path());
        let out = StatEntry.run(&json!({"path": "f.txt"}), &ctx).unwrap();
        assert!(out.ok, "{}", out.content);
        assert!(
            out.content.contains("\"type\": \"file\""),
            "{}",
            out.content
        );
        assert!(
            out.content.contains("\"size_bytes\": 11"),
            "the size is the byte length on disk: {}",
            out.content
        );
        assert!(
            out.content.contains("\"lines\": 2"),
            "a file reports its line count: {}",
            out.content
        );
        assert!(
            out.content.contains("\"modified_ms\": "),
            "the modification time is reported: {}",
            out.content
        );
    }

    #[test]
    fn stat_reports_a_directory_without_a_line_count() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        let ctx = workspace_ctx(dir.path());
        let out = StatEntry.run(&json!({"path": "sub"}), &ctx).unwrap();
        assert!(out.ok, "{}", out.content);
        assert!(out.content.contains("\"type\": \"dir\""), "{}", out.content);
        assert!(
            !out.content.contains("\"lines\""),
            "a directory has no lines: {}",
            out.content
        );
    }

    #[cfg(unix)]
    #[test]
    fn stat_reports_a_symlink_and_its_target_instead_of_following_it() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("real.txt"), "body\n").unwrap();
        std::os::unix::fs::symlink("real.txt", dir.path().join("link.txt")).unwrap();
        let ctx = workspace_ctx(dir.path());
        let out = StatEntry.run(&json!({"path": "link.txt"}), &ctx).unwrap();
        assert!(out.ok, "{}", out.content);
        assert!(
            out.content.contains("\"type\": \"symlink\""),
            "the link itself is described, not its target: {}",
            out.content
        );
        assert!(
            out.content.contains("\"target\": \"real.txt\""),
            "the link target is reported: {}",
            out.content
        );
        assert!(
            !out.content.contains("\"lines\""),
            "a symlink has no line count of its own: {}",
            out.content
        );
    }

    #[test]
    fn stat_reports_a_missing_path_as_a_failure() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = workspace_ctx(dir.path());
        let out = StatEntry.run(&json!({"path": "nope.txt"}), &ctx).unwrap();
        assert!(!out.ok, "{}", out.content);
        assert!(out.content.contains("cannot stat"), "{}", out.content);
    }

    #[test]
    fn stat_permission_is_a_read_of_the_named_path() {
        let req = StatEntry.permission(&json!({"path": "a.txt"})).unwrap();
        assert_eq!(req.action, ActionKind::Read);
        assert_eq!(req.verb, "fs.stat");
        assert_eq!(req.side_effect, SideEffect::None);
    }

    #[test]
    fn glob_finds_nested_files_and_skips_an_ignored_directory() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), ".gitignore", "ignored/\n");
        write(dir.path(), "src/main.rs", "fn main() {}\n");
        write(dir.path(), "src/deep/util.rs", "fn util() {}\n");
        write(dir.path(), "ignored/hidden.rs", "fn hidden() {}\n");
        write(dir.path(), "notes.md", "# notes\n");
        let ctx = workspace_ctx(dir.path());
        let out = GlobFiles
            .run(&json!({"pattern": "**/*.rs", "sort": "path"}), &ctx)
            .unwrap();
        assert!(out.ok, "{}", out.content);
        assert_eq!(
            out.content, "src/deep/util.rs\nsrc/main.rs",
            "a nested match is found and an ignored directory is not walked: {}",
            out.content
        );
        assert!(
            !out.content.contains(dir.path().to_str().unwrap()),
            "every path is relative to the workspace root: {}",
            out.content
        );
    }

    #[test]
    fn glob_returns_newest_first_by_default_and_by_name_when_asked() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "a.txt", "");
        write(dir.path(), "b.txt", "");
        touched(&dir.path().join("a.txt"), 1_000_000);
        touched(&dir.path().join("b.txt"), 2_000_000);
        let ctx = workspace_ctx(dir.path());
        let newest = GlobFiles.run(&json!({"pattern": "*.txt"}), &ctx).unwrap();
        assert_eq!(
            newest.content, "b.txt\na.txt",
            "the default order is mtime, newest first"
        );
        let by_path = GlobFiles
            .run(&json!({"pattern": "*.txt", "sort": "path"}), &ctx)
            .unwrap();
        assert_eq!(by_path.content, "a.txt\nb.txt");
    }

    #[test]
    fn glob_caps_results_and_names_the_total() {
        let dir = tempfile::tempdir().unwrap();
        for index in 0..5 {
            write(dir.path(), &format!("f{index}.txt"), "");
        }
        let ctx = workspace_ctx(dir.path());
        let out = GlobFiles
            .run(
                &json!({"pattern": "*.txt", "max_results": 2, "sort": "path"}),
                &ctx,
            )
            .unwrap();
        assert!(out.ok, "{}", out.content);
        let lines: Vec<&str> = out.content.lines().collect();
        assert_eq!(lines.len(), 3, "two hits plus the footer: {}", out.content);
        assert_eq!(lines[..2], ["f0.txt", "f1.txt"]);
        assert!(
            lines[2].contains("2 of 5"),
            "a capped listing names the total it cut from: {}",
            lines[2]
        );
        assert!(
            lines[2].contains("hard cap 1000"),
            "the footer names the ceiling it clamped to: {}",
            lines[2]
        );

        let alias_out = GlobFiles
            .run(
                &json!({"pattern": "*.txt", "limit": 2, "sort": "path"}),
                &ctx,
            )
            .unwrap();
        assert!(alias_out.ok, "{}", alias_out.content);
        assert_eq!(alias_out.content, out.content);
    }

    #[test]
    fn glob_lists_a_matching_directory_with_its_separator() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "src/main.rs", "");
        let ctx = workspace_ctx(dir.path());
        let out = GlobFiles.run(&json!({"pattern": "src"}), &ctx).unwrap();
        assert_eq!(
            out.content, "src/",
            "a directory match is marked with a trailing slash"
        );
    }

    #[test]
    fn glob_filters_by_kind_without_changing_the_default() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "src/main.rs", "");
        write(dir.path(), "notes.md", "");
        let ctx = workspace_ctx(dir.path());
        let both = GlobFiles
            .run(&json!({"pattern": "**", "sort": "path"}), &ctx)
            .unwrap();
        assert_eq!(
            both.content, "notes.md\nsrc/\nsrc/main.rs",
            "the default kind still returns files and directories"
        );
        let files = GlobFiles
            .run(
                &json!({"pattern": "**", "kind": "file", "sort": "path"}),
                &ctx,
            )
            .unwrap();
        assert_eq!(files.content, "notes.md\nsrc/main.rs");
        let dirs = GlobFiles
            .run(
                &json!({"pattern": "**", "kind": "dir", "sort": "path"}),
                &ctx,
            )
            .unwrap();
        assert_eq!(dirs.content, "src/");
    }

    #[test]
    fn glob_max_depth_stops_below_the_requested_level() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "a.txt", "");
        write(dir.path(), "sub/b.txt", "");
        write(dir.path(), "sub/deep/c.txt", "");
        let ctx = workspace_ctx(dir.path());
        let shallow = GlobFiles
            .run(
                &json!({"pattern": "**/*.txt", "max_depth": 1, "sort": "path"}),
                &ctx,
            )
            .unwrap();
        assert_eq!(shallow.content, "a.txt", "{}", shallow.content);
        let deeper = GlobFiles
            .run(
                &json!({"pattern": "**/*.txt", "max_depth": 2, "sort": "path"}),
                &ctx,
            )
            .unwrap();
        assert_eq!(
            deeper.content, "a.txt\nsub/b.txt",
            "max_depth 2 reaches one directory down: {}",
            deeper.content
        );
    }

    #[test]
    fn glob_says_so_when_nothing_matches_instead_of_failing() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "a.txt", "");
        let ctx = workspace_ctx(dir.path());
        let out = GlobFiles.run(&json!({"pattern": "**/*.rs"}), &ctx).unwrap();
        assert!(out.ok, "an empty listing is an answer, not an error");
        assert!(out.content.contains("no paths match"), "{}", out.content);
    }

    #[test]
    fn glob_rejects_a_pattern_that_is_not_a_glob() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "a.txt", "");
        let ctx = workspace_ctx(dir.path());
        let err = GlobFiles
            .run(&json!({"pattern": "src/[abc"}), &ctx)
            .unwrap_err();
        assert!(matches!(err, VikramError::ProviderRejected(_)), "{err}");
    }

    #[test]
    fn glob_does_not_follow_a_symlink_out_of_the_workspace() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("secret.rs"), "").unwrap();
        std::os::unix::fs::symlink(outside.path(), dir.path().join("link")).unwrap();
        let ctx = workspace_ctx(dir.path());
        let out = GlobFiles.run(&json!({"pattern": "**/*.rs"}), &ctx).unwrap();
        assert!(out.ok, "{}", out.content);
        assert!(
            out.content.contains("no paths match"),
            "a link is neither listed nor walked: {}",
            out.content
        );
    }

    #[test]
    fn delete_refuses_a_non_empty_directory_without_recursive_and_names_the_count() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "gone/a.txt", "");
        write(dir.path(), "gone/nested/b.txt", "");
        let ctx = workspace_ctx(dir.path());
        let out = DeleteFile.run(&json!({"path": "gone"}), &ctx).unwrap();
        assert!(!out.ok, "{}", out.content);
        assert!(
            out.content.contains("3 entries"),
            "the refusal names the number of entries it would remove: {}",
            out.content
        );
        assert!(
            out.content.contains("recursive=true"),
            "the refusal names the flag that would allow it: {}",
            out.content
        );
        assert!(
            dir.path().join("gone/nested/b.txt").exists(),
            "a refused delete removes nothing"
        );
    }

    #[test]
    fn delete_directory_preview_names_the_count_and_top_level_entries() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "gone/a.txt", "");
        write(dir.path(), "gone/b.txt", "");
        write(dir.path(), "gone/nested/c.txt", "");
        let ctx = workspace_ctx(dir.path());

        let preview = DeleteFile.preview(&call("fs.delete", json!({"path": "gone"})), &ctx);
        let Some(ApprovalPreview::Body { title, text }) = preview else {
            panic!("a directory delete gets a body preview, got {preview:?}");
        };
        assert_eq!(title, "delete gone");
        assert!(
            text.contains("4 entries"),
            "the recursive count is named: {text}"
        );
        assert!(text.contains("a.txt"), "a top-level file is named: {text}");
        assert!(
            text.contains("b.txt"),
            "a second top-level file is named: {text}"
        );
        assert!(
            text.contains("nested/"),
            "a top-level directory keeps its slash: {text}"
        );
        assert!(
            !text.contains("c.txt"),
            "a nested child is not a top-level entry: {text}"
        );

        let out = DeleteFile.run(&json!({"path": "gone"}), &ctx).unwrap();
        assert!(!out.ok, "{}", out.content);
        assert!(out.content.contains("4 entries"), "{}", out.content);
        assert!(out.content.contains("a.txt"), "{}", out.content);
        assert!(out.content.contains("nested/"), "{}", out.content);
    }

    #[test]
    fn delete_directory_preview_caps_the_top_level_names_at_five() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["a", "b", "c", "d", "e", "f", "g"] {
            write(dir.path(), &format!("gone/{name}.txt"), "");
        }
        let ctx = workspace_ctx(dir.path());
        let preview = DeleteFile.preview(&call("fs.delete", json!({"path": "gone"})), &ctx);
        let Some(ApprovalPreview::Body { text, .. }) = preview else {
            panic!("a directory delete gets a body preview");
        };
        assert!(text.contains("7 entries"), "{text}");
        assert!(text.contains("a.txt") && text.contains("e.txt"), "{text}");
        assert!(
            !text.contains("f.txt"),
            "only five names are listed: {text}"
        );
        assert!(text.contains("and 2 more top-level entries"), "{text}");
    }

    #[test]
    fn delete_removes_a_non_empty_directory_with_recursive() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "gone/a.txt", "");
        write(dir.path(), "gone/nested/b.txt", "");
        let ctx = workspace_ctx(dir.path());
        let out = DeleteFile
            .run(&json!({"path": "gone", "recursive": true}), &ctx)
            .unwrap();
        assert!(out.ok, "{}", out.content);
        assert!(!dir.path().join("gone").exists());
        assert!(
            out.content.contains("3 entries"),
            "the result says how much went: {}",
            out.content
        );
    }

    #[test]
    fn delete_removes_an_empty_directory_without_recursive() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("empty")).unwrap();
        let ctx = workspace_ctx(dir.path());
        let out = DeleteFile.run(&json!({"path": "empty"}), &ctx).unwrap();
        assert!(out.ok, "{}", out.content);
        assert!(!dir.path().join("empty").exists());
    }

    #[test]
    fn delete_removes_a_symlink_as_a_link_and_never_its_target() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("keep.txt"), "keep\n").unwrap();
        std::fs::create_dir(dir.path().join("tree")).unwrap();
        std::os::unix::fs::symlink(
            outside.path().join("keep.txt"),
            dir.path().join("tree/link.txt"),
        )
        .unwrap();
        let ctx = workspace_ctx(dir.path());
        let out = DeleteFile
            .run(&json!({"path": "tree", "recursive": true}), &ctx)
            .unwrap();
        assert!(out.ok, "{}", out.content);
        assert!(!dir.path().join("tree").exists());
        assert!(
            outside.path().join("keep.txt").exists(),
            "deleting a link must not delete what it points at"
        );
    }

    #[test]
    fn move_renames_a_file_and_reports_the_new_path() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "a.txt", "body\n");
        let ctx = workspace_ctx(dir.path());
        let out = MoveEntry
            .run(&json!({"path": "a.txt", "to": "sub/b.txt"}), &ctx)
            .unwrap();
        assert!(out.ok, "{}", out.content);
        assert_eq!(out.content, "moved a.txt -> sub/b.txt");
        assert!(!dir.path().join("a.txt").exists());
        assert_eq!(
            std::fs::read_to_string(dir.path().join("sub/b.txt")).unwrap(),
            "body\n"
        );
    }

    #[test]
    fn move_into_an_existing_directory_keeps_the_source_name() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "a.txt", "body\n");
        std::fs::create_dir(dir.path().join("dst")).unwrap();
        let ctx = workspace_ctx(dir.path());
        let out = MoveEntry
            .run(&json!({"path": "a.txt", "to": "dst"}), &ctx)
            .unwrap();
        assert!(out.ok, "{}", out.content);
        assert!(dir.path().join("dst/a.txt").is_file());
    }

    #[test]
    fn move_renames_a_directory_with_everything_in_it() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "old/inner/x.txt", "x\n");
        let ctx = workspace_ctx(dir.path());
        let out = MoveEntry
            .run(&json!({"path": "old", "to": "new"}), &ctx)
            .unwrap();
        assert!(out.ok, "{}", out.content);
        assert!(!dir.path().join("old").exists());
        assert!(dir.path().join("new/inner/x.txt").is_file());
    }

    #[test]
    fn move_refuses_a_destination_that_already_exists() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "a.txt", "a\n");
        write(dir.path(), "b.txt", "b\n");
        let ctx = workspace_ctx(dir.path());
        let out = MoveEntry
            .run(&json!({"path": "a.txt", "to": "b.txt"}), &ctx)
            .unwrap();
        assert!(!out.ok, "{}", out.content);
        assert!(out.content.contains("already exists"), "{}", out.content);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("b.txt")).unwrap(),
            "b\n",
            "an existing destination is not overwritten"
        );
    }

    #[test]
    fn copy_copies_a_file_and_creates_its_parent_directory() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "a.txt", "body\n");
        let ctx = workspace_ctx(dir.path());
        let out = CopyEntry
            .run(&json!({"path": "a.txt", "to": "backup/a.txt"}), &ctx)
            .unwrap();
        assert!(out.ok, "{}", out.content);
        assert_eq!(out.content, "copied a.txt -> backup/a.txt");
        assert_eq!(
            std::fs::read_to_string(dir.path().join("backup/a.txt")).unwrap(),
            "body\n"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("a.txt")).unwrap(),
            "body\n",
            "a copy leaves the source in place"
        );
    }

    #[test]
    fn copy_needs_recursive_for_a_directory_and_names_the_count() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "tree/a.txt", "");
        write(dir.path(), "tree/nested/b.txt", "");
        let ctx = workspace_ctx(dir.path());
        let out = CopyEntry
            .run(&json!({"path": "tree", "to": "copy"}), &ctx)
            .unwrap();
        assert!(!out.ok, "{}", out.content);
        assert!(
            out.content.contains("3 entries"),
            "the refusal names the number of entries it would copy: {}",
            out.content
        );
        assert!(out.content.contains("recursive=true"), "{}", out.content);
        assert!(!dir.path().join("copy").exists());
    }

    #[test]
    fn copy_with_recursive_copies_the_tree_and_leaves_the_source() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "tree/a.txt", "a\n");
        write(dir.path(), "tree/nested/b.txt", "b\n");
        let ctx = workspace_ctx(dir.path());
        let out = CopyEntry
            .run(
                &json!({"path": "tree", "to": "copy", "recursive": true}),
                &ctx,
            )
            .unwrap();
        assert!(out.ok, "{}", out.content);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("copy/nested/b.txt")).unwrap(),
            "b\n"
        );
        assert!(
            dir.path().join("tree/a.txt").is_file(),
            "a copy leaves the source in place"
        );
    }

    #[test]
    fn copy_skips_a_symlink_instead_of_following_it() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("secret.txt"), "secret\n").unwrap();
        write(dir.path(), "tree/a.txt", "a\n");
        std::os::unix::fs::symlink(
            outside.path().join("secret.txt"),
            dir.path().join("tree/link.txt"),
        )
        .unwrap();
        let ctx = workspace_ctx(dir.path());
        let out = CopyEntry
            .run(
                &json!({"path": "tree", "to": "copy", "recursive": true}),
                &ctx,
            )
            .unwrap();
        assert!(out.ok, "{}", out.content);
        assert!(!dir.path().join("copy/link.txt").exists());
        assert!(
            out.content.contains("1 symlinks skipped"),
            "the result says what it left out: {}",
            out.content
        );
    }

    #[test]
    fn copy_refuses_to_copy_a_directory_into_itself() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "tree/a.txt", "");
        let ctx = workspace_ctx(dir.path());
        let out = CopyEntry
            .run(
                &json!({"path": "tree", "to": "tree/inner", "recursive": true}),
                &ctx,
            )
            .unwrap();
        assert!(!out.ok, "{}", out.content);
        assert!(out.content.contains("into itself"), "{}", out.content);
    }

    #[test]
    fn append_creates_a_file_then_grows_it() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = workspace_ctx(dir.path());
        let first = AppendFile
            .run(&json!({"path": "logs/run.log", "content": "one\n"}), &ctx)
            .unwrap();
        assert!(first.ok, "{}", first.content);
        assert_eq!(
            first.content,
            "appended 4 bytes to logs/run.log (now 4 bytes)"
        );
        let second = AppendFile
            .run(&json!({"path": "logs/run.log", "content": "two\n"}), &ctx)
            .unwrap();
        assert!(second.ok, "{}", second.content);
        assert_eq!(
            second.content,
            "appended 4 bytes to logs/run.log (now 8 bytes)"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("logs/run.log")).unwrap(),
            "one\ntwo\n",
            "append adds to what was there instead of replacing it"
        );
    }

    #[test]
    fn append_refuses_a_chunk_over_the_write_limit() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = workspace_ctx(dir.path());
        let huge = "x".repeat(MAX_WRITE_BYTES + 1);
        let out = AppendFile
            .run(&json!({"path": "big.txt", "content": huge}), &ctx)
            .unwrap();
        assert!(!out.ok, "{}", out.content);
        assert!(!dir.path().join("big.txt").exists());
    }

    #[test]
    fn the_new_fs_tools_refuse_paths_outside_the_workspace() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "a.txt", "");
        let ctx = workspace_ctx(dir.path());
        let denied = |out: Result<ToolOutput, VikramError>| {
            matches!(out.unwrap_err(), VikramError::PolicyDenied { .. })
        };
        assert!(denied(
            GlobFiles.run(&json!({"pattern": "**/*.rs", "path": "../"}), &ctx)
        ));
        assert!(denied(
            MoveEntry.run(&json!({"path": "../a.txt", "to": "b.txt"}), &ctx)
        ));
        assert!(denied(
            MoveEntry.run(&json!({"path": "a.txt", "to": "../b.txt"}), &ctx)
        ));
        assert!(denied(
            CopyEntry.run(&json!({"path": "../a.txt", "to": "b.txt"}), &ctx)
        ));
        assert!(denied(
            CopyEntry.run(&json!({"path": "a.txt", "to": "../b.txt"}), &ctx)
        ));
        assert!(denied(
            AppendFile.run(&json!({"path": "../a.txt", "content": "x"}), &ctx)
        ));
        assert!(denied(
            DeleteFile.run(&json!({"path": "../a.txt", "recursive": true}), &ctx)
        ));
        assert!(
            dir.path().join("a.txt").exists(),
            "a denied call touched nothing"
        );
    }

    /// `VIKRAM_HOME` is process-global, so a test that points the home at a temporary directory
    /// holds the shared guard for its whole body.
    fn isolated_home(dir: &std::path::Path) -> std::sync::MutexGuard<'static, ()> {
        let guard = crate::config::lock_security_env();
        unsafe { std::env::set_var("VIKRAM_HOME", dir.join("home")) };
        guard
    }

    /// A context that carries a live session, so the read-before-edit ledger has somewhere to
    /// keep its memory: `runtime` for the registry, `session` for the key.
    async fn session_ctx(
        dir: &tempfile::TempDir,
    ) -> (
        crate::runtime::RuntimeHandle,
        ToolContext,
        vikram_contracts::SessionId,
    ) {
        let config = crate::config::Config {
            model: "test-model".into(),
            workspace_root: Some(dir.path().to_path_buf()),
            ..crate::config::Config::default()
        };
        let runtime = crate::runtime::Runtime::start(config)
            .await
            .expect("a runtime with no provider still boots");
        let handle = runtime.handle();
        let session = handle.snapshot().sessions[0].id.clone();
        let ctx = ToolContext {
            workspace_root: dir.path().to_path_buf(),
            runtime: Some(std::sync::Arc::clone(&handle.inner)),
            session: Some(session.clone()),
            ..ToolContext::default()
        };
        (handle, ctx, session)
    }

    #[tokio::test]
    // The home guard must outlive the boot, same as the runtime's own session tests.
    #[allow(clippy::await_holding_lock)]
    async fn an_edit_of_a_file_the_session_never_read_is_refused_until_it_reads() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let (_handle, ctx, _session) = session_ctx(&dir).await;
        std::fs::write(dir.path().join("f.txt"), "alpha\nbeta\n").unwrap();

        let refused = EditFile
            .run(
                &json!({"path": "f.txt", "old_string": "beta", "new_string": "BETA"}),
                &ctx,
            )
            .unwrap();
        assert!(!refused.ok, "{}", refused.content);
        assert!(
            refused.content.contains("fs.read"),
            "the refusal names the read that fixes it: {}",
            refused.content
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("f.txt")).unwrap(),
            "alpha\nbeta\n",
            "a refused edit touches nothing"
        );

        ReadFile.run(&json!({"path": "f.txt"}), &ctx).unwrap();
        let edited = EditFile
            .run(
                &json!({"path": "f.txt", "old_string": "beta", "new_string": "BETA"}),
                &ctx,
            )
            .unwrap();
        assert!(edited.ok, "{}", edited.content);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("f.txt")).unwrap(),
            "alpha\nBETA\n"
        );
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn an_edit_against_a_file_changed_since_the_read_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let (_handle, ctx, _session) = session_ctx(&dir).await;
        let path = dir.path().join("f.txt");
        std::fs::write(&path, "alpha\nbeta\n").unwrap();
        ReadFile.run(&json!({"path": "f.txt"}), &ctx).unwrap();

        // A shell, a worker, or the operator rewrites the file between the read and the edit.
        std::fs::write(&path, "alpha\nbeta changed elsewhere\n").unwrap();
        let refused = EditFile
            .run(
                &json!({"path": "f.txt", "old_string": "beta", "new_string": "BETA"}),
                &ctx,
            )
            .unwrap();
        assert!(!refused.ok, "{}", refused.content);
        assert!(
            refused.content.contains("changed on disk"),
            "the refusal says why the edit is unsafe: {}",
            refused.content
        );
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "alpha\nbeta changed elsewhere\n",
            "the newer content is not clobbered"
        );
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn write_creates_freely_but_overwriting_an_unseen_file_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let (_handle, ctx, _session) = session_ctx(&dir).await;
        std::fs::write(dir.path().join("old.txt"), "old\n").unwrap();

        let refused = WriteFile
            .run(&json!({"path": "old.txt", "content": "new\n"}), &ctx)
            .unwrap();
        assert!(!refused.ok, "{}", refused.content);
        assert!(refused.content.contains("fs.read"), "{}", refused.content);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("old.txt")).unwrap(),
            "old\n"
        );

        // A file that does not exist yet is a create, not an overwrite: no read is owed.
        let created = WriteFile
            .run(&json!({"path": "new.txt", "content": "one\n"}), &ctx)
            .unwrap();
        assert!(created.ok, "{}", created.content);

        // The session wrote this file itself, so it cannot unknow what it holds: the
        // overwrite is not blind and needs no read.
        let rewritten = WriteFile
            .run(&json!({"path": "new.txt", "content": "two\n"}), &ctx)
            .unwrap();
        assert!(rewritten.ok, "{}", rewritten.content);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("new.txt")).unwrap(),
            "two\n"
        );

        // Once read, the pre-existing file overwrites cleanly too.
        ReadFile.run(&json!({"path": "old.txt"}), &ctx).unwrap();
        let overwritten = WriteFile
            .run(&json!({"path": "old.txt", "content": "new\n"}), &ctx)
            .unwrap();
        assert!(overwritten.ok, "{}", overwritten.content);
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn one_sessions_reads_do_not_excuse_another_sessions_edit() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let (_handle, ctx, _session) = session_ctx(&dir).await;
        std::fs::write(dir.path().join("f.txt"), "alpha\n").unwrap();

        ReadFile.run(&json!({"path": "f.txt"}), &ctx).unwrap();

        // Same runtime, same file, a different session id: the ledger is keyed by session,
        // so the second caller still owes its own read.
        let stranger = ToolContext {
            session: Some(vikram_contracts::SessionId::generate()),
            ..ctx.clone()
        };
        let refused = EditFile
            .run(
                &json!({"path": "f.txt", "old_string": "alpha", "new_string": "omega"}),
                &stranger,
            )
            .unwrap();
        assert!(!refused.ok, "{}", refused.content);
    }

    /// Two sessions that read the same seed hold the same stamp. Released together, both
    /// writes would pass the stale check against that stamp if the check and the write were
    /// not one critical section — the loser would then truncate over the winner's bytes (or
    /// interleave with them). With the per-path lock the second writer re-checks against the
    /// winner's content and is refused as stale, so exactly one write lands, whole.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn two_concurrent_writes_with_the_same_stamp_exactly_one_wins() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let (_handle, ctx, _session) = session_ctx(&dir).await;
        let path = dir.path().join("f.txt");
        std::fs::write(&path, "seed\n").unwrap();

        let other = ToolContext {
            session: Some(vikram_contracts::SessionId::generate()),
            ..ctx.clone()
        };
        ReadFile.run(&json!({"path": "f.txt"}), &ctx).unwrap();
        ReadFile.run(&json!({"path": "f.txt"}), &other).unwrap();

        // Different lengths from the seed and from each other, so the winner's stamp differs
        // from the seed stamp by length alone — no reliance on mtime granularity.
        let bodies = ["a".repeat(1000), "b".repeat(2000)];
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        let results: Vec<(String, ToolOutput)> = std::thread::scope(|scope| {
            let handles: Vec<_> = bodies
                .iter()
                .zip([&ctx, &other])
                .map(|(body, ctx)| {
                    let barrier = std::sync::Arc::clone(&barrier);
                    scope.spawn(move || {
                        barrier.wait();
                        let out = WriteFile
                            .run(&json!({"path": "f.txt", "content": body}), ctx)
                            .unwrap();
                        (body.clone(), out)
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|handle| handle.join().unwrap())
                .collect()
        });

        let winners: Vec<&(String, ToolOutput)> =
            results.iter().filter(|(_, out)| out.ok).collect();
        assert_eq!(
            winners.len(),
            1,
            "exactly one of the two concurrent writes succeeds: {results:?}"
        );
        let losers: Vec<&(String, ToolOutput)> =
            results.iter().filter(|(_, out)| !out.ok).collect();
        assert_eq!(losers.len(), 1, "the other write is refused: {results:?}");
        assert!(
            losers[0].1.content.contains("changed on disk"),
            "the loser is refused as stale, not torn or overwritten: {}",
            losers[0].1.content
        );
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            winners[0].0,
            "the file holds the winner's whole bytes, not an interleave of the two"
        );
    }
}
