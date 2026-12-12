//! `vikram usage` — token usage from the durable ledger.
//!
//! Reads `vikram-store`'s usage tables: grand totals across every session, a
//! per-session breakdown, or one session's recent ledger rows. Everything
//! shown is recorded data; `measured` distinguishes provider-reported token
//! counts from local estimates. When the operator has configured
//! `pricing` in `config.json` (see `vikram_runtime::config::ModelPrice`),
//! estimated dollar costs are shown alongside; with no pricing configured
//! the output is exactly as it was before pricing existed. No prices are
//! built in — a model with no entry is unpriced, never presumed free.

use std::collections::HashMap;
use vikram_contracts::SessionId;
use vikram_runtime::config::ModelPrice;
use vikram_store::{Store, UsageRow, UsageTotals};

const SESSION_ROWS: usize = 20;

pub fn run(session: Option<String>, limit: usize, json: bool) -> Result<(), String> {
    let pricing = vikram_runtime::config::Config::load()
        .map_err(|err| err.to_string())?
        .pricing;
    let store =
        Store::open(&vikram_runtime::config::database_path()).map_err(|err| err.to_string())?;
    if json {
        let value = match session {
            Some(id) => session_json(&store, &SessionId::new(id), limit, &pricing)?,
            None => overview_json(&store, &pricing)?,
        };
        println!(
            "{}",
            serde_json::to_string_pretty(&value).map_err(|err| err.to_string())?
        );
        return Ok(());
    }
    let lines = match session {
        Some(id) => session_lines(&store, &SessionId::new(id), limit, &pricing)?,
        None => overview_lines(&store, &pricing)?,
    };
    for line in lines {
        println!("{line}");
    }
    Ok(())
}

/// What a totals line may say about money. `NotConfigured` is the empty-pricing case and
/// renders exactly as totals did before pricing existed.
#[derive(Clone, Copy, Debug, PartialEq)]
enum TotalsCost {
    NotConfigured,
    Priced(f64),
    UnpricedModels,
}

/// Estimated USD for one token slice set at `price`'s per-million rates.
///
/// The ledger's `prompt_tokens` is the *whole* prompt, on both wires: Anthropic's plain
/// `input_tokens` excludes cache reads and writes, but `Usage::prompt_total_tokens`
/// (provider.rs) adds both back, and the turn records that total as `prompt_tokens`
/// beside the read/write counts (turn/mod.rs); OpenAI's `prompt_tokens` already contains
/// its cached subset and reports no writes. So cache reads *and* cache writes are subsets
/// of the recorded prompt — subtracting only reads (leaving writes in the plain slice and
/// pricing them again as writes) would double-count Anthropic writes. The plain slice is
/// therefore `prompt - cache_read - cache_write` (saturating, for a malformed ledger),
/// each cache slice falls back to the input rate when the operator set no rate for it.
///
/// Limitation, deliberately kept simple: one `cache_write_per_mtok` is an approximation.
/// Providers price cache writes by tier (e.g. Anthropic's short- versus long-lived cache
/// entries cost different multiples of the input rate), and the ledger stores no TTL or
/// size split to price them separately — so the operator's single rate should match the
/// writes they actually make, and the result should be read as an estimate, not a bill.
fn estimated_cost_usd(
    price: &ModelPrice,
    prompt_tokens: u64,
    completion_tokens: u64,
    cache_read_tokens: u64,
    cache_write_tokens: u64,
) -> f64 {
    const PER_MTOK: f64 = 1_000_000.0;
    let billable_input = prompt_tokens
        .saturating_sub(cache_read_tokens)
        .saturating_sub(cache_write_tokens) as f64;
    billable_input / PER_MTOK * price.input_per_mtok
        + cache_read_tokens as f64 / PER_MTOK
            * price.cache_read_per_mtok.unwrap_or(price.input_per_mtok)
        + cache_write_tokens as f64 / PER_MTOK
            * price.cache_write_per_mtok.unwrap_or(price.input_per_mtok)
        + completion_tokens as f64 / PER_MTOK * price.output_per_mtok
}

fn row_cost_usd(row: &UsageRow, pricing: &HashMap<String, ModelPrice>) -> Option<f64> {
    pricing.get(&row.model).map(|price| {
        estimated_cost_usd(
            price,
            row.prompt_tokens,
            row.completion_tokens,
            row.cache_read_tokens,
            row.cache_write_tokens,
        )
    })
}

