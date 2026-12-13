//! `fs.patch` — apply a unified diff exactly, or write nothing at all.
//!
//! `fs.edit` replaces one exact string in one file. A change that spans several files is that call
//! repeated, with every intermediate state visible on disk and no way to undo a half-applied set.
//! This tool is the multi-file form: it parses a unified diff, checks every hunk against the file
//! as it is, and writes only when every file applied cleanly.
//!
//! Zero fuzz is the point. A context line that does not match is a failed patch, never a guess:
//! a guessed offset writes code the patch author never saw, and the file it lands in looks fine.

use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use vikram_contracts::{ActionKind, PermissionRequest, SideEffect, Trust, VikramError};

use crate::tools::*;

/// Largest file this tool puts on disk in one call. `fs.rs`'s write cap is private to that module,
/// so the same limit is restated here rather than letting a patch be the one unbounded write.
const MAX_WRITE_BYTES: usize = 4 * 1024 * 1024;

/// Bytes of per-file report echoed back before the tail is cut and counted.
const ECHO_BYTES: usize = 4000;

/// One body line of a hunk, with the newline state the diff declared for it.
struct BodyLine {
    kind: LineKind,
    text: String,
    /// The diff said `\ No newline at end of file` after this line.
    no_newline: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LineKind {
    Context,
    Remove,
    Add,
}

struct Hunk {
    /// The `@@` line verbatim, so an error quotes what the patch actually said.
    header: String,
    /// 1-based line of that header in the patch text, for "where" in a failure.
    patch_line: usize,
    old_start: usize,
    old_len: usize,
    body: Vec<BodyLine>,
}

struct FilePatch {
    /// The path as the diff spelled it, stripped of `a/`/`b/`, used in every message.
    raw: String,
    /// `--- /dev/null`: the file is being created.
    create: bool,
    /// `+++ /dev/null`: the file is being removed.
    delete: bool,
    hunks: Vec<Hunk>,
}

/// A target whose path resolved and whose current bytes were read.
struct Target {
    file: FilePatch,
    path: PathBuf,
    before: Option<Vec<u8>>,
}

/// What applying one file does, decided in memory before anything is written.
enum Change {
    Write(String),
    Remove,
}

struct Applied {
    raw: String,
    path: PathBuf,
    hunks: usize,
    added: usize,
    removed: usize,
    create: bool,
    delete: bool,
    change: Change,
    before: Option<Vec<u8>>,
}

/// A line without its terminator. `\r\n` is a terminator, not content: a patch written on one
/// platform must still apply to a file checked out on the other, and the file's own bytes are what
/// get written back.
fn strip_eol(line: &str) -> &str {
    let line = line.strip_suffix('\n').unwrap_or(line);
    line.strip_suffix('\r').unwrap_or(line)
}

/// The terminator `line` carries, empty when the line ends the file without one.
fn terminator(line: &str) -> &'static str {
    if line.ends_with("\r\n") {
        "\r\n"
    } else if line.ends_with('\n') {
        "\n"
    } else {
        ""
    }
}

/// The line ending the patch itself uses. Only a created file needs it: every other file supplies
/// its own, and git writes one diff with one ending.
fn patch_eol(patch: &str) -> &'static str {
    match patch.find('\n') {
        Some(index) if patch[..index].ends_with('\r') => "\r\n",
        _ => "\n",
    }
}

/// The path on a `---`/`+++` line: drop a leading `a/` or `b/`, and any tab-separated timestamp.
fn header_path(line: &str) -> &str {
    let path = line.split('\t').next().unwrap_or(line).trim_end();
    path.strip_prefix("a/")
        .or_else(|| path.strip_prefix("b/"))
        .unwrap_or(path)
}

/// The longest prefix of `text` that fits `max` bytes and does not split a character.
fn clip(text: &str, max: usize) -> &str {
    if text.len() <= max {
        return text;
    }
    let mut cut = max;
    while cut > 0 && !text.is_char_boundary(cut) {
        cut -= 1;
    }
    &text[..cut]
}

/// `-l` or `-l,s` from a hunk header. A bare start means one line.
fn parse_range(text: &str) -> Option<(usize, usize)> {
    let (start, len) = match text.split_once(',') {
        Some((start, len)) => (start, Some(len)),
        None => (text, None),
    };
    let start = start.parse().ok()?;
    let len = match len {
        Some(len) => len.parse().ok()?,
        None => 1,
    };
    Some((start, len))
}

