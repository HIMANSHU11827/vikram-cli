//! Symbol-to-symbol graph (`edges`) and level-batched BFS traversal
//! (`callers`, `callees`, `impact`) in `O(depth)` SQLite round-trips.

use crate::{Result, Symbol, parse_kind};
use rusqlite::{Connection, params};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

/// Maximum number of definitions for an ambiguous symbol name before graph
/// traversal refuses to fan out and reports recoverable ambiguity instead.
pub const AMBIGUOUS_NAME_CEILING: usize = 500;

/// A directed edge between two indexed symbols.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GraphEdge {
    pub source_id: i64,
    pub target_id: i64,
    pub kind: String,
    pub line: usize,
    pub col: usize,
    pub provenance: String,
}

/// A symbol node reached during BFS traversal along with its hop depth.
#[derive(Clone, Debug)]
pub struct GraphNode {
    pub id: i64,
    pub symbol: Symbol,
    pub depth: usize,
}

/// Traversal direction for graph BFS.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TraversalDirection {
    /// Incoming edges (`source_id -> target_id` where `target_id` is in the frontier).
    Callers,
    /// Outgoing edges (`source_id -> target_id` where `source_id` is in the frontier).
    Callees,
    /// Transitive incoming callers (blast radius of changing the target symbol).
    Impact,
}

/// Result of a level-batched BFS traversal.
#[derive(Clone, Debug, Default)]
pub struct TraversalResult {
    pub roots: Vec<Symbol>,
    pub nodes: Vec<GraphNode>,
    pub edges: Vec<GraphEdge>,
    /// Present when the symbol name matched more than `AMBIGUOUS_NAME_CEILING` definitions.
    pub ambiguous_count: Option<usize>,
}

fn fetch_symbols_by_ids(conn: &Connection, ids: &[i64]) -> Result<HashMap<i64, Symbol>> {
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let ids_json = encode_id_array(ids);
    let mut stmt = conn.prepare(
        "SELECT id, file, name, kind, start_line, end_line, signature
         FROM symbols
         WHERE id IN (SELECT value FROM json_each(?1))",
    )?;
    let rows = stmt.query_map(params![ids_json], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            Symbol {
                file: PathBuf::from(r.get::<_, String>(1)?),
                name: r.get(2)?,
                kind: parse_kind(&r.get::<_, String>(3)?),
                start_line: r.get::<_, i64>(4)? as usize,
                end_line: r.get::<_, i64>(5)? as usize,
                signature: r.get(6)?,
            },
        ))
    })?;
    let mut map = HashMap::new();
    for row in rows.flatten() {
        map.insert(row.0, row.1);
    }
    Ok(map)
}

fn encode_id_array(ids: &[i64]) -> String {
    let mut s = String::with_capacity(ids.len() * 6 + 2);
    s.push('[');
    for (idx, id) in ids.iter().enumerate() {
        if idx > 0 {
            s.push(',');
        }
        use std::fmt::Write;
        let _ = write!(&mut s, "{id}");
    }
    s.push(']');
    s
}

/// Perform a level-batched BFS traversal from all symbols matching `name` (`O(depth)` queries).
pub fn traverse_bfs(
    conn: &Connection,
    name: &str,
    direction: TraversalDirection,
    depth: usize,
    limit: usize,
) -> Result<TraversalResult> {
    let mut root_stmt = conn.prepare(
        "SELECT id, file, name, kind, start_line, end_line, signature
         FROM symbols
         WHERE name = ?1
         ORDER BY file, start_line
         LIMIT ?2",
    )?;
    let root_rows =
        root_stmt.query_map(params![name, (AMBIGUOUS_NAME_CEILING + 1) as i64], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                Symbol {
                    file: PathBuf::from(r.get::<_, String>(1)?),
                    name: r.get(2)?,
                    kind: parse_kind(&r.get::<_, String>(3)?),
                    start_line: r.get::<_, i64>(4)? as usize,
                    end_line: r.get::<_, i64>(5)? as usize,
                    signature: r.get(6)?,
                },
            ))
        })?;
    let mut root_pairs: Vec<(i64, Symbol)> = root_rows.filter_map(|r| r.ok()).collect();
    if root_pairs.len() > AMBIGUOUS_NAME_CEILING {
        let total_count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM symbols WHERE name = ?1",
            params![name],
            |r| r.get(0),
        )?;
        return Ok(TraversalResult {
            roots: Vec::new(),
            nodes: Vec::new(),
            edges: Vec::new(),
            ambiguous_count: Some(total_count.max(0) as usize),
        });
    }

    if root_pairs.is_empty() {
        return Ok(TraversalResult::default());
    }

    let mut visited: HashSet<i64> = root_pairs.iter().map(|(id, _)| *id).collect();
    let mut frontier: Vec<i64> = root_pairs.iter().map(|(id, _)| *id).collect();
    let roots: Vec<Symbol> = root_pairs.drain(..).map(|(_, s)| s).collect();

    let mut nodes = Vec::new();
    let mut edges = Vec::new();
    let max_depth = depth.max(1);

    let incoming = matches!(
        direction,
        TraversalDirection::Callers | TraversalDirection::Impact
    );

    for d in 1..=max_depth {
        if frontier.is_empty() || nodes.len() >= limit {
            break;
        }
        let ids_json = encode_id_array(&frontier);
        let sql = if incoming {
            "SELECT source_id, target_id, kind, line, col, provenance
             FROM edges
             WHERE target_id IN (SELECT value FROM json_each(?1))
             ORDER BY target_id, kind, source_id, line, col"
        } else {
            "SELECT source_id, target_id, kind, line, col, provenance
             FROM edges
             WHERE source_id IN (SELECT value FROM json_each(?1))
             ORDER BY source_id, kind, target_id, line, col"
        };

        let mut stmt = conn.prepare(sql)?;
        let level_edges: Vec<GraphEdge> = stmt
            .query_map(params![ids_json], |r| {
                Ok(GraphEdge {
                    source_id: r.get(0)?,
                    target_id: r.get(1)?,
                    kind: r.get(2)?,
                    line: r.get::<_, i64>(3)?.max(0) as usize,
                    col: r.get::<_, i64>(4)?.max(0) as usize,
                    provenance: r.get(5)?,
                })
            })?
            .filter_map(|r| r.ok())
            .collect();

        let mut next_frontier = Vec::new();
        for edge in level_edges {
            let neighbor_id = if incoming {
                edge.source_id
            } else {
                edge.target_id
            };
            edges.push(edge);
            if visited.insert(neighbor_id) {
                next_frontier.push(neighbor_id);
            }
        }

        if next_frontier.is_empty() {
            break;
        }

        let remaining = limit.saturating_sub(nodes.len());
        if next_frontier.len() > remaining {
            next_frontier.truncate(remaining);
        }

        let sym_map = fetch_symbols_by_ids(conn, &next_frontier)?;
        for id in &next_frontier {
            if let Some(sym) = sym_map.get(id) {
                nodes.push(GraphNode {
                    id: *id,
                    symbol: sym.clone(),
                    depth: d,
                });
            }
        }
        frontier = next_frontier;
    }

    Ok(TraversalResult {
        roots,
        nodes,
        edges,
        ambiguous_count: None,
    })
}
