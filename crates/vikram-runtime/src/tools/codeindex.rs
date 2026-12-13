use serde_json::{Value, json};
use std::path::Path;
use std::time::{Duration, SystemTime};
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
        // A symlink entry is neither walked nor read: a link planted inside the workspace cannot
        // smuggle a read outside the root the caller confined (`search.text` applies the same rule).
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_symlink() {
            continue;
        }
        if file_type.is_dir() {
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

/// How long a failed-build marker suppresses retries, and how long a
/// building marker is trusted before it is treated as a crashed build.
const FAILED_MARKER_TTL: Duration = Duration::from_secs(60 * 60);
const BUILDING_MARKER_TTL: Duration = Duration::from_secs(10 * 60);

/// An index DB at least this old is refreshed in the background even when the
/// bounded source scan below finds nothing newer.
const INDEX_MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);

/// Bounds for the staleness sample on the read path: at most this many files
/// and this much wall time, after which the sample is abandoned (the age
/// backstop above still applies).
const STALE_SCAN_MAX_FILES: usize = 2_000;
const STALE_SCAN_MAX_ELAPSED: Duration = Duration::from_millis(100);

/// Pure freshness decision: fresh while younger than `ttl`. A future mtime
/// (clock skew) counts as fresh rather than as a huge age.
fn marker_is_fresh_decision(modified: SystemTime, now: SystemTime, ttl: Duration) -> bool {
    match now.duration_since(modified) {
        Ok(age) => age < ttl,
        Err(_) => true,
    }
}

/// True when `path` exists and was modified within `ttl`. Missing or
/// unreadable markers are never fresh, so a stale or vanished marker cannot
/// block a build forever.
fn marker_is_fresh(path: &Path, ttl: Duration) -> bool {
    path.metadata()
        .and_then(|m| m.modified())
        .map(|modified| marker_is_fresh_decision(modified, SystemTime::now(), ttl))
        .unwrap_or(false)
}

/// Pure staleness decision: a source file newer than the DB, or a DB at
/// least `INDEX_MAX_AGE` old, means the served index may be out of date.
fn index_is_stale_decision(
    db_modified: SystemTime,
    now: SystemTime,
    newest_source: Option<SystemTime>,
) -> bool {
    if newest_source.is_some_and(|newest| newest > db_modified) {
        return true;
    }
    match now.duration_since(db_modified) {
        Ok(age) => age >= INDEX_MAX_AGE,
        Err(_) => false,
    }
}

/// Cheap staleness check for the read path: DB age first (O(1)), then a
/// bounded walk looking for any source file newer than the DB. The walk
/// stops at the first newer file and is capped in files and time, so on a
/// huge workspace it may only sample — the 24h age backstop still
/// guarantees an eventual refresh.
fn index_is_stale(root: &Path, db_path: &Path) -> bool {
    let Ok(db_modified) = db_path.metadata().and_then(|m| m.modified()) else {
        return false;
    };
    if index_is_stale_decision(db_modified, SystemTime::now(), None) {
        return true;
    }
    source_modified_after(root, db_modified)
}

fn source_modified_after(root: &Path, threshold: SystemTime) -> bool {
    let mut files = 0usize;
    let started = std::time::Instant::now();
    source_modified_after_walk(root, threshold, 0, &mut files, started)
}

