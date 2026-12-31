//! Structural repository intelligence: tree-sitter parsing, symbol extraction,
//! reference graph, PageRank-ish file ranking, persisted SQLite index, incremental updates.

pub mod classify;
pub mod graph;
pub mod query;
pub mod wal;

pub use classify::{FileClassification, FileRole, classify_file, is_generated_file, sha256_hex};
pub use graph::{
    AMBIGUOUS_NAME_CEILING, GraphEdge, GraphNode, TraversalDirection, TraversalResult,
};
pub use query::{ParsedQuery, kind_label, parse_query};
pub use wal::{DEFAULT_WAL_VALVE_BYTES, WalCheckpointValve};

use ignore::WalkBuilder;
use rusqlite::{Connection, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use thiserror::Error;
use tree_sitter::StreamingIterator;

#[derive(Debug, Error)]
pub enum IndexError {
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("sqlite: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("{0}")]
    Other(String),
}

pub type Result<T> = std::result::Result<T, IndexError>;

/// Upper bound on ref edges recorded per symbol name; a common name like `new`
/// would otherwise appear in nearly every file.
const MAX_REFS_PER_SYMBOL: usize = 256;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum SymbolKind {
    Function,
    Method,
    Struct,
    Class,
    Enum,
    Trait,
    Interface,
    Module,
    Const,
    Type,
    Impl,
    Other(String),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Symbol {
    pub name: String,
    pub kind: SymbolKind,
    pub file: PathBuf,
    pub start_line: usize,
    pub end_line: usize,
    pub signature: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FileEntry {
    pub path: PathBuf,
    pub language: String,
    pub mtime_ms: i64,
    pub size: u64,
    pub symbols: Vec<Symbol>,
}

pub struct CodeIndex {
    conn: Connection,
    root: PathBuf,
    db_path: PathBuf,
}

impl CodeIndex {
    pub fn open(root: &Path, db_path: &Path) -> Result<Self> {
        if let Some(parent) = db_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(db_path)?;
        conn.execute_batch(
            "PRAGMA foreign_keys = ON;
            CREATE TABLE IF NOT EXISTS files (
                path TEXT PRIMARY KEY,
                language TEXT NOT NULL,
                mtime_ms INTEGER NOT NULL,
                size INTEGER NOT NULL,
                content_hash TEXT NOT NULL DEFAULT ''
            );
            CREATE TABLE IF NOT EXISTS symbols (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                file TEXT NOT NULL,
                name TEXT NOT NULL,
                kind TEXT NOT NULL,
                start_line INTEGER NOT NULL,
                end_line INTEGER NOT NULL,
                signature TEXT,
                FOREIGN KEY(file) REFERENCES files(path) ON DELETE CASCADE
            );
            CREATE INDEX IF NOT EXISTS idx_symbols_name ON symbols(name);
            CREATE INDEX IF NOT EXISTS idx_symbols_file ON symbols(file);
            CREATE TABLE IF NOT EXISTS refs (
                from_file TEXT NOT NULL,
                to_symbol TEXT NOT NULL,
                hits INTEGER NOT NULL DEFAULT 1
            );
            CREATE INDEX IF NOT EXISTS idx_refs_sym ON refs(to_symbol);
            CREATE TABLE IF NOT EXISTS edges (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                source_id INTEGER NOT NULL,
                target_id INTEGER NOT NULL,
                kind TEXT NOT NULL,
                line INTEGER NOT NULL DEFAULT 0,
                col INTEGER NOT NULL DEFAULT 0,
                provenance TEXT NOT NULL DEFAULT 'heuristic',
                FOREIGN KEY(source_id) REFERENCES symbols(id) ON DELETE CASCADE,
                FOREIGN KEY(target_id) REFERENCES symbols(id) ON DELETE CASCADE
            );
            CREATE INDEX IF NOT EXISTS idx_edges_source ON edges(source_id, kind, target_id, line, col);
            CREATE INDEX IF NOT EXISTS idx_edges_target ON edges(target_id, kind, source_id, line, col);",
        )?;
        // Older databases stored one edge per (file, symbol); add the occurrence
        // counter so reference counts survive an upgrade.
        let has_hits = {
            let mut stmt = conn.prepare("PRAGMA table_info(refs)")?;
            let rows = stmt.query_map([], |r| r.get::<_, String>(1))?;
            rows.filter_map(|r| r.ok()).any(|name| name == "hits")
        };
        if !has_hits {
            conn.execute(
                "ALTER TABLE refs ADD COLUMN hits INTEGER NOT NULL DEFAULT 1",
                [],
            )?;
        }
        // Migrate older `files` tables lacking `content_hash`.
        let has_content_hash = {
            let mut stmt = conn.prepare("PRAGMA table_info(files)")?;
            let rows = stmt.query_map([], |r| r.get::<_, String>(1))?;
            rows.filter_map(|r| r.ok())
                .any(|name| name == "content_hash")
        };
        if !has_content_hash {
            conn.execute(
                "ALTER TABLE files ADD COLUMN content_hash TEXT NOT NULL DEFAULT ''",
                [],
            )?;
        }
        Ok(Self {
            conn,
            root: root.to_path_buf(),
            db_path: db_path.to_path_buf(),
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Index (or re-index) the repository. Skips fixtures/generated files,
    /// skips unchanged files via `(mtime_ms, size)` and `content_hash`, and
    /// gates global edge re-binding on `changed_names`.
    pub fn index(&mut self, exclude: &[&str]) -> Result<IndexStats> {
        let mut stats = IndexStats::default();
        let mut valve = WalCheckpointValve::with_default_threshold(&self.db_path);
        valve.begin_bulk(&self.conn)?;

        let exclude_parts: Vec<Vec<String>> = exclude
            .iter()
            .map(|e| {
                e.split(['/', '\\'])
                    .filter(|part| !part.is_empty())
                    .map(str::to_string)
                    .collect::<Vec<_>>()
            })
            .filter(|parts| !parts.is_empty())
            .collect();
        let root_for_filter = self.root.clone();
        let mut walker = WalkBuilder::new(&self.root);
        walker
            .hidden(true)
            .git_ignore(true)
            .git_global(false)
            .git_exclude(true)
            .require_git(false)
            .parents(false)
            .filter_entry(move |entry| {
                let path = entry.path();
                path == root_for_filter.as_path()
                    || !is_excluded(path, &root_for_filter, &exclude_parts)
            });

        let mut current: BTreeSet<PathBuf> = BTreeSet::new();
        for entry in walker.build().filter_map(|e| e.ok()) {
            if !entry.file_type().is_some_and(|ft| ft.is_file()) {
                continue;
            }
            let path = entry.path();
            if !is_source(path) {
                continue;
            }
            let rel = path
                .strip_prefix(&self.root)
                .unwrap_or(path)
                .to_string_lossy()
                .replace('\\', "/");
            let classification = classify_file(&rel);
            if matches!(classification.role, FileRole::Fixture | FileRole::Generated) {
                stats.skipped_scoping += 1;
                continue;
            }
            current.insert(path.to_path_buf());
        }

        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;

        let mut changed_names: BTreeSet<String> = BTreeSet::new();

        let existing: Vec<String> = {
            let mut stmt = tx.prepare("SELECT path FROM files")?;
            let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
            rows.filter_map(|r| r.ok()).collect()
        };
        {
            let mut sel_old_names =
                tx.prepare("SELECT DISTINCT name FROM symbols WHERE file = ?1")?;
            let mut del_file = tx.prepare("DELETE FROM files WHERE path = ?1")?;
            let mut del_syms = tx.prepare("DELETE FROM symbols WHERE file = ?1")?;
            let mut del_refs = tx.prepare("DELETE FROM refs WHERE from_file = ?1")?;
            for p in &existing {
                let abs = self.root.join(p);
                if !current.contains(&abs) {
                    if let Ok(rows) = sel_old_names.query_map(params![p], |r| r.get::<_, String>(0))
                    {
                        for name in rows.flatten() {
                            changed_names.insert(name);
                        }
                    }
                    del_file.execute(params![p])?;
                    del_syms.execute(params![p])?;
                    del_refs.execute(params![p])?;
                    stats.removed += 1;
                }
            }
        }

        let mut indexed_files: Vec<(String, String)> = Vec::new();
        {
            let mut sel_file =
                tx.prepare("SELECT mtime_ms, size, content_hash FROM files WHERE path = ?1")?;
            let mut upd_mtime = tx.prepare("UPDATE files SET mtime_ms = ?2 WHERE path = ?1")?;
            let mut upsert_file = tx.prepare(
                "INSERT INTO files(path, language, mtime_ms, size, content_hash) VALUES (?1,?2,?3,?4,?5)
                 ON CONFLICT(path) DO UPDATE SET language=excluded.language, mtime_ms=excluded.mtime_ms, size=excluded.size, content_hash=excluded.content_hash",
            )?;
            let mut sel_old_syms =
                tx.prepare("SELECT id, name, kind FROM symbols WHERE file = ?1 ORDER BY id")?;
            let mut upd_sym = tx.prepare(
                "UPDATE symbols SET start_line = ?2, end_line = ?3, signature = ?4 WHERE id = ?1",
            )?;
            let mut del_syms = tx.prepare("DELETE FROM symbols WHERE file = ?1")?;
            let mut ins_sym = tx.prepare(
                "INSERT INTO symbols(file, name, kind, start_line, end_line, signature) VALUES (?1,?2,?3,?4,?5,?6)",
            )?;

            for path in &current {
                let meta = match fs::metadata(path) {
                    Ok(m) => m,
                    Err(_) => continue,
                };
                let mtime_ms = meta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| d.as_millis() as i64)
                    .unwrap_or(0);
                let size = meta.len();
                let rel = path
                    .strip_prefix(&self.root)
                    .unwrap_or(path)
                    .to_string_lossy()
                    .replace('\\', "/");

                let stored: Option<(i64, i64, String)> = sel_file
                    .query_row(params![rel], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                    .ok();
                if let Some((stored_mtime, stored_size, ref stored_hash)) = stored
                    && stored_mtime == mtime_ms
                    && stored_size == size as i64
                    && !stored_hash.is_empty()
                {
                    stats.unchanged += 1;
                    continue;
                }

                let language = language_of(path).to_string();
                let content = match fs::read_to_string(path) {
                    Ok(c) => c,
                    Err(_) => continue,
                };
                let content_hash = sha256_hex(content.as_bytes());
                if let Some((_stored_mtime, stored_size, ref stored_hash)) = stored
                    && stored_size == size as i64
                    && !stored_hash.is_empty()
                    && stored_hash == &content_hash
                {
                    upd_mtime.execute(params![rel, mtime_ms])?;
                    stats.unchanged += 1;
                    continue;
                }

                let symbols = extract_symbols(path, &language, &content);
                let old_syms: Vec<(i64, String, String)> = sel_old_syms
                    .query_map(params![rel], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                    .filter_map(|r| r.ok())
                    .collect();

                let old_names: BTreeSet<String> =
                    old_syms.iter().map(|(_, n, _)| n.clone()).collect();
                let new_names: BTreeSet<String> = symbols.iter().map(|s| s.name.clone()).collect();
                for name in old_names.symmetric_difference(&new_names) {
                    changed_names.insert(name.clone());
                }

                upsert_file.execute(params![rel, language, mtime_ms, size as i64, content_hash])?;

                let same_shape = old_syms.len() == symbols.len()
                    && old_syms
                        .iter()
                        .zip(symbols.iter())
                        .all(|((_, oname, okind), sym)| {
                            oname == &sym.name && okind == &format!("{:?}", sym.kind)
                        });
                if same_shape && !old_syms.is_empty() {
                    for ((id, _, _), s) in old_syms.iter().zip(symbols.iter()) {
                        upd_sym.execute(params![
                            id,
                            s.start_line as i64,
                            s.end_line as i64,
                            s.signature
                        ])?;
                    }
                } else {
                    del_syms.execute(params![rel])?;
                    for s in &symbols {
                        ins_sym.execute(params![
                            rel,
                            s.name,
                            format!("{:?}", s.kind),
                            s.start_line as i64,
                            s.end_line as i64,
                            s.signature
                        ])?;
                    }
                }

                indexed_files.push((rel, content));
                stats.indexed += 1;
                stats.symbols += symbols.len();
                const WAL_CHECKPOINT_INTERVAL_FILES: usize = 64;
                if stats.indexed % WAL_CHECKPOINT_INTERVAL_FILES == 0 {
                    valve.maybe_checkpoint(&tx)?;
                }
            }
        }

        if stats.indexed > 0 || stats.removed > 0 {
            let needs_global_rebind = !changed_names.is_empty() || stats.removed > 0;
            stats.global_rebind_skipped = !needs_global_rebind;
            stats.changed_names = changed_names.iter().cloned().collect();

            // Build symbol name -> [(id, file)] lookup for edge binding.
            let mut name_to_ids: HashMap<String, Vec<(i64, String)>> = HashMap::new();
            let mut file_to_syms: HashMap<String, Vec<SymbolWithId>> = HashMap::new();
            {
                let mut stmt = tx.prepare(
                    "SELECT id, file, name, start_line, end_line FROM symbols ORDER BY file, start_line, id",
                )?;
                let rows = stmt.query_map([], |r| {
                    Ok(SymbolWithId {
                        id: r.get(0)?,
                        file: r.get(1)?,
                        name: r.get(2)?,
                        start_line: r.get::<_, i64>(3)?.max(1) as usize,
                        end_line: r.get::<_, i64>(4)?.max(1) as usize,
                    })
                })?;
                for sym in rows.flatten() {
                    name_to_ids
                        .entry(sym.name.clone())
                        .or_default()
                        .push((sym.id, sym.file.clone()));
                    file_to_syms.entry(sym.file.clone()).or_default().push(sym);
                }
            }

            if needs_global_rebind {
                let symbol_names: BTreeSet<String> = name_to_ids.keys().cloned().collect();
                tx.execute("DELETE FROM refs", [])?;
                tx.execute("DELETE FROM edges", [])?;

                let mut ref_edges: BTreeMap<(String, String), usize> = BTreeMap::new();
                let mut per_symbol: HashMap<String, usize> = HashMap::new();
                let mut sym_edges: Vec<(i64, i64, &'static str, usize, usize)> = Vec::new();

                for path in &current {
                    let Ok(content) = fs::read_to_string(path) else {
                        continue;
                    };
                    let rel = path
                        .strip_prefix(&self.root)
                        .unwrap_or(path)
                        .to_string_lossy()
                        .replace('\\', "/");

                    collect_file_refs(
                        &rel,
                        &content,
                        &symbol_names,
                        &mut per_symbol,
                        &mut ref_edges,
                    );
                    if let Some(syms) = file_to_syms.get(&rel) {
                        extract_file_edges(&rel, &content, syms, &name_to_ids, &mut sym_edges);
                    }
                }

                let mut ins_ref =
                    tx.prepare("INSERT INTO refs(from_file, to_symbol, hits) VALUES (?1,?2,?3)")?;
                for ((from_file, to_symbol), hits) in &ref_edges {
                    ins_ref.execute(params![from_file, to_symbol, *hits as i64])?;
                }

                let mut ins_edge = tx.prepare(
                    "INSERT INTO edges(source_id, target_id, kind, line, col, provenance) VALUES (?1,?2,?3,?4,?5,?6)",
                )?;
                for (src_id, tgt_id, kind, line, col) in &sym_edges {
                    ins_edge.execute(params![
                        src_id,
                        tgt_id,
                        kind,
                        *line as i64,
                        *col as i64,
                        "tree-sitter"
                    ])?;
                }
            } else {
                // Comment/whitespace/body-only edit with no changed symbol names:
                // skip global re-binding and update only the modified files' own outgoing refs/edges.
                let symbol_names: BTreeSet<String> = name_to_ids.keys().cloned().collect();
                let mut del_refs_file = tx.prepare("DELETE FROM refs WHERE from_file = ?1")?;
                let mut del_edges_file = tx.prepare(
                    "DELETE FROM edges WHERE source_id IN (SELECT id FROM symbols WHERE file = ?1)",
                )?;
                let mut ins_ref =
                    tx.prepare("INSERT INTO refs(from_file, to_symbol, hits) VALUES (?1,?2,?3)")?;
                let mut ins_edge = tx.prepare(
                    "INSERT INTO edges(source_id, target_id, kind, line, col, provenance) VALUES (?1,?2,?3,?4,?5,?6)",
                )?;

                for (rel, content) in &indexed_files {
                    del_refs_file.execute(params![rel])?;
                    del_edges_file.execute(params![rel])?;

                    let mut ref_edges: BTreeMap<(String, String), usize> = BTreeMap::new();
                    let mut per_symbol: HashMap<String, usize> = HashMap::new();
                    collect_file_refs(rel, content, &symbol_names, &mut per_symbol, &mut ref_edges);
                    for ((from_file, to_symbol), hits) in &ref_edges {
                        ins_ref.execute(params![from_file, to_symbol, *hits as i64])?;
                    }

                    if let Some(syms) = file_to_syms.get(rel) {
                        let mut sym_edges = Vec::new();
                        extract_file_edges(rel, content, syms, &name_to_ids, &mut sym_edges);
                        for (src_id, tgt_id, kind, line, col) in &sym_edges {
                            ins_edge.execute(params![
                                src_id,
                                tgt_id,
                                kind,
                                *line as i64,
                                *col as i64,
                                "tree-sitter"
                            ])?;
                        }
                    }
                }
            }
        }

        tx.commit()?;
        valve.maybe_checkpoint(&self.conn)?;
        valve.finish_bulk(&self.conn)?;
        Ok(stats)
    }

    pub fn is_indexed(&self) -> Result<bool> {
        let n: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM files", [], |r| r.get(0))?;
        Ok(n > 0)
    }

    /// Heuristic "contains" check for reference lookup: a file references a symbol
    /// when the symbol name appears as a token in it. Cheap and honest; the refs
    /// table built in `index()` uses the same rule.
    pub fn references_of(&self, symbol: &str) -> Result<Vec<String>> {
        let mut stmt = self
            .conn
            .prepare("SELECT DISTINCT from_file FROM refs WHERE to_symbol = ?1")?;
        let rows = stmt.query_map(params![symbol], |r| r.get::<_, String>(0))?;
        Ok(rows.filter_map(|r| r.ok()).collect())
    }

    /// Reference counts per file, sorted by path: how many times `symbol` appears
    /// as a token in each file that mentions it. Unlike `references_of` (kept for
    /// compatibility) this exposes the frequency, which is the useful signal when
    /// deciding which call sites matter.
    pub fn reference_counts(&self, symbol: &str) -> Result<Vec<(String, usize)>> {
        let mut stmt = self.conn.prepare(
            "SELECT from_file, SUM(hits) FROM refs WHERE to_symbol = ?1
             GROUP BY from_file ORDER BY from_file",
        )?;
        let rows = stmt.query_map(params![symbol], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
        })?;
        Ok(rows
            .filter_map(|r| r.ok())
            .map(|(file, hits)| (file, hits.max(0) as usize))
            .collect())
    }

    /// Definitions for a name, preferring exact matches.
    pub fn definitions_of(&self, name: &str) -> Result<Vec<Symbol>> {
        let mut out = self.search_symbols(name, 50)?;
        out.sort_by_key(|s| (s.name != name, s.name.clone(), s.file.clone()));
        Ok(out)
    }

    /// Ranked context snippet for a query string: definition matches first, then
    /// other symbol-name hits, then a repo-map slice. Returns "" when the index is
    /// empty (caller falls back to grep).
    pub fn ranked_context(&self, query: &str, limit: usize) -> Result<String> {
        if !self.is_indexed()? {
            return Ok(String::new());
        }
        let mut lines = Vec::new();
        for s in self.definitions_of(query)? {
            let line = format!(
                "{:?} {} {}:{}",
                s.kind,
                s.name,
                s.file.display(),
                s.start_line
            );
            if !lines.contains(&line) {
                lines.push(line);
            }
        }
        // Reference files add the "who uses this" half of the picture; the count
        // is the weight, so a symbol used five times in one file outranks a
        // passing mention in another.
        for (f, count) in self.reference_counts(query).unwrap_or_default() {
            lines.push(format!("referenced in {f} ({count})"));
        }
        if lines.len() > limit {
            lines.truncate(limit);
        }
        Ok(lines.join("\n"))
    }

    pub fn search_symbols(&self, query: &str, limit: usize) -> Result<Vec<Symbol>> {
        let mut stmt = self.conn.prepare(
            "SELECT file, name, kind, start_line, end_line, signature FROM symbols WHERE name LIKE ?1 ESCAPE '\\' LIMIT ?2",
        )?;
        let pattern = format!("%{}%", escape_like(query));
        let rows = stmt.query_map(params![pattern, limit as i64], |r| {
            Ok(Symbol {
                file: PathBuf::from(r.get::<_, String>(0)?),
                name: r.get(1)?,
                kind: parse_kind(&r.get::<_, String>(2)?),
                start_line: r.get::<_, i64>(3)? as usize,
                end_line: r.get::<_, i64>(4)? as usize,
                signature: r.get(5)?,
            })
        })?;
        Ok(rows.filter_map(|r| r.ok()).collect())
    }

    /// Search symbols using field-qualified syntax (`kind:`, `lang:`, `path:`, `name:`)
    /// composed with free-text substring matching on `symbols.name`.
    pub fn search_symbols_qualified(&self, query: &str, limit: usize) -> Result<Vec<Symbol>> {
        let parsed = parse_query(query);
        if !parsed.has_filters() {
            return self.search_symbols(&parsed.text, limit);
        }

        let mut clauses: Vec<String> = Vec::new();
        let mut bind_values: Vec<rusqlite::types::Value> = Vec::new();

        if !parsed.kinds.is_empty() {
            let mut sub = Vec::with_capacity(parsed.kinds.len());
            for k in &parsed.kinds {
                bind_values.push(rusqlite::types::Value::Text(format!("{k:?}")));
                sub.push(format!("s.kind = ?{}", bind_values.len()));
            }
            clauses.push(format!("({})", sub.join(" OR ")));
        }

        if !parsed.languages.is_empty() {
            let mut sub = Vec::with_capacity(parsed.languages.len());
            for lang in &parsed.languages {
                bind_values.push(rusqlite::types::Value::Text(lang.clone()));
                sub.push(format!("LOWER(f.language) = ?{}", bind_values.len()));
            }
            clauses.push(format!("({})", sub.join(" OR ")));
        }

        if !parsed.path_filters.is_empty() {
            let mut sub = Vec::with_capacity(parsed.path_filters.len());
            for pf in &parsed.path_filters {
                let pat = format!("%{}%", escape_like(&pf.to_ascii_lowercase()));
                bind_values.push(rusqlite::types::Value::Text(pat));
                sub.push(format!(
                    "LOWER(s.file) LIKE ?{} ESCAPE '\\'",
                    bind_values.len()
                ));
            }
            clauses.push(format!("({})", sub.join(" OR ")));
        }

        if !parsed.name_filters.is_empty() {
            let mut sub = Vec::with_capacity(parsed.name_filters.len());
            for nf in &parsed.name_filters {
                let pat = format!("%{}%", escape_like(&nf.to_ascii_lowercase()));
                bind_values.push(rusqlite::types::Value::Text(pat));
                sub.push(format!(
                    "LOWER(s.name) LIKE ?{} ESCAPE '\\'",
                    bind_values.len()
                ));
            }
            clauses.push(format!("({})", sub.join(" OR ")));
        }

        if !parsed.text.is_empty() {
            let pat = format!("%{}%", escape_like(&parsed.text.to_ascii_lowercase()));
            bind_values.push(rusqlite::types::Value::Text(pat));
            clauses.push(format!(
                "LOWER(s.name) LIKE ?{} ESCAPE '\\'",
                bind_values.len()
            ));
        }

        let where_sql = if clauses.is_empty() {
            String::new()
        } else {
            format!("WHERE {}", clauses.join(" AND "))
        };
        bind_values.push(rusqlite::types::Value::Integer(limit as i64));
        let sql = format!(
            "SELECT s.file, s.name, s.kind, s.start_line, s.end_line, s.signature
             FROM symbols s
             JOIN files f ON f.path = s.file
             {where_sql}
             ORDER BY s.file, s.start_line
             LIMIT ?{}",
            bind_values.len()
        );

        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(bind_values.iter()), |r| {
            Ok(Symbol {
                file: PathBuf::from(r.get::<_, String>(0)?),
                name: r.get(1)?,
                kind: parse_kind(&r.get::<_, String>(2)?),
                start_line: r.get::<_, i64>(3)? as usize,
                end_line: r.get::<_, i64>(4)? as usize,
                signature: r.get(5)?,
            })
        })?;
        Ok(rows.filter_map(|r| r.ok()).collect())
    }

    /// Count exact definitions matching `name`.
    pub fn count_definitions(&self, name: &str) -> Result<usize> {
        let n: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM symbols WHERE name = ?1",
            params![name],
            |r| r.get(0),
        )?;
        Ok(n.max(0) as usize)
    }

    /// Level-batched BFS traversal of incoming callers up to `depth` hops.
    pub fn callers(&self, name: &str, depth: usize, limit: usize) -> Result<TraversalResult> {
        graph::traverse_bfs(&self.conn, name, TraversalDirection::Callers, depth, limit)
    }

    /// Level-batched BFS traversal of outgoing callees up to `depth` hops.
    pub fn callees(&self, name: &str, depth: usize, limit: usize) -> Result<TraversalResult> {
        graph::traverse_bfs(&self.conn, name, TraversalDirection::Callees, depth, limit)
    }

    /// Level-batched BFS traversal of transitive impact (callers) up to `depth` hops.
    pub fn impact(&self, name: &str, depth: usize, limit: usize) -> Result<TraversalResult> {
        graph::traverse_bfs(&self.conn, name, TraversalDirection::Impact, depth, limit)
    }

    pub fn symbols_in_path(&self, path: &str, limit: usize) -> Result<Vec<Symbol>> {
        let trimmed = path.trim();
        let rel = Path::new(trimmed)
            .strip_prefix(&self.root)
            .unwrap_or_else(|_| Path::new(trimmed));
        let mut norm = rel.to_string_lossy().replace('\\', "/");
        while let Some(rest) = norm.strip_prefix("./") {
            norm = rest.to_owned();
        }
        let norm = norm.trim_end_matches('/');

        let map_row = |r: &rusqlite::Row<'_>| {
            Ok(Symbol {
                file: PathBuf::from(r.get::<_, String>(0)?),
                name: r.get(1)?,
                kind: parse_kind(&r.get::<_, String>(2)?),
                start_line: r.get::<_, i64>(3)? as usize,
                end_line: r.get::<_, i64>(4)? as usize,
                signature: r.get(5)?,
            })
        };

        if norm.is_empty() || norm == "." {
            let mut stmt = self.conn.prepare(
                "SELECT file, name, kind, start_line, end_line, signature
                 FROM symbols
                 ORDER BY file, start_line
                 LIMIT ?1",
            )?;
            let rows = stmt.query_map(params![limit as i64], map_row)?;
            return Ok(rows.filter_map(|r| r.ok()).collect());
        }

        let dir_start = format!("{norm}/");
        let dir_end = format!("{norm}0");
        let mut stmt = self.conn.prepare(
            "SELECT file, name, kind, start_line, end_line, signature
             FROM symbols
             WHERE file = ?1 OR (file >= ?2 AND file < ?3)
             ORDER BY file, start_line
             LIMIT ?4",
        )?;
        let rows = stmt.query_map(params![norm, dir_start, dir_end, limit as i64], map_row)?;
        Ok(rows.filter_map(|r| r.ok()).collect())
    }

    pub fn repo_map(&self, token_budget: usize) -> Result<String> {
        // Rank files by symbol count + reference count.
        let mut file_scores: BTreeMap<String, f64> = BTreeMap::new();
        {
            let mut stmt = self
                .conn
                .prepare("SELECT file, COUNT(*) FROM symbols GROUP BY file")?;
            let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?;
            for r in rows.filter_map(|r| r.ok()) {
                *file_scores.entry(r.0).or_insert(0.0) += r.1 as f64;
            }
        }
        {
            let mut stmt = self.conn.prepare(
                "SELECT symbols.file, COUNT(*) FROM refs
                 JOIN symbols ON symbols.name = refs.to_symbol
                 GROUP BY symbols.file",
            )?;
            let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?;
            for r in rows.filter_map(|r| r.ok()) {
                // A file that defines a symbol used all over the repository is
                // more informative than one that merely defines many symbols.
                *file_scores.entry(r.0).or_insert(0.0) += r.1 as f64;
            }
        }

        // Build output sorted by score desc, trimmed to token budget (approx chars/4).
        let mut ranked: Vec<(String, f64)> = file_scores.into_iter().collect();
        ranked.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));

        let mut out = String::new();
        let mut used = 0usize;
        let budget_chars = token_budget * 4;
        for (file, _score) in ranked {
            // fetch symbols for file
            let mut stmt = self
                .conn
                .prepare("SELECT name, kind, start_line FROM symbols WHERE file = ?1")?;
            let rows = stmt.query_map(params![file], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                ))
            })?;
            let mut lines = Vec::new();
            lines.push(file.clone());
            for r in rows.filter_map(|r| r.ok()) {
                lines.push(format!("  {} {} (L{})", r.1, r.0, r.2));
            }
            let block = lines.join("\n") + "\n";
            if used + block.len() > budget_chars {
                // One very large file must not end the map while smaller files
                // still fit: skip it and keep scanning. Only stop once the budget
                // is nearly spent, so the tail of the ranking is not walked for
                // blocks that can never fit.
                if budget_chars.saturating_sub(used) < budget_chars / 10 {
                    break;
                }
                continue;
            }
            out.push_str(&block);
            used += block.len();
        }
        Ok(out)
    }
}

