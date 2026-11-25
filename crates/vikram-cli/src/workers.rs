use std::path::Path;

use serde_json::Value;
use vikram_store::{Store, WorkerRow};

use crate::WorkersAction;
use crate::evolution::truncate;

pub fn run(action: WorkersAction, db: &Path) -> Result<(), String> {
    let store = open_existing(db)?;
    let lines = match action {
        WorkersAction::List { status } => list(&store, status.as_deref())?,
        WorkersAction::Show { id } => show(&store, &id)?,
    };
    for line in lines {
        println!("{line}");
    }
    Ok(())
}

fn open_existing(db: &Path) -> Result<Store, String> {
    if !db.exists() {
        return Err(format!(
            "no database at {} — the runtime has not recorded anything yet",
            db.display()
        ));
    }
    Store::open(db).map_err(|e| e.to_string())
}

fn list(store: &Store, status: Option<&str>) -> Result<Vec<String>, String> {
    let rows = store.list_workers().map_err(|e| e.to_string())?;
    if rows.is_empty() {
        return Ok(vec![
            "no delegated workers have been recorded yet".to_string(),
        ]);
    }
    let total = rows.len();
    let shown: Vec<&WorkerRow> = match status.map(|state| state.trim().to_lowercase()) {
        Some(state) => rows
            .iter()
            .filter(|row| row.status.to_lowercase() == state)
            .collect(),
        None => rows.iter().collect(),
    };
    if shown.is_empty() {
        return Ok(vec![format!(
            "no worker is `{}`; {total} worker(s) on record",
            status.unwrap_or_default().trim()
        )]);
    }
    let mut out = vec![format!(
        "{} of {total} worker(s), oldest first",
        shown.len()
    )];
    for row in shown {
        out.push(format!(
            "{}  {}  attempt {}  {}",
            row.id,
            row.status,
            row.attempts,
            objective_of(row)
        ));
    }
    Ok(out)
}

fn show(store: &Store, id: &str) -> Result<Vec<String>, String> {
    let row = store
        .get_worker(id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("no worker named `{id}`"))?;
    let value = record_value(&row).unwrap_or(Value::Null);
    let mut out = vec![
        format!("id: {}", row.id),
        format!("status: {}  attempts: {}", row.status, row.attempts),
        format!("session: {}", row.session),
        format!("parent: {}", row.parent),
        format!("objective: {}", objective_of(&row)),
    ];
    if let Some(model) = value["brief"]["model"].as_str() {
        out.push(format!("model: {model}"));
    }
    if let Some(artifact) = value["artifact"].as_str() {
        out.push(format!("artifact: {artifact}"));
    }
    let notes = value["notes"].as_array().cloned().unwrap_or_default();
    if notes.is_empty() {
        out.push("notes waiting: none".to_string());
        return Ok(out);
    }
    out.push(format!("notes waiting: {}", notes.len()));
    for note in notes {
        let from = note["from_worker"].as_str().unwrap_or("unknown");
        let text = note["text"].as_str().unwrap_or_default();
        out.push(format!("  from {from}: {}", truncate(text.trim(), 200)));
    }
    Ok(out)
}

fn record_value(row: &WorkerRow) -> Option<Value> {
    serde_json::from_str::<Value>(&row.record).ok()
}

fn objective_of(row: &WorkerRow) -> String {
    record_value(row)
        .and_then(|value| value["brief"]["objective"].as_str().map(str::to_owned))
        .map(|text| truncate(text.trim(), 80))
        .filter(|text| !text.is_empty() && text != "…")
        .unwrap_or_else(|| "(no objective recorded)".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store_with(rows: Vec<WorkerRow>) -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("vikram.db");
        let store = Store::open(&db).unwrap();
        for row in rows {
            store.upsert_worker(&row).unwrap();
        }
        (dir, store)
    }

    fn worker_row(id: &str, status: &str, attempts: u32, record: String) -> WorkerRow {
        WorkerRow {
            id: id.to_string(),
            session: format!("ses-{id}"),
            parent: "ses-parent".to_string(),
            status: status.to_string(),
            attempts,
            record,
            created_ms: 1_000,
            updated_ms: 2_000,
        }
    }

    fn record(objective: &str, model: Option<&str>, notes: &[(&str, &str)]) -> String {
        let notes: Vec<Value> = notes
            .iter()
            .map(|(from, text)| serde_json::json!({"from_worker": from, "text": text, "at_ms": 5}))
            .collect();
        serde_json::json!({
            "brief": {"objective": objective, "model": model},
            "artifact": "src/exporter.rs",
            "notes": notes,
        })
        .to_string()
    }

    #[test]
    fn the_list_names_each_worker_and_its_objective() {
        let (_dir, store) = store_with(vec![
            worker_row(
                "wrk-a",
                "partial",
                2,
                record("port the exporter to the new schema", None, &[]),
            ),
            worker_row(
                "wrk-b",
                "done",
                1,
                record("audit the cron table", None, &[]),
            ),
        ]);
        let lines = list(&store, None).unwrap();
        assert_eq!(lines[0], "2 of 2 worker(s), oldest first");
        assert!(lines[1].starts_with("wrk-a  partial  attempt 2  port the exporter"));
        assert!(lines[2].starts_with("wrk-b  done  attempt 1  audit the cron table"));
    }

    #[test]
    fn a_status_filter_that_matches_nothing_says_how_many_are_on_record() {
        let (_dir, store) = store_with(vec![worker_row(
            "wrk-a",
            "done",
            1,
            record("audit the cron table", None, &[]),
        )]);
        let lines = list(&store, Some("partial")).unwrap();
        assert_eq!(lines, vec!["no worker is `partial`; 1 worker(s) on record"]);
    }

    #[test]
    fn show_prints_the_brief_and_the_waiting_notes() {
        let (_dir, store) = store_with(vec![worker_row(
            "wrk-a",
            "partial",
            3,
            record(
                "port the exporter",
                Some("gpt-4.1"),
                &[("wrk-b", "the schema lives in store.rs\nread it first")],
            ),
        )]);
        let lines = show(&store, "wrk-a").unwrap();
        assert!(lines.contains(&"status: partial  attempts: 3".to_string()));
        assert!(lines.contains(&"objective: port the exporter".to_string()));
        assert!(lines.contains(&"model: gpt-4.1".to_string()));
        assert!(lines.contains(&"artifact: src/exporter.rs".to_string()));
        assert!(lines.contains(&"notes waiting: 1".to_string()));
        assert!(
            lines.contains(&"  from wrk-b: the schema lives in store.rs read it first".to_string())
        );
    }

    #[test]
    fn an_unknown_worker_is_named_in_the_error() {
        let (_dir, store) = store_with(Vec::new());
        let err = show(&store, "wrk-ghost").expect_err("no such worker");
        assert_eq!(err, "no worker named `wrk-ghost`");
    }
}