fn source_modified_after_walk(
    dir: &Path,
    threshold: SystemTime,
    depth: usize,
    files: &mut usize,
    started: std::time::Instant,
) -> bool {
    if depth > 12 || *files >= STALE_SCAN_MAX_FILES || started.elapsed() >= STALE_SCAN_MAX_ELAPSED {
        return false;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    for entry in entries.flatten() {
        if *files >= STALE_SCAN_MAX_FILES || started.elapsed() >= STALE_SCAN_MAX_ELAPSED {
            return false;
        }
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        // Same skip list as the grep fallback: hidden entries, VCS/tool
        // state and build caches are never sources worth sampling.
        if name.starts_with('.') || name == "target" || name == "node_modules" || name == ".vikram"
        {
            continue;
        }
        // Same skip as the grep fallback: a symlink is neither walked nor sampled, so a link
        // planted inside the workspace cannot make the staleness scan read outside it.
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_symlink() {
            continue;
        }
        if file_type.is_dir() {
            if source_modified_after_walk(&path, threshold, depth + 1, files, started) {
                return true;
            }
            continue;
        }
        *files += 1;
        if entry
            .metadata()
            .and_then(|m| m.modified())
            .is_ok_and(|mtime| mtime > threshold)
        {
            return true;
        }
    }
    false
}

/// Claim the build slot and run one index build on the blocking pool. The
/// `.building` marker is claimed with `create_new` so concurrent callers
/// cannot double-build; a stale (crashed) marker is removed first. When no
/// runtime is available to spawn on (sync callers/tests) this is a no-op
/// that leaves no marker behind, so the slot is never wedged by a spawn
/// that cannot happen.
fn spawn_background_build(root: &Path) -> bool {
    if tokio::runtime::Handle::try_current().is_err() {
        return false;
    }
    let vikram_dir = root.join(".vikram");
    if std::fs::create_dir_all(&vikram_dir).is_err() {
        return false;
    }
    let building = vikram_dir.join("codeindex.building");
    if building.exists() && !marker_is_fresh(&building, BUILDING_MARKER_TTL) {
        let _ = std::fs::remove_file(&building);
    }
    if std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&building)
        .is_err()
    {
        return false;
    }
    let root = root.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let db_path = root.join(".vikram").join("codeindex.db");
        let outcome =
            CodeIndex::open(&root, &db_path).and_then(|mut idx| idx.index(&[]).map(|_| ()));
        let _ = std::fs::remove_file(&building);
        if outcome.is_err() {
            let _ = std::fs::write(root.join(".vikram").join("codeindex.failed"), "");
        } else {
            // Clear any stale failed marker so it cannot suppress later rebuilds.
            let _ = std::fs::remove_file(root.join(".vikram").join("codeindex.failed"));
        }
    });
    true
}

/// Kick a background index build once per workspace: only when a project
/// manifest exists, no index is present, and no earlier attempt left a
/// *fresh* marker. A `.failed` marker then suppresses retries for an hour,
/// and a `.building` marker for ten minutes — without expiry, one failed
/// build (or a crash mid-build) would block every future build forever.
/// The turn never waits on the build — the next turn picks the index up.
pub fn maybe_build_index(root: &Path) {
    let vikram_dir = root.join(".vikram");
    if vikram_dir.join("codeindex.db").is_file()
        || marker_is_fresh(&vikram_dir.join("codeindex.failed"), FAILED_MARKER_TTL)
        || marker_is_fresh(&vikram_dir.join("codeindex.building"), BUILDING_MARKER_TTL)
        || !MANIFESTS.iter().any(|m| root.join(m).is_file())
    {
        return;
    }
    let _ = spawn_background_build(root);
}

/// Kick one background rebuild when the existing index looks stale. Fresh
/// failed/building markers suppress retries exactly as in
/// `maybe_build_index`, so a failing or in-progress rebuild is never
/// restarted every turn. Never blocks or fails the caller.
fn maybe_refresh_index(root: &Path) {
    let vikram_dir = root.join(".vikram");
    let db_path = vikram_dir.join("codeindex.db");
    if !db_path.is_file()
        || marker_is_fresh(&vikram_dir.join("codeindex.failed"), FAILED_MARKER_TTL)
        || marker_is_fresh(&vikram_dir.join("codeindex.building"), BUILDING_MARKER_TTL)
        || !index_is_stale(root, &db_path)
    {
        return;
    }
    let _ = spawn_background_build(root);
}

