//! Structural repository intelligence: tree-sitter parsing, symbol extraction,
//! reference graph, PageRank-ish file ranking, persisted SQLite index, incremental updates.

use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use thiserror::Error;
use tree_sitter::StreamingIterator;
use walkdir::WalkDir;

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
}

impl CodeIndex {
    pub fn open(root: &Path, db_path: &Path) -> Result<Self> {
        if let Some(parent) = db_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(db_path)?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS files (
                path TEXT PRIMARY KEY,
                language TEXT NOT NULL,
                mtime_ms INTEGER NOT NULL,
                size INTEGER NOT NULL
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
            CREATE INDEX IF NOT EXISTS idx_refs_sym ON refs(to_symbol);",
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
        Ok(Self {
            conn,
            root: root.to_path_buf(),
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Index (or re-index) the repository. Only re-parses files whose mtime changed.
    pub fn index(&mut self, exclude: &[&str]) -> Result<IndexStats> {
        let mut stats = IndexStats::default();
        let gitignore = GitignoreRules::load(&self.root);
        // Collect current files.
        let mut current: BTreeSet<PathBuf> = BTreeSet::new();
        for entry in WalkDir::new(&self.root)
            .into_iter()
            .filter_entry(|e| {
                e.path() == self.root.as_path()
                    || !is_excluded(e.path(), &self.root, exclude, &gitignore)
            })
            .filter_map(|e| e.ok())
        {
            if !entry.file_type().is_file() {
                continue;
            }
            let path = entry.path();
            if !is_source(path) {
                continue;
            }
            current.insert(path.to_path_buf());
        }

        // Remove deleted files.
        let existing: Vec<String> = {
            let mut stmt = self.conn.prepare("SELECT path FROM files")?;
            let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
            rows.filter_map(|r| r.ok()).collect()
        };
        for p in &existing {
            let abs = self.root.join(p);
            if !current.contains(&abs) {
                self.conn
                    .execute("DELETE FROM files WHERE path = ?1", params![p])?;
                self.conn
                    .execute("DELETE FROM symbols WHERE file = ?1", params![p])?;
                self.conn
                    .execute("DELETE FROM refs WHERE from_file = ?1", params![p])?;
                stats.removed += 1;
            }
        }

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
                .to_string();

            // Check if unchanged: mtime alone misses same-mtime rewrites, so the
            // stored size must match too.
            let stored: Option<(i64, i64)> = self
                .conn
                .query_row(
                    "SELECT mtime_ms, size FROM files WHERE path = ?1",
                    params![rel],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .ok();
            if stored == Some((mtime_ms, size as i64)) {
                stats.unchanged += 1;
                continue;
            }

            // Parse.
            let language = language_of(path).to_string();
            let content = match fs::read_to_string(path) {
                Ok(c) => c,
                Err(_) => continue,
            };
            let symbols = extract_symbols(path, &language, &content);

            // Upsert file row.
            self.conn.execute(
                "INSERT INTO files(path, language, mtime_ms, size) VALUES (?1,?2,?3,?4)
                 ON CONFLICT(path) DO UPDATE SET language=excluded.language, mtime_ms=excluded.mtime_ms, size=excluded.size",
                params![rel, language, mtime_ms, size as i64],
            )?;
            self.conn
                .execute("DELETE FROM symbols WHERE file = ?1", params![rel])?;
            for s in &symbols {
                self.conn.execute(
                    "INSERT INTO symbols(file, name, kind, start_line, end_line, signature) VALUES (?1,?2,?3,?4,?5,?6)",
                    params![rel, s.name, format!("{:?}", s.kind), s.start_line as i64, s.end_line as i64, s.signature],
                )?;
            }
            stats.indexed += 1;
            stats.symbols += symbols.len();
        }

        // Build reference edges by token match. Each file is tokenized once and
        // looked up in the symbol-name set, which is O(file bytes) rather than
        // files × symbols substring scans; the transaction, edge dedup and
        // per-symbol cap keep the refs table bounded. Files are streamed one at
        // a time instead of holding every file's contents in memory.
        if stats.indexed > 0 || stats.removed > 0 {
            let symbol_names: BTreeSet<String> = {
                let mut stmt = self.conn.prepare("SELECT DISTINCT name FROM symbols")?;
                let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
                rows.filter_map(|r| r.ok()).collect()
            };
            let tx = self.conn.transaction()?;
            tx.execute("DELETE FROM refs", [])?;
            let mut edges: BTreeMap<(String, String), usize> = BTreeMap::new();
            let mut per_symbol: HashMap<String, usize> = HashMap::new();
            for path in &current {
                let Ok(content) = fs::read_to_string(path) else {
                    continue;
                };
                let rel = path
                    .strip_prefix(&self.root)
                    .unwrap_or(path)
                    .to_string_lossy()
                    .to_string();
                let mut matched: HashMap<&str, usize> = HashMap::new();
                for token in identifier_tokens(&content) {
                    if symbol_names.contains(token) {
                        *matched.entry(token).or_insert(0) += 1;
                    }
                }
                for (name, hits) in matched {
                    if per_symbol.get(name).copied().unwrap_or(0) >= MAX_REFS_PER_SYMBOL {
                        continue;
                    }
                    let key = (rel.clone(), name.to_string());
                    if edges.contains_key(&key) {
                        continue;
                    }
                    *per_symbol.entry(name.to_string()).or_insert(0) += 1;
                    edges.insert(key, hits);
                }
            }
            for ((from_file, to_symbol), hits) in &edges {
                tx.execute(
                    "INSERT INTO refs(from_file, to_symbol, hits) VALUES (?1,?2,?3)",
                    params![from_file, to_symbol, *hits as i64],
                )?;
            }
            tx.commit()?;
        }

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
        let escaped = query
            .replace('\\', "\\\\")
            .replace('%', "\\%")
            .replace('_', "\\_");
        let pattern = format!("%{escaped}%");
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
}

/// Literal `.gitignore` rules from the repository root. No glob engine: patterns
/// with wildcards are skipped rather than matched incorrectly, and negations are
/// unsupported (a re-included path stays excluded). This keeps exclusion cheap
/// and deterministic, which is all the indexer needs.
#[derive(Debug, Default)]
struct GitignoreRules {
    /// Patterns without a slash; matched at any depth (gitignore's default).
    any_depth: Vec<Vec<String>>,
    /// Patterns anchored to the root by a leading slash or an inner slash.
    anchored: Vec<Vec<String>>,
}

impl GitignoreRules {
    fn load(root: &Path) -> Self {
        let Ok(text) = fs::read_to_string(root.join(".gitignore")) else {
            return Self::default();
        };
        let mut rules = Self::default();
        for raw in text.lines() {
            let line = raw.trim();
            if line.is_empty() || line.starts_with('#') || line.starts_with('!') {
                continue;
            }
            if line.contains(['*', '?', '[']) {
                continue;
            }
            let anchored = line.starts_with('/') || line.trim_end_matches('/').contains('/');
            let parts: Vec<String> = line
                .trim_start_matches('/')
                .trim_end_matches('/')
                .split(['/', '\\'])
                .filter(|part| !part.is_empty() && *part != ".")
                .map(str::to_string)
                .collect();
            if parts.is_empty() {
                continue;
            }
            if anchored {
                rules.anchored.push(parts);
            } else {
                rules.any_depth.push(parts);
            }
        }
        rules
    }

    fn matches(&self, rel: &Path) -> bool {
        let components: Vec<String> = rel
            .components()
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .collect();
        let starts_with = |parts: &[String]| {
            components.len() >= parts.len() && components.iter().zip(parts).all(|(c, p)| c == p)
        };
        self.anchored.iter().any(|parts| starts_with(parts))
            || self.any_depth.iter().any(|parts| {
                components.len() >= parts.len()
                    && components
                        .windows(parts.len())
                        .any(|window| window.iter().zip(parts).all(|(c, p)| c == p))
            })
    }
}

fn is_excluded(path: &Path, root: &Path, exclude: &[&str], gitignore: &GitignoreRules) -> bool {
    // Exclude entries match whole path components (or component sequences for
    // entries containing a separator), never substrings: `my-targets` is not
    // excluded by `target`.
    let components: Vec<String> = path
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect();
    for e in exclude {
        let parts: Vec<&str> = e
            .split(['/', '\\'])
            .filter(|part| !part.is_empty())
            .collect();
        if parts.is_empty() {
            continue;
        }
        if components.len() >= parts.len()
            && components
                .windows(parts.len())
                .any(|window| window.iter().map(String::as_str).eq(parts.iter().copied()))
        {
            return true;
        }
    }
    let rel = path.strip_prefix(root).unwrap_or(path);
    if gitignore.matches(rel) {
        return true;
    }
    // skip hidden dirs and common build dirs
    for comp in rel.components() {
        let c = comp.as_os_str().to_string_lossy();
        if c.starts_with('.') || c == "target" || c == "node_modules" || c == "dist" {
            return true;
        }
    }
    false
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

fn ts_extract_rust(content: &str) -> Option<ExtractedSymbols> {
    use tree_sitter::{Parser, Query, QueryCursor};
    let mut parser = Parser::new();
    let lang = tree_sitter_rust::LANGUAGE;
    parser.set_language(&lang.into()).ok()?;
    let tree = parser.parse(content, None)?;
    let root = tree.root_node();
    // Query top-level items.
    let q = Query::new(
        &lang.into(),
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
    .ok()?;
    let mut cursor = QueryCursor::new();
    let mut out = Vec::new();
    let mut matches = cursor.matches(&q, root, content.as_bytes());
    while let Some(m) = matches.next() {
        // find capture named "name"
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
    use tree_sitter::{Parser, Query, QueryCursor};
    let mut parser = Parser::new();
    let lang = tree_sitter_python::LANGUAGE;
    parser.set_language(&lang.into()).ok()?;
    let tree = parser.parse(content, None)?;
    let root = tree.root_node();
    let q = Query::new(
        &lang.into(),
        r#"
        (function_definition name: (identifier) @name) @fn
        (class_definition name: (identifier) @name) @cl
        "#,
    )
    .ok()?;
    let mut cursor = QueryCursor::new();
    let mut out = Vec::new();
    let mut matches = cursor.matches(&q, root, content.as_bytes());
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
    use tree_sitter::{Parser, Query, QueryCursor};
    let mut parser = Parser::new();
    let lang = tree_sitter_go::LANGUAGE;
    parser.set_language(&lang.into()).ok()?;
    let tree = parser.parse(content, None)?;
    let root = tree.root_node();
    let q = Query::new(
        &lang.into(),
        r#"
        (function_declaration name: (identifier) @name) @fn
        (method_declaration name: (field_identifier) @name) @me
        (type_declaration (type_spec name: (type_identifier) @name)) @ty
        "#,
    )
    .ok()?;
    let mut cursor = QueryCursor::new();
    let mut out = Vec::new();
    let mut matches = cursor.matches(&q, root, content.as_bytes());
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
    use tree_sitter::{Parser, Query, QueryCursor};
    let mut parser = Parser::new();
    let lang = tree_sitter_typescript::LANGUAGE_TYPESCRIPT;
    parser.set_language(&lang.into()).ok()?;
    let tree = parser.parse(content, None)?;
    let root = tree.root_node();
    let q = Query::new(
        &lang.into(),
        r#"
        (function_declaration name: (identifier) @name) @fn
        (class_declaration name: (type_identifier) @name) @cl
        (interface_declaration name: (type_identifier) @name) @if
        (type_alias_declaration name: (type_identifier) @name) @ty
        "#,
    )
    .ok()?;
    let mut cursor = QueryCursor::new();
    let mut out = Vec::new();
    let mut matches = cursor.matches(&q, root, content.as_bytes());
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
}
