use ignore::WalkBuilder;
use ignore::overrides::{Override, OverrideBuilder};
use regex::{Regex, RegexBuilder};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use vikram_contracts::{ActionKind, PermissionRequest, SideEffect, Trust, VikramError};

use crate::tools::*;

/// Safety nets, not search policy: the walker already respects ignore rules.
const MAX_FILE_BYTES: u64 = 1_000_000;
pub(crate) const MAX_DEPTH: usize = 64;
const DEFAULT_MAX_RESULTS: usize = 100;
const HARD_MAX_RESULTS: usize = 500;
const BINARY_PROBE_BYTES: usize = 8_192;
/// Directories a walk never descends into even when no ignore file mentions them.
pub(crate) const SKIP_DIRS: [&str; 3] = [".git", "target", "node_modules"];

pub(crate) struct SearchText;

impl Tool for SearchText {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "search.text".into(),
            description:
                "Search files for text (ripgrep-style); respects .gitignore, skips binary files."
                    .into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "query": {"type": "string", "description": "Text, or a regex with `is_regex`."},
                    "is_regex": {"type": "boolean", "description": "Treat `query` as a regex."},
                    "case_sensitive": {"type": "boolean", "description": "Match case."},
                    "glob": {"type": "string", "description": "Only files matching this glob."},
                    "context_lines": {"type": "integer", "description": "Context lines around each match."},
                    "max_results": {"type": "integer", "description": "Max matches (hard cap 500)."},
                    "offset": {"type": "integer", "description": "Matches to skip (default 0)."},
                    "files_only": {"type": "boolean", "description": "path and count"},
                    "path": {"type": "string", "description": "File or directory to search."}
                },
                "required": ["query"]
            }),
        }
    }

    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
        let query = arg_str(args, "query")?;
        Ok(PermissionRequest::new(
            ActionKind::Read,
            "search.text",
            query,
            SideEffect::None,
            Trust::Model,
        ))
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let query = arg_str(args, "query")?;
        let pattern = build_pattern(
            &query,
            flag(args, "is_regex", false),
            flag(args, "case_sensitive", true),
        )?;
        let context_lines = args
            .get("context_lines")
            .and_then(Value::as_u64)
            .unwrap_or(0) as usize;
        let max_results = args
            .get("max_results")
            .and_then(Value::as_u64)
            .unwrap_or(DEFAULT_MAX_RESULTS as u64)
            .clamp(1, HARD_MAX_RESULTS as u64) as usize;
        let offset = args.get("offset").and_then(Value::as_u64).unwrap_or(0) as usize;
        let raw = args.get("path").and_then(Value::as_str).unwrap_or(".");
        let (root, _) = canonical_resource(&ctx.workspace_root, raw)?;
        let overrides = match args.get("glob").and_then(Value::as_str) {
            Some(glob) if !glob.is_empty() => Some(build_overrides(&root, glob)?),
            _ => None,
        };
        let (files, overflow) = gather(
            &root,
            &ctx.workspace_root,
            &pattern,
            overrides,
            offset.saturating_add(max_results),
        );
        let collected: usize = files.iter().map(|file| file.hits.len()).sum();
        let total = collected.saturating_add(overflow);
        let files = page(files, offset, max_results);
        let shown: usize = files.iter().map(|file| file.hits.len()).sum();
        let content = if flag(args, "files_only", false) {
            render_files_only(&files, overflow, &query, offset, total, shown)
        } else {
            render(
                &files,
                overflow,
                &query,
                context_lines,
                offset,
                total,
                shown,
            )
        };
        Ok(ToolOutput {
            content: carried(content, ctx),
            ok: true,
        })
    }
}

fn flag(args: &Value, key: &str, default: bool) -> bool {
    args.get(key).and_then(Value::as_bool).unwrap_or(default)
}

