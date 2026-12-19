//! Workspace-contained SQLite inspection and query tools (`db.tables`, `db.query`).

use crate::fs::{check_lease_write, lexical_normalize, resolve_workspace_path};
use async_trait::async_trait;
use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
use rusqlite::types::ValueRef;
use rusqlite::{Connection, OpenFlags};
use serde_json::{Value, json};
use std::path::Path;
use std::time::{Duration, Instant};
use vikram_loop::{Tool, ToolContext, ToolEffectClass, ToolError, ToolOutput};

const DEFAULT_ROW_LIMIT: usize = 100;
const MAX_ROW_LIMIT: usize = 1000;
const SQLITE_BUSY_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_STATEMENT_DURATION: Duration = Duration::from_secs(15);

/// Pragma names that take an argument for read-only inspection (e.g. `PRAGMA table_info(users)`).
const READ_ARG_PRAGMAS: &[&str] = &[
    "foreign_key_list",
    "index_info",
    "index_list",
    "index_xinfo",
    "table_info",
    "table_list",
    "table_xinfo",
];

const ALLOWED_PRAGMAS: &[&str] = &[
    "application_id",
    "collation_list",
    "database_list",
    "encoding",
    "foreign_key_list",
    "freelist_count",
    "index_info",
    "index_list",
    "index_xinfo",
    "page_count",
    "page_size",
    "schema_version",
    "table_info",
    "table_list",
    "table_xinfo",
    "user_version",
];

/// SQLite authorizer that blocks filesystem, virtual-table, writable-pragma, and
/// (in read-only mode) DDL/DML escapes from user SQL.
fn guard_authorizer(ctx: AuthContext<'_>, allow_write: bool) -> Authorization {
    let action = ctx.action;
    match action {
        AuthAction::Attach { .. }
        | AuthAction::Detach { .. }
        | AuthAction::CreateVtable { .. }
        | AuthAction::DropVtable { .. }
        | AuthAction::Unknown { .. } => Authorization::Deny,
        AuthAction::Function { function_name } => {
            if matches!(
                function_name.to_ascii_lowercase().as_str(),
                "readfile" | "writefile" | "load_extension"
            ) {
                Authorization::Deny
            } else {
                Authorization::Allow
            }
        }
        AuthAction::Pragma {
            pragma_name,
            pragma_value,
        } => {
            let lower = pragma_name.to_ascii_lowercase();
            let read_only_form =
                pragma_value.is_none() || READ_ARG_PRAGMAS.contains(&lower.as_str());
            if ALLOWED_PRAGMAS.contains(&lower.as_str()) && read_only_form {
                Authorization::Allow
            } else {
                Authorization::Deny
            }
        }
        // Deny pragma/dbstat table-valued functions which bypass statement allowlisting
        // and expose schema/internal page state.
        AuthAction::Read { table_name, .. } => {
            let lower = table_name.to_ascii_lowercase();
            if lower.starts_with("pragma_") || lower == "dbstat" {
                Authorization::Deny
            } else {
                Authorization::Allow
            }
        }
        AuthAction::Insert { .. }
        | AuthAction::Update { .. }
        | AuthAction::Delete { .. }
        | AuthAction::CreateIndex { .. }
        | AuthAction::CreateTable { .. }
        | AuthAction::CreateTempIndex { .. }
        | AuthAction::CreateTempTable { .. }
        | AuthAction::CreateTempTrigger { .. }
        | AuthAction::CreateTempView { .. }
        | AuthAction::CreateTrigger { .. }
        | AuthAction::CreateView { .. }
        | AuthAction::DropIndex { .. }
        | AuthAction::DropTable { .. }
        | AuthAction::DropTempIndex { .. }
        | AuthAction::DropTempTable { .. }
        | AuthAction::DropTempTrigger { .. }
        | AuthAction::DropTempView { .. }
        | AuthAction::DropTrigger { .. }
        | AuthAction::DropView { .. }
        | AuthAction::AlterTable { .. }
        | AuthAction::Reindex { .. }
        | AuthAction::Analyze { .. } => {
            if allow_write {
                Authorization::Allow
            } else {
                Authorization::Deny
            }
        }
        _ => Authorization::Allow,
    }
}

fn guard_authorizer_read(ctx: AuthContext<'_>) -> Authorization {
    guard_authorizer(ctx, false)
}