#[derive(Default, Debug)]
pub struct IndexStats {
    pub indexed: usize,
    pub unchanged: usize,
    pub removed: usize,
    pub symbols: usize,
    pub skipped_scoping: usize,
    pub global_rebind_skipped: bool,
    pub changed_names: Vec<String>,
}

struct SymbolWithId {
    id: i64,
    file: String,
    name: String,
    start_line: usize,
    end_line: usize,
}

fn collect_file_refs(
    rel: &str,
    content: &str,
    symbol_names: &BTreeSet<String>,
    per_symbol: &mut HashMap<String, usize>,
    edges: &mut BTreeMap<(String, String), usize>,
) {
    let mut matched: HashMap<&str, usize> = HashMap::new();
    for token in identifier_tokens(content) {
        if symbol_names.contains(token) {
            *matched.entry(token).or_insert(0) += 1;
        }
    }
    for (name, hits) in matched {
        if per_symbol.get(name).copied().unwrap_or(0) >= MAX_REFS_PER_SYMBOL {
            continue;
        }
        let key = (rel.to_string(), name.to_string());
        if edges.contains_key(&key) {
            continue;
        }
        *per_symbol.entry(name.to_string()).or_insert(0) += 1;
        edges.insert(key, hits);
    }
}

fn skip_quoted(bytes: &[u8], start: usize, quote: u8) -> usize {
    let mut i = start + 1;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            i = (i + 2).min(bytes.len());
            continue;
        }
        if bytes[i] == quote {
            return i + 1;
        }
        i += 1;
    }
    bytes.len()
}

