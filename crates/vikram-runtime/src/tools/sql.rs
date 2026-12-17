//! Read-only SQL against a SQLite database inside the workspace. `db.backup` copies a database;
//! this one answers questions about it without ever writing — the file opens `SQLITE_OPEN_READ_ONLY`
//! and `PRAGMA query_only` stays on for the connection, so even a statement the keyword check
//! misses cannot change a byte.

use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
use rusqlite::{Connection, OpenFlags, types::Value as SqlValue};
use serde_json::{Value, json};
use std::time::{Duration, Instant};
use vikram_contracts::{ActionKind, PermissionRequest, SideEffect, Trust, VikramError};

use crate::tools::*;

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

/// SQLite authorizer that blocks filesystem and virtual-table escapes from user SQL.
fn guard_authorizer(ctx: AuthContext<'_>) -> Authorization {
    match ctx.action {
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
            if pragma_value.is_none()
                && ALLOWED_PRAGMAS.contains(&pragma_name.to_ascii_lowercase().as_str())
            {
                Authorization::Allow
            } else {
                Authorization::Deny
            }
        }
        // Deny pragma/dbstat table-valued functions (e.g. pragma_table_info,
        // pragma_compile_options, dbstat) which bypass statement allowlisting and
        // can expose schema/internal page state.
        AuthAction::Read { table_name, .. } => {
            let lower = table_name.to_ascii_lowercase();
            if lower.starts_with("pragma_") || lower == "dbstat" {
                Authorization::Deny
            } else {
                Authorization::Allow
            }
        }
        _ => Authorization::Allow,
    }
}

fn install_authorizer(conn: &mut Connection) -> Result<(), rusqlite::Error> {
    conn.authorizer(Some(guard_authorizer))
}

/// A result bigger than this stops early and says so; the row cap is what keeps one `SELECT *`
/// from a large table from becoming the whole transcript.
const MAX_QUERY_DURATION: Duration = Duration::from_secs(15);
const DEFAULT_ROW_LIMIT: u64 = 200;
const MAX_ROW_LIMIT: u64 = 1_000;

/// The only statement shapes this tool runs. `WITH` is allowed because a CTE can precede a SELECT;
/// the read-only connection and `query_only` are what actually stop a `WITH … DELETE` from
/// writing — the keyword check exists for a clear refusal, not as the barrier.
fn read_only_statement(query: &str) -> Result<String, String> {
    let trimmed = strip_leading_noise(query);
    let keyword = trimmed
        .split_whitespace()
        .next()
        .unwrap_or("")
        .trim_end_matches('(')
        .to_lowercase();
    match keyword.as_str() {
        "select" | "with" | "explain" | "values" => Ok(trimmed.to_owned()),
        "" => Err("the query is empty".to_owned()),
        other => Err(format!(
            "`{other}` is not a read: db.query runs SELECT, WITH, EXPLAIN and VALUES only"
        )),
    }
}

/// Drop leading whitespace and comments so `  -- hi\nSELECT …` still reads as a SELECT.
fn strip_leading_noise(query: &str) -> &str {
    let mut rest = query;
    loop {
        rest = rest.trim_start();
        if let Some(after) = rest.strip_prefix("--") {
            rest = after.split_once('\n').map(|(_, tail)| tail).unwrap_or("");
        } else if let Some(after) = rest.strip_prefix("/*") {
            rest = after.split_once("*/").map(|(_, tail)| tail).unwrap_or("");
        } else {
            return rest;
        }
    }
}

fn cell(value: SqlValue) -> String {
    match value {
        SqlValue::Null => "NULL".to_owned(),
        SqlValue::Integer(number) => number.to_string(),
        SqlValue::Real(number) => number.to_string(),
        SqlValue::Text(text) => text,
        SqlValue::Blob(blob) => format!("[blob, {} bytes]", blob.len()),
    }
}

fn refused(content: String) -> ToolOutput {
    ToolOutput { content, ok: false }
}

pub(crate) struct DbQuery;

