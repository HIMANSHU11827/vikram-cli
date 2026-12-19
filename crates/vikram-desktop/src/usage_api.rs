//! Token-usage reporting for the desktop settings view.
//!
//! Mirrors the durable ledger rules of `vikram usage`: prompt tokens are the
//! whole prompt, so cache reads and writes are subtracted before billing the
//! plain input slice; unset cache rates fall back to the input rate. No prices
//! are built in — a model without an operator-configured entry is unpriced,
//! and a total that contains one is reported as unpriced rather than a
//! partial sum.

use std::collections::HashMap;

use serde::Serialize;
use vikram_contracts::SessionId;
use vikram_runtime::config::{Config, ModelPrice, database_path};
use vikram_store::{Store, UsageRow, UsageTotals};

const SESSION_ROWS: usize = 20;

#[derive(Clone, Copy, Debug, PartialEq)]
enum TotalsCost {
    NotConfigured,
    Priced(f64),
    UnpricedModels,
}

impl TotalsCost {
    fn state(self) -> &'static str {
        match self {
            Self::NotConfigured => "notConfigured",
            Self::Priced(_) => "priced",
            Self::UnpricedModels => "unpricedModels",
        }
    }

    fn amount(self) -> Option<f64> {
        match self {
            Self::Priced(cost) => Some(cost),
            _ => None,
        }
    }
}

fn row_cost_usd(row: &UsageRow, pricing: &HashMap<String, ModelPrice>) -> Option<f64> {
    pricing.get(&row.model).map(|price| {
        price.estimated_cost_usd(
            row.prompt_tokens,
            row.completion_tokens,
            row.cache_read_tokens,
            row.cache_write_tokens,
        )
    })
}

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

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageTotalsView {
    pub requests: u64,
    pub measured_requests: u64,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub total_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub cost_state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub estimated_cost_usd: Option<f64>,
}