fn is_rust_char_literal(bytes: &[u8], start: usize) -> bool {
    // `'x'` or `'\n'` / `'\x7f'` / `'\u{...}'`
    if start + 2 >= bytes.len() {
        return false;
    }
    if bytes[start + 1] == b'\\' {
        let mut i = start + 2;
        while i < bytes.len() && i <= start + 12 {
            if bytes[i] == b'\'' {
                return true;
            }
            i += 1;
        }
        false
    } else {
        bytes[start + 2] == b'\''
    }
}

fn extract_file_edges(
    rel: &str,
    content: &str,
    file_syms: &[SymbolWithId],
    name_to_ids: &HashMap<String, Vec<(i64, String)>>,
    out: &mut Vec<(i64, i64, &'static str, usize, usize)>,
) {
    if file_syms.is_empty() {
        return;
    }
    let is_rust = rel.ends_with(".rs");
    let mut seen = std::collections::HashSet::new();
    let mut in_block_comment = false;

    for (idx, line_str) in content.lines().enumerate() {
        let line_no = idx + 1;
        let bytes = line_str.as_bytes();
        let trimmed = line_str.trim_start();

        // Check spanning symbols, but still track block-comment state across all lines.
        let spanning: Vec<&SymbolWithId> = file_syms
            .iter()
            .filter(|s| s.start_line <= line_no && line_no <= s.end_line)
            .collect();

        // Skip standalone doc-comment continuation lines (`* ...` or `*`).
        if !in_block_comment && (trimmed == "*" || trimmed.starts_with("* ")) {
            continue;
        }

        let mut i = 0;
        while i < bytes.len() {
            if in_block_comment {
                if i + 1 < bytes.len() && bytes[i] == b'*' && bytes[i + 1] == b'/' {
                    in_block_comment = false;
                    i += 2;
                } else {
                    i += 1;
                }
                continue;
            }

            // Line comments: `//`, `--`, `#` (excluding Rust attributes `#[` / `#![`).
            if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'/' {
                break;
            }
            if i + 1 < bytes.len() && bytes[i] == b'-' && bytes[i + 1] == b'-' {
                break;
            }
            if bytes[i] == b'#' {
                let is_rust_attr = is_rust
                    && ((i + 1 < bytes.len() && bytes[i + 1] == b'[')
                        || (i + 2 < bytes.len() && bytes[i + 1] == b'!' && bytes[i + 2] == b'['));
                if !is_rust_attr {
                    break;
                }
            }

            // Block comment start: `/*`.
            if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
                in_block_comment = true;
                i += 2;
                continue;
            }

            // String / template / char literals.
            if bytes[i] == b'"' || bytes[i] == b'`' {
                i = skip_quoted(bytes, i, bytes[i]);
                continue;
            }
            if bytes[i] == b'\'' && (!is_rust || is_rust_char_literal(bytes, i)) {
                i = skip_quoted(bytes, i, b'\'');
                continue;
            }

            if spanning.is_empty() {
                i += 1;
                continue;
            }

            if !(bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
                continue;
            }
            let start = i;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            let tok = &line_str[start..i];
            let Some(targets) = name_to_ids.get(tok) else {
                continue;
            };
            if targets.len() > AMBIGUOUS_NAME_CEILING {
                continue;
            }

            // Look ahead past spaces for `(` to distinguish `calls` vs `references`.
            let mut j = i;
            while j < bytes.len() && bytes[j] == b' ' {
                j += 1;
            }
            let edge_kind = if j < bytes.len() && bytes[j] == b'(' {
                "calls"
            } else {
                "references"
            };
            let col = start + 1;

            let same_file_targets: Vec<i64> = targets
                .iter()
                .filter(|(_, f)| f == rel)
                .map(|(id, _)| *id)
                .collect();
            let chosen_targets: Vec<i64> = if !same_file_targets.is_empty() {
                same_file_targets
            } else {
                targets.iter().map(|(id, _)| *id).collect()
            };

            for src in &spanning {
                // Skip the symbol's own definition identifier on its header line.
                if line_no == src.start_line && tok == src.name && edge_kind != "calls" {
                    continue;
                }
                for &tgt_id in &chosen_targets {
                    if tgt_id == src.id && line_no == src.start_line {
                        continue;
                    }
                    if seen.insert((src.id, tgt_id, edge_kind, line_no, col)) {
                        out.push((src.id, tgt_id, edge_kind, line_no, col));
                    }
                }
            }
        }
    }
}

