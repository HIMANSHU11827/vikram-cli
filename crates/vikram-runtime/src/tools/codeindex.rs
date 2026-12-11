use serde_json::{Value, json};
use std::path::Path;
use vikram_codeindex::{CodeIndex, SymbolKind};
use vikram_contracts::{ActionKind, PermissionRequest, SideEffect, Trust, VikramError};

use crate::tools::*;

/// Open the index if it already exists; returns None (never creates) when absent so
/// callers can degrade to grep instead of an empty answer.
fn open_existing(root: &Path) -> Option<CodeIndex> {
    let db_path = root.join(".vikram").join("codeindex.db");
    if !db_path.is_file() {
        return None;
    }
    CodeIndex::open(root, &db_path).ok()
}

/// Upper bounds for the no-index fallback scan. The workspace root can be an entire home
/// directory, and an unbounded read of every file under it stalls the turn for minutes before
/// the model is ever asked anything — with nothing on screen to say why.
const GREP_MAX_FILES: usize = 20_000;
const GREP_MAX_ELAPSED: std::time::Duration = std::time::Duration::from_secs(2);

/// Progress of one fallback scan, shared across the recursion so every branch sees the same
/// deadline and file count.
struct GrepScan {
    files: usize,
    started: std::time::Instant,
    truncated: bool,
}

impl Default for GrepScan {
    fn default() -> Self {
        Self {
            files: 0,
            started: std::time::Instant::now(),
            truncated: false,
        }
    }
}

impl GrepScan {
    fn exhausted(&mut self) -> bool {
        if !self.truncated
            && (self.files >= GREP_MAX_FILES || self.started.elapsed() >= GREP_MAX_ELAPSED)
        {
            self.truncated = true;
        }
        self.truncated
    }
}

/// Plain-text fallback when no index exists: bounded line search over source files,
/// same cap as `search.text` so it cannot hang a turn.
fn grep_fallback(root: &Path, query: &str) -> String {
    if query.trim().is_empty() {
        return "[codeindex] no index at `.vikram/codeindex.db`; run codeindex index first (grep fallback has no query)".to_string();
    }
    let mut hits: Vec<String> = Vec::new();
    let mut scan = GrepScan::default();
    grep_walk(root, query, &mut hits, 0, &mut scan);
    let note = if scan.truncated {
        " (scan truncated: workspace too large)"
    } else {
        ""
    };
    if hits.is_empty() {
        format!(
            "[codeindex] no index at `.vikram/codeindex.db`; grep fallback found no matches for `{query}`{note}"
        )
    } else {
        format!(
            "[codeindex] no index at `.vikram/codeindex.db`; grep fallback{note}:\n{}",
            hits.join("\n")
        )
    }
}

fn grep_walk(dir: &Path, query: &str, hits: &mut Vec<String>, depth: usize, scan: &mut GrepScan) {
    if depth > 12 || hits.len() >= 100 || scan.exhausted() {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if scan.exhausted() {
            return;
        }
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        // Hidden entries are skipped the way ripgrep skips them: VCS internals, tool state and
        // cache directories are never the code a query is about, and on a home-directory
        // workspace they are most of the tree.
        if name.starts_with('.') || name == "target" || name == "node_modules" || name == ".vikram"
        {
            continue;
        }
        if path.is_dir() {
            grep_walk(&path, query, hits, depth + 1, scan);
            continue;
        }
        let Ok(meta) = entry.metadata() else { continue };
        if meta.len() > 1_000_000 {
            continue;
        }
        scan.files += 1;
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        for (idx, line) in text.lines().enumerate() {
            if hits.len() >= 100 {
                return;
            }
            if line.contains(query) {
                hits.push(format!("{}:{}: {}", path.display(), idx + 1, line.trim()));
            }
        }
    }
}

/// Manifests that mark a workspace as a code project worth indexing.
const MANIFESTS: &[&str] = &[
    "Cargo.toml",
    "package.json",
    "pyproject.toml",
    "go.mod",
    "pom.xml",
    "build.gradle",
    "build.gradle.kts",
    "composer.json",
    "Gemfile",
    "deno.json",
];

