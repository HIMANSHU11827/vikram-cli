//! `vikram usage` — token usage from the durable ledger.
//!
//! Reads `vikram-store`'s usage tables: grand totals across every session, a
//! per-session breakdown, or one session's recent ledger rows. Everything
//! shown is recorded data; `measured` distinguishes provider-reported token
//! counts from local estimates.

use vikram_contracts::SessionId;
use vikram_store::{Store, UsageRow, UsageTotals};

const SESSION_ROWS: usize = 20;

pub fn run(session: Option<String>, limit: usize, json: bool) -> Result<(), String> {
    let store =
        Store::open(&vikram_runtime::config::database_path()).map_err(|err| err.to_string())?;
    if json {
        let value = match session {
            Some(id) => session_json(&store, &SessionId::new(id), limit)?,
            None => overview_json(&store)?,
        };
        println!(
            "{}",
            serde_json::to_string_pretty(&value).map_err(|err| err.to_string())?
        );
        return Ok(());
    }
    let lines = match session {
        Some(id) => session_lines(&store, &SessionId::new(id), limit)?,
        None => overview_lines(&store)?,
    };
    for line in lines {
        println!("{line}");
    }
    Ok(())
}

fn totals_line(totals: &UsageTotals) -> String {
    format!(
        "{} request(s), {} measured — {} prompt + {} completion = {} total tokens",
        totals.requests,
        totals.measured_requests,
        totals.prompt_tokens,
        totals.completion_tokens,
        totals.total_tokens,
    )
}

fn overview_lines(store: &Store) -> Result<Vec<String>, String> {
    let grand = store.usage_grand_totals().map_err(|e| e.to_string())?;
    if grand.requests == 0 {
        return Ok(vec!["no usage recorded yet".to_string()]);
    }
    let mut out = vec![
        format!("all sessions: {}", totals_line(&grand)),
        String::new(),
    ];

    let sessions = store.list_sessions().map_err(|e| e.to_string())?;
    let mut rows: Vec<(String, UsageTotals)> = Vec::new();
    for row in &sessions {
        let totals = store.usage_totals(&row.id).map_err(|e| e.to_string())?;
        if totals.requests > 0 {
            rows.push((row.title.clone(), totals));
        }
    }
    rows.sort_by_key(|a| std::cmp::Reverse(a.1.total_tokens));
    let shown = rows.len().min(SESSION_ROWS);
    rows.truncate(SESSION_ROWS);
    if shown == 0 {
        return Ok(out);
    }
    out.push(format!(
        "{:>10}  {:>7}  {:>14}  {}",
        "requests", "tokens", "prompt+compl", "session"
    ));
    for (title, totals) in rows {
        let title: String = title.chars().take(40).collect();
        out.push(format!(
            "{:>10}  {:>7}  {:>7}+{:>6}  {}",
            totals.requests,
            totals.total_tokens,
            totals.prompt_tokens,
            totals.completion_tokens,
            title,
        ));
    }
    if sessions.len() > SESSION_ROWS {
        out.push(format!(
            "(top {SESSION_ROWS} of {} sessions with usage)",
            sessions.len()
        ));
    }
    Ok(out)
}

fn session_lines(store: &Store, id: &SessionId, limit: usize) -> Result<Vec<String>, String> {
    let Some(session) = store.get_session(id).map_err(|e| e.to_string())? else {
        return Err(format!("no session `{id}`"));
    };
    let totals = store.usage_totals(id).map_err(|e| e.to_string())?;
    let mut out = vec![format!("{} — {}", session.title, id), totals_line(&totals)];
    if totals.requests == 0 {
        return Ok(out);
    }

    // `list_usage_page` pages ascending, so the newest `limit` rows start at
    // requests - limit.
    let offset = totals.requests.saturating_sub(limit as u64) as usize;
    let rows = store
        .list_usage_page(id, Some(limit), offset)
        .map_err(|e| e.to_string())?;
    out.push(String::new());
    out.push(format!(
        "{:>6}  {:>7}  {:>7}  {:>9}  {:>4}  {}",
        "prompt", "compl.", "total", "when", "meas", "model"
    ));
    let now = vikram_runtime::types::now_ms();
    for row in rows {
        out.push(format!(
            "{:>6}  {:>7}  {:>7}  {:>9}  {:>4}  {}",
            row.prompt_tokens,
            row.completion_tokens,
            row.total_tokens,
            crate::format_age(now, row.ts_ms),
            if row.measured { "yes" } else { "est" },
            row.model,
        ));
    }
    Ok(out)
}