impl UsageTotalsView {
    fn from_totals(totals: &UsageTotals, cost: TotalsCost) -> Self {
        Self {
            requests: totals.requests,
            measured_requests: totals.measured_requests,
            prompt_tokens: totals.prompt_tokens,
            completion_tokens: totals.completion_tokens,
            total_tokens: totals.total_tokens,
            cache_read_tokens: totals.cache_read_tokens,
            cache_write_tokens: totals.cache_write_tokens,
            cost_state: cost.state().to_string(),
            estimated_cost_usd: cost.amount(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageSessionRow {
    pub session: String,
    pub title: String,
    pub requests: u64,
    pub measured_requests: u64,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub total_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub cost_state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub estimated_cost_usd: Option<f64>,
}

impl UsageSessionRow {
    fn new(id: &SessionId, title: &str, totals: &UsageTotals, cost: TotalsCost) -> Self {
        Self {
            session: id.to_string(),
            title: title.to_string(),
            requests: totals.requests,
            measured_requests: totals.measured_requests,
            prompt_tokens: totals.prompt_tokens,
            completion_tokens: totals.completion_tokens,
            total_tokens: totals.total_tokens,
            cache_read_tokens: totals.cache_read_tokens,
            cache_write_tokens: totals.cache_write_tokens,
            cost_state: cost.state().to_string(),
            estimated_cost_usd: cost.amount(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageOverview {
    pub totals: UsageTotalsView,
    pub sessions: Vec<UsageSessionRow>,
    pub total_sessions_with_usage: usize,
    pub truncated: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageRowView {
    pub session: String,
    pub ts_ms: u64,
    pub model: String,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub total_tokens: u64,
    pub measured: bool,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub estimated_cost_usd: Option<f64>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageSessionDetail {
    pub session: String,
    pub title: String,
    pub totals: UsageTotalsView,
    pub rows: Vec<UsageRowView>,
}

/// Account-wide usage across every active session. Totals include archived
/// sessions, matching the ledger's grand totals; the per-session table shows
/// active sessions with usage, newest token leaders first, capped at 20.
pub fn overview_from(
    store: &Store,
    pricing: &HashMap<String, ModelPrice>,
) -> Result<UsageOverview, String> {
    let grand = store.usage_grand_totals().map_err(|e| e.to_string())?;
    let sessions = store.list_sessions().map_err(|e| e.to_string())?;
    let mut rows: Vec<(SessionId, String, UsageTotals, TotalsCost)> = Vec::new();
    let mut grand_cost = TotalsCost::NotConfigured;
    for row in &sessions {
        let totals = store.usage_totals(&row.id).map_err(|e| e.to_string())?;
        if totals.requests == 0 {
            continue;
        }
        let cost = if pricing.is_empty() {
            TotalsCost::NotConfigured
        } else {
            let session_rows = store.list_usage(&row.id).map_err(|e| e.to_string())?;
            totals_cost_for_rows(&session_rows, pricing)
        };
        grand_cost = add_totals_cost(grand_cost, cost);
        rows.push((row.id.clone(), row.title.clone(), totals, cost));
    }
    rows.sort_by_key(|row| std::cmp::Reverse(row.2.total_tokens));
    let total_sessions_with_usage = rows.len();
    rows.truncate(SESSION_ROWS);
    let truncated = total_sessions_with_usage > SESSION_ROWS;
    Ok(UsageOverview {
        totals: UsageTotalsView::from_totals(&grand, grand_cost),
        sessions: rows
            .iter()
            .map(|(id, title, totals, cost)| UsageSessionRow::new(id, title, totals, *cost))
            .collect(),
        total_sessions_with_usage,
        truncated,
    })
}

/// One session's totals and its newest `limit` ledger rows in ascending order.
pub fn session_from(
    store: &Store,
    id: &SessionId,
    limit: usize,
    pricing: &HashMap<String, ModelPrice>,
) -> Result<UsageSessionDetail, String> {
    let Some(session) = store.get_session(id).map_err(|e| e.to_string())? else {
        return Err(format!("no session `{id}`"));
    };
    let totals = store.usage_totals(id).map_err(|e| e.to_string())?;
    let cost = if pricing.is_empty() || totals.requests == 0 {
        TotalsCost::NotConfigured
    } else {
        let all_rows = store.list_usage(id).map_err(|e| e.to_string())?;
        totals_cost_for_rows(&all_rows, pricing)
    };
    let mut rows = Vec::new();
    if totals.requests > 0 && limit > 0 {
        let offset = totals.requests.saturating_sub(limit as u64) as usize;
        let page = store
            .list_usage_page(id, Some(limit), offset)
            .map_err(|e| e.to_string())?;
        rows = page
            .iter()
            .map(|row| UsageRowView {
                session: id.to_string(),
                ts_ms: row.ts_ms,
                model: row.model.clone(),
                prompt_tokens: row.prompt_tokens,
                completion_tokens: row.completion_tokens,
                total_tokens: row.total_tokens,
                measured: row.measured,
                cache_read_tokens: row.cache_read_tokens,
                cache_write_tokens: row.cache_write_tokens,
                estimated_cost_usd: row_cost_usd(row, pricing),
            })
            .collect();
    }
    Ok(UsageSessionDetail {
        session: id.to_string(),
        title: session.title,
        totals: UsageTotalsView::from_totals(&totals, cost),
        rows,
    })
}

fn load_context() -> Result<(Store, HashMap<String, ModelPrice>), String> {
    let config = Config::load().map_err(|e| e.to_string())?;
    let store = Store::open(&database_path()).map_err(|e| e.to_string())?;
    Ok((store, config.pricing))
}

pub fn overview() -> Result<UsageOverview, String> {
    let (store, pricing) = load_context()?;
    overview_from(&store, &pricing)
}

pub fn session(id: &str, limit: usize) -> Result<UsageSessionDetail, String> {
    let (store, pricing) = load_context()?;
    session_from(&store, &SessionId::new(id), limit, &pricing)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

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
    fn empty_store_has_zero_totals_and_no_sessions() {
        let store = Store::open_in_memory().unwrap();
        let overview = overview_from(&store, &HashMap::new()).unwrap();
        assert_eq!(overview.totals.requests, 0);
        assert_eq!(overview.totals.cost_state, "notConfigured");
        assert!(overview.totals.estimated_cost_usd.is_none());
        assert!(overview.sessions.is_empty());
    }

    #[test]
    fn overview_aggregates_and_sorts_sessions_by_tokens() {
        let store = Store::open_in_memory().unwrap();
        let big = store
            .create_session("big", Path::new("/w"), None, 1)
            .unwrap();
        let small = store
            .create_session("small", Path::new("/w"), None, 1)
            .unwrap();
        store.record_usage(&usage_row(&big.id, 10, 300)).unwrap();
        store.record_usage(&usage_row(&small.id, 11, 100)).unwrap();

        let overview = overview_from(&store, &HashMap::new()).unwrap();
        assert_eq!(overview.totals.requests, 2);
        assert_eq!(overview.totals.total_tokens, 400);
        assert_eq!(overview.sessions.len(), 2);
        assert_eq!(overview.sessions[0].title, "big");
        assert_eq!(overview.sessions[1].title, "small");
        assert_eq!(overview.totals.cost_state, "notConfigured");
    }

    #[test]
    fn session_detail_shows_newest_rows_ascending() {
        let store = Store::open_in_memory().unwrap();
        let session = store.create_session("s", Path::new("/w"), None, 1).unwrap();
        for i in 0..5u64 {
            store
                .record_usage(&usage_row(&session.id, 100 + i, 10 + i))
                .unwrap();
        }
        let detail = session_from(&store, &session.id, 2, &HashMap::new()).unwrap();
        assert_eq!(detail.title, "s");
        assert_eq!(detail.totals.requests, 5);
        assert_eq!(detail.rows.len(), 2);
        assert_eq!(detail.rows[0].total_tokens, 13);
        assert_eq!(detail.rows[1].total_tokens, 14);
    }

    #[test]
    fn unknown_session_is_an_error() {
        let store = Store::open_in_memory().unwrap();
        let err = session_from(&store, &SessionId::new("nope"), 5, &HashMap::new()).unwrap_err();
        assert!(err.contains("no session"), "{err}");
    }

    #[test]
    fn priced_row_costs_6_125_with_both_cache_slices_subtracted() {
        let store = Store::open_in_memory().unwrap();
        let session = store.create_session("s", Path::new("/w"), None, 1).unwrap();
        store
            .record_usage(&priced_row(&session.id, "priced-model", 10))
            .unwrap();
        let pricing = pricing_for("priced-model");

        let overview = overview_from(&store, &pricing).unwrap();
        assert_eq!(overview.totals.cost_state, "priced");
        assert_eq!(overview.totals.estimated_cost_usd, Some(6.125));
        assert_eq!(overview.sessions[0].estimated_cost_usd, Some(6.125));

        let detail = session_from(&store, &session.id, 5, &pricing).unwrap();
        assert_eq!(detail.totals.estimated_cost_usd, Some(6.125));
        assert_eq!(detail.rows[0].estimated_cost_usd, Some(6.125));

        let value = serde_json::to_value(&overview).unwrap();
        assert_eq!(value["totals"]["costState"], "priced");
        assert_eq!(
            value["totals"]["estimatedCostUsd"],
            serde_json::json!(6.125)
        );
    }

    #[test]
    fn unset_cache_rates_fall_back_to_input_rate() {
        let store = Store::open_in_memory().unwrap();
        let session = store.create_session("s", Path::new("/w"), None, 1).unwrap();
        store
            .record_usage(&priced_row(&session.id, "plain-model", 10))
            .unwrap();
        let plain = ModelPrice {
            cache_read_per_mtok: None,
            cache_write_per_mtok: None,
            ..priced_price()
        };
        let pricing = HashMap::from([("plain-model".to_string(), plain)]);
        let detail = session_from(&store, &session.id, 5, &pricing).unwrap();
        assert_eq!(detail.totals.estimated_cost_usd, Some(6.0));
        assert_eq!(detail.rows[0].estimated_cost_usd, Some(6.0));
    }

    #[test]
    fn unpriced_model_omits_cost_everywhere() {
        let store = Store::open_in_memory().unwrap();
        let session = store.create_session("s", Path::new("/w"), None, 1).unwrap();
        store
            .record_usage(&priced_row(&session.id, "priced-model", 10))
            .unwrap();
        let pricing = pricing_for("some-other-model");

        let overview = overview_from(&store, &pricing).unwrap();
        assert_eq!(overview.totals.cost_state, "unpricedModels");
        assert!(overview.totals.estimated_cost_usd.is_none());
        assert!(overview.sessions[0].estimated_cost_usd.is_none());

        let detail = session_from(&store, &session.id, 5, &pricing).unwrap();
        assert_eq!(detail.totals.cost_state, "unpricedModels");
        assert!(detail.totals.estimated_cost_usd.is_none());
        assert!(detail.rows[0].estimated_cost_usd.is_none());
    }

    #[test]
    fn mixed_session_total_is_unpriced_but_priced_row_keeps_its_cost() {
        let store = Store::open_in_memory().unwrap();
        let session = store.create_session("s", Path::new("/w"), None, 1).unwrap();
        store
            .record_usage(&priced_row(&session.id, "priced-model", 10))
            .unwrap();
        store
            .record_usage(&usage_row(&session.id, 11, 100))
            .unwrap();
        let pricing = pricing_for("priced-model");

        let detail = session_from(&store, &session.id, 5, &pricing).unwrap();
        assert_eq!(detail.totals.cost_state, "unpricedModels");
        assert!(detail.totals.estimated_cost_usd.is_none());
        assert_eq!(detail.rows[0].estimated_cost_usd, Some(6.125));
        assert!(detail.rows[1].estimated_cost_usd.is_none());

        let overview = overview_from(&store, &pricing).unwrap();
        assert_eq!(overview.totals.cost_state, "unpricedModels");
        assert!(overview.sessions[0].estimated_cost_usd.is_none());
    }

    #[test]
    fn no_pricing_never_emits_cost_fields() {
        let store = Store::open_in_memory().unwrap();
        let session = store.create_session("s", Path::new("/w"), None, 1).unwrap();
        store
            .record_usage(&priced_row(&session.id, "priced-model", 10))
            .unwrap();
        let detail = session_from(&store, &session.id, 5, &HashMap::new()).unwrap();
        let json = serde_json::to_string(&detail).unwrap();
        assert!(!json.contains("estimatedCostUsd"), "{json}");
        assert_eq!(detail.totals.cost_state, "notConfigured");
    }
}
