//! Gitignore-aware workspace search tools (`search.glob` and `search.grep`).

use crate::bash_ast::is_protected_path;
use crate::fs::resolve_workspace_path;
use async_trait::async_trait;
use globset::{Glob, GlobMatcher};
use ignore::WalkBuilder;
use regex::RegexBuilder;
use std::path::{Path, PathBuf};
use vikram_loop::{Tool, ToolContext, ToolEffectClass, ToolError, ToolOutput};

const DEFAULT_MAX_RESULTS: usize = 200;
const HARD_MAX_RESULTS: usize = 2_000;

fn normalize_rel(path: &Path, root: &Path) -> String {
    let rel = path.strip_prefix(root).unwrap_or(path);
    rel.to_string_lossy().replace('\\', "/")
}

fn compile_glob(pattern: &str) -> Result<GlobMatcher, ToolError> {
    Glob::new(pattern)
        .map(|g| g.compile_matcher())
        .map_err(|e| ToolError::InvalidArguments(format!("invalid glob pattern `{pattern}`: {e}")))
}

fn canonical_ws(root: &Path) -> PathBuf {
    std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf())
}

/// Finds files matching a glob pattern under the workspace while respecting `.gitignore`.
#[derive(Debug, Default, Clone, Copy)]
pub struct SearchGlobTool;

#[async_trait]
impl Tool for SearchGlobTool {
    fn name(&self) -> &str {
        "search.glob"
    }

    fn description(&self) -> &str {
        "Find workspace files matching a glob pattern against the workspace-relative path (or the bare filename when the pattern has no `/`), honoring .gitignore and skipping protected paths; results are sorted and capped at max_results (default 200). Use to locate files by name or extension; use fs.list to browse directories and search.grep to search file contents."
    }

    fn input_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "pattern": { "type": "string", "description": "Glob pattern (e.g. '**/*.rs')" },
                "path": { "type": "string", "description": "Optional subdirectory inside workspace" },
                "max_results": { "type": "integer", "minimum": 1, "default": 200 }
            },
            "required": ["pattern"]
        })
    }

    fn effect_class(&self, _input: &serde_json::Value) -> ToolEffectClass {
        ToolEffectClass::PureRead
    }

    fn conflict_key(&self, _input: &serde_json::Value) -> Option<String> {
        None
    }

    async fn execute(
        &self,
        input: serde_json::Value,
        ctx: ToolContext,
    ) -> Result<ToolOutput, ToolError> {
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }

        let pattern = input
            .get("pattern")
            .and_then(|v| v.as_str())
            .ok_or_else(|| {
                ToolError::InvalidArguments("missing string field `pattern`".to_owned())
            })?
            .to_owned();
        let matcher = compile_glob(&pattern)?;

        let max_results = input
            .get("max_results")
            .and_then(|v| v.as_u64())
            .map(|n| (n as usize).clamp(1, HARD_MAX_RESULTS))
            .unwrap_or(DEFAULT_MAX_RESULTS);

        let ws_root = canonical_ws(&ctx.workspace_root);
        let search_root = match input.get("path").and_then(|v| v.as_str()) {
            Some(sub) => resolve_workspace_path(sub, &ws_root)?,
            None => ws_root.clone(),
        };

        let cancel = ctx.cancel.clone();
        let matches = tokio::task::spawn_blocking(move || {
            let mut results = Vec::new();
            let mut truncated = false;

            let ws_for_filter = ws_root.clone();
            let walker = WalkBuilder::new(&search_root)
                .require_git(false)
                .git_ignore(true)
                .git_global(false)
                .git_exclude(true)
                .ignore(true)
                .filter_entry(move |entry| {
                    let rel = entry
                        .path()
                        .strip_prefix(&ws_for_filter)
                        .unwrap_or(entry.path());
                    !is_protected_path(rel)
                })
                .build();

            for entry in walker {
                if cancel.is_cancelled() {
                    return Err(ToolError::Cancelled);
                }
                let Ok(entry) = entry else {
                    continue;
                };
                let rel_path = entry.path().strip_prefix(&ws_root).unwrap_or(entry.path());
                if is_protected_path(rel_path) {
                    continue;
                }
                if !entry.file_type().is_some_and(|ft| ft.is_file()) {
                    continue;
                }
                let rel = normalize_rel(entry.path(), &ws_root);
                if matcher.is_match(&rel)
                    || entry
                        .path()
                        .file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|name| !pattern.contains('/') && matcher.is_match(name))
                {
                    if results.len() >= max_results {
                        truncated = true;
                        break;
                    }
                    results.push(rel);
                }
            }

            results.sort();
            Ok((results, truncated))
        })
        .await
        .map_err(|e| ToolError::ExecutionFailed(format!("search.glob task failed: {e}")))??;

        let (results, truncated) = matches;
        let mut out = results.join("\n");
        if truncated {
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(&format!("[truncated at {max_results} results]"));
        }
        Ok(ToolOutput::ok(out))
    }
}

