//! Tree-sitter backed structural code intelligence tools (`code.symbols`,
//! `code.outline`, `code.references`, `code.repomap`).

use crate::fs::{lexical_normalize, resolve_workspace_path};
use crate::plugins::sha256_hex;
use async_trait::async_trait;
use serde_json::{Value, json};
use std::path::Path;
use vikram_codeindex::{CodeIndex, Symbol, SymbolKind};
use vikram_loop::{Tool, ToolContext, ToolEffectClass, ToolError, ToolOutput};

const INDEX_EXCLUDES: &[&str] = &["target", "node_modules", ".git", ".vikram"];

fn kind_label(kind: &SymbolKind) -> &str {
    match kind {
        SymbolKind::Function => "function",
        SymbolKind::Method => "method",
        SymbolKind::Struct => "struct",
        SymbolKind::Class => "class",
        SymbolKind::Enum => "enum",
        SymbolKind::Trait => "trait",
        SymbolKind::Interface => "interface",
        SymbolKind::Module => "module",
        SymbolKind::Const => "const",
        SymbolKind::Type => "type",
        SymbolKind::Impl => "impl",
        SymbolKind::Other(other) => other.as_str(),
    }
}

fn format_symbol_line(sym: &Symbol) -> String {
    let kind = kind_label(&sym.kind);
    match sym
        .signature
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(sig) => format!(
            "{}:{}-{} [{}] {} ({})",
            sym.file.display(),
            sym.start_line,
            sym.end_line,
            kind,
            sym.name,
            sig
        ),
        None => format!(
            "{}:{}-{} [{}] {}",
            sym.file.display(),
            sym.start_line,
            sym.end_line,
            kind,
            sym.name
        ),
    }
}

fn require_non_empty_string(input: &Value, field: &str) -> Result<String, ToolError> {
    input
        .get(field)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| {
            ToolError::InvalidArguments(format!("missing non-empty string field `{field}`"))
        })
}

async fn with_code_index<F, R>(workspace_root: &Path, f: F) -> Result<R, ToolError>
where
    F: FnOnce(&CodeIndex) -> vikram_codeindex::Result<R> + Send + 'static,
    R: Send + 'static,
{
    let ws =
        std::fs::canonicalize(workspace_root).unwrap_or_else(|_| lexical_normalize(workspace_root));

    tokio::task::spawn_blocking(move || {
        // CodeIndex manages its own cache inside `.vikram/codeindex.db` (bypassing
        // `resolve_workspace_path` because `.vikram` is protected from LLM writes),
        // falling back to a per-workspace temp path if `.vikram` isn't creatable.
        let primary_db = ws.join(".vikram").join("codeindex.db");
        let mut idx = match CodeIndex::open(&ws, &primary_db) {
            Ok(idx) => idx,
            Err(_) => {
                let hash = &sha256_hex(ws.to_string_lossy().as_bytes())[..16];
                let fallback_db = std::env::temp_dir().join(format!("vikram-codeindex-{hash}.db"));
                CodeIndex::open(&ws, &fallback_db).map_err(|e| {
                    ToolError::ExecutionFailed(format!("failed opening code index: {e}"))
                })?
            }
        };
        idx.index(INDEX_EXCLUDES)
            .map_err(|e| ToolError::ExecutionFailed(format!("failed indexing workspace: {e}")))?;
        f(&idx).map_err(|e| ToolError::ExecutionFailed(format!("code index query failed: {e}")))
    })
    .await
    .map_err(|e| ToolError::ExecutionFailed(format!("code index task failed: {e}")))?
}

/// Searches indexed symbols across the workspace (`code.symbols`).
#[derive(Debug, Default, Clone, Copy)]
pub struct CodeSymbolsTool;

#[async_trait]
impl Tool for CodeSymbolsTool {
    fn name(&self) -> &str {
        "code.symbols"
    }

    fn description(&self) -> &str {
        "Search indexed workspace symbols (functions, structs, traits, methods, classes) by name substring, up to limit (default 25, max 100); the index covers the workspace minus target, node_modules, .git, and .vikram. Use to locate definitions across the repo without a language server; skip for regex text matches (search.grep) or column-accurate call sites (lsp.references)."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "query": { "type": "string", "description": "Symbol name substring to search for" },
                "limit": { "type": "integer", "minimum": 1, "maximum": 100, "default": 25 }
            },
            "required": ["query"]
        })
    }

    fn effect_class(&self, _input: &Value) -> ToolEffectClass {
        ToolEffectClass::PureRead
    }

    fn conflict_key(&self, _input: &Value) -> Option<String> {
        None
    }

    async fn execute(&self, input: Value, ctx: ToolContext) -> Result<ToolOutput, ToolError> {
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        let query = require_non_empty_string(&input, "query")?;
        let limit = input
            .get("limit")
            .and_then(Value::as_u64)
            .map(|n| n.clamp(1, 100) as usize)
            .unwrap_or(25);

        let symbols = with_code_index(&ctx.workspace_root, move |idx| {
            idx.search_symbols(&query, limit)
        })
        .await?;

        if symbols.is_empty() {
            return Ok(ToolOutput::ok("(no matching symbols)".to_owned()));
        }
        let lines: Vec<String> = symbols.iter().map(format_symbol_line).collect();
        Ok(ToolOutput::ok(lines.join("\n")))
    }
}