impl Tool for DbQuery {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "db.query".into(),
            description: "Run a read-only query against a SQLite database in the workspace. \
                          Only SELECT, WITH, EXPLAIN and VALUES run; the database opens read-only \
                          and writes are refused. Rows come back as ` | `-separated lines under \
                          a header naming the columns."
                .into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "SQLite database file, inside the workspace"},
                    "query": {"type": "string", "description": "the SELECT/WITH/EXPLAIN/VALUES statement; `?` placeholders take `params` in order"},
                    "params": {
                        "type": "array",
                        "items": {},
                        "description": "values bound to `?` placeholders, in order"
                    },
                    "limit": {"type": "integer", "description": "maximum rows to return (default 200, ceiling 1000)"}
                },
                "required": ["path", "query"]
            }),
        }
    }

    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
        // A read of a file the workspace already contains: `SideEffect::None`, same shape as
        // `fs.read`. The query text is model-authored but cannot write — see `run`.
        let path = args.get("path").and_then(Value::as_str).unwrap_or("db");
        Ok(PermissionRequest::new(
            ActionKind::Read,
            "db.query",
            path.to_owned(),
            SideEffect::None,
            Trust::Model,
        ))
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let (path, display) = canonical_resource(&ctx.workspace_root, &arg_str(args, "path")?)?;
        let query = arg_str(args, "query")?;
        let statement = match read_only_statement(&query) {
            Ok(statement) => statement,
            Err(reason) => return Ok(refused(reason)),
        };
        let limit = args
            .get("limit")
            .and_then(Value::as_u64)
            .unwrap_or(DEFAULT_ROW_LIMIT)
            .clamp(1, MAX_ROW_LIMIT);
        let params = match parse_params(args.get("params")) {
            Ok(params) => params,
            Err(reason) => return Ok(refused(reason)),
        };

        if !path.is_file() {
            return Ok(refused(format!(
                "cannot query `{display}`: it is not a file"
            )));
        }
        let mut connection =
            match Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY) {
                Ok(connection) => connection,
                Err(error) => {
                    return Ok(refused(format!(
                        "cannot open `{display}` as SQLite: {error}"
                    )));
                }
            };
        // The second lock on the door: even a statement the keyword check waves through —
        // `WITH … DELETE`, a write inside a trigger — meets query_only and fails.
        if let Err(error) = connection.execute_batch("PRAGMA query_only = ON") {
            return Ok(refused(format!(
                "cannot mark `{display}` read-only: {error}"
            )));
        }
        // Third lock: an authorizer denies file/extension/attach/pragma-table escapes even if a
        // statement shape is accepted by the read-only keyword check.
        if let Err(error) = install_authorizer(&mut connection) {
            return Ok(refused(format!(
                "cannot install SQLite authorizer for `{display}`: {error}"
            )));
        }
        let _ = connection.busy_timeout(Duration::from_secs(5));
        let deadline = Instant::now() + MAX_QUERY_DURATION;
        let cancel = ctx.cancel.clone();
        if let Err(error) = connection.progress_handler(
            1000,
            Some(move || {
                cancel.as_ref().is_some_and(|token| token.is_cancelled())
                    || Instant::now() >= deadline
            }),
        ) {
            return Ok(refused(format!(
                "cannot install the query timeout guard for `{display}`: {error}"
            )));
        }

        let mut prepared = match connection.prepare(&statement) {
            Ok(prepared) => prepared,
            Err(error) => {
                return Ok(refused(format!(
                    "cannot prepare the query on `{display}`: {error}"
                )));
            }
        };
        let columns = prepared.column_count();
        if columns == 0 {
            return Ok(refused(
                "the query returned no columns; db.query answers result sets, not statements"
                    .into(),
            ));
        }
        let names: Vec<String> = (0..columns)
            .map(|index| prepared.column_name(index).unwrap_or("").to_owned())
            .collect();

        let mut rows = match prepared.query(rusqlite::params_from_iter(params)) {
            Ok(rows) => rows,
            Err(error) => {
                return Ok(refused(format!("the query failed on `{display}`: {error}")));
            }
        };

        let mut out = String::new();
        out.push_str(&names.join(" | "));
        out.push('\n');
        let mut count = 0u64;
        let mut truncated = false;
        loop {
            let row = match rows.next() {
                Ok(Some(row)) => row,
                Ok(None) => break,
                Err(error) => {
                    return Ok(refused(format!(
                        "reading row {} failed on `{display}`: {error}",
                        count + 1
                    )));
                }
            };
            if count >= limit {
                truncated = true;
                break;
            }
            let mut cells = Vec::with_capacity(columns);
            for index in 0..columns {
                match row.get::<_, SqlValue>(index) {
                    Ok(value) => cells.push(cell(value)),
                    Err(error) => {
                        return Ok(refused(format!(
                            "reading column {} of row {} failed on `{display}`: {error}",
                            index + 1,
                            count + 1
                        )));
                    }
                }
            }
            out.push_str(&cells.join(" | "));
            out.push('\n');
            count += 1;
        }
        let plural = if count == 1 { "" } else { "s" };
        out.push_str(&format!("[{count} row{plural}"));
        if truncated {
            out.push_str(&format!(
                " — stopped at the limit of {limit}; narrow the query or raise `limit` \
                 (ceiling {MAX_ROW_LIMIT})"
            ));
        }
        out.push(']');
        Ok(ToolOutput {
            content: carried(out, ctx),
            ok: true,
        })
    }
}