fn parse_hunk_header(
    header: &str,
    patch_line: usize,
) -> Result<(usize, usize, usize, usize), VikramError> {
    let bad = || {
        VikramError::ToolInput(format!(
            "patch line {patch_line}: `{}` is not a hunk header `@@ -l,s +l,s @@`",
            clip(header, 120)
        ))
    };
    let body = header.strip_prefix("@@").ok_or_else(bad)?;
    let end = body.find("@@").ok_or_else(bad)?;
    let mut ranges = body[..end].split_whitespace();
    let old = ranges.next().ok_or_else(bad)?;
    let new = ranges.next().ok_or_else(bad)?;
    let (old_start, old_len) = old
        .strip_prefix('-')
        .and_then(parse_range)
        .ok_or_else(bad)?;
    let (new_start, new_len) = new
        .strip_prefix('+')
        .and_then(parse_range)
        .ok_or_else(bad)?;
    Ok((old_start, old_len, new_start, new_len))
}

/// One hunk, read from its header line to the last line its counts claim. The counts are trusted
/// before the line prefixes are: a removal of a line that itself starts with `--` is spelled
/// `--- `, which is exactly a file header, and only the count can tell the two apart.
fn parse_hunk(lines: &[&str], at: usize) -> Result<(Hunk, usize), VikramError> {
    let header = lines[at].to_owned();
    let patch_line = at + 1;
    let (old_start, old_len, _, new_len) = parse_hunk_header(&header, patch_line)?;
    let mut index = at + 1;
    let (mut old_left, mut new_left) = (old_len, new_len);
    let mut body: Vec<BodyLine> = Vec::new();
    while old_left > 0 || new_left > 0 {
        let Some(raw) = lines.get(index) else {
            return Err(VikramError::ToolInput(format!(
                "patch line {patch_line}: hunk `{header}` runs out of lines before its \
                 {old_len} old / {new_len} new lines are all present"
            )));
        };
        // The marker can sit between the removal and the addition it describes, so it is handled
        // in place rather than only after the hunk.
        if raw.starts_with('\\') {
            let Some(last) = body.last_mut() else {
                return Err(VikramError::ToolInput(format!(
                    "patch line {}: `\\ No newline at end of file` is not attached to a line of \
                     hunk `{header}`",
                    index + 1
                )));
            };
            last.no_newline = true;
            index += 1;
            continue;
        }
        let kind = match raw.as_bytes().first().copied() {
            Some(b' ') => LineKind::Context,
            Some(b'-') => LineKind::Remove,
            Some(b'+') => LineKind::Add,
            // A bare empty line is an empty context line; some generators write those.
            None => LineKind::Context,
            Some(_) => {
                return Err(VikramError::ToolInput(format!(
                    "patch line {}: `{}` is not a hunk line (each starts with a space, `-` or `+`)",
                    index + 1,
                    clip(raw, 80)
                )));
            }
        };
        let text = match raw.as_bytes().first() {
            Some(b' ') | Some(b'-') | Some(b'+') => &raw[1..],
            _ => "",
        };
        match kind {
            LineKind::Context => {
                old_left = old_left.checked_sub(1).ok_or_else(|| {
                    VikramError::ToolInput(format!(
                        "patch line {}: hunk `{header}` has more old lines than its header declares",
                        index + 1
                    ))
                })?;
                new_left = new_left.checked_sub(1).ok_or_else(|| {
                    VikramError::ToolInput(format!(
                        "patch line {}: hunk `{header}` has more new lines than its header declares",
                        index + 1
                    ))
                })?;
            }
            LineKind::Remove => {
                old_left = old_left.checked_sub(1).ok_or_else(|| {
                    VikramError::ToolInput(format!(
                        "patch line {}: hunk `{header}` has more removals than its header declares",
                        index + 1
                    ))
                })?;
            }
            LineKind::Add => {
                new_left = new_left.checked_sub(1).ok_or_else(|| {
                    VikramError::ToolInput(format!(
                        "patch line {}: hunk `{header}` has more additions than its header declares",
                        index + 1
                    ))
                })?;
            }
        }
        body.push(BodyLine {
            kind,
            text: text.to_owned(),
            no_newline: false,
        });
        index += 1;
    }
    // The marker follows the last counted line and describes that line, whichever side it is on.
    if let Some(next) = lines.get(index)
        && next.starts_with('\\')
        && let Some(last) = body.last_mut()
    {
        last.no_newline = true;
        index += 1;
    }
    Ok((
        Hunk {
            header,
            patch_line,
            old_start,
            old_len,
            body,
        },
        index,
    ))
}

