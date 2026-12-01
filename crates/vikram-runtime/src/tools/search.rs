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
            description: "Search workspace files for text, ripgrep-style. Respects .gitignore, skips binary files, and prints `path:line:column: text` grouped per file (context lines use `path-line-text`, groups split by `--`).".into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "query": {"type": "string", "description": "Text to find, or a pattern when `is_regex` is set."},
                    "is_regex": {"type": "boolean", "description": "Treat `query` as a regular expression instead of literal text.", "default": false},
                    "case_sensitive": {"type": "boolean", "description": "Match case sensitively.", "default": true},
                    "glob": {"type": "string", "description": "Only search files matching this glob, e.g. `**/*.rs`."},
                    "context_lines": {"type": "integer", "description": "Lines of context shown around each match.", "default": 0},
                    "max_results": {"type": "integer", "description": "Maximum matches to report (hard cap 500).", "default": 100},
                    "path": {"type": "string", "description": "File or directory to search, relative to the workspace root.", "default": "."}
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
        let raw = args.get("path").and_then(Value::as_str).unwrap_or(".");
        let (root, _) = canonical_resource(&ctx.workspace_root, raw)?;
        let overrides = match args.get("glob").and_then(Value::as_str) {
            Some(glob) if !glob.is_empty() => Some(build_overrides(&root, glob)?),
            _ => None,
        };
        let (files, overflow) =
            gather(&root, &ctx.workspace_root, &pattern, overrides, max_results);
        let content = render(&files, overflow, &query, context_lines);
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

fn render(files: &[FileHits], overflow: usize, query: &str, context_lines: usize) -> String {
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
        return format!("no matches for `{query}`");
    }
    if overflow > 0 {
        out.push(format!(
            "… {overflow} more matches; narrow the query or raise max_results"
        ));
    }
    out.join("\n")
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