fn build_pattern(query: &str, is_regex: bool, case_sensitive: bool) -> Result<Regex, VikramError> {
    let pattern = if is_regex {
        query.to_owned()
    } else {
        regex::escape(query)
    };
    RegexBuilder::new(&pattern)
        .case_insensitive(!case_sensitive)
        .build()
        .map_err(|err| VikramError::ProviderRejected(format!("invalid regex `{query}`: {err}")))
}

pub(crate) fn build_overrides(root: &Path, glob: &str) -> Result<Override, VikramError> {
    let mut builder = OverrideBuilder::new(root);
    builder
        .add(glob)
        .map_err(|err| VikramError::ProviderRejected(format!("invalid glob `{glob}`: {err}")))?;
    builder
        .build()
        .map_err(|err| VikramError::ProviderRejected(format!("invalid glob `{glob}`: {err}")))
}

struct FileHits {
    rel: String,
    text: String,
    /// `(line number, 1-based column)`, one entry per matching line.
    hits: Vec<(usize, usize)>,
}

fn gather(
    root: &Path,
    workspace: &Path,
    pattern: &Regex,
    overrides: Option<Override>,
    max_results: usize,
) -> (Vec<FileHits>, usize) {
    let mut builder = WalkBuilder::new(root);
    builder
        .max_depth(Some(MAX_DEPTH))
        .follow_links(false)
        .hidden(false)
        .require_git(false);
    // `filter_entry` prunes the directory itself, so `target` is never descended into.
    builder.filter_entry(|entry| {
        let name = entry.file_name().to_string_lossy();
        !SKIP_DIRS.contains(&name.as_ref())
    });
    if let Some(overrides) = overrides {
        builder.overrides(overrides);
    }
    let mut files: Vec<FileHits> = Vec::new();
    let mut total = 0usize;
    let mut overflow = 0usize;
    for entry in builder.build().flatten() {
        // A symlink entry is neither walked nor read: a link planted inside the workspace cannot
        // smuggle a read outside the root the caller confined.
        let Some(file_type) = entry.file_type() else {
            continue;
        };
        if !file_type.is_file() {
            continue;
        }
        let Ok(meta) = entry.metadata() else { continue };
        if meta.len() > MAX_FILE_BYTES {
            continue;
        }
        let Ok(bytes) = std::fs::read(entry.path()) else {
            continue;
        };
        if is_binary(&bytes) {
            continue;
        }
        let text = String::from_utf8_lossy(&bytes).into_owned();
        let mut hits = Vec::new();
        for (idx, line) in text.lines().enumerate() {
            let Some(found) = pattern.find(line) else {
                continue;
            };
            if total + hits.len() >= max_results {
                overflow += 1;
                continue;
            }
            hits.push((idx + 1, line[..found.start()].chars().count() + 1));
        }
        if hits.is_empty() {
            continue;
        }
        total += hits.len();
        files.push(FileHits {
            rel: relative(workspace, root, entry.path()),
            text,
            hits,
        });
    }
    files.sort_by(|a, b| a.rel.cmp(&b.rel));
    (files, overflow)
}

fn is_binary(bytes: &[u8]) -> bool {
    bytes[..bytes.len().min(BINARY_PROBE_BYTES)].contains(&0)
}

/// A path relative to the workspace root, never absolute.
fn relative(workspace: &Path, root: &Path, path: &Path) -> String {
    if let Ok(rel) = path.strip_prefix(workspace)
        && !rel.as_os_str().is_empty()
    {
        return rel.to_string_lossy().into_owned();
    }
    let tail = path
        .strip_prefix(root)
        .map(Path::to_path_buf)
        .unwrap_or_else(|_| path.file_name().map(PathBuf::from).unwrap_or_default());
    if let Ok(prefix) = root.strip_prefix(workspace)
        && !prefix.as_os_str().is_empty()
    {
        return prefix.join(tail).to_string_lossy().into_owned();
    }
    if tail.as_os_str().is_empty() {
        return path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
    }
    tail.to_string_lossy().into_owned()
}