/// Kick a background index build once per workspace: only when a project manifest
/// exists, no index is present, and no earlier attempt left a marker. The turn
/// never waits on the build — the next turn picks the index up.
pub fn maybe_build_index(root: &Path) {
    let vikram_dir = root.join(".vikram");
    if vikram_dir.join("codeindex.db").is_file()
        || vikram_dir.join("codeindex.failed").is_file()
        || vikram_dir.join("codeindex.building").exists()
        || !MANIFESTS.iter().any(|m| root.join(m).is_file())
    {
        return;
    }
    if std::fs::create_dir_all(&vikram_dir).is_err() {
        return;
    }
    let building = vikram_dir.join("codeindex.building");
    if std::fs::write(&building, "").is_err() {
        return;
    }
    let root = root.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let db_path = root.join(".vikram").join("codeindex.db");
        let outcome =
            CodeIndex::open(&root, &db_path).and_then(|mut idx| idx.index(&[]).map(|_| ()));
        let _ = std::fs::remove_file(&building);
        if outcome.is_err() {
            let _ = std::fs::write(root.join(".vikram").join("codeindex.failed"), "");
        }
    });
}

/// Ranked context used by turn-loop injection: index results first, grep fallback
/// when the index is absent. Public so `turn.rs` can call it directly.
pub fn codeindex_context(root: &Path, query: &str) -> String {
    match open_existing(root) {
        Some(idx) => match idx.ranked_context(query, 20) {
            Ok(text) if !text.trim().is_empty() => text,
            _ => grep_fallback(root, query),
        },
        None => grep_fallback(root, query),
    }
}

/// Optional token budget for `repo_map`. `budget` is the documented name;
/// `budget_tokens` stays accepted so older callers keep working. A present but
/// invalid value is rejected instead of silently falling back to the default.
fn repo_map_budget(args: &Value) -> Result<usize, VikramError> {
    let Some(value) = args.get("budget").or_else(|| args.get("budget_tokens")) else {
        return Ok(2000);
    };
    let tokens = value
        .as_u64()
        .filter(|tokens| *tokens >= 1)
        .ok_or_else(|| {
            VikramError::ToolInput(
                "argument `budget` must be a positive integer (tokens)".to_string(),
            )
        })?;
    Ok(tokens as usize)
}

pub(crate) struct CodeIndexTool;