/// Every file section of a diff, in the order the patch names them.
fn parse_patch(text: &str) -> Result<Vec<FilePatch>, VikramError> {
    let lines: Vec<&str> = text.split('\n').map(strip_eol).collect();
    let mut files: Vec<FilePatch> = Vec::new();
    let mut index = 0;
    while index < lines.len() {
        let line = lines[index];
        if line.starts_with("rename from")
            || line.starts_with("rename to")
            || line.starts_with("similarity index")
        {
            return Err(VikramError::ToolInput(format!(
                "patch line {}: renames are not applied; express the change as a delete plus a \
                 create so both paths are visible",
                index + 1
            )));
        }
        if !line.starts_with("--- ") {
            // Everything before the first `---` is email or `git diff` header noise.
            index += 1;
            continue;
        }
        let header_line = index + 1;
        let old = header_path(&line[4..]);
        let Some(plus) = lines.get(index + 1).filter(|next| next.starts_with("+++ ")) else {
            return Err(VikramError::ToolInput(format!(
                "patch line {header_line}: `--- {old}` has no following `+++ ` line"
            )));
        };
        let new = header_path(&plus[4..]);
        index += 2;
        let mut hunks = Vec::new();
        while index < lines.len() {
            let line = lines[index];
            if line.starts_with("@@") {
                let (hunk, next) = parse_hunk(&lines, index)?;
                hunks.push(hunk);
                index = next;
            } else if line.starts_with("--- ") || line.starts_with("diff --git") {
                break;
            } else if line.trim().is_empty() {
                index += 1;
            } else {
                return Err(VikramError::ToolInput(format!(
                    "patch line {}: `{}` is outside a hunk",
                    index + 1,
                    clip(line, 80)
                )));
            }
        }
        let create = old == "/dev/null";
        let delete = new == "/dev/null";
        if create && delete {
            return Err(VikramError::ToolInput(format!(
                "patch line {header_line}: both sides of the diff are `/dev/null`"
            )));
        }
        if !create && !delete && old != new {
            return Err(VikramError::ToolInput(format!(
                "patch line {header_line}: `--- {old}` and `+++ {new}` name different files; \
                 renames are not applied"
            )));
        }
        let raw = if delete { old } else { new };
        if raw.is_empty() || raw == "/dev/null" {
            return Err(VikramError::ToolInput(format!(
                "patch line {header_line}: the diff does not name a file"
            )));
        }
        if hunks.is_empty() {
            return Err(VikramError::ToolInput(format!(
                "patch line {header_line}: `{raw}` has a `---`/`+++` header but no hunks"
            )));
        }
        files.push(FilePatch {
            raw: raw.to_owned(),
            create,
            delete,
            hunks,
        });
    }
    Ok(files)
}

/// The first target the diff names, for the policy line. It never fails: a malformed patch must
/// reach `run` to be told so, not be denied on a path this guess could not find.
/// The scoped policy verdict for one file this patch would write. `None` means
/// there is no live runtime to ask (a direct tool call) or the write is allowed.
fn write_refused_by_policy(path: &Path, ctx: &ToolContext) -> Option<String> {
    let runtime = ctx.runtime.as_ref()?;
    let session = ctx.session.as_ref().and_then(|id| runtime.session(id));
    let scope = session
        .as_ref()
        .map(|session| session.capability_scope())
        .unwrap_or_default();
    let depth = session.as_ref().map(|session| session.depth()).unwrap_or(0);
    let request = PermissionRequest::new(
        ActionKind::Write,
        "fs.write",
        path.to_string_lossy().into_owned(),
        SideEffect::LocalMutation,
        Trust::Model,
    );
    match runtime.judge_scoped(&request, &scope, depth) {
        vikram_contracts::Decision::Allow => None,
        vikram_contracts::Decision::Deny { reason } => Some(reason),
        vikram_contracts::Decision::RequireApproval { reason, .. } => Some(format!(
            "{reason} (fs.patch cannot ask for each file; apply it as fs.write)"
        )),
    }
}

fn first_path(patch: &str) -> String {
    let mut old: Option<&str> = None;
    for line in patch.split('\n') {
        if let Some(rest) = line.strip_prefix("+++ ") {
            let path = header_path(rest);
            if path != "/dev/null" && !path.is_empty() {
                return path.to_owned();
            }
            if let Some(old) = old.filter(|path| *path != "/dev/null" && !path.is_empty()) {
                return old.to_owned();
            }
        } else if let Some(rest) = line.strip_prefix("--- ") {
            old = Some(header_path(rest));
        }
    }
    old.map(str::to_owned).unwrap_or_else(|| "patch".to_owned())
}