/// Regex content search across workspace files while respecting `.gitignore`.
#[derive(Debug, Default, Clone, Copy)]
pub struct SearchGrepTool;

#[async_trait]
impl Tool for SearchGrepTool {
    fn name(&self) -> &str {
        "search.grep"
    }

    fn description(&self) -> &str {
        "Search workspace files line by line with a regular expression and return `path:line:text` matches, honoring .gitignore and skipping binary or non-UTF-8 files; optional `glob`, `path`, and `case_insensitive` narrow the search and results cap at max_results (default 200). Use to find where something is defined or used; use search.glob for filenames, fs.read for surrounding context, and shell.run for counts, multiline, or other ripgrep flags this wrapper does not expose."
    }

    fn input_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "pattern": { "type": "string", "description": "Regular expression to search for" },
                "path": { "type": "string", "description": "Optional subdirectory or file inside workspace" },
                "glob": { "type": "string", "description": "Optional file glob filter" },
                "case_insensitive": { "type": "boolean", "default": false },
                "max_results": { "type": "integer", "minimum": 1, "default": 200 }
            },
            "required": ["pattern"]
        })
    }

    fn effect_class(&self, _input: &serde_json::Value) -> ToolEffectClass {
        ToolEffectClass::PureRead
    }

    fn conflict_key(&self, _input: &serde_json::Value) -> Option<String> {
        None
    }

    async fn execute(
        &self,
        input: serde_json::Value,
        ctx: ToolContext,
    ) -> Result<ToolOutput, ToolError> {
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }

        let pattern = input
            .get("pattern")
            .and_then(|v| v.as_str())
            .ok_or_else(|| {
                ToolError::InvalidArguments("missing string field `pattern`".to_owned())
            })?;
        let case_insensitive = input
            .get("case_insensitive")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let regex = RegexBuilder::new(pattern)
            .case_insensitive(case_insensitive)
            .build()
            .map_err(|e| ToolError::InvalidArguments(format!("invalid regex `{pattern}`: {e}")))?;

        let glob_matcher = match input.get("glob").and_then(|v| v.as_str()) {
            Some(g) => Some((g.to_owned(), compile_glob(g)?)),
            None => None,
        };

        let max_results = input
            .get("max_results")
            .and_then(|v| v.as_u64())
            .map(|n| (n as usize).clamp(1, HARD_MAX_RESULTS))
            .unwrap_or(DEFAULT_MAX_RESULTS);

        let ws_root = canonical_ws(&ctx.workspace_root);
        let search_root = match input.get("path").and_then(|v| v.as_str()) {
            Some(sub) => resolve_workspace_path(sub, &ws_root)?,
            None => ws_root.clone(),
        };

        let cancel = ctx.cancel.clone();
        let matches = tokio::task::spawn_blocking(move || {
            let mut lines_out = Vec::new();
            let mut truncated = false;

            let ws_for_filter = ws_root.clone();
            let walker = WalkBuilder::new(&search_root)
                .require_git(false)
                .git_ignore(true)
                .git_global(false)
                .git_exclude(true)
                .ignore(true)
                .filter_entry(move |entry| {
                    let rel = entry
                        .path()
                        .strip_prefix(&ws_for_filter)
                        .unwrap_or(entry.path());
                    !is_protected_path(rel)
                })
                .build();

            for entry in walker {
                if cancel.is_cancelled() {
                    return Err(ToolError::Cancelled);
                }
                let Ok(entry) = entry else {
                    continue;
                };
                let rel_path = entry.path().strip_prefix(&ws_root).unwrap_or(entry.path());
                if is_protected_path(rel_path) {
                    continue;
                }
                if !entry.file_type().is_some_and(|ft| ft.is_file()) {
                    continue;
                }
                let rel = normalize_rel(entry.path(), &ws_root);
                if let Some((ref raw_glob, ref matcher)) = glob_matcher {
                    let file_match = entry
                        .path()
                        .file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|name| !raw_glob.contains('/') && matcher.is_match(name));
                    if !matcher.is_match(&rel) && !file_match {
                        continue;
                    }
                }

                let Ok(bytes) = std::fs::read(entry.path()) else {
                    continue;
                };
                if bytes.contains(&0) {
                    continue;
                }
                let Ok(content) = std::str::from_utf8(&bytes) else {
                    continue;
                };

                for (idx, line) in content.lines().enumerate() {
                    if regex.is_match(line) {
                        if lines_out.len() >= max_results {
                            truncated = true;
                            break;
                        }
                        lines_out.push(format!("{rel}:{}:{line}", idx + 1));
                    }
                }
                if truncated {
                    break;
                }
            }

            Ok((lines_out, truncated))
        })
        .await
        .map_err(|e| ToolError::ExecutionFailed(format!("search.grep task failed: {e}")))??;

        let (results, truncated) = matches;
        let mut out = results.join("\n");
        if truncated {
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(&format!("[truncated at {max_results} matches]"));
        }
        Ok(ToolOutput::ok(out))
    }
}