fn is_excluded(path: &Path, root: &Path, exclude: &[Vec<String>]) -> bool {
    let components: Vec<String> = path
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect();
    for parts in exclude {
        if components.len() >= parts.len()
            && components
                .windows(parts.len())
                .any(|window| window.iter().zip(parts).all(|(c, p)| c == p))
        {
            return true;
        }
    }
    let rel = path.strip_prefix(root).unwrap_or(path);
    for comp in rel.components() {
        let c = comp.as_os_str().to_string_lossy();
        if c.starts_with('.') || c == "target" || c == "node_modules" || c == "dist" {
            return true;
        }
    }
    false
}

fn escape_like(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

/// Splits source text into identifier-ish tokens: maximal runs of alphanumerics
/// and `_`. A symbol name "appears as a token" only when bounded by
/// non-identifier characters, so `foo` does not match inside `foobar`.
fn identifier_tokens(content: &str) -> impl Iterator<Item = &str> {
    content
        .split(|c: char| !(c.is_alphanumeric() || c == '_'))
        .filter(|t| !t.is_empty())
}

fn is_source(path: &Path) -> bool {
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
    matches!(
        ext,
        "rs" | "py" | "ts" | "tsx" | "js" | "jsx" | "go" | "java" | "c" | "cpp" | "h" | "hpp"
    )
}

fn language_of(path: &Path) -> &'static str {
    match path.extension().and_then(|e| e.to_str()).unwrap_or("") {
        "rs" => "rust",
        "py" => "python",
        "ts" | "tsx" => "typescript",
        "js" | "jsx" => "javascript",
        "go" => "go",
        "java" => "java",
        "c" | "h" => "c",
        "cpp" | "hpp" => "cpp",
        _ => "unknown",
    }
}