/// The requested page of the collected hits. `offset` skips matches across file boundaries; files
/// left with no hits on this page are dropped, so the renderer never prints an empty file header.
fn page(files: Vec<FileHits>, offset: usize, max: usize) -> Vec<FileHits> {
    let mut skip = offset;
    let mut left = max;
    let mut out = Vec::new();
    for file in files {
        if left == 0 {
            break;
        }
        let mut hits = Vec::new();
        for hit in file.hits {
            if skip > 0 {
                skip -= 1;
                continue;
            }
            if left == 0 {
                break;
            }
            hits.push(hit);
            left -= 1;
        }
        if !hits.is_empty() {
            out.push(FileHits {
                rel: file.rel,
                text: file.text,
                hits,
            });
        }
    }
    out
}

/// The explicit continuation footer. A page cut by the 500-match ceiling or by an offset names the
/// span it shows and the offset that returns the next one, so a model never has to guess how much
/// of the result it is missing.
fn pagination_footer(offset: usize, shown: usize, total: usize) -> String {
    let first = offset + 1;
    let last = offset + shown;
    format!("… showing matches {first}-{last} of {total}; continue with offset={last}")
}

/// Push the footer that matches the page that was actually built. With no offset the legacy
/// `max_results` cut keeps its old wording (and its `more matches` count); an offset, or the hard
/// ceiling itself, uses the paging footer because a larger `max_results` cannot recover those.
fn push_footer(out: &mut Vec<String>, offset: usize, shown: usize, total: usize, overflow: usize) {
    if total == 0 || shown == 0 {
        return;
    }
    if offset > 0 {
        out.push(pagination_footer(offset, shown, total));
    } else if total > HARD_MAX_RESULTS {
        out.push(format!(
            "{} ({overflow} more matches; narrow the query or raise max_results)",
            pagination_footer(offset, shown, total)
        ));
    } else if overflow > 0 {
        out.push(format!(
            "… {overflow} more matches; narrow the query or raise max_results"
        ));
    }
}

/// One line per file that matched: its path and how many matches it holds. The same capped hit
/// list `render` uses feeds it, so the 500-match ceiling and its overflow footer are unchanged.
fn render_files_only(
    files: &[FileHits],
    overflow: usize,
    query: &str,
    offset: usize,
    total: usize,
    shown: usize,
) -> String {
    if files.is_empty() {
        return empty_page(query, offset, total);
    }
    let mut out: Vec<String> = files
        .iter()
        .map(|file| format!("{}: {}", file.rel, file.hits.len()))
        .collect();
    push_footer(&mut out, offset, shown, total, overflow);
    out.join("\n")
}

fn render(
    files: &[FileHits],
    overflow: usize,
    query: &str,
    context_lines: usize,
    offset: usize,
    total: usize,
    shown: usize,
) -> String {
    let mut out: Vec<String> = Vec::new();
    for file in files {
        let lines: Vec<&str> = file.text.lines().collect();
        let mut last_end = 0usize;
        for (line_no, _) in &file.hits {
            let start = line_no.saturating_sub(context_lines).max(1);
            let end = (line_no + context_lines).min(lines.len());
            if context_lines > 0 && !out.is_empty() && (last_end == 0 || start > last_end + 1) {
                out.push("--".to_owned());
            }
            for n in start.max(last_end + 1)..=end {
                let text = lines[n - 1];
                match file.hits.iter().find(|(hit, _)| *hit == n) {
                    Some((_, col)) => out.push(format!("{}:{n}:{col}: {text}", file.rel)),
                    None => out.push(format!("{}-{n}-{text}", file.rel)),
                }
            }
            last_end = end;
        }
    }
    if out.is_empty() {
        return empty_page(query, offset, total);
    }
    push_footer(&mut out, offset, shown, total, overflow);
    out.join("\n")
}