impl Tool for CodeIndexTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "codeindex".into(),
            description: "Structural repository intelligence: index, search symbols, definitions, counted references, and a budgeted repo map."
                .into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "action": {"type": "string", "enum": ["index", "search", "repo_map", "symbols", "definitions", "references"]},
                    "query": {"type": "string", "description": "symbol name or search text"},
                    "path": {"type": "string", "description": "file or directory prefix for `symbols`"},
                    "budget": {"type": "integer", "minimum": 1, "description": "repo_map token budget (default 2000)"},
                    "budget_tokens": {"type": "integer", "minimum": 1, "description": "alias for `budget`, kept for compatibility"}
                },
                "required": ["action"]
            }),
        }
    }

    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
        let action = args
            .get("action")
            .and_then(Value::as_str)
            .unwrap_or("search");
        let (ak, se) = match action {
            "index" => (ActionKind::Write, SideEffect::LocalMutation),
            _ => (ActionKind::Read, SideEffect::None),
        };
        Ok(PermissionRequest::new(
            ak,
            "codeindex",
            action,
            se,
            Trust::Model,
        ))
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let action = arg_str(args, "action")?;
        let db_path = ctx.workspace_root.join(".vikram").join("codeindex.db");
        match action.as_str() {
            "index" => {
                let mut idx = CodeIndex::open(&ctx.workspace_root, &db_path)
                    .map_err(|e| VikramError::ProviderRejected(e.to_string()))?;
                let stats = idx
                    .index(&[])
                    .map_err(|e| VikramError::ProviderRejected(e.to_string()))?;
                Ok(ToolOutput {
                    content: format!(
                        "indexed: {} files, {} symbols, {} unchanged, {} removed",
                        stats.indexed, stats.symbols, stats.unchanged, stats.removed
                    ),
                    ok: true,
                })
            }
            "search" => {
                let q = args.get("query").and_then(Value::as_str).unwrap_or("");
                if q.trim().is_empty() {
                    // No query: a ranked context dump is more useful than an empty list.
                    let ctx_text = codeindex_context(&ctx.workspace_root, "");
                    return Ok(ToolOutput {
                        content: carried(ctx_text, ctx),
                        ok: true,
                    });
                }
                match open_existing(&ctx.workspace_root) {
                    Some(idx) => {
                        let syms = idx
                            .search_symbols(q, 50)
                            .map_err(|e| VikramError::ProviderRejected(e.to_string()))?;
                        if syms.is_empty() {
                            let fb = grep_fallback(&ctx.workspace_root, q);
                            return Ok(ToolOutput {
                                content: carried(fb, ctx),
                                ok: true,
                            });
                        }
                        let out: Vec<String> = syms
                            .iter()
                            .map(|s| {
                                format!(
                                    "{} {} {}:{}",
                                    kind_str(&s.kind),
                                    s.name,
                                    s.file.display(),
                                    s.start_line
                                )
                            })
                            .collect();
                        Ok(ToolOutput {
                            content: carried(out.join("\n"), ctx),
                            ok: true,
                        })
                    }
                    None => Ok(ToolOutput {
                        content: carried(grep_fallback(&ctx.workspace_root, q), ctx),
                        ok: true,
                    }),
                }
            }
            "definitions" | "references" => {
                let q = args.get("query").and_then(Value::as_str).unwrap_or("");
                if q.trim().is_empty() {
                    return Ok(ToolOutput {
                        content: "codeindex definitions/references need a `query`".into(),
                        ok: false,
                    });
                }
                match open_existing(&ctx.workspace_root) {
                    Some(idx) => {
                        let content = match action.as_str() {
                            "definitions" => {
                                let defs = idx
                                    .definitions_of(q)
                                    .map_err(|e| VikramError::ProviderRejected(e.to_string()))?;
                                let mut lines: Vec<String> = defs
                                    .iter()
                                    .map(|s| {
                                        format!(
                                            "{} {} {}:{}",
                                            kind_str(&s.kind),
                                            s.name,
                                            s.file.display(),
                                            s.start_line
                                        )
                                    })
                                    .collect();
                                // Call-graph approximation: files that reference the name.
                                for f in idx.references_of(q).unwrap_or_default() {
                                    lines.push(format!("called/referenced from {f}"));
                                }
                                if lines.is_empty() {
                                    format!("no indexed definition for `{q}`")
                                } else {
                                    lines.join("\n")
                                }
                            }
                            "references" => {
                                let refs = idx
                                    .reference_counts(q)
                                    .map_err(|e| VikramError::ProviderRejected(e.to_string()))?;
                                if refs.is_empty() {
                                    format!("no indexed references to `{q}`")
                                } else {
                                    refs.iter()
                                        .map(|(file, count)| format!("{file} ({count})"))
                                        .collect::<Vec<_>>()
                                        .join("\n")
                                }
                            }
                            _ => unreachable!("matched arm only admits definitions|references"),
                        };
                        Ok(ToolOutput {
                            content: carried(content, ctx),
                            ok: true,
                        })
                    }
                    None => Ok(ToolOutput {
                        content: carried(grep_fallback(&ctx.workspace_root, q), ctx),
                        ok: true,
                    }),
                }
            }
            "repo_map" => {
                let budget = repo_map_budget(args)?;
                match open_existing(&ctx.workspace_root) {
                    Some(idx) => {
                        let m = idx
                            .repo_map(budget)
                            .map_err(|e| VikramError::ProviderRejected(e.to_string()))?;
                        Ok(ToolOutput {
                            content: if m.trim().is_empty() {
                                "[codeindex] index is empty; run codeindex index first".to_owned()
                            } else {
                                m
                            },
                            ok: true,
                        })
                    }
                    None => Ok(ToolOutput {
                        content: "[codeindex] no index at `.vikram/codeindex.db`; run codeindex index first (repo_map unavailable)"
                            .to_owned(),
                        ok: true,
                    }),
                }
            }
            "symbols" => {
                let path = args.get("path").and_then(Value::as_str).unwrap_or("");
                match open_existing(&ctx.workspace_root) {
                    Some(idx) => {
                        let syms = idx
                            .symbols_in_path(path, 1000)
                            .map_err(|e| VikramError::ProviderRejected(e.to_string()))?;
                        let filtered: Vec<String> = syms
                            .iter()
                            .map(|s| format!("{} {} L{}", kind_str(&s.kind), s.name, s.start_line))
                            .collect();
                        Ok(ToolOutput {
                            content: carried(filtered.join("\n"), ctx),
                            ok: true,
                        })
                    }
                    None => Ok(ToolOutput {
                        content: "[codeindex] no index at `.vikram/codeindex.db`; run codeindex index first (symbols unavailable)"
                            .to_owned(),
                        ok: true,
                    }),
                }
            }
            other => Ok(ToolOutput {
                content: format!("unknown action: {other}"),
                ok: false,
            }),
        }
    }
}

