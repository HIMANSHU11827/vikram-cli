//! Per-model unsupported-parameter circuit breaker for HTTP 400/422 responses.

use crate::retry::is_context_overflow_message;
use serde_json::Value;
use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, RwLock};

/// Known optional request parameters that strict or older provider endpoints may reject
/// with HTTP 400 or 422.
pub const OPTIONAL_PARAMS: &[&str] = &[
    "reasoning_effort",
    "response_format",
    "tool_choice",
    "max_completion_tokens",
    "max_tokens",
    "prompt_cache_key",
    "stream_options",
    "parallel_tool_calls",
    "chat_template_kwargs",
    "thinking",
];

/// Thread-safe cache of rejected optional request parameters keyed by `(provider, model)`.
#[derive(Debug, Default, Clone)]
pub struct UnsupportedParamCache {
    inner: Arc<RwLock<HashMap<(String, String), BTreeSet<String>>>>,
}

impl UnsupportedParamCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// Records `param` as unsupported for `(provider, model)`. Returns `true` if newly added.
    pub fn record_rejected(&self, provider: &str, model: &str, param: &str) -> bool {
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        guard
            .entry((provider.to_owned(), model.to_owned()))
            .or_default()
            .insert(param.to_owned())
    }

    /// Returns `true` if `param` has been cached as unsupported for `(provider, model)`.
    pub fn is_rejected(&self, provider: &str, model: &str, param: &str) -> bool {
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        guard
            .get(&(provider.to_owned(), model.to_owned()))
            .is_some_and(|set| set.contains(param))
    }

    /// Returns the set of all rejected parameters cached for `(provider, model)`.
    pub fn rejected_params(&self, provider: &str, model: &str) -> BTreeSet<String> {
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        guard
            .get(&(provider.to_owned(), model.to_owned()))
            .cloned()
            .unwrap_or_default()
    }

    /// Strips any cached rejected parameters from `payload` (if `payload` is a JSON object),
    /// returning the parameter names that were removed.
    pub fn strip_payload(&self, provider: &str, model: &str, payload: &mut Value) -> Vec<String> {
        let rejected = self.rejected_params(provider, model);
        if rejected.is_empty() {
            return Vec::new();
        }
        let Some(obj) = payload.as_object_mut() else {
            return Vec::new();
        };
        let mut stripped = Vec::new();
        for param in &rejected {
            if obj.remove(param).is_some() {
                stripped.push(param.clone());
            }
        }
        stripped
    }

    /// Inspects an error message from `(provider, model)`. If it is an HTTP 400 or 422
    /// parameter rejection, records newly-discovered rejected parameters and returns them.
    ///
    /// When `payload` is `Some`, only parameters actually present in `payload` are recorded
    /// so unrelated words in an error message do not poison the cache.
    pub fn record_from_error(
        &self,
        provider: &str,
        model: &str,
        err_msg: &str,
        payload: Option<&Value>,
    ) -> Vec<String> {
        if !is_param_rejection_error(err_msg) {
            return Vec::new();
        }
        let detected = detect_rejected_params(err_msg);
        let mut newly_recorded = Vec::new();
        for param in detected {
            let in_payload = payload
                .and_then(Value::as_object)
                .is_none_or(|obj| obj.contains_key(param));
            if in_payload && self.record_rejected(provider, model, param) {
                newly_recorded.push(param.to_owned());
            }
        }
        newly_recorded
    }

    /// Clears all cached entries.
    pub fn clear(&self) {
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        guard.clear();
    }
}

/// Returns `true` when `err_msg` represents an HTTP 400 or 422 error that is not a
/// context-overflow failure.
pub fn is_param_rejection_error(err_msg: &str) -> bool {
    let has_status = err_msg.contains("400") || err_msg.contains("422");
    has_status && !is_context_overflow_message(err_msg)
}

/// Detects optional request parameter names mentioned in an HTTP 400/422 error message.
pub fn detect_rejected_params(err_msg: &str) -> Vec<&'static str> {
    if !is_param_rejection_error(err_msg) {
        return Vec::new();
    }
    let lower = err_msg.to_ascii_lowercase();
    let mut found = Vec::new();

    if lower.contains("prompt_cache_key") || lower.contains("cache_key") {
        found.push("prompt_cache_key");
    }
    if lower.contains("stream_options") || lower.contains("include_usage") {
        found.push("stream_options");
    }
    if lower.contains("reasoning_effort") {
        found.push("reasoning_effort");
    }
    if lower.contains("response_format") {
        found.push("response_format");
    }
    if lower.contains("tool_choice") {
        found.push("tool_choice");
    }
    if lower.contains("max_completion_tokens") {
        found.push("max_completion_tokens");
    }
    if lower.contains("max_tokens") {
        found.push("max_tokens");
    }
    if lower.contains("parallel_tool_calls") {
        found.push("parallel_tool_calls");
    }
    if lower.contains("chat_template_kwargs") {
        found.push("chat_template_kwargs");
    }
    if lower.contains("thinking") && !lower.contains("chat_template_kwargs") {
        found.push("thinking");
    }

    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn caches_and_strips_per_provider_and_model() {
        let cache = UnsupportedParamCache::new();
        let mut payload = json!({
            "model": "deepseek-r1",
            "reasoning_effort": "high",
            "response_format": { "type": "json_object" },
            "tool_choice": "required",
            "max_tokens": 1024,
            "messages": []
        });

        let recorded = cache.record_from_error(
            "openai",
            "deepseek-r1",
            "HTTP 422 Unprocessable Entity: Extra inputs are not permitted: reasoning_effort, response_format",
            Some(&payload),
        );
        assert_eq!(recorded, vec!["reasoning_effort", "response_format"]);

        let stripped = cache.strip_payload("openai", "deepseek-r1", &mut payload);
        assert_eq!(stripped, vec!["reasoning_effort", "response_format"]);
        assert!(payload.get("reasoning_effort").is_none());
        assert!(payload.get("response_format").is_none());
        assert!(payload.get("tool_choice").is_some());
        assert!(payload.get("max_tokens").is_some());

        // Different model is unaffected.
        let mut other_payload = json!({
            "model": "gpt-4o",
            "reasoning_effort": "high",
        });
        assert!(
            cache
                .strip_payload("openai", "gpt-4o", &mut other_payload)
                .is_empty()
        );
        assert!(other_payload.get("reasoning_effort").is_some());
    }

    #[test]
    fn ignores_context_overflow_400_and_non_400_422() {
        let cache = UnsupportedParamCache::new();
        let payload = json!({ "max_tokens": 1024 });

        assert!(
            cache
                .record_from_error(
                    "openai",
                    "gpt-4o",
                    "HTTP 400 Bad Request: context_length_exceeded max_tokens",
                    Some(&payload)
                )
                .is_empty()
        );
        assert!(
            cache
                .record_from_error(
                    "openai",
                    "gpt-4o",
                    "HTTP 500 Internal Server Error: max_tokens",
                    Some(&payload)
                )
                .is_empty()
        );
    }
}