fn guard_authorizer_write(ctx: AuthContext<'_>) -> Authorization {
    guard_authorizer(ctx, true)
}

fn install_authorizer(conn: &mut Connection, allow_write: bool) -> Result<(), ToolError> {
    let authorizer: fn(AuthContext<'_>) -> Authorization = if allow_write {
        guard_authorizer_write
    } else {
        guard_authorizer_read
    };
    conn.authorizer(Some(authorizer)).map_err(|e| {
        ToolError::ExecutionFailed(format!("failed installing SQLite authorizer: {e}"))
    })
}

fn install_runaway_guard(
    conn: &mut Connection,
    cancel: tokio_util::sync::CancellationToken,
) -> Result<(), ToolError> {
    let deadline = Instant::now() + MAX_STATEMENT_DURATION;
    conn.progress_handler(
        1000,
        Some(move || cancel.is_cancelled() || Instant::now() >= deadline),
    )
    .map_err(|e| {
        ToolError::ExecutionFailed(format!("failed installing SQLite progress guard: {e}"))
    })
}

fn require_non_empty_string<'a>(input: &'a Value, field: &str) -> Result<&'a str, ToolError> {
    let val = input
        .get(field)
        .and_then(Value::as_str)
        .ok_or_else(|| ToolError::InvalidArguments(format!("missing string field `{field}`")))?;
    if val.trim().is_empty() {
        return Err(ToolError::InvalidArguments(format!(
            "field `{field}` must not be empty"
        )));
    }
    Ok(val)
}

fn path_conflict_key(input: &Value) -> Option<String> {
    input.get("path").and_then(Value::as_str).map(|s| {
        lexical_normalize(Path::new(s))
            .to_string_lossy()
            .into_owned()
    })
}

async fn ensure_existing_regular_file(path: &Path, raw_path: &str) -> Result<(), ToolError> {
    let meta = tokio::fs::metadata(path).await.map_err(|_| {
        ToolError::InvalidArguments(format!("SQLite database `{raw_path}` does not exist"))
    })?;
    if !meta.is_file() {
        return Err(ToolError::InvalidArguments(format!(
            "path `{raw_path}` is not a regular file"
        )));
    }
    Ok(())
}

fn format_sqlite_value(val: ValueRef<'_>) -> String {
    match val {
        ValueRef::Null => "NULL".to_owned(),
        ValueRef::Integer(i) => i.to_string(),
        ValueRef::Real(f) => f.to_string(),
        ValueRef::Text(bytes) => String::from_utf8_lossy(bytes).replace(['\r', '\n'], " "),
        ValueRef::Blob(bytes) => format!("<blob: {} bytes>", bytes.len()),
    }
}

struct QueryRows {
    columns: Vec<String>,
    rows: Vec<Vec<String>>,
    truncated: bool,
}

fn format_table_rows(result: &QueryRows) -> String {
    if result.columns.is_empty() {
        return "query returned 0 columns".to_owned();
    }
    if result.rows.is_empty() {
        return format!("{}\n(0 rows)", result.columns.join(" | "));
    }

    let mut out = Vec::with_capacity(result.rows.len() + 3);
    out.push(result.columns.join(" | "));
    out.push(
        result
            .columns
            .iter()
            .map(|c| "-".repeat(c.len().max(3)))
            .collect::<Vec<_>>()
            .join("-+-"),
    );
    for row in &result.rows {
        out.push(row.join(" | "));
    }
    if result.truncated {
        out.push(format!(
            "(showing first {} row(s); limit reached)",
            result.rows.len()
        ));
    } else {
        out.push(format!("({} row(s))", result.rows.len()));
    }
    out.join("\n")
}

fn collect_query_rows(
    stmt: &mut rusqlite::Statement<'_>,
    limit: usize,
) -> Result<QueryRows, rusqlite::Error> {
    let col_count = stmt.column_count();
    let columns: Vec<String> = (0..col_count)
        .map(|idx| stmt.column_name(idx).unwrap_or("?").to_owned())
        .collect();

    let mut rows_iter = stmt.query([])?;
    let mut rows = Vec::new();
    let mut truncated = false;

    while let Some(row) = rows_iter.next()? {
        if rows.len() >= limit {
            truncated = true;
            break;
        }
        let mut cells = Vec::with_capacity(col_count);
        for idx in 0..col_count {
            cells.push(format_sqlite_value(row.get_ref(idx)?));
        }
        rows.push(cells);
    }

    Ok(QueryRows {
        columns,
        rows,
        truncated,
    })
}