fn parse_kind(s: &str) -> SymbolKind {
    match s {
        "Function" => SymbolKind::Function,
        "Method" => SymbolKind::Method,
        "Struct" => SymbolKind::Struct,
        "Class" => SymbolKind::Class,
        "Enum" => SymbolKind::Enum,
        "Trait" => SymbolKind::Trait,
        "Interface" => SymbolKind::Interface,
        "Module" => SymbolKind::Module,
        "Const" => SymbolKind::Const,
        "Type" => SymbolKind::Type,
        "Impl" => SymbolKind::Impl,
        other => SymbolKind::Other(other.to_string()),
    }
}

/// Extract top-level symbols. Uses tree-sitter when available for Rust/Python/TS/Go;
/// falls back to a lightweight regex-ish scan otherwise.
fn extract_symbols(path: &Path, language: &str, content: &str) -> Vec<Symbol> {
    // Try tree-sitter for supported languages.
    let ts_symbols = match language {
        "rust" => ts_extract_rust(content),
        "python" => ts_extract_python(content),
        "go" => ts_extract_go(content),
        "typescript" | "javascript" => ts_extract_ts(content),
        _ => None,
    };
    if let Some(syms) = ts_symbols {
        return syms
            .into_iter()
            .map(|(name, kind, start, end, sig)| Symbol {
                name,
                kind,
                file: path.to_path_buf(),
                start_line: start,
                end_line: end,
                signature: sig,
            })
            .collect();
    }
    // Fallback: regex-ish line scan.
    fallback_extract(content, path)
}

fn fallback_extract(content: &str, path: &Path) -> Vec<Symbol> {
    let mut syms = Vec::new();
    for (i, line) in content.lines().enumerate() {
        let t = line.trim();
        let mut kind = None;
        let mut name = None;
        for kw in [
            "fn ",
            "def ",
            "class ",
            "struct ",
            "enum ",
            "trait ",
            "interface ",
        ] {
            if let Some(rest) = t.strip_prefix(kw) {
                // extract identifier
                let ident: String = rest
                    .chars()
                    .take_while(|c| c.is_alphanumeric() || *c == '_')
                    .collect();
                if !ident.is_empty() {
                    kind = Some(match kw.trim() {
                        "fn" => SymbolKind::Function,
                        "def" => SymbolKind::Function,
                        "class" => SymbolKind::Class,
                        "struct" => SymbolKind::Struct,
                        "enum" => SymbolKind::Enum,
                        "trait" => SymbolKind::Trait,
                        "interface" => SymbolKind::Interface,
                        _ => SymbolKind::Other(kw.to_string()),
                    });
                    name = Some(ident);
                    break;
                }
            }
        }
        if let (Some(k), Some(n)) = (kind, name) {
            syms.push(Symbol {
                name: n,
                kind: k,
                file: path.to_path_buf(),
                start_line: i + 1,
                end_line: i + 1,
                signature: Some(line.trim().to_string()),
            });
        }
    }
    syms
}

// ---------- tree-sitter extractors ----------
/// One extracted symbol: name, kind, start line, end line, optional signature.
type ExtractedSymbol = (String, SymbolKind, usize, usize, Option<String>);
type ExtractedSymbols = Vec<ExtractedSymbol>;

fn rust_query() -> &'static tree_sitter::Query {
    static QUERY: OnceLock<tree_sitter::Query> = OnceLock::new();
    QUERY.get_or_init(|| {
        tree_sitter::Query::new(
            &tree_sitter_rust::LANGUAGE.into(),
            r#"
            (function_item name: (identifier) @name) @fn
            (struct_item name: (type_identifier) @name) @st
            (enum_item name: (type_identifier) @name) @en
            (trait_item name: (type_identifier) @name) @tr
            (impl_item (type_identifier) @name) @im
            (const_item name: (identifier) @name) @co
            (type_item name: (type_identifier) @name) @ty
            "#,
        )
        .expect("valid rust tree-sitter query")
    })
}

fn python_query() -> &'static tree_sitter::Query {
    static QUERY: OnceLock<tree_sitter::Query> = OnceLock::new();
    QUERY.get_or_init(|| {
        tree_sitter::Query::new(
            &tree_sitter_python::LANGUAGE.into(),
            r#"
            (function_definition name: (identifier) @name) @fn
            (class_definition name: (identifier) @name) @cl
            "#,
        )
        .expect("valid python tree-sitter query")
    })
}

fn go_query() -> &'static tree_sitter::Query {
    static QUERY: OnceLock<tree_sitter::Query> = OnceLock::new();
    QUERY.get_or_init(|| {
        tree_sitter::Query::new(
            &tree_sitter_go::LANGUAGE.into(),
            r#"
            (function_declaration name: (identifier) @name) @fn
            (method_declaration name: (field_identifier) @name) @me
            (type_declaration (type_spec name: (type_identifier) @name)) @ty
            "#,
        )
        .expect("valid go tree-sitter query")
    })
}

fn ts_query() -> &'static tree_sitter::Query {
    static QUERY: OnceLock<tree_sitter::Query> = OnceLock::new();
    QUERY.get_or_init(|| {
        tree_sitter::Query::new(
            &tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
            r#"
            (function_declaration name: (identifier) @name) @fn
            (class_declaration name: (type_identifier) @name) @cl
            (interface_declaration name: (type_identifier) @name) @if
            (type_alias_declaration name: (type_identifier) @name) @ty
            "#,
        )
        .expect("valid typescript tree-sitter query")
    })
}

fn ts_extract_rust(content: &str) -> Option<ExtractedSymbols> {
    use tree_sitter::{Parser, QueryCursor};
    let mut parser = Parser::new();
    let lang = tree_sitter_rust::LANGUAGE;
    parser.set_language(&lang.into()).ok()?;
    let tree = parser.parse(content, None)?;
    let root = tree.root_node();
    let q = rust_query();
    let mut cursor = QueryCursor::new();
    let mut out = Vec::new();
    let mut matches = cursor.matches(q, root, content.as_bytes());
    while let Some(m) = matches.next() {
        for cap in m.captures() {
            let cap_name = q.capture_names()[cap.index as usize];
            if cap_name == "name" {
                let node = cap.node;
                let name = node.utf8_text(content.as_bytes()).ok()?.to_string();
                let parent = node.parent()?;
                let kind = match parent.kind() {
                    "function_item" => SymbolKind::Function,
                    "struct_item" => SymbolKind::Struct,
                    "enum_item" => SymbolKind::Enum,
                    "trait_item" => SymbolKind::Trait,
                    "impl_item" => SymbolKind::Impl,
                    "const_item" => SymbolKind::Const,
                    "type_item" => SymbolKind::Type,
                    _ => SymbolKind::Other(parent.kind().to_string()),
                };
                let start = parent.start_position().row + 1;
                let end = parent.end_position().row + 1;
                let sig = content.lines().nth(start - 1).map(|l| l.trim().to_string());
                out.push((name, kind, start, end, sig));
            }
        }
    }
    Some(out)
}

fn ts_extract_python(content: &str) -> Option<ExtractedSymbols> {
    use tree_sitter::{Parser, QueryCursor};
    let mut parser = Parser::new();
    let lang = tree_sitter_python::LANGUAGE;
    parser.set_language(&lang.into()).ok()?;
    let tree = parser.parse(content, None)?;
    let root = tree.root_node();
    let q = python_query();
    let mut cursor = QueryCursor::new();
    let mut out = Vec::new();
    let mut matches = cursor.matches(q, root, content.as_bytes());
    while let Some(m) = matches.next() {
        for cap in m.captures() {
            let cap_name = q.capture_names()[cap.index as usize];
            if cap_name == "name" {
                let node = cap.node;
                let name = node.utf8_text(content.as_bytes()).ok()?.to_string();
                let parent = node.parent()?;
                let kind = match parent.kind() {
                    "function_definition" => SymbolKind::Function,
                    "class_definition" => SymbolKind::Class,
                    _ => SymbolKind::Other(parent.kind().to_string()),
                };
                let start = parent.start_position().row + 1;
                let end = parent.end_position().row + 1;
                let sig = content.lines().nth(start - 1).map(|l| l.trim().to_string());
                out.push((name, kind, start, end, sig));
            }
        }
    }
    Some(out)
}

fn ts_extract_go(content: &str) -> Option<ExtractedSymbols> {
    use tree_sitter::{Parser, QueryCursor};
    let mut parser = Parser::new();
    let lang = tree_sitter_go::LANGUAGE;
    parser.set_language(&lang.into()).ok()?;
    let tree = parser.parse(content, None)?;
    let root = tree.root_node();
    let q = go_query();
    let mut cursor = QueryCursor::new();
    let mut out = Vec::new();
    let mut matches = cursor.matches(q, root, content.as_bytes());
    while let Some(m) = matches.next() {
        for cap in m.captures() {
            let cap_name = q.capture_names()[cap.index as usize];
            if cap_name == "name" {
                let node = cap.node;
                let name = node.utf8_text(content.as_bytes()).ok()?.to_string();
                let parent = node.parent().unwrap_or(node);
                let kind = match parent.kind() {
                    "function_declaration" => SymbolKind::Function,
                    "method_declaration" => SymbolKind::Method,
                    "type_spec" => SymbolKind::Type,
                    _ => SymbolKind::Other(parent.kind().to_string()),
                };
                let start = parent.start_position().row + 1;
                let end = parent.end_position().row + 1;
                let sig = content.lines().nth(start - 1).map(|l| l.trim().to_string());
                out.push((name, kind, start, end, sig));
            }
        }
    }
    Some(out)
}