/// Lists structural symbol outline for a workspace file or directory (`code.outline`).
#[derive(Debug, Default, Clone, Copy)]
pub struct CodeOutlineTool;

#[async_trait]
impl Tool for CodeOutlineTool {
    fn name(&self) -> &str {
        "code.outline"
    }

    fn description(&self) -> &str {
        "Show the structural symbol outline (definitions, kinds, line ranges, signatures) for a workspace file or directory, up to limit (default 50, max 200). Use to understand a file's or module's shape before reading code in full; skip for a single small file you can read with fs.read, or for searching by name (code.symbols)."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "Workspace-contained file or directory path" },
                "limit": { "type": "integer", "minimum": 1, "maximum": 200, "default": 50 }
            },
            "required": ["path"]
        })
    }

    fn effect_class(&self, _input: &Value) -> ToolEffectClass {
        ToolEffectClass::PureRead
    }

    fn conflict_key(&self, _input: &Value) -> Option<String> {
        None
    }

    async fn execute(&self, input: Value, ctx: ToolContext) -> Result<ToolOutput, ToolError> {
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        let raw_path = require_non_empty_string(&input, "path")?;
        let limit = input
            .get("limit")
            .and_then(Value::as_u64)
            .map(|n| n.clamp(1, 200) as usize)
            .unwrap_or(50);

        let resolved = resolve_workspace_path(&raw_path, &ctx.workspace_root)?;
        let ws_canon = std::fs::canonicalize(&ctx.workspace_root)
            .unwrap_or_else(|_| lexical_normalize(&ctx.workspace_root));
        let rel = resolved.strip_prefix(&ws_canon).unwrap_or(&resolved);
        let rel_str = {
            let s = rel.to_string_lossy().replace('\\', "/");
            if s.is_empty() { ".".to_owned() } else { s }
        };

        let rel_for_msg = rel_str.clone();
        let symbols = with_code_index(&ctx.workspace_root, move |idx| {
            idx.symbols_in_path(&rel_str, limit)
        })
        .await?;

        if symbols.is_empty() {
            return Ok(ToolOutput::ok(format!(
                "(no symbols indexed in `{rel_for_msg}`)"
            )));
        }
        let lines: Vec<String> = symbols.iter().map(format_symbol_line).collect();
        Ok(ToolOutput::ok(lines.join("\n")))
    }
}

/// Finds definitions and per-file reference counts for a symbol (`code.references`).
#[derive(Debug, Default, Clone, Copy)]
pub struct CodeReferencesTool;

#[async_trait]
impl Tool for CodeReferencesTool {
    fn name(&self) -> &str {
        "code.references"
    }

    fn description(&self) -> &str {
        "Find definitions of an exact symbol name plus per-file reference hit counts across the indexed workspace. Use to see where a symbol is defined and how widely it is used; use lsp.references instead when you need exact column-accurate reference locations from a language server, or search.grep for arbitrary text matches."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "symbol": { "type": "string", "description": "Exact symbol name to look up" }
            },
            "required": ["symbol"]
        })
    }

    fn effect_class(&self, _input: &Value) -> ToolEffectClass {
        ToolEffectClass::PureRead
    }

    fn conflict_key(&self, _input: &Value) -> Option<String> {
        None
    }

    async fn execute(&self, input: Value, ctx: ToolContext) -> Result<ToolOutput, ToolError> {
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        let symbol = require_non_empty_string(&input, "symbol")?;

        let (defs, refs) = with_code_index(&ctx.workspace_root, move |idx| {
            let defs = idx.definitions_of(&symbol)?;
            let refs = idx.reference_counts(&symbol)?;
            Ok((defs, refs))
        })
        .await?;

        let mut out = String::new();
        out.push_str("Definitions:\n");
        if defs.is_empty() {
            out.push_str("  (none)\n");
        } else {
            for sym in &defs {
                out.push_str("  ");
                out.push_str(&format_symbol_line(sym));
                out.push('\n');
            }
        }

        out.push_str("References:\n");
        if refs.is_empty() {
            out.push_str("  (none)");
        } else {
            let ref_lines: Vec<String> = refs
                .into_iter()
                .map(|(file, count)| format!("  {file} ({count} hits)"))
                .collect();
            out.push_str(&ref_lines.join("\n"));
        }

        Ok(ToolOutput::ok(out))
    }
}

/// Generates a PageRank-ranked repository structural map within a token budget (`code.repomap`).
#[derive(Debug, Default, Clone, Copy)]
pub struct CodeRepoMapTool;

#[async_trait]
impl Tool for CodeRepoMapTool {
    fn name(&self) -> &str {
        "code.repomap"
    }