/// The first line of the file the diff disagrees with, said in full: which hunk, which patch line,
/// which file line, and both texts, so the diff can be corrected without re-running to find out.
fn mismatch(hunk: &Hunk, line: usize, expected: &str, found: &str) -> String {
    let mut message = format!(
        "hunk at patch line {} (`{}`) does not match line {line} of the file: expected `{}`, \
         found `{}`",
        hunk.patch_line,
        clip(&hunk.header, 120),
        clip(expected, 120),
        clip(found, 120)
    );
    if strip_eol(expected).trim_end() == strip_eol(found).trim_end() {
        message.push_str("; the lines differ only in trailing whitespace");
    }
    message
}

/// Apply every hunk of one file to its text, verifying each line it claims to know. Returns the
/// new text plus the counts the report echoes.
fn apply_hunks(
    content: Option<&str>,
    hunks: &[Hunk],
    default_eol: &str,
) -> Result<(String, usize, usize), String> {
    let content = content.unwrap_or("");
    let lines: Vec<&str> = if content.is_empty() {
        Vec::new()
    } else {
        content.split_inclusive('\n').collect()
    };
    let file_eol = lines
        .iter()
        .map(|line| terminator(line))
        .find(|eol| !eol.is_empty())
        .unwrap_or(default_eol);
    let mut out: Vec<String> = Vec::new();
    let mut cursor = 0usize;
    let (mut added, mut removed) = (0usize, 0usize);
    for hunk in hunks {
        // A hunk with no old lines is an insertion *before* `old_start`, not a replacement of it.
        let start = if hunk.old_len == 0 {
            hunk.old_start
        } else {
            hunk.old_start.saturating_sub(1)
        };
        if start < cursor {
            return Err(format!(
                "hunk at patch line {} (`{}`) starts at line {} but the previous hunk already \
                 reached line {}",
                hunk.patch_line,
                clip(&hunk.header, 120),
                start + 1,
                cursor + 1
            ));
        }
        if start > lines.len() {
            return Err(format!(
                "hunk at patch line {} (`{}`) starts at line {} but the file has {} lines",
                hunk.patch_line,
                clip(&hunk.header, 120),
                start + 1,
                lines.len()
            ));
        }
        out.extend(lines[cursor..start].iter().map(|line| (*line).to_owned()));
        let mut at = start;
        for body in &hunk.body {
            match body.kind {
                LineKind::Add => {
                    if body.no_newline {
                        out.push(body.text.clone());
                    } else {
                        out.push(format!("{}{file_eol}", body.text));
                    }
                    added += 1;
                }
                LineKind::Context | LineKind::Remove => {
                    let Some(actual) = lines.get(at) else {
                        return Err(format!(
                            "hunk at patch line {} (`{}`) expects `{}` after the last line of the \
                             file ({} lines)",
                            hunk.patch_line,
                            clip(&hunk.header, 120),
                            clip(&body.text, 120),
                            lines.len()
                        ));
                    };
                    if strip_eol(actual) != body.text {
                        return Err(mismatch(hunk, at + 1, &body.text, strip_eol(actual)));
                    }
                    if body.no_newline != terminator(actual).is_empty() {
                        return Err(format!(
                            "hunk at patch line {} (`{}`): line {} of the file {}, but the diff \
                             says {}",
                            hunk.patch_line,
                            clip(&hunk.header, 120),
                            at + 1,
                            if terminator(actual).is_empty() {
                                "ends without a newline"
                            } else {
                                "ends with a newline"
                            },
                            if body.no_newline {
                                "it is the last line, with no newline"
                            } else {
                                "it is not the last line"
                            }
                        ));
                    }
                    if body.kind == LineKind::Remove {
                        removed += 1;
                    } else {
                        out.push((*actual).to_owned());
                    }
                    at += 1;
                }
            }
        }
        cursor = at;
    }
    out.extend(lines[cursor..].iter().map(|line| (*line).to_owned()));
    // Only the file's last line may lack a terminator. `\ No newline at end of file`
    // on a context line describes the old file; when additions follow it, the new
    // file's copy of that line does end with a newline, and pushing the old bytes
    // verbatim would glue the next added line onto it (`beta` + `gamma` → `betagamma`).
    let unterminated = out.len().saturating_sub(1);
    for line in out.iter_mut().take(unterminated) {
        if !line.ends_with('\n') {
            line.push_str(file_eol);
        }
    }
    Ok((out.concat(), added, removed))
}