fn empty_page(query: &str, offset: usize, total: usize) -> String {
    if offset > 0 {
        format!("no matches for `{query}` at offset {offset} (of {total})")
    } else {
        format!("no matches for `{query}`")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn workspace_ctx(dir: &Path) -> ToolContext {
        ToolContext {
            workspace_root: dir.to_path_buf(),
            ..ToolContext::default()
        }
    }

    fn write(dir: &Path, rel: &str, body: &str) {
        let path = dir.join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, body).unwrap();
    }

    fn search(dir: &Path, args: Value) -> String {
        let ctx = workspace_ctx(dir);
        let out = SearchText.run(&args, &ctx).unwrap();
        assert!(out.ok, "{}", out.content);
        out.content
    }

    #[test]
    fn search_files_only_lists_one_line_per_file_with_its_match_count() {
        let workspace = tempfile::tempdir().unwrap();
        write(workspace.path(), "a.txt", "needle\nhay\nneedle\n");
        write(workspace.path(), "b.txt", "needle\n");
        let content = search(
            workspace.path(),
            json!({"query": "needle", "files_only": true}),
        );
        assert_eq!(content, "a.txt: 2\nb.txt: 1");
    }

    #[test]
    fn search_files_only_keeps_the_match_cap_and_its_footer() {
        let workspace = tempfile::tempdir().unwrap();
        write(workspace.path(), "a.txt", "needle\n");
        write(workspace.path(), "b.txt", "needle\n");
        write(workspace.path(), "c.txt", "needle\n");
        let content = search(
            workspace.path(),
            json!({"query": "needle", "files_only": true, "max_results": 2}),
        );
        let lines: Vec<&str> = content.lines().collect();
        assert_eq!(lines.len(), 3, "two files plus the footer: {content}");
        assert!(
            lines[2].contains("1 more matches"),
            "the remaining match is counted: {content}"
        );
        assert!(
            lines[..2].iter().all(|line| line.ends_with(": 1")),
            "each listed file names its kept match count: {content}"
        );
    }

    #[test]
    fn search_reports_literal_matches_with_a_relative_path_line_and_column() {
        let workspace = tempfile::tempdir().unwrap();
        write(
            workspace.path(),
            "src/lib.rs",
            "fn a() {}\nfn needle() {}\n",
        );
        let content = search(workspace.path(), json!({"query": "needle"}));
        assert_eq!(content, "src/lib.rs:2:4: fn needle() {}");
        assert!(
            !content.contains(workspace.path().to_str().unwrap()),
            "{content}"
        );
    }

    #[test]
    fn search_is_case_sensitive_by_default_and_loose_when_asked() {
        let workspace = tempfile::tempdir().unwrap();
        write(workspace.path(), "a.txt", "Needle\n");
        let strict = search(workspace.path(), json!({"query": "needle"}));
        assert!(strict.contains("no matches"), "{strict}");
        let loose = search(
            workspace.path(),
            json!({"query": "needle", "case_sensitive": false}),
        );
        assert_eq!(loose, "a.txt:1:1: Needle");
    }

    #[test]
    fn search_treats_the_query_as_a_literal_unless_is_regex_is_set() {
        let workspace = tempfile::tempdir().unwrap();
        write(workspace.path(), "a.txt", "fn alpha()\naxb\n");
        let literal = search(workspace.path(), json!({"query": "a.b"}));
        assert!(literal.contains("no matches"), "{literal}");
        let regex = search(workspace.path(), json!({"query": "a.b", "is_regex": true}));
        assert_eq!(regex, "a.txt:2:1: axb");
    }

    #[test]
    fn search_rejects_an_invalid_regex() {
        let workspace = tempfile::tempdir().unwrap();
        write(workspace.path(), "a.txt", "needle\n");
        let ctx = workspace_ctx(workspace.path());
        let err = SearchText
            .run(&json!({"query": "a(", "is_regex": true}), &ctx)
            .unwrap_err();
        assert!(matches!(err, VikramError::ProviderRejected(_)), "{err}");
    }

    #[test]
    fn search_glob_filter_excludes_files_that_do_not_match() {
        let workspace = tempfile::tempdir().unwrap();
        write(workspace.path(), "src/main.rs", "needle\n");
        write(workspace.path(), "notes.txt", "needle\n");
        let content = search(
            workspace.path(),
            json!({"query": "needle", "glob": "**/*.rs"}),
        );
        assert_eq!(content, "src/main.rs:1:1: needle");
    }

    #[test]
    fn search_respects_gitignore() {
        let workspace = tempfile::tempdir().unwrap();
        write(workspace.path(), ".gitignore", "secret.txt\n");
        write(workspace.path(), "secret.txt", "needle\n");
        write(workspace.path(), "public.txt", "needle\n");
        let content = search(workspace.path(), json!({"query": "needle"}));
        assert_eq!(content, "public.txt:1:1: needle");
    }

    #[test]
    fn search_always_skips_vcs_and_build_directories() {
        let workspace = tempfile::tempdir().unwrap();
        write(workspace.path(), ".git/config", "needle\n");
        write(workspace.path(), "target/debug/x.txt", "needle\n");
        write(workspace.path(), "node_modules/pkg/a.js", "needle\n");
        write(workspace.path(), "keep.txt", "needle\n");
        let content = search(workspace.path(), json!({"query": "needle"}));
        assert_eq!(content, "keep.txt:1:1: needle");
    }

    #[test]
    fn search_renders_context_lines_around_each_match() {
        let workspace = tempfile::tempdir().unwrap();
        write(workspace.path(), "a.txt", "one\ntwo\nneedle\nfour\nfive\n");
        let content = search(
            workspace.path(),
            json!({"query": "needle", "context_lines": 1}),
        );
        assert_eq!(content, "a.txt-2-two\na.txt:3:1: needle\na.txt-4-four");
    }

    #[test]
    fn search_separates_disjoint_context_groups() {
        let workspace = tempfile::tempdir().unwrap();
        write(workspace.path(), "a.txt", "needle\nx\nx\nx\nneedle\n");
        let content = search(
            workspace.path(),
            json!({"query": "needle", "context_lines": 1}),
        );
        assert_eq!(
            content,
            "a.txt:1:1: needle\na.txt-2-x\n--\na.txt-4-x\na.txt:5:1: needle"
        );
    }

    #[test]
    fn search_caps_results_and_reports_the_remainder() {
        let workspace = tempfile::tempdir().unwrap();
        let body: String = (0..5).map(|i| format!("needle {i}\n")).collect();
        write(workspace.path(), "a.txt", &body);
        let content = search(
            workspace.path(),
            json!({"query": "needle", "max_results": 2}),
        );
        assert_eq!(
            content,
            "a.txt:1:1: needle 0\na.txt:2:1: needle 1\n… 3 more matches; narrow the query or raise max_results"
        );
    }

    #[test]
    fn search_pages_with_offset_without_overlapping_matches() {
        let workspace = tempfile::tempdir().unwrap();
        let body: String = (0..5).map(|i| format!("needle {i}\n")).collect();
        write(workspace.path(), "a.txt", &body);
        let first = search(
            workspace.path(),
            json!({"query": "needle", "max_results": 2, "offset": 0}),
        );
        let second = search(
            workspace.path(),
            json!({"query": "needle", "max_results": 2, "offset": 2}),
        );
        let first_hits: Vec<&str> = first
            .lines()
            .filter(|line| line.contains("needle"))
            .collect();
        let second_hits: Vec<&str> = second
            .lines()
            .filter(|line| line.contains("needle"))
            .collect();
        assert_eq!(first_hits, ["a.txt:1:1: needle 0", "a.txt:2:1: needle 1"]);
        assert_eq!(second_hits, ["a.txt:3:1: needle 2", "a.txt:4:1: needle 3"]);
        assert!(
            first_hits.iter().all(|line| !second_hits.contains(line)),
            "pages overlap: {first}\n---\n{second}"
        );
        assert!(
            second.contains("showing matches 3-4 of 5; continue with offset=4"),
            "page two names its span and the next offset: {second}"
        );
    }

    #[test]
    fn search_names_the_hard_cap_page_and_the_next_offset() {
        let workspace = tempfile::tempdir().unwrap();
        let body: String = (0..520).map(|i| format!("needle {i}\n")).collect();
        write(workspace.path(), "a.txt", &body);
        let content = search(
            workspace.path(),
            json!({"query": "needle", "max_results": 10_000}),
        );
        assert!(
            content.contains("showing matches 1-500 of 520; continue with offset=500"),
            "the 500-match ceiling names the page it can return: {content}"
        );
        assert!(
            content.contains("20 more matches"),
            "the old remainder count stays visible: {content}"
        );
    }

    #[test]
    fn search_has_no_paging_footer_when_everything_fits() {
        let workspace = tempfile::tempdir().unwrap();
        write(workspace.path(), "a.txt", "needle\nneedle\n");
        let content = search(workspace.path(), json!({"query": "needle"}));
        assert!(!content.contains("showing matches"), "{content}");
        assert!(!content.contains("more matches"), "{content}");
    }

    #[test]
    fn search_clamps_max_results_to_the_hard_cap() {
        let workspace = tempfile::tempdir().unwrap();
        let body: String = (0..620).map(|i| format!("needle {i}\n")).collect();
        write(workspace.path(), "a.txt", &body);
        let content = search(
            workspace.path(),
            json!({"query": "needle", "max_results": 10_000}),
        );
        let lines: Vec<&str> = content.lines().collect();
        assert_eq!(lines.len(), 501, "{}", lines.len());
        assert!(lines[500].contains("120 more matches"), "{}", lines[500]);
    }

    #[test]
    fn search_skips_binary_files() {
        let workspace = tempfile::tempdir().unwrap();
        std::fs::write(workspace.path().join("blob.bin"), b"needle\0\0\0").unwrap();
        write(workspace.path(), "note.txt", "needle\n");
        let content = search(workspace.path(), json!({"query": "needle"}));
        assert_eq!(content, "note.txt:1:1: needle");
    }

    #[test]
    fn search_scopes_to_the_requested_path() {
        let workspace = tempfile::tempdir().unwrap();
        write(workspace.path(), "inside/a.txt", "needle\n");
        write(workspace.path(), "outside/b.txt", "needle\n");
        let content = search(
            workspace.path(),
            json!({"query": "needle", "path": "inside"}),
        );
        assert_eq!(content, "inside/a.txt:1:1: needle");
    }

    #[test]
    fn search_refuses_a_path_outside_the_workspace() {
        let workspace = tempfile::tempdir().unwrap();
        let ctx = workspace_ctx(workspace.path());
        let err = SearchText
            .run(&json!({"query": "needle", "path": "../"}), &ctx)
            .unwrap_err();
        assert!(matches!(err, VikramError::PolicyDenied { .. }), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn search_does_not_follow_symlinks_out_of_the_workspace() {
        let workspace = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("secrets.txt"), "needle-outside\n").unwrap();
        std::fs::write(workspace.path().join("real.txt"), "needle-inside\n").unwrap();
        std::os::unix::fs::symlink(outside.path(), workspace.path().join("dir-link")).unwrap();
        std::os::unix::fs::symlink(
            outside.path().join("secrets.txt"),
            workspace.path().join("file-link.txt"),
        )
        .unwrap();
        let ctx = workspace_ctx(workspace.path());
        let out = SearchText
            .run(&json!({"query": "needle-outside"}), &ctx)
            .unwrap();
        assert!(out.ok, "{}", out.content);
        assert!(out.content.contains("no matches"), "{}", out.content);
        let out = SearchText
            .run(&json!({"query": "needle-inside"}), &ctx)
            .unwrap();
        assert!(out.content.contains("real.txt"), "{}", out.content);
    }
}