fn ts_extract_ts(content: &str) -> Option<ExtractedSymbols> {
    use tree_sitter::{Parser, QueryCursor};
    let mut parser = Parser::new();
    let lang = tree_sitter_typescript::LANGUAGE_TYPESCRIPT;
    parser.set_language(&lang.into()).ok()?;
    let tree = parser.parse(content, None)?;
    let root = tree.root_node();
    let q = ts_query();
    let mut cursor = QueryCursor::new();
    let mut out = Vec::new();
    let mut matches = cursor.matches(q, root, content.as_bytes());
    while let Some(m) = matches.next() {
        for cap in m.captures() {
            let cap_name = q.capture_names()[cap.index as usize];
            if cap_name == "name" {
                let node = cap.node;
                let name = node.utf8_text(content.as_bytes()).ok()?.to_string();
                let parent = node.parent().unwrap_or(node);
                let kind = match parent.kind() {
                    "function_declaration" => SymbolKind::Function,
                    "class_declaration" => SymbolKind::Class,
                    "interface_declaration" => SymbolKind::Interface,
                    "type_alias_declaration" => SymbolKind::Type,
                    _ => SymbolKind::Other(parent.kind().to_string()),
                };
                let start = parent.start_position().row + 1;
                let end = parent.end_position().row + 1;
                let sig = content.lines().nth(start - 1).map(|l| l.trim().to_string());
                out.push((name, kind, start, end, sig));
            }
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;
    #[test]
    fn index_and_search() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join("a.rs"), "fn foo() {}\nstruct Bar {}\n").unwrap();
        fs::write(
            root.join("b.py"),
            "def baz():\n    pass\nclass Q:\n    pass\n",
        )
        .unwrap();
        let db = root.join("idx.db");
        let mut idx = CodeIndex::open(root, &db).unwrap();
        let stats = idx.index(&[]).unwrap();
        assert!(stats.indexed >= 2);
        assert!(stats.symbols >= 4);
        let syms = idx.search_symbols("foo", 10).unwrap();
        assert!(!syms.is_empty());
        let m = idx.repo_map(1000).unwrap();
        assert!(m.contains("a.rs"));
    }
    #[test]
    fn incremental_skips_unchanged() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join("a.rs"), "fn foo() {}\n").unwrap();
        let db = root.join("idx.db");
        let mut idx = CodeIndex::open(root, &db).unwrap();
        idx.index(&[]).unwrap();
        let stats2 = idx.index(&[]).unwrap();
        assert_eq!(stats2.indexed, 0);
        assert!(stats2.unchanged >= 1);
    }

    #[test]
    fn the_repo_map_ranks_files_by_the_symbols_they_define_being_used() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join("lib.rs"), "fn shared() {}\n").unwrap();
        fs::write(root.join("other.rs"), "fn lonely() {}\n").unwrap();
        for name in ["one.rs", "two.rs", "three.rs"] {
            fs::write(root.join(name), "fn main() { shared(); }\n").unwrap();
        }
        let db = root.join("idx.db");
        let mut idx = CodeIndex::open(root, &db).unwrap();
        idx.index(&[]).unwrap();
        let map = idx.repo_map(10_000).unwrap();
        let lib = map.find("lib.rs").expect("lib.rs is in the map");
        let other = map.find("other.rs").expect("other.rs is in the map");
        assert!(
            lib < other,
            "a symbol used by three files outranks an unused one:\n{map}"
        );
    }

    #[test]
    fn refs_match_symbol_names_as_tokens_not_substrings() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join("a.rs"), "fn foo() {}\n").unwrap();
        // `foo` only appears inside larger identifiers here; a substring scan
        // would record edges, token matching must not.
        fs::write(
            root.join("b.rs"),
            "fn foobar() {}\nfn food() {}\nlet x = foo_bar;\n",
        )
        .unwrap();
        fs::write(root.join("c.py"), "def foo():\n    pass\nfoo()\n").unwrap();
        let db = root.join("idx.db");
        let mut idx = CodeIndex::open(root, &db).unwrap();
        idx.index(&[]).unwrap();
        let mut refs = idx.references_of("foo").unwrap();
        refs.sort();
        assert_eq!(refs, vec!["a.rs".to_string(), "c.py".to_string()]);
        // `foo` occurs twice in c.py but dedups to a single edge.
        let n: i64 = idx
            .conn
            .query_row(
                "SELECT COUNT(*) FROM refs WHERE to_symbol = 'foo' AND from_file = 'c.py'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(n, 1);
    }

    #[test]
    fn refs_per_symbol_are_capped() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join("a.rs"), "fn common() {}\n").unwrap();
        for i in 0..(MAX_REFS_PER_SYMBOL + 10) {
            fs::write(
                root.join(format!("f{i:03}.rs")),
                "fn main() {}\n// common\n",
            )
            .unwrap();
        }
        let db = root.join("idx.db");
        let mut idx = CodeIndex::open(root, &db).unwrap();
        idx.index(&[]).unwrap();
        let n: i64 = idx
            .conn
            .query_row(
                "SELECT COUNT(*) FROM refs WHERE to_symbol = 'common'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(n as usize, MAX_REFS_PER_SYMBOL);
    }

    #[test]
    fn a_size_change_reindexes_even_when_mtime_is_unchanged() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join("a.rs"), "fn foo() {}\n").unwrap();
        let db = root.join("idx.db");
        let mut idx = CodeIndex::open(root, &db).unwrap();
        idx.index(&[]).unwrap();
        idx.conn
            .execute("UPDATE files SET size = size + 1 WHERE path = 'a.rs'", [])
            .unwrap();
        let stats = idx.index(&[]).unwrap();
        assert_eq!(stats.indexed, 1);
        assert_eq!(stats.unchanged, 0);
    }

    #[test]
    fn exclusions_match_path_components_not_substrings() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("my-targets")).unwrap();
        fs::create_dir_all(root.join("mybuild")).unwrap();
        fs::create_dir_all(root.join("build")).unwrap();
        fs::write(root.join("my-targets/a.rs"), "fn foo() {}\n").unwrap();
        fs::write(root.join("mybuild/b.rs"), "fn bar() {}\n").unwrap();
        fs::write(root.join("build/c.rs"), "fn baz() {}\n").unwrap();
        let db = root.join("idx.db");
        let mut idx = CodeIndex::open(root, &db).unwrap();
        idx.index(&["build"]).unwrap();
        let mut paths: Vec<String> = {
            let mut stmt = idx
                .conn
                .prepare("SELECT path FROM files ORDER BY path")
                .unwrap();
            let rows = stmt.query_map([], |r| r.get::<_, String>(0)).unwrap();
            rows.filter_map(|r| r.ok()).collect()
        };
        paths.sort();
        assert!(paths.iter().any(|p| p.contains("my-targets")));
        assert!(paths.iter().any(|p| p.contains("mybuild")));
        assert!(!paths.iter().any(|p| p.starts_with("build/")));
    }

    #[test]
    fn symbol_search_treats_like_wildcards_literally() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        fs::write(
            root.join("a.py"),
            "def a_b():\n    pass\ndef axb():\n    pass\ndef pct():\n    pass\n",
        )
        .unwrap();
        let db = root.join("idx.db");
        let mut idx = CodeIndex::open(root, &db).unwrap();
        idx.index(&[]).unwrap();
        // Unescaped, `a_b` would also match `axb`.
        let names: Vec<String> = idx
            .search_symbols("a_b", 10)
            .unwrap()
            .into_iter()
            .map(|s| s.name)
            .collect();
        assert_eq!(names, vec!["a_b".to_string()]);
        let names: Vec<String> = idx
            .search_symbols("%", 10)
            .unwrap()
            .into_iter()
            .map(|s| s.name)
            .collect();
        assert!(names.is_empty());
    }

    #[test]
    fn gitignore_excludes_ignored_files_and_directories() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        fs::write(
            root.join(".gitignore"),
            "# generated\n\nignored.rs\n/generated\n*.log\n",
        )
        .unwrap();
        fs::write(root.join("ignored.rs"), "fn ignored_fn() {}\n").unwrap();
        fs::create_dir_all(root.join("generated")).unwrap();
        fs::write(root.join("generated/gen.rs"), "fn generated_fn() {}\n").unwrap();
        fs::create_dir_all(root.join("nested")).unwrap();
        fs::write(
            root.join("nested/ignored.rs"),
            "fn nested_ignored_fn() {}\n",
        )
        .unwrap();
        fs::write(root.join("nested/keep.rs"), "fn kept_fn() {}\n").unwrap();
        let db = root.join("idx.db");
        let mut idx = CodeIndex::open(root, &db).unwrap();
        idx.index(&[]).unwrap();

        assert!(
            idx.search_symbols("ignored_fn", 10).unwrap().is_empty(),
            "a plain .gitignore file name excludes the file"
        );
        assert!(
            idx.search_symbols("generated_fn", 10).unwrap().is_empty(),
            "an anchored .gitignore directory excludes its contents"
        );
        // A plain pattern applies at any depth, like git itself.
        assert!(
            idx.search_symbols("nested_ignored_fn", 10)
                .unwrap()
                .is_empty(),
            "a plain .gitignore file name excludes nested files too"
        );
        assert!(
            !idx.search_symbols("kept_fn", 10).unwrap().is_empty(),
            "non-ignored files are still indexed"
        );
        let paths: Vec<String> = {
            let mut stmt = idx
                .conn
                .prepare("SELECT path FROM files ORDER BY path")
                .unwrap();
            let rows = stmt.query_map([], |r| r.get::<_, String>(0)).unwrap();
            rows.filter_map(|r| r.ok()).collect()
        };
        assert!(!paths.iter().any(|p| p.starts_with("generated/")));
        assert!(paths.iter().any(|p| p == "nested/keep.rs"));
    }

    #[test]
    fn reference_counts_expose_occurrences_and_ranked_context_shows_them() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join("a.rs"), "fn foo() {}\n").unwrap();
        fs::write(root.join("b.rs"), "fn main() { foo(); foo(); foo(); }\n").unwrap();
        let db = root.join("idx.db");
        let mut idx = CodeIndex::open(root, &db).unwrap();
        idx.index(&[]).unwrap();

        // Sorted by file, with real occurrence counts rather than one per edge.
        assert_eq!(
            idx.reference_counts("foo").unwrap(),
            vec![("a.rs".to_string(), 1), ("b.rs".to_string(), 3)]
        );
        // The compatibility API still lists each referring file once.
        let mut refs = idx.references_of("foo").unwrap();
        refs.sort();
        assert_eq!(refs, vec!["a.rs".to_string(), "b.rs".to_string()]);
        let context = idx.ranked_context("foo", 20).unwrap();
        assert!(
            context.contains("referenced in b.rs (3)"),
            "ranked context carries the count:\n{context}"
        );
        assert!(
            context.contains("referenced in a.rs (1)"),
            "single mentions are still counted:\n{context}"
        );
    }

    #[test]
    fn repo_map_skips_an_oversized_file_and_keeps_smaller_ones() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        let mut huge = String::new();
        for i in 0..400 {
            huge.push_str(&format!("fn big{i:03}() {{}}\n"));
        }
        fs::write(root.join("huge.rs"), huge).unwrap();
        fs::write(root.join("small.rs"), "fn tiny() {}\n").unwrap();
        let db = root.join("idx.db");
        let mut idx = CodeIndex::open(root, &db).unwrap();
        idx.index(&[]).unwrap();

        // 50 tokens ≈ 200 chars: huge.rs cannot fit, small.rs can.
        let map = idx.repo_map(50).unwrap();
        assert!(
            !map.contains("huge.rs"),
            "the oversized block is skipped:\n{map}"
        );
        assert!(
            map.contains("small.rs"),
            "a smaller file after an oversized one still makes the map:\n{map}"
        );
    }

    #[test]
    fn gitignore_supports_wildcards_and_negations() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        fs::write(
            root.join(".gitignore"),
            "*.gen.rs\n!keep.gen.rs\nfile?.rs\nitem[0-9].rs\n",
        )
        .unwrap();
        fs::write(root.join("drop.gen.rs"), "fn dropped_gen() {}\n").unwrap();
        fs::write(root.join("keep.gen.rs"), "fn kept_gen() {}\n").unwrap();
        fs::write(root.join("file1.rs"), "fn wildcard_q() {}\n").unwrap();
        fs::write(root.join("item5.rs"), "fn wildcard_bracket() {}\n").unwrap();
        fs::write(root.join("real.rs"), "fn real_fn() {}\n").unwrap();

        let db = root.join("idx.db");
        let mut idx = CodeIndex::open(root, &db).unwrap();
        idx.index(&[]).unwrap();

        assert!(idx.search_symbols("dropped_gen", 10).unwrap().is_empty());
        assert!(!idx.search_symbols("kept_gen", 10).unwrap().is_empty());
        assert!(idx.search_symbols("wildcard_q", 10).unwrap().is_empty());
        assert!(
            idx.search_symbols("wildcard_bracket", 10)
                .unwrap()
                .is_empty()
        );
        assert!(!idx.search_symbols("real_fn", 10).unwrap().is_empty());
    }

    #[test]
    fn tree_sitter_queries_are_cached_across_calls() {
        assert!(std::ptr::eq(rust_query(), rust_query()));
        assert!(std::ptr::eq(python_query(), python_query()));
        assert!(std::ptr::eq(go_query(), go_query()));
        assert!(std::ptr::eq(ts_query(), ts_query()));
    }

    #[test]
    fn symbols_in_path_filters_in_sql_even_past_1000_global_symbols() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        let mut big = String::new();
        for i in 0..1_050 {
            big.push_str(&format!("fn filler_{i:04}() {{}}\n"));
        }
        fs::write(root.join("aaa.rs"), big).unwrap();
        fs::create_dir_all(root.join("zzz")).unwrap();
        fs::write(
            root.join("zzz/target.rs"),
            "fn target_alpha() {}\nstruct TargetBeta {}\n",
        )
        .unwrap();
        fs::write(root.join("zz_other.rs"), "fn should_not_match() {}\n").unwrap();

        let db = root.join("idx.db");
        let mut idx = CodeIndex::open(root, &db).unwrap();
        let stats = idx.index(&[]).unwrap();
        assert!(stats.symbols >= 1_053);

        let by_file = idx.symbols_in_path("zzz/target.rs", 100).unwrap();
        let names: Vec<&str> = by_file.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["target_alpha", "TargetBeta"]);

        let by_dir = idx.symbols_in_path("zzz/", 100).unwrap();
        let dir_names: Vec<&str> = by_dir.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(dir_names, vec!["target_alpha", "TargetBeta"]);

        let by_abs = idx
            .symbols_in_path(&root.join("zzz/target.rs").to_string_lossy(), 100)
            .unwrap();
        assert_eq!(by_abs.len(), 2);

        let no_prefix_collision = idx.symbols_in_path("zz", 100).unwrap();
        assert!(no_prefix_collision.is_empty(), "{no_prefix_collision:?}");
    }

    #[test]
    fn corpus_scoping_excludes_fixtures_snapshots_and_generated_files() {
        assert_eq!(
            classify_file("src/__fixtures__/sample.ts").role,
            FileRole::Fixture
        );
        assert_eq!(
            classify_file("pkg/testData/broken.go").role,
            FileRole::Fixture
        );
        assert_eq!(
            classify_file("ui/__snapshots__/card.tsx").role,
            FileRole::Fixture
        );
        assert_eq!(
            classify_file("vendor/bundle.min.js").role,
            FileRole::Generated
        );
        assert_eq!(
            classify_file("proto/service.pb.go").role,
            FileRole::Generated
        );
        assert_eq!(
            classify_file("src/api.generated.ts").role,
            FileRole::Generated
        );
        assert_eq!(classify_file("src/auth.test.ts").role, FileRole::Test);
        assert_eq!(classify_file("src/auth.ts").role, FileRole::Code);

        let dir = tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("src/__fixtures__")).unwrap();
        fs::create_dir_all(root.join("pkg/testData")).unwrap();
        fs::create_dir_all(root.join("ui/__snapshots__")).unwrap();
        fs::write(root.join("src/real.rs"), "fn real_symbol() {}\n").unwrap();
        fs::write(root.join("src/real.test.ts"), "function test_symbol() {}\n").unwrap();
        fs::write(
            root.join("src/__fixtures__/fix.ts"),
            "function fixture_symbol() {}\n",
        )
        .unwrap();
        fs::write(
            root.join("pkg/testData/td.go"),
            "func testdata_symbol() {}\n",
        )
        .unwrap();
        fs::write(
            root.join("ui/__snapshots__/snap.ts"),
            "function snap_symbol() {}\n",
        )
        .unwrap();
        fs::write(root.join("src/app.min.js"), "function min_symbol() {}\n").unwrap();

        let db = root.join("idx.db");
        let mut idx = CodeIndex::open(root, &db).unwrap();
        let stats = idx.index(&[]).unwrap();
        assert!(stats.skipped_scoping >= 4);
        assert!(!idx.search_symbols("real_symbol", 10).unwrap().is_empty());
        assert!(!idx.search_symbols("test_symbol", 10).unwrap().is_empty());
        assert!(idx.search_symbols("fixture_symbol", 10).unwrap().is_empty());
        assert!(
            idx.search_symbols("testdata_symbol", 10)
                .unwrap()
                .is_empty()
        );
        assert!(idx.search_symbols("snap_symbol", 10).unwrap().is_empty());
        assert!(idx.search_symbols("min_symbol", 10).unwrap().is_empty());
    }

    #[test]
    fn content_hash_skips_reparse_when_only_mtime_changes() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        let file = root.join("a.rs");
        fs::write(&file, "fn stable_fn() {}\n").unwrap();
        let db = root.join("idx.db");
        let mut idx = CodeIndex::open(root, &db).unwrap();
        idx.index(&[]).unwrap();

        let stored_hash: String = idx
            .conn
            .query_row(
                "SELECT content_hash FROM files WHERE path = 'a.rs'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(stored_hash, sha256_hex(b"fn stable_fn() {}\n"));

        // Simulate mtime drift in SQLite without changing file content or size.
        idx.conn
            .execute("UPDATE files SET mtime_ms = 1 WHERE path = 'a.rs'", [])
            .unwrap();
        let stats = idx.index(&[]).unwrap();
        assert_eq!(stats.indexed, 0);
        assert_eq!(stats.unchanged, 1);
    }

    #[test]
    fn changed_names_gate_skips_global_rebind_on_comment_edits() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join("a.rs"), "fn target_fn() {}\n").unwrap();
        fs::write(root.join("b.rs"), "fn caller_fn() {\n    target_fn();\n}\n").unwrap();

        let db = root.join("idx.db");
        let mut idx = CodeIndex::open(root, &db).unwrap();
        let stats1 = idx.index(&[]).unwrap();
        assert!(!stats1.global_rebind_skipped);
        assert!(!stats1.changed_names.is_empty());

        // Comment-only edit in a.rs: symbol name `target_fn` is unchanged.
        fs::write(
            root.join("a.rs"),
            "// harmless comment\nfn target_fn() {}\n",
        )
        .unwrap();
        idx.conn
            .execute("UPDATE files SET mtime_ms = 1 WHERE path = 'a.rs'", [])
            .unwrap();
        let stats2 = idx.index(&[]).unwrap();
        assert_eq!(stats2.indexed, 1);
        assert!(
            stats2.changed_names.is_empty(),
            "{:?}",
            stats2.changed_names
        );
        assert!(stats2.global_rebind_skipped);

        // Incoming edge from b.rs::caller_fn -> a.rs::target_fn must survive.
        let callers = idx.callers("target_fn", 1, 10).unwrap();
        assert!(
            callers.nodes.iter().any(|n| n.symbol.name == "caller_fn"),
            "incoming edge preserved across comment edit"
        );

        // Now rename the symbol: changed_names is non-empty and global rebind runs.
        fs::write(root.join("a.rs"), "fn renamed_fn() {}\n").unwrap();
        idx.conn
            .execute("UPDATE files SET mtime_ms = 2 WHERE path = 'a.rs'", [])
            .unwrap();
        let stats3 = idx.index(&[]).unwrap();
        assert!(!stats3.global_rebind_skipped);
        assert!(stats3.changed_names.contains(&"target_fn".to_string()));
        assert!(stats3.changed_names.contains(&"renamed_fn".to_string()));
    }

    #[test]
    fn edges_bfs_callers_callees_impact_and_ambiguous_ceiling() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        fs::write(
            root.join("chain.rs"),
            "fn leaf() {}\nfn mid() {\n    leaf();\n}\nfn top() {\n    mid();\n}\n",
        )
        .unwrap();

        let db = root.join("idx.db");
        let mut idx = CodeIndex::open(root, &db).unwrap();
        idx.index(&[]).unwrap();

        // Depth 1 callers of leaf -> mid
        let c1 = idx.callers("leaf", 1, 50).unwrap();
        let c1_names: Vec<&str> = c1.nodes.iter().map(|n| n.symbol.name.as_str()).collect();
        assert_eq!(c1_names, vec!["mid"]);

        // Depth 2 impact of leaf -> mid (depth 1), top (depth 2)
        let imp = idx.impact("leaf", 2, 50).unwrap();
        assert_eq!(imp.nodes.len(), 2);
        assert_eq!(imp.nodes[0].symbol.name, "mid");
        assert_eq!(imp.nodes[0].depth, 1);
        assert_eq!(imp.nodes[1].symbol.name, "top");
        assert_eq!(imp.nodes[1].depth, 2);

        // Depth 2 callees of top -> mid (depth 1), leaf (depth 2)
        let cal = idx.callees("top", 2, 50).unwrap();
        assert_eq!(cal.nodes.len(), 2);
        assert_eq!(cal.nodes[0].symbol.name, "mid");
        assert_eq!(cal.nodes[1].symbol.name, "leaf");

        // Ambiguous symbol exceeding AMBIGUOUS_NAME_CEILING (500)
        let mut many = String::new();
        for _ in 0..=AMBIGUOUS_NAME_CEILING {
            many.push_str("fn overloaded() {}\n");
        }
        fs::write(root.join("many.rs"), many).unwrap();
        idx.index(&[]).unwrap();
        let amb = idx.callers("overloaded", 1, 50).unwrap();
        assert!(amb.ambiguous_count.is_some());
        assert!(amb.ambiguous_count.unwrap() > AMBIGUOUS_NAME_CEILING);
        assert!(amb.nodes.is_empty());
    }

    #[test]
    fn wal_checkpoint_valve_defers_and_checkpoints_on_growth() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("valve.db");
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch("CREATE TABLE t (id INTEGER PRIMARY KEY, body TEXT);")
            .unwrap();

        let mut valve = WalCheckpointValve::new(&db_path, 1024);
        valve.begin_bulk(&conn).unwrap();
        let auto_during: i64 = conn
            .query_row("PRAGMA wal_autocheckpoint", [], |r| r.get(0))
            .unwrap();
        assert_eq!(auto_during, 0);

        let payload = "x".repeat(4096);
        for i in 0..10 {
            conn.execute(
                "INSERT INTO t(id, body) VALUES (?1, ?2)",
                params![i, payload],
            )
            .unwrap();
        }
        assert!(valve.growth_bytes() >= 1024);
        let triggered = valve.maybe_checkpoint(&conn).unwrap();
        assert!(triggered);
        assert_eq!(valve.checkpoints_triggered(), 1);

        valve.finish_bulk(&conn).unwrap();
        let auto_after: i64 = conn
            .query_row("PRAGMA wal_autocheckpoint", [], |r| r.get(0))
            .unwrap();
        assert_ne!(auto_after, 0);
    }

    #[test]
    fn query_parser_and_qualified_search_work() {
        let q = parse_query(r#"kind:function lang:rust path:"src/api" name:auth TODO:fix"#);
        assert_eq!(q.kinds, vec![SymbolKind::Function]);
        assert_eq!(q.languages, vec!["rust".to_string()]);
        assert_eq!(q.path_filters, vec!["src/api".to_string()]);
        assert_eq!(q.name_filters, vec!["auth".to_string()]);
        assert_eq!(q.text, "TODO:fix");

        let dir = tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("src/api")).unwrap();
        fs::write(
            root.join("src/api/auth.rs"),
            "struct AuthConfig {}\nfn auth_login() {}\n",
        )
        .unwrap();
        fs::write(root.join("src/api/auth.py"), "def auth_py():\n    pass\n").unwrap();

        let db = root.join("idx.db");
        let mut idx = CodeIndex::open(root, &db).unwrap();
        idx.index(&[]).unwrap();

        let res = idx
            .search_symbols_qualified("kind:function lang:rust path:src/api auth", 10)
            .unwrap();
        let names: Vec<&str> = res.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["auth_login"]);
    }

    #[test]
    fn migrates_legacy_schema_without_content_hash_or_edges() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        let db = root.join("legacy.db");
        {
            let conn = Connection::open(&db).unwrap();
            conn.execute_batch(
                "CREATE TABLE files (path TEXT PRIMARY KEY, language TEXT NOT NULL, mtime_ms INTEGER NOT NULL, size INTEGER NOT NULL);
                 CREATE TABLE symbols (id INTEGER PRIMARY KEY AUTOINCREMENT, file TEXT NOT NULL, name TEXT NOT NULL, kind TEXT NOT NULL, start_line INTEGER NOT NULL, end_line INTEGER NOT NULL, signature TEXT);
                 CREATE TABLE refs (from_file TEXT NOT NULL, to_symbol TEXT NOT NULL);",
            )
            .unwrap();
        }
        fs::write(root.join("a.rs"), "fn migrated() {}\n").unwrap();
        let mut idx = CodeIndex::open(root, &db).unwrap();
        let stats = idx.index(&[]).unwrap();
        assert_eq!(stats.indexed, 1);
        assert!(!idx.search_symbols("migrated", 10).unwrap().is_empty());
    }

    #[test]
    fn extract_file_edges_ignores_comments_and_strings() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        fs::write(
            root.join("lib.rs"),
            r#"
fn decoy() {}
fn real_target() {}
fn caller_fn() {
    // decoy();
    /* decoy();
     * decoy();
     */
    let _msg = "decoy() and \"decoy()\"";
    real_target(); // decoy();
}
"#,
        )
        .unwrap();
        fs::write(
            root.join("script.py"),
            r#"
def py_decoy():
    pass

def py_real():
    pass

def py_caller():
    # py_decoy()
    -- py_decoy()
    s = 'py_decoy()'
    py_real() # py_decoy()
"#,
        )
        .unwrap();

        let db = root.join("edges.db");
        let mut idx = CodeIndex::open(root, &db).unwrap();
        idx.index(&[]).unwrap();

        let decoy_callers = idx.callers("decoy", 1, 50).unwrap();
        assert!(
            decoy_callers.nodes.is_empty(),
            "comment/string occurrences must not produce edges for decoy: {:?}",
            decoy_callers.nodes
        );

        let real_callers = idx.callers("real_target", 1, 50).unwrap();
        let real_names: Vec<&str> = real_callers
            .nodes
            .iter()
            .map(|n| n.symbol.name.as_str())
            .collect();
        assert_eq!(real_names, vec!["caller_fn"]);

        let py_decoy_callers = idx.callers("py_decoy", 1, 50).unwrap();
        assert!(py_decoy_callers.nodes.is_empty());

        let py_real_callers = idx.callers("py_real", 1, 50).unwrap();
        let py_real_names: Vec<&str> = py_real_callers
            .nodes
            .iter()
            .map(|n| n.symbol.name.as_str())
            .collect();
        assert_eq!(py_real_names, vec!["py_caller"]);
    }
}
