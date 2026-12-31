//! Normalized token pricing shared by CLI, TUI, desktop, and runtime surfaces.
//!
//! Prices come from the operator's `$VIKRAM_HOME/config.json` `pricing` map, keyed by
//! model name. Nothing ships with a built-in price: an absent entry stays `None`
//! ("unpriced"), never a fake or zero cost. The cost formula mirrors OpenCode's
//! `SessionUsage.calculateCost`: fresh input, visible output plus reasoning at the
//! output rate, and cache reads/writes at their own rates (falling back to the input
//! rate when unset, matching Vikram's existing `ModelPrice` contract).
//!
//! Known gaps relative to OpenCode: context-tier pricing and provider-reported cost
//! overrides are not modeled by Vikram's config or wire protocol yet.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::protocol::TokenUsage;

/// One model's price in USD per million tokens.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TokenPrice {
    /// Fresh, non-cached input tokens, USD per million.
    pub input_per_mtok: f64,
    /// Visible output tokens and reasoning tokens, USD per million.
    pub output_per_mtok: f64,
    /// Cache-read tokens, USD per million. Unset falls back to `input_per_mtok`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read_per_mtok: Option<f64>,
    /// Cache-write tokens, USD per million. Unset falls back to `input_per_mtok`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_per_mtok: Option<f64>,
}

impl TokenPrice {
    /// Whether every configured rate is a finite, non-negative number.
    pub fn is_valid(&self) -> bool {
        let rate_ok = |rate: f64| rate.is_finite() && rate >= 0.0;
        rate_ok(self.input_per_mtok)
            && rate_ok(self.output_per_mtok)
            && self.cache_read_per_mtok.is_none_or(rate_ok)
            && self.cache_write_per_mtok.is_none_or(rate_ok)
    }

    /// Estimated USD for one normalized [`TokenUsage`] slice set at this price.
    pub fn estimated_cost_usd(&self, usage: &TokenUsage) -> f64 {
        const PER_MTOK: f64 = 1_000_000.0;
        let input = usage.input_tokens as f64 / PER_MTOK * self.input_per_mtok;
        let output = usage.output_tokens.saturating_add(usage.reasoning_tokens) as f64 / PER_MTOK
            * self.output_per_mtok;
        let cache_read = usage.cache_read_tokens as f64 / PER_MTOK
            * self.cache_read_per_mtok.unwrap_or(self.input_per_mtok);
        let cache_write = usage.cache_write_tokens as f64 / PER_MTOK
            * self.cache_write_per_mtok.unwrap_or(self.input_per_mtok);
        input + output + cache_read + cache_write
    }
}

/// Looks up a model's normalized cost, returning `None` when the model is unpriced.
pub fn estimate_cost_usd(
    prices: &HashMap<String, TokenPrice>,
    model: &str,
    usage: &TokenUsage,
) -> Option<f64> {
    prices
        .get(model)
        .filter(|price| price.is_valid())
        .map(|price| price.estimated_cost_usd(usage))
}

/// Parses the `pricing` object from arbitrary config JSON.
///
/// Malformed or negative entries are skipped rather than treated as free, and an
/// absent or non-object value yields an empty map (every model unpriced).
pub fn parse_pricing_map(value: Option<&Value>) -> HashMap<String, TokenPrice> {
    let Some(map) = value.and_then(Value::as_object) else {
        return HashMap::new();
    };
    let mut prices = HashMap::new();
    for (model, raw) in map {
        if let Ok(price) = serde_json::from_value::<TokenPrice>(raw.clone())
            && price.is_valid()
        {
            prices.insert(model.clone(), price);
        }
    }
    prices
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn usage(
        input: u64,
        output: u64,
        reasoning: u64,
        cache_read: u64,
        cache_write: u64,
    ) -> TokenUsage {
        TokenUsage {
            input_tokens: input,
            output_tokens: output,
            reasoning_tokens: reasoning,
            cache_read_tokens: cache_read,
            cache_write_tokens: cache_write,
        }
    }

    #[test]
    fn cost_uses_normalized_slices_and_includes_reasoning_as_output() {
        let price = TokenPrice {
            input_per_mtok: 2.0,
            output_per_mtok: 8.0,
            cache_read_per_mtok: Some(0.5),
            cache_write_per_mtok: Some(4.0),
        };
        // input 1M * 2 + (output 250k + reasoning 250k) * 8 + cache read 500k * 0.5
        // + cache write 250k * 4 = 2 + 4 + 0.25 + 1 = 7.25.
        let cost = price.estimated_cost_usd(&usage(1_000_000, 250_000, 250_000, 500_000, 250_000));
        assert!((cost - 7.25).abs() < 1e-9, "{cost}");
    }

    #[test]
    fn unset_cache_rates_fall_back_to_input_rate() {
        let price = TokenPrice {
            input_per_mtok: 2.0,
            output_per_mtok: 8.0,
            cache_read_per_mtok: None,
            cache_write_per_mtok: None,
        };
        // 1M input*2 + 1M output*8 + 500k cache read*2 + 250k cache write*2 = 2+8+1+0.5.
        let cost = price.estimated_cost_usd(&usage(1_000_000, 1_000_000, 0, 500_000, 250_000));
        assert!((cost - 11.5).abs() < 1e-9, "{cost}");
    }

    #[test]
    fn missing_or_invalid_price_is_unpriced() {
        let prices = parse_pricing_map(Some(&json!({
            "priced": {"input_per_mtok": 1.0, "output_per_mtok": 2.0},
            "missing-output": {"input_per_mtok": 1.0},
            "negative": {"input_per_mtok": -1.0, "output_per_mtok": 2.0}
        })));
        assert_eq!(prices.len(), 1);
        assert!(prices.contains_key("priced"));
        let u = usage(10, 5, 0, 0, 0);
        assert!(estimate_cost_usd(&prices, "priced", &u).is_some());
        assert_eq!(estimate_cost_usd(&prices, "missing-output", &u), None);
        assert_eq!(estimate_cost_usd(&prices, "negative", &u), None);
        assert_eq!(estimate_cost_usd(&prices, "absent", &u), None);
        assert!(parse_pricing_map(None).is_empty());
        assert!(parse_pricing_map(Some(&json!("nope"))).is_empty());
    }
}