/// Decide one file's new state, refusing anything that would not apply cleanly.
fn plan(target: &Target, default_eol: &str) -> Result<Applied, String> {
    let before =
        match &target.before {
            Some(bytes) => Some(std::str::from_utf8(bytes).map_err(|_| {
                "the file is not valid UTF-8; `fs.patch` applies text only".to_owned()
            })?),
            None => None,
        };
    if target.file.create && before.is_some() {
        return Err(
            "a `--- /dev/null` hunk would create a file that already exists; patch it in place or \
             delete it first"
                .to_owned(),
        );
    }
    if !target.file.create && before.is_none() {
        return Err(
            "the file does not exist; a new file needs `--- /dev/null` so the create is explicit"
                .to_owned(),
        );
    }
    let (text, added, removed) = apply_hunks(before, &target.file.hunks, default_eol)?;
    if target.file.delete && !text.is_empty() {
        return Err(format!(
            "the deletion hunks leave {} of the file behind; a `+++ /dev/null` patch must remove \
             every line",
            pluralise(text.lines().count(), "line")
        ));
    }
    let change = if target.file.delete {
        Change::Remove
    } else {
        if text.len() > MAX_WRITE_BYTES {
            return Err(format!(
                "the result is {} bytes, over the {MAX_WRITE_BYTES} byte write limit",
                text.len()
            ));
        }
        Change::Write(text)
    };
    Ok(Applied {
        raw: target.file.raw.clone(),
        path: target.path.clone(),
        hunks: target.file.hunks.len(),
        added,
        removed,
        create: target.file.create,
        delete: target.file.delete,
        change,
        before: target.before.clone(),
    })
}

fn pluralise(count: usize, noun: &str) -> String {
    if count == 1 {
        format!("{count} {noun}")
    } else {
        format!("{count} {noun}s")
    }
}

/// Write through a sibling temp file and a rename, so a reader never sees half a patch and a crash
/// leaves either the whole old file or the whole new one.
fn write_atomic(path: &Path, text: &str) -> std::io::Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    let mut temp = path.as_os_str().to_owned();
    temp.push(".vikram-tmp");
    let temp = PathBuf::from(temp);
    std::fs::write(&temp, text)?;
    if let Err(error) = std::fs::rename(&temp, path) {
        let _ = std::fs::remove_file(&temp);
        return Err(error);
    }
    Ok(())
}

/// The report: one line per file, then what the whole patch did.
fn report(applied: &[Applied], dry_run: bool) -> String {
    let mut lines: Vec<String> = applied
        .iter()
        .map(|file| {
            format!(
                "{}: {} hunk(s), +{}/-{}",
                file.raw, file.hunks, file.added, file.removed
            )
        })
        .collect();
    let added: usize = applied.iter().map(|file| file.added).sum();
    let removed: usize = applied.iter().map(|file| file.removed).sum();
    let created = applied.iter().filter(|file| file.create).count();
    let deleted = applied.iter().filter(|file| file.delete).count();
    let mut summary = format!(
        "{}: {added} added, {removed} removed",
        pluralise(applied.len(), "file")
    );
    if created > 0 {
        summary.push_str(&format!(", {created} created"));
    }
    if deleted > 0 {
        summary.push_str(&format!(", {deleted} deleted"));
    }
    if dry_run {
        summary.push_str(" — nothing written");
    }
    lines.push(summary);
    lines.join("\n")
}

/// The report, cut at [`ECHO_BYTES`] with the cut counted rather than hidden.
fn echoed(text: String) -> String {
    if text.len() <= ECHO_BYTES {
        return text;
    }
    let mut cut = ECHO_BYTES;
    while cut > 0 && !text.is_char_boundary(cut) {
        cut -= 1;
    }
    format!("{}\n… [report clipped at {ECHO_BYTES} bytes]", &text[..cut])
}

/// Whether `session` has seen `path`; a call outside a session has no ledger and no guard.
fn file_seen(ctx: &ToolContext, path: &Path) -> bool {
    match (ctx.runtime.as_ref(), ctx.session.as_ref()) {
        (Some(runtime), Some(session)) => runtime.tools.file_seen(session, path),
        _ => true,
    }
}

/// Record that this session has now seen `path`: a patch it applied itself is content it knows.
fn note_file_seen(ctx: &ToolContext, path: &Path) {
    if let (Some(runtime), Some(session)) = (ctx.runtime.as_ref(), ctx.session.as_ref()) {
        runtime.tools.note_file_seen(session, path);
    }
}

fn checkpoint(ctx: &ToolContext, applied: &Applied) {
    let (Some(runtime), Some(session)) = (ctx.runtime.as_ref(), ctx.session.as_ref()) else {
        return;
    };
    let operation = if applied.delete {
        "delete"
    } else if applied.create {
        "create"
    } else {
        "modify"
    };
    let _ = runtime.workspace.record_file_change(
        session,
        None,
        &applied.path,
        operation,
        applied.before.as_deref(),
    );
}