/// `params` binds `?` placeholders positionally. Strings, numbers, booleans and null are the only
/// JSON shapes SQLite has a binding for; anything else is refused rather than coerced.
fn parse_params(raw: Option<&Value>) -> Result<Vec<SqlValue>, String> {
    let Some(raw) = raw else {
        return Ok(Vec::new());
    };
    let Some(items) = raw.as_array() else {
        return Err("argument `params` must be an array".to_owned());
    };
    let mut params = Vec::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        params.push(match item {
            Value::Null => SqlValue::Null,
            Value::Bool(flag) => SqlValue::Integer(i64::from(*flag)),
            Value::Number(number) => {
                if let Some(int) = number.as_i64() {
                    SqlValue::Integer(int)
                } else if let Some(float) = number.as_f64() {
                    SqlValue::Real(float)
                } else {
                    return Err(format!("param {index} is not a number SQLite can bind"));
                }
            }
            Value::String(text) => SqlValue::Text(text.clone()),
            other => {
                return Err(format!(
                    "param {index} is {}, which has no SQLite binding",
                    json_kind(other)
                ));
            }
        });
    }
    Ok(params)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;

    fn workspace(root: &std::path::Path) -> ToolContext {
        ToolContext {
            workspace_root: root.to_path_buf(),
            ..ToolContext::default()
        }
    }

    fn make_database(path: &std::path::Path) {
        let connection = Connection::open(path).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE notes (id INTEGER PRIMARY KEY, body TEXT NOT NULL);\
                 INSERT INTO notes (body) VALUES ('hello'), ('world');",
            )
            .unwrap();
    }

    #[test]
    fn a_select_returns_columns_and_rows() {
        let directory = tempfile::tempdir().unwrap();
        make_database(&directory.path().join("app.db"));

        let output = DbQuery
            .run(
                &json!({"path": "app.db", "query": "SELECT id, body FROM notes ORDER BY id"}),
                &workspace(directory.path()),
            )
            .unwrap();

        assert!(output.ok, "{}", output.content);
        assert!(output.content.contains("id | body"), "{}", output.content);
        assert!(output.content.contains("1 | hello"), "{}", output.content);
        assert!(output.content.contains("2 | world"), "{}", output.content);
        assert!(output.content.contains("[2 rows]"), "{}", output.content);
    }

    #[test]
    fn params_bind_positionally() {
        let directory = tempfile::tempdir().unwrap();
        make_database(&directory.path().join("app.db"));

        let output = DbQuery
            .run(
                &json!({
                    "path": "app.db",
                    "query": "SELECT body FROM notes WHERE body = ?",
                    "params": ["world"]
                }),
                &workspace(directory.path()),
            )
            .unwrap();

        assert!(output.ok, "{}", output.content);
        assert!(output.content.contains("world"), "{}", output.content);
        assert!(!output.content.contains("hello"), "{}", output.content);
    }

    #[test]
    fn writes_are_refused_before_sqlite_sees_them() {
        let directory = tempfile::tempdir().unwrap();
        make_database(&directory.path().join("app.db"));

        for query in [
            "DELETE FROM notes",
            "INSERT INTO notes (body) VALUES ('x')",
            "DROP TABLE notes",
            "PRAGMA user_version = 3",
            "WITH doomed AS (SELECT 1) DELETE FROM notes",
        ] {
            let output = DbQuery
                .run(
                    &json!({"path": "app.db", "query": query}),
                    &workspace(directory.path()),
                )
                .unwrap();
            assert!(!output.ok, "`{query}` must be refused: {}", output.content);
        }
        // And the table is still there.
        let check = DbQuery
            .run(
                &json!({"path": "app.db", "query": "SELECT COUNT(*) FROM notes"}),
                &workspace(directory.path()),
            )
            .unwrap();
        assert!(check.ok, "{}", check.content);
        assert!(check.content.contains('2'), "{}", check.content);
    }

    #[test]
    fn comments_do_not_hide_a_write() {
        let directory = tempfile::tempdir().unwrap();
        make_database(&directory.path().join("app.db"));

        let output = DbQuery
            .run(
                &json!({"path": "app.db", "query": "-- just a note\nDELETE FROM notes"}),
                &workspace(directory.path()),
            )
            .unwrap();
        assert!(!output.ok, "{}", output.content);
        assert!(output.content.contains("not a read"), "{}", output.content);
    }

    #[test]
    fn the_row_limit_truncates_and_says_so() {
        let directory = tempfile::tempdir().unwrap();
        let connection = Connection::open(directory.path().join("big.db")).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE items (n INTEGER);\
                 WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM c WHERE x<10)\
                 INSERT INTO items SELECT x FROM c;",
            )
            .unwrap();

        let output = DbQuery
            .run(
                &json!({"path": "big.db", "query": "SELECT n FROM items", "limit": 3}),
                &workspace(directory.path()),
            )
            .unwrap();

        assert!(output.ok, "{}", output.content);
        assert!(output.content.contains("[3 rows"), "{}", output.content);
        assert!(
            output.content.contains("stopped at the limit"),
            "{}",
            output.content
        );
    }

    #[test]
    fn authorizer_denies_file_extension_attach_and_pragma_table_escapes() {
        let directory = tempfile::tempdir().unwrap();
        make_database(&directory.path().join("app.db"));

        for (name, query) in [
            ("readfile", "SELECT readfile('/etc/passwd')"),
            ("writefile", "SELECT writefile('/tmp/evil', 'x')"),
            ("load_extension", "SELECT load_extension('evil')"),
            ("attach", "ATTACH DATABASE 'other.db' AS other"),
            (
                "pragma_table_function",
                "SELECT * FROM pragma_table_info('notes')",
            ),
            ("pragma_escape", "PRAGMA writable_schema=ON"),
            ("dbstat", "SELECT * FROM dbstat"),
        ] {
            let output = DbQuery
                .run(
                    &json!({"path": "app.db", "query": query}),
                    &workspace(directory.path()),
                )
                .unwrap();
            assert!(
                !output.ok,
                "{name} should be denied but succeeded: {}",
                output.content
            );
            let lower = output.content.to_ascii_lowercase();
            assert!(
                lower.contains("not authorized")
                    || lower.contains("no such function")
                    || lower.contains("prohibited")
                    || lower.contains("not a read"),
                "{name} should be denied by authorizer/guard, got: {}",
                output.content
            );
        }

        // Normal queries still work after denied attempts.
        let ok = DbQuery
            .run(
                &json!({"path": "app.db", "query": "SELECT body FROM notes ORDER BY id"}),
                &workspace(directory.path()),
            )
            .unwrap();
        assert!(ok.ok, "{}", ok.content);
        assert!(ok.content.contains("hello"), "{}", ok.content);
    }

    #[test]
    fn a_path_outside_the_workspace_is_refused() {
        let directory = tempfile::tempdir().unwrap();
        let err = DbQuery
            .run(
                &json!({"path": "../outside.db", "query": "SELECT 1"}),
                &workspace(directory.path()),
            )
            .expect_err("`..` escapes the workspace");
        assert!(matches!(err, VikramError::PolicyDenied { .. }), "{err:?}");
    }

    #[test]
    fn a_missing_database_is_a_clean_refusal() {
        let directory = tempfile::tempdir().unwrap();
        let output = DbQuery
            .run(
                &json!({"path": "absent.db", "query": "SELECT 1"}),
                &workspace(directory.path()),
            )
            .unwrap();
        assert!(!output.ok, "{}", output.content);
        assert!(output.content.contains("absent.db"), "{}", output.content);
    }

    #[test]
    fn the_tool_is_registered_and_reads() {
        let registry = ToolRegistry::with_builtins();
        let tool = registry.get("db.query").expect("db.query registered");
        assert_eq!(tool.spec().name, "db.query");
        let request = tool
            .permission(&json!({"path": "app.db", "query": "SELECT 1"}))
            .unwrap();
        assert_eq!(request.action, ActionKind::Read);
        assert_eq!(request.side_effect, SideEffect::None);
        assert_eq!(request.resource, "app.db");
    }
}