/// Cost of a set of rows at their own models' prices: summed only when *every* row's
/// model is priced. One unpriced model makes the whole set unpriced — a partial sum
/// presented as a total would be a fabricated bill.
fn totals_cost_for_rows(rows: &[UsageRow], pricing: &HashMap<String, ModelPrice>) -> TotalsCost {
    if pricing.is_empty() || rows.is_empty() {
        return TotalsCost::NotConfigured;
    }
    let mut total = 0.0;
    for row in rows {
        match row_cost_usd(row, pricing) {
            Some(cost) => total += cost,
            None => return TotalsCost::UnpricedModels,
        }
    }
    TotalsCost::Priced(total)
}

fn add_totals_cost(current: TotalsCost, next: TotalsCost) -> TotalsCost {
    match (current, next) {
        (TotalsCost::Priced(a), TotalsCost::Priced(b)) => TotalsCost::Priced(a + b),
        (TotalsCost::NotConfigured, other) | (other, TotalsCost::NotConfigured) => other,
        _ => TotalsCost::UnpricedModels,
    }
}

fn totals_line(totals: &UsageTotals, cost: TotalsCost) -> String {
    let base = format!(
        "{} request(s), {} measured — {} prompt + {} completion = {} total tokens",
        totals.requests,
        totals.measured_requests,
        totals.prompt_tokens,
        totals.completion_tokens,
        totals.total_tokens,
    );
    let base = if totals.cache_read_tokens == 0 && totals.cache_write_tokens == 0 {
        base
    } else {
        format!(
            "{base} — {} cache read + {} cache write tokens",
            totals.cache_read_tokens, totals.cache_write_tokens,
        )
    };
    match cost {
        TotalsCost::NotConfigured => base,
        TotalsCost::Priced(cost) => format!("{base} — est. cost ${cost:.4}"),
        TotalsCost::UnpricedModels => format!("{base} — cost: — (unpriced models present)"),
    }
}

fn overview_lines(
    store: &Store,
    pricing: &HashMap<String, ModelPrice>,
) -> Result<Vec<String>, String> {
    let grand = store.usage_grand_totals().map_err(|e| e.to_string())?;
    if grand.requests == 0 {
        return Ok(vec!["no usage recorded yet".to_string()]);
    }

    let sessions = store.list_sessions().map_err(|e| e.to_string())?;
    let mut rows: Vec<(String, UsageTotals, TotalsCost)> = Vec::new();
    let mut grand_cost = TotalsCost::NotConfigured;
    for row in &sessions {
        let totals = store.usage_totals(&row.id).map_err(|e| e.to_string())?;
        if totals.requests > 0 {
            // Totals aggregate models, so a session's cost is priced from its
            // own rows at each model's rate — never from the summed tokens.
            // With no pricing configured the rows are not loaded at all.
            let cost = if pricing.is_empty() {
                TotalsCost::NotConfigured
            } else {
                let session_rows = store.list_usage(&row.id).map_err(|e| e.to_string())?;
                totals_cost_for_rows(&session_rows, pricing)
            };
            grand_cost = add_totals_cost(grand_cost, cost);
            rows.push((row.title.clone(), totals, cost));
        }
    }
    let mut out = vec![
        format!("all sessions: {}", totals_line(&grand, grand_cost)),
        String::new(),
    ];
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
    for (title, totals, cost) in rows {
        let title: String = title.chars().take(40).collect();
        let title = if totals.cache_read_tokens == 0 && totals.cache_write_tokens == 0 {
            title
        } else {
            format!(
                "{title} ({} cache read + {} cache write)",
                totals.cache_read_tokens, totals.cache_write_tokens,
            )
        };
        let title = match cost {
            TotalsCost::Priced(cost) => format!("{title} — est. cost ${cost:.4}"),
            _ => title,
        };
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

fn session_lines(
    store: &Store,
    id: &SessionId,
    limit: usize,
    pricing: &HashMap<String, ModelPrice>,
) -> Result<Vec<String>, String> {
    let Some(session) = store.get_session(id).map_err(|e| e.to_string())? else {
        return Err(format!("no session `{id}`"));
    };
    let totals = store.usage_totals(id).map_err(|e| e.to_string())?;
    // The session total spans every row, not just the recent page below, so
    // its cost is priced from all of the session's rows at their own models.
    let cost = if pricing.is_empty() {
        TotalsCost::NotConfigured
    } else {
        let all_rows = store.list_usage(id).map_err(|e| e.to_string())?;
        totals_cost_for_rows(&all_rows, pricing)
    };
    let mut out = vec![
        format!("{} — {}", session.title, id),
        totals_line(&totals, cost),
    ];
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
        let model = match row_cost_usd(&row, pricing) {
            Some(cost) => format!("{}  est. ${cost:.4}", row.model),
            None => row.model.clone(),
        };
        out.push(format!(
            "{:>6}  {:>7}  {:>7}  {:>9}  {:>4}  {}",
            row.prompt_tokens,
            row.completion_tokens,
            row.total_tokens,
            crate::format_age(now, row.ts_ms),
            if row.measured { "yes" } else { "est" },
            model,
        ));
    }
    Ok(out)
}

fn session_json(
    store: &Store,
    id: &SessionId,
    limit: usize,
    pricing: &HashMap<String, ModelPrice>,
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
        .map(|row| usage_row_value(&session.id, row, pricing))
        .collect())
}