fn session_json(
    store: &Store,
    id: &SessionId,
    limit: usize,
) -> Result<Vec<serde_json::Value>, String> {
    let Some(session) = store.get_session(id).map_err(|e| e.to_string())? else {
        return Err(format!("no session `{id}`"));
    };
    let totals = store.usage_totals(id).map_err(|e| e.to_string())?;
    if totals.requests == 0 {
        return Ok(Vec::new());
    }
    let offset = totals.requests.saturating_sub(limit as u64) as usize;
    let rows = store
        .list_usage_page(id, Some(limit), offset)
        .map_err(|e| e.to_string())?;
    Ok(rows
        .iter()
        .map(|row| usage_row_value(&session.id, row))
        .collect())
}

/// One ledger row as JSON: the columns the `--session` table prints, plus its timestamp.
fn usage_row_value(session: &SessionId, row: &UsageRow) -> serde_json::Value {
    serde_json::json!({
        "session": session.to_string(),
        "ts_ms": row.ts_ms,
        "model": row.model,
        "prompt_tokens": row.prompt_tokens,
        "completion_tokens": row.completion_tokens,
        "total_tokens": row.total_tokens,
        "measured": row.measured,
    })
}

fn overview_json(store: &Store) -> Result<Vec<serde_json::Value>, String> {
    let sessions = store.list_sessions().map_err(|e| e.to_string())?;
    let mut rows: Vec<(String, UsageTotals)> = Vec::new();
    for row in &sessions {
        let totals = store.usage_totals(&row.id).map_err(|e| e.to_string())?;
        if totals.requests > 0 {
            rows.push((row.title.clone(), totals));
        }
    }
    rows.sort_by_key(|a| std::cmp::Reverse(a.1.total_tokens));
    rows.truncate(SESSION_ROWS);
    Ok(rows
        .iter()
        .map(|(title, totals)| {
            serde_json::json!({
                "session": title,
                "requests": totals.requests,
                "measured_requests": totals.measured_requests,
                "prompt_tokens": totals.prompt_tokens,
                "completion_tokens": totals.completion_tokens,
                "total_tokens": totals.total_tokens,
            })
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use vikram_store::UsageRow;

    fn usage_row(session: &SessionId, ts_ms: u64, total: u64) -> UsageRow {
        UsageRow {
            id: 0,
            session: session.clone(),
            ts_ms,
            model: "m".into(),
            prompt_tokens: total / 2,
            completion_tokens: total - total / 2,
            total_tokens: total,
            measured: true,
        }
    }

    #[test]
    fn empty_store_reports_no_usage() {
        let store = Store::open_in_memory().unwrap();
        assert_eq!(overview_lines(&store).unwrap(), ["no usage recorded yet"]);
    }

    #[test]
    fn overview_aggregates_sessions_by_tokens() {
        let store = Store::open_in_memory().unwrap();
        let big = store
            .create_session("big", Path::new("/w"), None, 1)
            .unwrap();
        let small = store
            .create_session("small", Path::new("/w"), None, 1)
            .unwrap();
        store.record_usage(&usage_row(&big.id, 10, 300)).unwrap();
        store.record_usage(&usage_row(&small.id, 11, 100)).unwrap();

        let lines = overview_lines(&store).unwrap();
        assert!(lines[0].contains("2 request(s)"));
        assert!(lines[0].contains("400 total tokens"));
        // Sorted by tokens desc: big session row precedes small.
        let big_at = lines.iter().position(|l| l.contains("big")).unwrap();
        let small_at = lines.iter().position(|l| l.contains("small")).unwrap();
        assert!(big_at < small_at);
    }

    #[test]
    fn session_lines_show_totals_and_recent_rows() {
        let store = Store::open_in_memory().unwrap();
        let session = store.create_session("s", Path::new("/w"), None, 1).unwrap();
        for i in 0..5u64 {
            store
                .record_usage(&usage_row(&session.id, 100 + i, 10 + i))
                .unwrap();
        }
        let lines = session_lines(&store, &session.id, 2).unwrap();
        assert!(lines[1].contains("5 request(s)"));
        // title, totals, blank, header, then exactly `limit` data rows.
        assert_eq!(lines.len(), 6);
        assert!(lines[3].contains("compl."));
        // The two newest rows (totals 13 and 14) are shown, oldest first.
        assert!(lines[4].contains("13"));
        assert!(lines[5].contains("14"));
    }

    #[test]
    fn unknown_session_is_an_honest_error() {
        let store = Store::open_in_memory().unwrap();
        let err = session_lines(&store, &SessionId::new("nope"), 5).unwrap_err();
        assert!(err.contains("no session"));
    }

    #[test]
    fn a_usage_row_becomes_the_columns_the_table_prints() {
        let session = SessionId::new("ses-1");
        let value = usage_row_value(&session, &usage_row(&session, 42, 10));
        assert_eq!(value["session"], "ses-1");
        assert_eq!(value["ts_ms"], 42);
        assert_eq!(value["model"], "m");
        assert_eq!(value["prompt_tokens"], 5);
        assert_eq!(value["completion_tokens"], 5);
        assert_eq!(value["total_tokens"], 10);
        assert_eq!(value["measured"], true);
    }
}