/// The refusal a file this session has not read gets, naming the read that fixes it.
fn unread_refusal(raw: &str) -> String {
    format!(
        "`{raw}` exists but this session has not read it; call fs.read on it first (a bounded \
         region is enough) so the change is not made against content you have not seen"
    )
}

fn refused(content: String) -> ToolOutput {
    ToolOutput { content, ok: false }
}

pub(crate) struct PatchFiles;

impl Tool for PatchFiles {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "fs.patch".into(),
            description: "Apply a unified diff across one or more files, exactly: every hunk must match, and no file is written unless all of them do.".into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "patch": {"type": "string"},
                    "dry_run": {"type": "boolean"}
                },
                "required": ["patch"]
            }),
        }
    }

    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
        let patch = args
            .get("patch")
            .and_then(Value::as_str)
            .unwrap_or_default();
        Ok(PermissionRequest::new(
            ActionKind::Write,
            "fs.patch",
            first_path(patch),
            SideEffect::LocalMutation,
            Trust::Model,
        ))
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let patch = arg_str(args, "patch")?;
        let dry_run = match args.get("dry_run") {
            None | Some(Value::Null) => false,
            Some(Value::Bool(flag)) => *flag,
            Some(_) => {
                return Err(VikramError::ToolInput(
                    "`dry_run` must be a boolean".to_owned(),
                ));
            }
        };
        let files = parse_patch(&patch)?;
        if files.is_empty() {
            return Err(VikramError::ToolInput(
                "the patch has no `---`/`+++` file sections to apply".to_owned(),
            ));
        }

        // Resolve every target's path, then take their locks (in sorted order, see
        // `lock_paths`) before reading any of them: the bytes a hunk is verified against in
        // `plan` and the bytes `write_atomic` later replaces must be the same bytes, or a
        // concurrent `fs.write`/`fs.edit` lands between the check and the rename and is
        // overwritten by a patch computed from older content (the shared `.vikram-tmp` sibling
        // would collide, too). The guards live until this `run` returns, refusals included.
        let mut paths: Vec<PathBuf> = Vec::with_capacity(files.len());
        for file in &files {
            let (path, _) = canonical_resource(&ctx.workspace_root, &file.raw)?;
            paths.push(path);
        }
        let _locks = lock_paths(&paths);

        // Read every target next: a patch that names a file it may not reach is
        // refused whole, so nothing is written for the files that came before it.
        let mut targets: Vec<Target> = Vec::with_capacity(files.len());
        for (file, path) in files.into_iter().zip(paths) {
            let before = match std::fs::read(&path) {
                Ok(bytes) => Some(bytes),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                Err(error) => {
                    return Ok(refused(format!(
                        "cannot read `{}`: {error}",
                        path.display()
                    )));
                }
            };
            targets.push(Target { file, path, before });
        }

        // `permission()` names the first `+++` path because a policy request has one
        // resource. A multi-file patch has many writes, so each resolved target is
        // judged under the same scoped policy before anything is written: a worker
        // cannot slip a second file past its file scope by putting an allowed file
        // first, and an operator rule protecting one path applies to it.
        if !dry_run {
            for target in &targets {
                if let Some(reason) = write_refused_by_policy(&target.path, ctx) {
                    return Ok(refused(format!(
                        "`{}` was refused by policy: {reason}",
                        target.path.display()
                    )));
                }
            }
        }

        let unseen: Vec<String> = targets
            .iter()
            .filter(|target| target.before.is_some() && !file_seen(ctx, &target.path))
            .map(|target| unread_refusal(&target.file.raw))
            .collect();
        if !unseen.is_empty() {
            return Ok(refused(unseen.join("\n")));
        }

        let eol = patch_eol(&patch);
        let mut applied: Vec<Applied> = Vec::with_capacity(targets.len());
        let mut errors: Vec<String> = Vec::new();
        for target in &targets {
            match plan(target, eol) {
                Ok(file) => applied.push(file),
                Err(error) => errors.push(format!("{}: {error}", target.file.raw)),
            }
        }
        if !errors.is_empty() {
            return Ok(refused(format!(
                "patch not applied, nothing written ({} of {} failed):\n{}",
                errors.len(),
                targets.len(),
                errors.join("\n")
            )));
        }

        if dry_run {
            return Ok(ToolOutput {
                content: echoed(format!("dry run: {}", report(&applied, true))),
                ok: true,
            });
        }

        let mut written = 0usize;
        for file in &applied {
            let result = match &file.change {
                Change::Write(text) => write_atomic(&file.path, text),
                Change::Remove => std::fs::remove_file(&file.path),
            };
            match result {
                Ok(()) => {
                    note_file_seen(ctx, &file.path);
                    checkpoint(ctx, file);
                    written += 1;
                }
                Err(error) => {
                    return Ok(refused(format!(
                        "wrote {written} of {} file(s), then `{}` failed: {error}. The patch is \
                         partially applied: the files before it are already on disk.",
                        applied.len(),
                        file.raw
                    )));
                }
            }
        }

        Ok(ToolOutput {
            content: echoed(report(&applied, false)),
            ok: true,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx(dir: &Path) -> ToolContext {
        ToolContext {
            workspace_root: dir.to_path_buf(),
            ..ToolContext::default()
        }
    }

    fn apply(dir: &Path, patch: &str) -> ToolOutput {
        PatchFiles
            .run(&json!({"patch": patch}), &ctx(dir))
            .expect("a well-formed patch is not an input error")
    }

    fn read(dir: &Path, name: &str) -> String {
        std::fs::read_to_string(dir.join(name)).unwrap()
    }

    #[test]
    fn a_single_hunk_replaces_the_line_it_names() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("f.txt"), "alpha\nbeta\ngamma\n").unwrap();
        let out = apply(
            dir.path(),
            "--- a/f.txt\n+++ b/f.txt\n@@ -1,3 +1,3 @@\n alpha\n-beta\n+BETA\n gamma\n",
        );

        assert!(out.ok, "{}", out.content);
        assert_eq!(read(dir.path(), "f.txt"), "alpha\nBETA\ngamma\n");
        assert!(
            out.content.contains("f.txt: 1 hunk(s), +1/-1"),
            "{}",
            out.content
        );
        assert!(
            out.content.contains("1 file: 1 added, 1 removed"),
            "{}",
            out.content
        );
        assert!(
            !dir.path().join("f.txt.vikram-tmp").exists(),
            "the temp file must not survive the rename"
        );
    }

    #[test]
    fn two_hunks_in_one_file_apply_in_order() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("f.txt"), "1\n2\n3\n4\n5\n6\n7\n8\n9\n").unwrap();
        let out = apply(
            dir.path(),
            "--- a/f.txt\n+++ b/f.txt\n\
             @@ -1,3 +1,3 @@\n 1\n-2\n+two\n 3\n\
             @@ -7,3 +7,4 @@\n 7\n 8\n+between\n 9\n",
        );

        assert!(out.ok, "{}", out.content);
        assert_eq!(
            read(dir.path(), "f.txt"),
            "1\ntwo\n3\n4\n5\n6\n7\n8\nbetween\n9\n"
        );
        assert!(
            out.content.contains("f.txt: 2 hunk(s), +2/-1"),
            "{}",
            out.content
        );
    }

    #[test]
    fn two_files_are_applied_together() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "one\n").unwrap();
        std::fs::write(dir.path().join("b.txt"), "two\n").unwrap();
        let out = apply(
            dir.path(),
            "--- a/a.txt\n+++ b/a.txt\n@@ -1,1 +1,1 @@\n-one\n+ONE\n\
             --- a/b.txt\n+++ b/b.txt\n@@ -1,1 +1,1 @@\n-two\n+TWO\n",
        );

        assert!(out.ok, "{}", out.content);
        assert_eq!(read(dir.path(), "a.txt"), "ONE\n");
        assert_eq!(read(dir.path(), "b.txt"), "TWO\n");
        assert!(
            out.content.contains("2 files: 2 added, 2 removed"),
            "{}",
            out.content
        );
    }

    #[test]
    fn a_bad_hunk_in_one_file_writes_nothing_anywhere() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "one\n").unwrap();
        std::fs::write(dir.path().join("b.txt"), "two\n").unwrap();
        let out = apply(
            dir.path(),
            "--- a/a.txt\n+++ b/a.txt\n@@ -1,1 +1,1 @@\n-one\n+ONE\n\
             --- a/b.txt\n+++ b/b.txt\n@@ -1,1 +1,1 @@\n-WRONG\n+TWO\n",
        );

        assert!(!out.ok, "{}", out.content);
        assert_eq!(
            read(dir.path(), "a.txt"),
            "one\n",
            "a failed patch must not leave the first file changed"
        );
        assert_eq!(read(dir.path(), "b.txt"), "two\n");
        assert!(out.content.contains("nothing written"), "{}", out.content);
        assert!(
            out.content.contains("b.txt: hunk at patch line 8"),
            "{}",
            out.content
        );
        assert!(
            out.content.contains("line 1 of the file"),
            "{}",
            out.content
        );
        assert!(out.content.contains("expected `WRONG`"), "{}", out.content);
        assert!(out.content.contains("found `two`"), "{}", out.content);
    }

    #[test]
    fn a_path_outside_the_workspace_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        // The repo's escape contract is `PolicyDenied` — fs.edit and fs.delete assert the same —
        // so a patch reachable outside the root is a policy answer, not a malformed argument.
        let err = PatchFiles
            .run(
                &json!({"patch": "--- a/../x.txt\n+++ b/../x.txt\n@@ -1,1 +1,1 @@\n-a\n+b\n"}),
                &ctx(dir.path()),
            )
            .unwrap_err();
        assert!(matches!(err, VikramError::PolicyDenied { .. }), "{err:?}");
        assert!(!dir.path().parent().unwrap().join("x.txt").exists());

        let err = PatchFiles
            .run(
                &json!({"patch": "--- a//etc/passwd\n+++ b//etc/passwd\n@@ -1,1 +1,1 @@\n-a\n+b\n"}),
                &ctx(dir.path()),
            )
            .unwrap_err();
        assert!(matches!(err, VikramError::PolicyDenied { .. }), "{err:?}");
    }

    #[test]
    fn a_dry_run_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("f.txt"), "alpha\n").unwrap();
        let out = PatchFiles
            .run(
                &json!({
                    "patch": "--- a/f.txt\n+++ b/f.txt\n@@ -1,1 +1,1 @@\n-alpha\n+ALPHA\n",
                    "dry_run": true
                }),
                &ctx(dir.path()),
            )
            .unwrap();

        assert!(out.ok, "{}", out.content);
        assert_eq!(read(dir.path(), "f.txt"), "alpha\n");
        assert!(out.content.starts_with("dry run: "), "{}", out.content);
        assert!(out.content.contains("nothing written"), "{}", out.content);
    }

    #[test]
    fn a_crlf_file_keeps_its_line_endings() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("f.txt"), "a\r\nb\r\nc\r\n").unwrap();
        let out = apply(
            dir.path(),
            "--- a/f.txt\n+++ b/f.txt\n@@ -1,3 +1,4 @@\n a\n-b\n+B\n+extra\n c\n",
        );

        assert!(out.ok, "{}", out.content);
        assert_eq!(read(dir.path(), "f.txt"), "a\r\nB\r\nextra\r\nc\r\n");
    }

    #[test]
    fn a_new_file_is_created_with_its_parents() {
        let dir = tempfile::tempdir().unwrap();
        let out = apply(
            dir.path(),
            "--- /dev/null\n+++ b/new/dir/n.txt\n@@ -0,0 +1,2 @@\n+one\n+two\n",
        );

        assert!(out.ok, "{}", out.content);
        assert_eq!(read(dir.path(), "new/dir/n.txt"), "one\ntwo\n");
        assert!(
            out.content.contains("new/dir/n.txt: 1 hunk(s), +2/-0"),
            "{}",
            out.content
        );
        assert!(out.content.contains("1 created"), "{}", out.content);
    }

    #[test]
    fn a_deletion_removes_the_file() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("gone.txt"), "x\ny\n").unwrap();
        let out = apply(
            dir.path(),
            "--- a/gone.txt\n+++ /dev/null\n@@ -1,2 +0,0 @@\n-x\n-y\n",
        );

        assert!(out.ok, "{}", out.content);
        assert!(!dir.path().join("gone.txt").exists());
        assert!(
            out.content.contains("gone.txt: 1 hunk(s), +0/-2"),
            "{}",
            out.content
        );
        assert!(out.content.contains("1 deleted"), "{}", out.content);
    }

    #[test]
    fn appending_after_a_missing_trailing_newline_does_not_glue_lines() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("f.txt"), "alpha\nbeta").unwrap();
        // The `\ No newline` marker describes the old file's last line; the new
        // file's copy of `beta` is followed by `gamma`, so it must be terminated.
        let out = apply(
            dir.path(),
            "--- a/f.txt\n+++ b/f.txt\n@@ -1,2 +1,3 @@\n alpha\n beta\n\\ No newline at end of file\n+gamma\n",
        );

        assert!(out.ok, "{}", out.content);
        assert_eq!(read(dir.path(), "f.txt"), "alpha\nbeta\ngamma\n");
    }

    #[test]
    fn a_missing_trailing_newline_survives() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("f.txt"), "alpha\nbeta").unwrap();
        let out = apply(
            dir.path(),
            "--- a/f.txt\n+++ b/f.txt\n@@ -1,2 +1,2 @@\n alpha\n-beta\n\\ No newline at end of file\n+BETA\n\\ No newline at end of file\n",
        );

        assert!(out.ok, "{}", out.content);
        assert_eq!(read(dir.path(), "f.txt"), "alpha\nBETA");
    }
}