/// Expose the codeindex's `ranked_context` as a first-class tool.
pub(crate) struct CodeSearch;

impl Tool for CodeSearch {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "code_search".into(),
            description: "Ranked code context from the repository index for a query.".into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "query": {"type": "string", "description": "search query"},
                    "limit": {"type": "integer", "description": "maximum number of results", "default": 20}
                },
                "required": ["query"]
            }),
        }
    }

    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
        let query = args
            .get("query")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        Ok(PermissionRequest::new(
            ActionKind::Read,
            "code_search",
            query,
            SideEffect::None,
            Trust::Model,
        ))
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let query = arg_str(args, "query")?;
        let limit = args
            .get("limit")
            .and_then(Value::as_u64)
            .map(|n| n as usize)
            .unwrap_or(20);
        match open_existing(&ctx.workspace_root) {
            Some(idx) => match idx.ranked_context(&query, limit) {
                Ok(text) if !text.trim().is_empty() => Ok(ToolOutput {
                    content: carried(text, ctx),
                    ok: true,
                }),
                Ok(_) => Ok(ToolOutput {
                    content:
                        "[codeindex] index is empty or has no matches; run codeindex index first"
                            .to_owned(),
                    ok: false,
                }),
                Err(e) => Ok(ToolOutput {
                    content: format!("[codeindex] ranked_context failed: {e}"),
                    ok: false,
                }),
            },
            None => Ok(ToolOutput {
                content:
                    "[codeindex] no index at `.vikram/codeindex.db`; run codeindex index first"
                        .to_owned(),
                ok: false,
            }),
        }
    }
}

fn kind_str(k: &SymbolKind) -> &'static str {
    match k {
        SymbolKind::Function => "fn",
        SymbolKind::Method => "method",
        SymbolKind::Struct => "struct",
        SymbolKind::Class => "class",
        SymbolKind::Enum => "enum",
        SymbolKind::Trait => "trait",
        SymbolKind::Interface => "interface",
        SymbolKind::Module => "mod",
        SymbolKind::Const => "const",
        SymbolKind::Type => "type",
        SymbolKind::Impl => "impl",
        SymbolKind::Other(_) => "other",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn symbols_with_path_finds_target_even_with_over_1000_global_symbols() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let mut big = String::new();
        for i in 0..1_050 {
            big.push_str(&format!("fn filler_{i:04}() {{}}\n"));
        }
        std::fs::write(root.join("aaa.rs"), big).unwrap();
        std::fs::create_dir_all(root.join("zzz")).unwrap();
        std::fs::write(
            root.join("zzz/target.rs"),
            "fn needle_symbol() {}\nstruct NeedleType {}\n",
        )
        .unwrap();

        let ctx = ToolContext {
            workspace_root: root.to_path_buf(),
            ..ToolContext::default()
        };
        let indexed = CodeIndexTool
            .run(&json!({"action": "index"}), &ctx)
            .unwrap();
        assert!(indexed.ok, "{}", indexed.content);

        let out = CodeIndexTool
            .run(
                &json!({"action": "symbols", "path": "zzz/target.rs"}),
                &ctx,
            )
            .unwrap();
        assert!(out.ok, "{}", out.content);
        assert!(out.content.contains("fn needle_symbol"), "{}", out.content);
        assert!(
            out.content.contains("struct NeedleType"),
            "{}",
            out.content
        );
        assert!(!out.content.contains("filler_0000"), "{}", out.content);
    }
}