/// Lists tables, views, and their SQL definitions in a workspace SQLite database (`db.tables`).
#[derive(Debug, Default, Clone, Copy)]
pub struct DbTablesTool;

#[async_trait]
impl Tool for DbTablesTool {
    fn name(&self) -> &str {
        "db.tables"
    }

    fn description(&self) -> &str {
        "List tables and views with their SQL schema definitions from a workspace SQLite database, opened read-only. Use first to learn the schema before running SQL in db.query; skip for non-SQLite files, and note the database file must exist as a regular non-protected file inside the workspace."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "Path to SQLite database inside workspace" }
            },
            "required": ["path"]
        })
    }

    fn effect_class(&self, _input: &Value) -> ToolEffectClass {
        ToolEffectClass::PureRead
    }

    fn conflict_key(&self, input: &Value) -> Option<String> {
        path_conflict_key(input)
    }

    async fn execute(&self, input: Value, ctx: ToolContext) -> Result<ToolOutput, ToolError> {
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }

        let raw_path = require_non_empty_string(&input, "path")?;
        let path = resolve_workspace_path(raw_path, &ctx.workspace_root)?;
        ensure_existing_regular_file(&path, raw_path).await?;

        let cancel = ctx.cancel.clone();
        let rendered = tokio::task::spawn_blocking(move || -> Result<String, ToolError> {
            let mut conn = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY)
                .map_err(|e| {
                    ToolError::ExecutionFailed(format!("failed opening SQLite DB read-only: {e}"))
                })?;
            install_authorizer(&mut conn, false)?;
            install_runaway_guard(&mut conn, cancel)?;
            let _ = conn.busy_timeout(SQLITE_BUSY_TIMEOUT);

            let mut stmt = conn
                .prepare(
                    "SELECT name, type, sql
                     FROM sqlite_master
                     WHERE type IN ('table', 'view')
                     ORDER BY type, name",
                )
                .map_err(|e| {
                    ToolError::ExecutionFailed(format!("failed querying sqlite_master: {e}"))
                })?;

            let rows = stmt
                .query_map([], |row| {
                    let name: String = row.get(0)?;
                    let kind: String = row.get(1)?;
                    let sql: Option<String> = row.get(2)?;
                    Ok((name, kind, sql))
                })
                .map_err(|e| {
                    ToolError::ExecutionFailed(format!("failed reading sqlite_master rows: {e}"))
                })?;

            let mut entries = Vec::new();
            for row in rows {
                let (name, kind, sql) = row.map_err(|e| {
                    ToolError::ExecutionFailed(format!("failed decoding sqlite_master row: {e}"))
                })?;
                let schema_sql = sql.unwrap_or_else(|| "<no SQL definition>".to_owned());
                entries.push(format!("[{kind}] {name}\n{schema_sql}"));
            }

            if entries.is_empty() {
                Ok("no tables or views found".to_owned())
            } else {
                Ok(entries.join("\n\n"))
            }
        })
        .await
        .map_err(|e| ToolError::ExecutionFailed(format!("db.tables task failed: {e}")))??;

        Ok(ToolOutput::ok(rendered))
    }
}

/// Executes SQL queries against a workspace SQLite database (`db.query`).
///
/// Opens with `SQLITE_OPEN_READ_ONLY` by default; `allow_write: true` requires write lease
/// capability and explicit approval (`ctx.pre_approved`).
#[derive(Debug, Default, Clone, Copy)]
pub struct DbQueryTool;

#[async_trait]
impl Tool for DbQueryTool {
    fn name(&self) -> &str {
        "db.query"
    }