    fn description(&self) -> &str {
        "Build a ranked repository symbol map ordered by definition and reference importance within a token budget (default 1500, max 8000). Use at the start of unfamiliar-repo exploration for a compact structural orientation; skip once you know where to look and use code.symbols or code.outline for targeted queries."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "budget": { "type": "integer", "minimum": 1, "maximum": 8000, "default": 1500 }
            }
        })
    }

    fn effect_class(&self, _input: &Value) -> ToolEffectClass {
        ToolEffectClass::PureRead
    }

    fn conflict_key(&self, _input: &Value) -> Option<String> {
        None
    }

    async fn execute(&self, input: Value, ctx: ToolContext) -> Result<ToolOutput, ToolError> {
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        let budget = input
            .get("budget")
            .and_then(Value::as_u64)
            .map(|n| n.clamp(1, 8000) as usize)
            .unwrap_or(1500);

        let map = with_code_index(&ctx.workspace_root, move |idx| idx.repo_map(budget)).await?;

        if map.trim().is_empty() {
            return Ok(ToolOutput::ok("(repository map is empty)".to_owned()));
        }
        Ok(ToolOutput::ok(map))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::Arc;
    use tempfile::TempDir;
    use tokio_util::sync::CancellationToken;
    use vikram_kernel::{CapabilityLease, KernelStore, now_ms};
    use vikram_loop::{FileStampTracker, PathLockTable};

    async fn make_ctx(root: &Path, store_dir: &Path) -> ToolContext {
        let now = now_ms();
        let store = KernelStore::open(store_dir.join("kernel.db"))
            .await
            .unwrap();
        ToolContext {
            session_id: "ses-codeindex-test".to_owned(),
            step_seq: 1,
            workspace_root: root.to_path_buf(),
            cancel: CancellationToken::new(),
            store,
            locks: Arc::new(PathLockTable::new()),
            stamps: Arc::new(FileStampTracker::new()),
            lease: CapabilityLease::new_root(now, now + 60_000, None, Vec::new(), false, 1),
            pre_approved: false,
        }
    }

    fn sample_workspace() -> (TempDir, PathBuf, TempDir) {
        let ws = tempfile::Builder::new()
            .prefix("vikram-codeindex-test-")
            .tempdir_in("/tmp")
            .unwrap_or_else(|_| TempDir::new().unwrap());
        let project = ws.path().join("project");
        let store_dir = TempDir::new().unwrap();
        std::fs::create_dir_all(project.join("src")).unwrap();
        std::fs::write(
            project.join("src/lib.rs"),
            "pub struct Config {\n    pub port: u16,\n}\n\npub fn compute_score(x: i32) -> i32 {\n    x * 2\n}\n",
        )
        .unwrap();
        std::fs::write(
            project.join("src/main.rs"),
            "fn main() {\n    let a = compute_score(3);\n    let b = compute_score(a);\n    println!(\"{b}\");\n}\n",
        )
        .unwrap();
        (ws, project, store_dir)
    }

    #[tokio::test]
    async fn code_symbols_outline_references_and_repomap_work() {
        let (_ws_guard, project, store_dir) = sample_workspace();
        let ctx = make_ctx(&project, store_dir.path()).await;

        let symbols_out = CodeSymbolsTool
            .execute(
                json!({ "query": "compute_score", "limit": 10 }),
                ctx.clone(),
            )
            .await
            .unwrap();
        assert!(!symbols_out.is_error);
        assert!(symbols_out.text.contains("compute_score"));
        assert!(symbols_out.text.contains("src/lib.rs"));
        assert!(symbols_out.text.contains("[function]"));

        let outline_out = CodeOutlineTool
            .execute(json!({ "path": "src/lib.rs" }), ctx.clone())
            .await
            .unwrap();
        assert!(outline_out.text.contains("Config"));
        assert!(outline_out.text.contains("compute_score"));

        let refs_out = CodeReferencesTool
            .execute(json!({ "symbol": "compute_score" }), ctx.clone())
            .await
            .unwrap();
        assert!(refs_out.text.contains("Definitions:"));
        assert!(refs_out.text.contains("src/lib.rs"));
        assert!(refs_out.text.contains("References:"));
        assert!(refs_out.text.contains("src/main.rs (2 hits)"));

        let repomap_out = CodeRepoMapTool
            .execute(json!({ "budget": 1500 }), ctx)
            .await
            .unwrap();
        assert!(repomap_out.text.contains("src/lib.rs"));
        assert!(repomap_out.text.contains("compute_score"));
    }

    #[tokio::test]
    async fn code_outline_rejects_protected_and_escaping_paths() {
        let (_ws_guard, project, store_dir) = sample_workspace();
        std::fs::write(project.join(".env"), "SECRET=abc\n").unwrap();
        let ctx = make_ctx(&project, store_dir.path()).await;

        let env_err = CodeOutlineTool
            .execute(json!({ "path": ".env" }), ctx.clone())
            .await
            .unwrap_err();
        assert!(matches!(env_err, ToolError::CapabilityDenied(_)));

        let escape_err = CodeOutlineTool
            .execute(json!({ "path": "../outside" }), ctx)
            .await
            .unwrap_err();
        assert!(matches!(escape_err, ToolError::CapabilityDenied(_)));
    }
}