/// Ranked context used by turn-loop injection: index results first, grep fallback
/// when the index is absent. Public so `turn.rs` can call it directly.
pub fn codeindex_context(root: &Path, query: &str) -> String {
    match open_existing(root) {
        Some(idx) => {
            let result = idx.ranked_context(query, 20);
            // Release the DB handle before kicking a refresh so the
            // background rebuild never contends with this read. Serving
            // the current (possibly stale) answer now and refreshing for
            // the next turn keeps this path non-blocking.
            drop(idx);
            maybe_refresh_index(root);
            match result {
                Ok(text) if !text.trim().is_empty() => text,
                _ => grep_fallback(root, query),
            }
        }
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
            .run(&json!({"action": "symbols", "path": "zzz/target.rs"}), &ctx)
            .unwrap();
        assert!(out.ok, "{}", out.content);
        assert!(out.content.contains("fn needle_symbol"), "{}", out.content);
        assert!(out.content.contains("struct NeedleType"), "{}", out.content);
        assert!(!out.content.contains("filler_0000"), "{}", out.content);
    }

    #[test]
    fn marker_freshness_decision_respects_ttl_and_future_mtimes() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        assert!(marker_is_fresh_decision(
            now - Duration::from_secs(59 * 60),
            now,
            FAILED_MARKER_TTL
        ));
        assert!(!marker_is_fresh_decision(
            now - Duration::from_secs(61 * 60),
            now,
            FAILED_MARKER_TTL
        ));
        // Exactly at the TTL the marker no longer blocks.
        assert!(!marker_is_fresh_decision(
            now - FAILED_MARKER_TTL,
            now,
            FAILED_MARKER_TTL
        ));
        // Building markers expire much sooner (crashed build).
        assert!(marker_is_fresh_decision(
            now - Duration::from_secs(9 * 60),
            now,
            BUILDING_MARKER_TTL
        ));
        assert!(!marker_is_fresh_decision(
            now - Duration::from_secs(11 * 60),
            now,
            BUILDING_MARKER_TTL
        ));
        // Clock skew: a future mtime is fresh, not infinitely old.
        assert!(marker_is_fresh_decision(
            now + Duration::from_secs(60),
            now,
            FAILED_MARKER_TTL
        ));
    }

    #[test]
    fn fresh_marker_files_block_and_missing_markers_do_not() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("codeindex.failed");
        assert!(!marker_is_fresh(&marker, FAILED_MARKER_TTL));
        std::fs::write(&marker, "").unwrap();
        assert!(marker_is_fresh(&marker, FAILED_MARKER_TTL));
        assert!(marker_is_fresh(&marker, BUILDING_MARKER_TTL));
    }

    #[test]
    fn index_staleness_decision_covers_age_and_newer_sources() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(10_000_000);
        let db = now - Duration::from_secs(3600);
        assert!(!index_is_stale_decision(db, now, None));
        assert!(!index_is_stale_decision(
            db,
            now,
            Some(db - Duration::from_secs(60))
        ));
        assert!(index_is_stale_decision(
            db,
            now,
            Some(db + Duration::from_secs(60))
        ));
        let old_db = now - INDEX_MAX_AGE;
        assert!(index_is_stale_decision(old_db, now, None));
        assert!(index_is_stale_decision(old_db, now, Some(old_db)));
        // Future DB mtime (clock skew) is not stale by age.
        assert!(!index_is_stale_decision(
            now + Duration::from_secs(60),
            now,
            None
        ));
    }

    #[cfg(unix)]
    fn backdate(path: &Path, age: Duration) {
        let modified = SystemTime::now() - age;
        let since_epoch = modified.duration_since(SystemTime::UNIX_EPOCH).unwrap();
        let ts = libc::timespec {
            tv_sec: since_epoch.as_secs().try_into().unwrap(),
            tv_nsec: since_epoch.subsec_nanos().into(),
        };
        let times = [ts, ts];
        let c_path = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
        let rc = unsafe { libc::utimensat(libc::AT_FDCWD, c_path.as_ptr(), times.as_ptr(), 0) };
        assert_eq!(
            rc,
            0,
            "backdating {} failed: {}",
            path.display(),
            std::io::Error::last_os_error()
        );
    }

    #[cfg(unix)]
    fn write_project(root: &Path) {
        std::fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        std::fs::write(root.join("main.rs"), "fn sample_symbol() {}\n").unwrap();
    }

    #[cfg(unix)]
    async fn wait_until(check: impl Fn() -> bool) -> bool {
        for _ in 0..50 {
            if check() {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        check()
    }

    #[cfg(unix)]
    #[test]
    fn grep_fallback_does_not_follow_symlinks_out_of_the_workspace() {
        let workspace = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(
            outside.path().join("secrets.rs"),
            "fn needle_outside() {}\n",
        )
        .unwrap();
        std::fs::write(workspace.path().join("real.rs"), "fn needle_inside() {}\n").unwrap();
        std::os::unix::fs::symlink(outside.path(), workspace.path().join("dir-link")).unwrap();
        std::os::unix::fs::symlink(
            outside.path().join("secrets.rs"),
            workspace.path().join("file-link.rs"),
        )
        .unwrap();

        let out = grep_fallback(workspace.path(), "needle_outside");
        assert!(
            out.contains("no matches"),
            "a symlinked directory or file must not leak outside content: {out}"
        );
        assert!(!out.contains("secrets.rs"), "{out}");
        let out = grep_fallback(workspace.path(), "needle_inside");
        assert!(out.contains("real.rs"), "{out}");
    }

    #[cfg(unix)]
    #[test]
    fn staleness_scan_does_not_follow_symlinks_out_of_the_workspace() {
        let workspace = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        // The only "newer" file lives outside the workspace behind a symlinked directory.
        std::fs::write(outside.path().join("new.rs"), "fn x() {}\n").unwrap();
        std::os::unix::fs::symlink(outside.path(), workspace.path().join("dir-link")).unwrap();
        std::os::unix::fs::symlink(
            outside.path().join("new.rs"),
            workspace.path().join("file-link.rs"),
        )
        .unwrap();
        let threshold = SystemTime::now() - Duration::from_secs(3600);
        assert!(
            !source_modified_after(workspace.path(), threshold),
            "symlinked entries outside the workspace must not count as newer sources"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn expired_failed_marker_allows_rebuild() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write_project(root);
        let vikram = root.join(".vikram");
        std::fs::create_dir_all(&vikram).unwrap();
        let failed = vikram.join("codeindex.failed");
        std::fs::write(&failed, "").unwrap();
        backdate(&failed, Duration::from_secs(2 * 3600));

        maybe_build_index(root);

        let db = vikram.join("codeindex.db");
        let building = vikram.join("codeindex.building");
        assert!(
            wait_until(|| db.is_file() && !building.exists()).await,
            "expired .failed marker should allow a rebuild"
        );
        assert!(!failed.exists(), "successful rebuild clears the marker");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn expired_building_marker_from_crashed_build_allows_rebuild() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write_project(root);
        let vikram = root.join(".vikram");
        std::fs::create_dir_all(&vikram).unwrap();
        let building = vikram.join("codeindex.building");
        std::fs::write(&building, "").unwrap();
        backdate(&building, Duration::from_secs(11 * 60));

        maybe_build_index(root);

        let db = vikram.join("codeindex.db");
        assert!(
            wait_until(|| db.is_file() && !building.exists()).await,
            "stale .building marker should be replaced by a real build"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn fresh_failed_marker_still_suppresses_rebuild() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write_project(root);
        let vikram = root.join(".vikram");
        std::fs::create_dir_all(&vikram).unwrap();
        std::fs::write(vikram.join("codeindex.failed"), "").unwrap();

        maybe_build_index(root);

        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!vikram.join("codeindex.db").exists());
        assert!(!vikram.join("codeindex.building").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn fresh_building_marker_still_suppresses_rebuild() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write_project(root);
        let vikram = root.join(".vikram");
        std::fs::create_dir_all(&vikram).unwrap();
        let building = vikram.join("codeindex.building");
        std::fs::write(&building, "").unwrap();

        maybe_build_index(root);

        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!vikram.join("codeindex.db").exists());
        assert!(building.exists(), "fresh building marker is untouched");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn codeindex_context_refreshes_index_when_source_is_newer_than_db() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("a.rs"), "fn alpha_symbol() {}\n").unwrap();
        let ctx = ToolContext {
            workspace_root: root.to_path_buf(),
            ..ToolContext::default()
        };
        let indexed = CodeIndexTool
            .run(&json!({"action": "index"}), &ctx)
            .unwrap();
        assert!(indexed.ok, "{}", indexed.content);

        // A new symbol after indexing, with the DB made to look older than it.
        std::fs::write(root.join("b.rs"), "fn beta_symbol() {}\n").unwrap();
        let db = root.join(".vikram").join("codeindex.db");
        backdate(&db, Duration::from_secs(60));

        let served = codeindex_context(root, "alpha_symbol");
        assert!(
            served.contains("alpha_symbol"),
            "current answer served immediately: {served}"
        );

        let root_buf = root.to_path_buf();
        let refreshed = wait_until(|| {
            open_existing(&root_buf)
                .and_then(|idx| idx.search_symbols("beta_symbol", 5).ok())
                .is_some_and(|syms| !syms.is_empty())
        })
        .await;
        assert!(refreshed, "background refresh should index beta_symbol");
    }
}