    fn description(&self) -> &str {
        "Run one SQL statement against a workspace SQLite database, read-only by default (limit default 100, max 1000); pass allow_write=true for mutations or DDL, which requires a write lease plus explicit approval. Use after db.tables to inspect or change rows; the authorizer blocks ATTACH/DETACH, readfile/writefile, load_extension, virtual tables, writable pragmas, and pragma_/dbstat table functions, and statements stop after 15s or on cancellation."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "Path to SQLite database inside workspace" },
                "sql": { "type": "string", "description": "SQL statement to execute" },
                "limit": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": 1000,
                    "default": 100,
                    "description": "Maximum rows returned for result-set queries"
                },
                "allow_write": {
                    "type": "boolean",
                    "default": false,
                    "description": "Allow write/DDL statements (requires write lease and approval)"
                }
            },
            "required": ["path", "sql"]
        })
    }

    fn effect_class(&self, input: &Value) -> ToolEffectClass {
        if input.get("allow_write").and_then(Value::as_bool) == Some(true) {
            ToolEffectClass::Mutating
        } else {
            ToolEffectClass::PureRead
        }
    }

    fn conflict_key(&self, input: &Value) -> Option<String> {
        path_conflict_key(input)
    }

    async fn execute(&self, input: Value, ctx: ToolContext) -> Result<ToolOutput, ToolError> {
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }

        let raw_path = require_non_empty_string(&input, "path")?;
        let sql = require_non_empty_string(&input, "sql")?.to_owned();

        let limit = match input.get("limit") {
            None | Some(Value::Null) => DEFAULT_ROW_LIMIT,
            Some(v) => {
                let raw = v.as_u64().ok_or_else(|| {
                    ToolError::InvalidArguments("`limit` must be a positive integer".to_owned())
                })?;
                if !(1..=MAX_ROW_LIMIT as u64).contains(&raw) {
                    return Err(ToolError::InvalidArguments(format!(
                        "`limit` must be between 1 and {MAX_ROW_LIMIT}"
                    )));
                }
                raw as usize
            }
        };

        let allow_write = match input.get("allow_write") {
            None | Some(Value::Null) => false,
            Some(v) => v.as_bool().ok_or_else(|| {
                ToolError::InvalidArguments("`allow_write` must be a boolean".to_owned())
            })?,
        };

        let path = resolve_workspace_path(raw_path, &ctx.workspace_root)?;

        if !allow_write {
            ensure_existing_regular_file(&path, raw_path).await?;
            let cancel = ctx.cancel.clone();
            let rendered = tokio::task::spawn_blocking(move || -> Result<String, ToolError> {
                let mut conn = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY)
                    .map_err(|e| {
                        ToolError::ExecutionFailed(format!(
                            "failed opening SQLite DB read-only: {e}"
                        ))
                    })?;
                install_authorizer(&mut conn, false)?;
                install_runaway_guard(&mut conn, cancel)?;
                let _ = conn.busy_timeout(SQLITE_BUSY_TIMEOUT);

                let mut stmt = conn.prepare(&sql).map_err(|e| {
                    ToolError::ExecutionFailed(format!("SQL prepare failed (read-only): {e}"))
                })?;

                if stmt.column_count() == 0 {
                    stmt.execute([]).map_err(|e| {
                        ToolError::ExecutionFailed(format!(
                            "SQL execution failed (read-only mode): {e}"
                        ))
                    })?;
                    return Ok("statement executed (0 rows)".to_owned());
                }

                let query_rows = collect_query_rows(&mut stmt, limit).map_err(|e| {
                    ToolError::ExecutionFailed(format!("SQL query failed (read-only): {e}"))
                })?;
                Ok(format_table_rows(&query_rows))
            })
            .await
            .map_err(|e| ToolError::ExecutionFailed(format!("db.query task failed: {e}")))??;

            return Ok(ToolOutput::ok(rendered));
        }

        check_lease_write(&ctx.lease, &path)?;
        if !ctx.pre_approved {
            let preview_sql: String = sql.split_whitespace().collect::<Vec<_>>().join(" ");
            let truncated_sql: String = preview_sql.chars().take(120).collect();
            return Err(ToolError::ApprovalRequired {
                preview: format!("db.query (allow_write=true) on `{raw_path}`: {truncated_sql}"),
            });
        }

        if let Ok(meta) = tokio::fs::metadata(&path).await
            && meta.is_dir()
        {
            return Err(ToolError::InvalidArguments(format!(
                "path `{raw_path}` is a directory"
            )));
        }

        let _guards = ctx.locks.acquire_sorted(std::slice::from_ref(&path)).await;
        let path_for_task = path.clone();
        let cancel = ctx.cancel.clone();

        let rendered = tokio::task::spawn_blocking(move || -> Result<String, ToolError> {
            if let Some(parent) = path_for_task.parent()
                && !parent.exists()
            {
                std::fs::create_dir_all(parent).map_err(|e| {
                    ToolError::ExecutionFailed(format!(
                        "failed creating parent directory for `{}`: {e}",
                        path_for_task.display()
                    ))
                })?;
            }
            let mut conn = Connection::open_with_flags(
                &path_for_task,
                OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE,
            )
            .map_err(|e| {
                ToolError::ExecutionFailed(format!("failed opening SQLite DB read-write: {e}"))
            })?;
            install_authorizer(&mut conn, true)?;
            install_runaway_guard(&mut conn, cancel)?;
            let _ = conn.busy_timeout(SQLITE_BUSY_TIMEOUT);

            let mut stmt = conn
                .prepare(&sql)
                .map_err(|e| ToolError::ExecutionFailed(format!("SQL prepare failed: {e}")))?;

            if stmt.column_count() == 0 {
                let changed = stmt.execute([]).map_err(|e| {
                    ToolError::ExecutionFailed(format!("SQL execution failed: {e}"))
                })?;
                Ok(format!("executed successfully ({changed} row(s) affected)"))
            } else {
                let query_rows = collect_query_rows(&mut stmt, limit)
                    .map_err(|e| ToolError::ExecutionFailed(format!("SQL query failed: {e}")))?;
                Ok(format_table_rows(&query_rows))
            }
        })
        .await
        .map_err(|e| ToolError::ExecutionFailed(format!("db.query task failed: {e}")))??;

        Ok(ToolOutput::ok(rendered).with_edited_paths(vec![path]))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use tempfile::TempDir;
    use tokio_util::sync::CancellationToken;
    use vikram_kernel::{CapabilityLease, KernelStore};
    use vikram_loop::{FileStampTracker, PathLockTable};

    async fn make_ctx(ws: &TempDir, writable: bool, pre_approved: bool) -> ToolContext {
        let store = KernelStore::open_in_memory().await.unwrap();
        let writable_roots = if writable {
            vec![ws.path().to_path_buf()]
        } else {
            Vec::new()
        };
        let lease = CapabilityLease::new_root(0, u64::MAX, None, writable_roots, false, 2);
        ToolContext {
            session_id: "test-db".to_owned(),
            step_seq: 1,
            workspace_root: ws.path().to_path_buf(),
            cancel: CancellationToken::new(),
            store,
            locks: Arc::new(PathLockTable::new()),
            stamps: Arc::new(FileStampTracker::new()),
            lease,
            pre_approved,
        }
    }

    fn seed_db(path: &Path) {
        let conn = Connection::open(path).unwrap();
        conn.execute_batch(
            "CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT NOT NULL, score REAL, raw BLOB, note TEXT);
             CREATE VIEW active_users AS SELECT id, name FROM users WHERE id > 0;
             INSERT INTO users (id, name, score, raw, note) VALUES
                (1, 'alice', 9.5, X'CAFE', NULL),
                (2, 'bob', 8.0, X'BEEF01', 'hi'),
                (3, 'carol', 7.25, NULL, 'ok');",
        )
        .unwrap();
    }

    #[tokio::test]
    async fn tables_and_readonly_query_with_limit_work() {
        let ws = TempDir::new().unwrap();
        let db_path = ws.path().join("app.db");
        seed_db(&db_path);

        let ctx = make_ctx(&ws, false, false).await;

        let tables_out = DbTablesTool
            .execute(json!({ "path": "app.db" }), ctx.clone())
            .await
            .unwrap();
        assert!(tables_out.text.contains("[table] users"));
        assert!(tables_out.text.contains("CREATE TABLE users"));
        assert!(tables_out.text.contains("[view] active_users"));

        let query_out = DbQueryTool
            .execute(
                json!({
                    "path": "app.db",
                    "sql": "SELECT id, name, score, raw, note FROM users ORDER BY id",
                    "limit": 2
                }),
                ctx,
            )
            .await
            .unwrap();
        assert!(query_out.text.contains("id | name | score | raw | note"));
        assert!(
            query_out
                .text
                .contains("1 | alice | 9.5 | <blob: 2 bytes> | NULL")
        );
        assert!(
            query_out
                .text
                .contains("2 | bob | 8 | <blob: 3 bytes> | hi")
        );
        assert!(!query_out.text.contains("carol"));
        assert!(query_out.text.contains("limit reached"));
    }

    #[tokio::test]
    async fn readonly_rejects_insert_and_write_requires_approval_and_lease() {
        let ws = TempDir::new().unwrap();
        let db_path = ws.path().join("app.db");
        seed_db(&db_path);

        let ro_ctx = make_ctx(&ws, false, false).await;
        let insert_ro = DbQueryTool
            .execute(
                json!({
                    "path": "app.db",
                    "sql": "INSERT INTO users (id, name) VALUES (4, 'dave')"
                }),
                ro_ctx.clone(),
            )
            .await
            .unwrap_err();
        assert!(matches!(insert_ro, ToolError::ExecutionFailed(_)));

        // allow_write=true without write lease fails CapabilityDenied.
        let denied = DbQueryTool
            .execute(
                json!({
                    "path": "app.db",
                    "sql": "INSERT INTO users (id, name) VALUES (4, 'dave')",
                    "allow_write": true
                }),
                ro_ctx,
            )
            .await
            .unwrap_err();
        assert!(matches!(denied, ToolError::CapabilityDenied(_)));

        // allow_write=true with write lease but pre_approved=false fails ApprovalRequired.
        let rw_unapproved = make_ctx(&ws, true, false).await;
        let approval = DbQueryTool
            .execute(
                json!({
                    "path": "app.db",
                    "sql": "INSERT INTO users (id, name) VALUES (4, 'dave')",
                    "allow_write": true
                }),
                rw_unapproved,
            )
            .await
            .unwrap_err();
        assert!(matches!(approval, ToolError::ApprovalRequired { .. }));

        // Pre-approved write succeeds and updates the DB.
        let rw_approved = make_ctx(&ws, true, true).await;
        let write_out = DbQueryTool
            .execute(
                json!({
                    "path": "app.db",
                    "sql": "INSERT INTO users (id, name) VALUES (4, 'dave')",
                    "allow_write": true
                }),
                rw_approved.clone(),
            )
            .await
            .unwrap();
        assert!(write_out.text.contains("1 row(s) affected"));
        assert_eq!(write_out.edited_paths.len(), 1);

        let verify_out = DbQueryTool
            .execute(
                json!({ "path": "app.db", "sql": "SELECT name FROM users WHERE id = 4" }),
                rw_approved,
            )
            .await
            .unwrap();
        assert!(verify_out.text.contains("dave"));
    }

    #[tokio::test]
    async fn authorizer_blocks_sql_escapes_in_read_and_write_modes() {
        let ws = TempDir::new().unwrap();
        let db_path = ws.path().join("app.db");
        seed_db(&db_path);

        let ro_ctx = make_ctx(&ws, false, false).await;
        for sql in [
            "ATTACH DATABASE 'other.db' AS other",
            "SELECT readfile('/etc/passwd')",
            "SELECT writefile('/tmp/evil', 'x')",
            "SELECT load_extension('evil')",
            "PRAGMA writable_schema=ON",
            "SELECT * FROM pragma_table_info('users')",
        ] {
            let err = DbQueryTool
                .execute(json!({ "path": "app.db", "sql": sql }), ro_ctx.clone())
                .await
                .unwrap_err();
            let rendered = format!("{err:?}");
            let lower = rendered.to_ascii_lowercase();
            assert!(
                lower.contains("not authorized")
                    || lower.contains("no such function")
                    || lower.contains("prohibited"),
                "expected authorizer denial for `{sql}`, got: {rendered}"
            );
        }

        // Normal read query and allowlisted PRAGMA statement still work.
        let allowed = DbQueryTool
            .execute(
                json!({ "path": "app.db", "sql": "PRAGMA table_info(users)" }),
                ro_ctx.clone(),
            )
            .await
            .unwrap();
        assert!(allowed.text.contains("name"));

        let rows = DbQueryTool
            .execute(
                json!({ "path": "app.db", "sql": "SELECT name FROM users ORDER BY id" }),
                ro_ctx,
            )
            .await
            .unwrap();
        assert!(rows.text.contains("alice"));
        assert!(rows.text.contains("bob"));

        let rw_ctx = make_ctx(&ws, true, true).await;
        for sql in [
            "ATTACH DATABASE 'other.db' AS other",
            "DETACH DATABASE main",
            "CREATE VIRTUAL TABLE vt USING fts5(content)",
            "SELECT readfile('/etc/passwd')",
            "SELECT load_extension('evil')",
            "SELECT writefile('/tmp/evil', 'x')",
            "PRAGMA writable_schema=ON",
            "SELECT * FROM pragma_compile_options",
        ] {
            let err = DbQueryTool
                .execute(
                    json!({ "path": "app.db", "sql": sql, "allow_write": true }),
                    rw_ctx.clone(),
                )
                .await
                .unwrap_err();
            let rendered = format!("{err:?}");
            let lower = rendered.to_ascii_lowercase();
            assert!(
                lower.contains("not authorized")
                    || lower.contains("no such function")
                    || lower.contains("prohibited"),
                "expected authorizer denial for `{sql}`, got: {rendered}"
            );
        }

        let create_ok = DbQueryTool
            .execute(
                json!({
                    "path": "app.db",
                    "sql": "CREATE TABLE notes (id INTEGER PRIMARY KEY, body TEXT)",
                    "allow_write": true
                }),
                rw_ctx,
            )
            .await
            .unwrap();
        assert!(create_ok.text.contains("executed successfully"));
    }

    #[tokio::test]
    async fn authorizer_denies_writable_pragmas_dbstat_temp_ddl_and_cancels_runaway() {
        let ws = TempDir::new().unwrap();
        let db_path = ws.path().join("app.db");
        seed_db(&db_path);

        let ro_ctx = make_ctx(&ws, false, false).await;
        for sql in [
            "PRAGMA user_version=99",
            "PRAGMA main.schema_version=123",
            "PRAGMA application_id=123",
            "SELECT * FROM dbstat",
            "CREATE TEMP TABLE tt(a)",
        ] {
            let err = DbQueryTool
                .execute(json!({ "path": "app.db", "sql": sql }), ro_ctx.clone())
                .await;
            assert!(err.is_err(), "`{sql}` must be denied in read-only mode");
        }

        let rw_ctx = make_ctx(&ws, true, true).await;
        for sql in [
            "PRAGMA user_version=99",
            "PRAGMA main.schema_version=123",
            "PRAGMA application_id=123",
            "SELECT * FROM dbstat",
        ] {
            let err = DbQueryTool
                .execute(
                    json!({ "path": "app.db", "sql": sql, "allow_write": true }),
                    rw_ctx.clone(),
                )
                .await;
            assert!(err.is_err(), "`{sql}` must be denied in write mode");
        }

        // A runaway recursive CTE must observe cancellation instead of hanging forever.
        let cancel_ctx = make_ctx(&ws, false, false).await;
        let cancel = cancel_ctx.cancel.clone();
        let task = tokio::spawn(async move {
            DbQueryTool
                .execute(
                    json!({
                        "path": "app.db",
                        "sql": "WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM r) SELECT count(*) FROM r"
                    }),
                    cancel_ctx,
                )
                .await
        });
        tokio::time::sleep(std::time::Duration::from_millis(60)).await;
        cancel.cancel();
        let result = tokio::time::timeout(std::time::Duration::from_secs(5), task)
            .await
            .expect("query must stop after cancellation")
            .unwrap();
        assert!(
            result.is_err(),
            "cancelled runaway query must fail: {result:?}"
        );
    }

    #[tokio::test]
    async fn rejects_protected_env_and_traversal() {
        let ws = TempDir::new().unwrap();
        std::fs::write(ws.path().join(".env"), "SECRET=1\n").unwrap();
        let ctx = make_ctx(&ws, true, true).await;

        let env_err = DbTablesTool
            .execute(json!({ "path": ".env" }), ctx.clone())
            .await
            .unwrap_err();
        assert!(matches!(env_err, ToolError::CapabilityDenied(_)));

        let traversal_err = DbQueryTool
            .execute(json!({ "path": "../outside.db", "sql": "SELECT 1" }), ctx)
            .await
            .unwrap_err();
        assert!(matches!(traversal_err, ToolError::CapabilityDenied(_)));
    }
}