/// One ledger row as JSON: the columns the `--session` table prints, plus its timestamp.
/// `cost_usd` appears only when the row's model is priced; an unpriced row omits the
/// field entirely rather than carrying a fabricated 0.
fn usage_row_value(
    session: &SessionId,
    row: &UsageRow,
    pricing: &HashMap<String, ModelPrice>,
) -> serde_json::Value {
    let mut value = serde_json::json!({
        "session": session.to_string(),
        "ts_ms": row.ts_ms,
        "model": row.model,
        "prompt_tokens": row.prompt_tokens,
        "completion_tokens": row.completion_tokens,
        "total_tokens": row.total_tokens,
        "measured": row.measured,
        "cache_read_tokens": row.cache_read_tokens,
        "cache_write_tokens": row.cache_write_tokens,
    });
    if let Some(cost) = row_cost_usd(row, pricing) {
        value["cost_usd"] = serde_json::json!(cost);
    }
    value
}

fn overview_json(
    store: &Store,
    pricing: &HashMap<String, ModelPrice>,
) -> Result<Vec<serde_json::Value>, String> {
    let sessions = store.list_sessions().map_err(|e| e.to_string())?;
    let mut rows: Vec<(String, UsageTotals, TotalsCost)> = Vec::new();
    for row in &sessions {
        let totals = store.usage_totals(&row.id).map_err(|e| e.to_string())?;
        if totals.requests > 0 {
            let cost = if pricing.is_empty() {
                TotalsCost::NotConfigured
            } else {
                let session_rows = store.list_usage(&row.id).map_err(|e| e.to_string())?;
                totals_cost_for_rows(&session_rows, pricing)
            };
            rows.push((row.title.clone(), totals, cost));
        }
    }
    rows.sort_by_key(|a| std::cmp::Reverse(a.1.total_tokens));
    rows.truncate(SESSION_ROWS);
    Ok(rows
        .iter()
        .map(|(title, totals, cost)| {
            let mut value = serde_json::json!({
                "session": title,
                "requests": totals.requests,
                "measured_requests": totals.measured_requests,
                "prompt_tokens": totals.prompt_tokens,
                "completion_tokens": totals.completion_tokens,
                "total_tokens": totals.total_tokens,
                "cache_read_tokens": totals.cache_read_tokens,
                "cache_write_tokens": totals.cache_write_tokens,
            });
            // Only a fully priced session carries a total; a mixed session
            // omits the field rather than publishing a partial sum.
            if let TotalsCost::Priced(cost) = cost {
                value["cost_usd"] = serde_json::json!(cost);
            }
            value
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
            cache_read_tokens: 0,
            cache_write_tokens: 0,
        }
    }

    fn no_pricing() -> HashMap<String, ModelPrice> {
        HashMap::new()
    }

    /// Hand-computed fixture: at these rates the row from [`priced_row`] costs
    /// 0.5M plain input × $2 + 0.25M cache read × $0.5 + 0.25M cache write × $4
    /// + 0.5M output × $8 = $1 + $0.125 + $1 + $4 = $6.125.
    fn priced_price() -> ModelPrice {
        ModelPrice {
            input_per_mtok: 2.0,
            output_per_mtok: 8.0,
            cache_read_per_mtok: Some(0.5),
            cache_write_per_mtok: Some(4.0),
        }
    }

    fn pricing_for(model: &str) -> HashMap<String, ModelPrice> {
        HashMap::from([(model.to_owned(), priced_price())])
    }

    fn priced_row(session: &SessionId, model: &str, ts_ms: u64) -> UsageRow {
        let mut row = usage_row(session, ts_ms, 1_500_000);
        row.model = model.into();
        row.prompt_tokens = 1_000_000;
        row.completion_tokens = 500_000;
        row.total_tokens = 1_500_000;
        row.cache_read_tokens = 250_000;
        row.cache_write_tokens = 250_000;
        row
    }

    #[test]
    fn empty_store_reports_no_usage() {
        let store = Store::open_in_memory().unwrap();
        assert_eq!(
            overview_lines(&store, &no_pricing()).unwrap(),
            ["no usage recorded yet"]
        );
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

        let lines = overview_lines(&store, &no_pricing()).unwrap();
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
        let lines = session_lines(&store, &session.id, 2, &no_pricing()).unwrap();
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
        let err = session_lines(&store, &SessionId::new("nope"), 5, &no_pricing()).unwrap_err();
        assert!(err.contains("no session"));
    }

    #[test]
    fn a_usage_row_becomes_the_columns_the_table_prints() {
        let session = SessionId::new("ses-1");
        let mut row = usage_row(&session, 42, 10);
        row.cache_read_tokens = 7;
        row.cache_write_tokens = 3;
        let value = usage_row_value(&session, &row, &no_pricing());
        assert_eq!(value["session"], "ses-1");
        assert_eq!(value["ts_ms"], 42);
        assert_eq!(value["model"], "m");
        assert_eq!(value["prompt_tokens"], 5);
        assert_eq!(value["completion_tokens"], 5);
        assert_eq!(value["total_tokens"], 10);
        assert_eq!(value["measured"], true);
        assert_eq!(value["cache_read_tokens"], 7);
        assert_eq!(value["cache_write_tokens"], 3);
    }

    #[test]
    fn cache_totals_show_only_when_nonzero() {
        let store = Store::open_in_memory().unwrap();
        let session = store.create_session("s", Path::new("/w"), None, 1).unwrap();
        store
            .record_usage(&usage_row(&session.id, 10, 100))
            .unwrap();

        // Zero cache: the lines are exactly what they were before cache accounting.
        let lines = overview_lines(&store, &no_pricing()).unwrap();
        assert!(
            !lines[0].contains("cache"),
            "zero cache stays silent: {lines:?}"
        );
        let lines = session_lines(&store, &session.id, 5, &no_pricing()).unwrap();
        assert!(
            !lines[1].contains("cache"),
            "zero cache stays silent: {lines:?}"
        );

        let mut cached = usage_row(&session.id, 11, 60);
        cached.cache_read_tokens = 70;
        cached.cache_write_tokens = 30;
        store.record_usage(&cached).unwrap();

        let lines = overview_lines(&store, &no_pricing()).unwrap();
        assert!(
            lines[0].contains("70 cache read + 30 cache write"),
            "{lines:?}"
        );
        assert!(
            lines.iter().any(|l| l.contains("s (70 cache read")),
            "{lines:?}"
        );
        let lines = session_lines(&store, &session.id, 5, &no_pricing()).unwrap();
        assert!(
            lines[1].contains("70 cache read + 30 cache write"),
            "{lines:?}"
        );

        let overview = overview_json(&store, &no_pricing()).unwrap();
        assert_eq!(overview[0]["cache_read_tokens"], 70);
        assert_eq!(overview[0]["cache_write_tokens"], 30);
    }

    #[test]
    fn estimated_cost_subtracts_both_cache_slices_from_the_prompt() {
        // 1M prompt = 500k plain + 250k cache read + 250k cache write (the
        // ledger prompt is the whole prompt on both wires, so both slices
        // are subsets of it; leaving writes in the plain slice as well
        // would bill them twice):
        // 0.5×2 + 0.25×0.5 + 0.25×4 + 0.5×8 = 6.125.
        assert_eq!(
            estimated_cost_usd(&priced_price(), 1_000_000, 500_000, 250_000, 250_000),
            6.125
        );
        // Unset cache rates fall back to the input rate: 1 + 0.5 + 0.5 + 4 = 6.
        let plain = ModelPrice {
            cache_read_per_mtok: None,
            cache_write_per_mtok: None,
            ..priced_price()
        };
        assert_eq!(
            estimated_cost_usd(&plain, 1_000_000, 500_000, 250_000, 250_000),
            6.0
        );
    }

    #[test]
    fn a_priced_model_shows_its_cost_in_lines_and_json() {
        let store = Store::open_in_memory().unwrap();
        let session = store.create_session("s", Path::new("/w"), None, 1).unwrap();
        store
            .record_usage(&priced_row(&session.id, "priced-model", 10))
            .unwrap();
        let pricing = pricing_for("priced-model");

        let lines = overview_lines(&store, &pricing).unwrap();
        assert!(lines[0].contains("est. cost $6.1250"), "{lines:?}");
        assert!(
            lines.iter().any(|l| l.contains("est. cost $6.1250")),
            "{lines:?}"
        );

        let lines = session_lines(&store, &session.id, 5, &pricing).unwrap();
        assert!(lines[1].contains("est. cost $6.1250"), "{lines:?}");
        assert!(
            lines
                .iter()
                .any(|l| l.contains("priced-model  est. $6.1250")),
            "the row line is priced at its own model: {lines:?}"
        );

        let rows = session_json(&store, &session.id, 5, &pricing).unwrap();
        assert_eq!(rows[0]["cost_usd"], serde_json::json!(6.125));
        let overview = overview_json(&store, &pricing).unwrap();
        assert_eq!(overview[0]["cost_usd"], serde_json::json!(6.125));
    }

    #[test]
    fn an_unpriced_model_shows_no_cost() {
        let store = Store::open_in_memory().unwrap();
        let session = store.create_session("s", Path::new("/w"), None, 1).unwrap();
        store
            .record_usage(&priced_row(&session.id, "priced-model", 10))
            .unwrap();
        // Pricing configured, but for a different model than the ledger holds.
        let pricing = pricing_for("some-other-model");

        let lines = overview_lines(&store, &pricing).unwrap();
        assert!(
            lines[0].contains("cost: — (unpriced models present)"),
            "{lines:?}"
        );
        assert!(!lines.join("\n").contains('$'), "{lines:?}");

        let lines = session_lines(&store, &session.id, 5, &pricing).unwrap();
        assert!(
            lines[1].contains("cost: — (unpriced models present)"),
            "{lines:?}"
        );
        assert!(
            !lines.iter().any(|l| l.contains('$')),
            "the row line stays cost-free: {lines:?}"
        );

        let rows = session_json(&store, &session.id, 5, &pricing).unwrap();
        assert!(rows[0].get("cost_usd").is_none(), "{rows:?}");
        let overview = overview_json(&store, &pricing).unwrap();
        assert!(overview[0].get("cost_usd").is_none(), "{overview:?}");
    }

    #[test]
    fn a_mixed_total_is_noted_not_summed() {
        let store = Store::open_in_memory().unwrap();
        let session = store.create_session("s", Path::new("/w"), None, 1).unwrap();
        store
            .record_usage(&priced_row(&session.id, "priced-model", 10))
            .unwrap();
        store
            .record_usage(&usage_row(&session.id, 11, 100))
            .unwrap();
        let pricing = pricing_for("priced-model");

        let lines = overview_lines(&store, &pricing).unwrap();
        assert!(
            lines[0].contains("cost: — (unpriced models present)"),
            "the grand total must not present the priced slice as the whole: {lines:?}"
        );
        assert!(!lines[0].contains('$'), "{lines:?}");

        let lines = session_lines(&store, &session.id, 5, &pricing).unwrap();
        assert!(
            lines[1].contains("cost: — (unpriced models present)"),
            "{lines:?}"
        );
        // …while the priced row line itself still carries its own cost.
        assert!(
            lines
                .iter()
                .any(|l| l.contains("priced-model  est. $6.1250")),
            "{lines:?}"
        );

        let overview = overview_json(&store, &pricing).unwrap();
        assert!(overview[0].get("cost_usd").is_none(), "{overview:?}");
        let rows = session_json(&store, &session.id, 5, &pricing).unwrap();
        assert_eq!(rows[0]["cost_usd"], serde_json::json!(6.125));
        assert!(rows[1].get("cost_usd").is_none(), "{rows:?}");
    }

    #[test]
    fn zero_config_output_mentions_no_cost_anywhere() {
        let store = Store::open_in_memory().unwrap();
        let session = store.create_session("s", Path::new("/w"), None, 1).unwrap();
        store
            .record_usage(&priced_row(&session.id, "priced-model", 10))
            .unwrap();

        // The pre-pricing output, byte for byte: no cost word, no `$`, no
        // `cost_usd` key — the existing format tests above pin the rest.
        let lines = overview_lines(&store, &no_pricing()).unwrap();
        assert!(!lines.join("\n").contains("cost"), "{lines:?}");
        assert!(!lines.join("\n").contains('$'), "{lines:?}");
        let lines = session_lines(&store, &session.id, 5, &no_pricing()).unwrap();
        assert!(!lines.join("\n").contains("cost"), "{lines:?}");
        assert!(!lines.join("\n").contains('$'), "{lines:?}");

        let rows = session_json(&store, &session.id, 5, &no_pricing()).unwrap();
        assert!(rows[0].get("cost_usd").is_none(), "{rows:?}");
        let overview = overview_json(&store, &no_pricing()).unwrap();
        assert!(overview[0].get("cost_usd").is_none(), "{overview:?}");
    }
}
