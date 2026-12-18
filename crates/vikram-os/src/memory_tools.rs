//! Plane 3 cognitive memory tools exposing `BiTemporalStore` to agents and MCP clients.

use async_trait::async_trait;
use serde_json::{Value, json};
use vikram_kernel::now_ms;
use vikram_loop::{Tool, ToolContext, ToolEffectClass, ToolError, ToolOutput};
use vikram_memory::{BiTemporalStore, MemoryError};

/// Read-only `memory.search` tool querying `BiTemporalStore::query_at`.
#[derive(Debug, Clone)]
pub struct MemorySearchTool {
    graph: BiTemporalStore,
}

impl MemorySearchTool {
    /// Creates a `memory.search` tool backed by `graph`.
    pub fn new(graph: BiTemporalStore) -> Self {
        Self { graph }
    }
}

#[async_trait]
impl Tool for MemorySearchTool {
    fn name(&self) -> &str {
        "memory.search"
    }

    fn description(&self) -> &str {
        "Search the bi-temporal knowledge graph for facts valid at a given timestamp. Use at the start of a task or when earlier context might matter (user preferences, stable project facts, conventions); pass as_of_valid_ms only to ask what was true at an earlier time."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "query": {
                    "type": "string",
                    "description": "Search query matching fact subject, predicate, or object"
                },
                "as_of_valid_ms": {
                    "type": "integer",
                    "minimum": 0,
                    "description": "Valid-time epoch ms to query at (defaults to current time)"
                },
                "limit": {
                    "type": "integer",
                    "minimum": 1,
                    "default": 10
                }
            },
            "required": ["query"]
        })
    }

    fn effect_class(&self, _input: &Value) -> ToolEffectClass {
        ToolEffectClass::PureRead
    }

    fn conflict_key(&self, _input: &Value) -> Option<String> {
        None
    }

    async fn execute(&self, input: Value, ctx: ToolContext) -> Result<ToolOutput, ToolError> {
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }

        let query = input
            .get("query")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                ToolError::InvalidArguments("missing non-empty string field `query`".to_owned())
            })?;

        let as_of_valid_ms = input
            .get("as_of_valid_ms")
            .and_then(|v| v.as_u64())
            .unwrap_or_else(now_ms);

        let limit = input
            .get("limit")
            .and_then(|v| v.as_u64())
            .map(|n| n.clamp(1, 100) as usize)
            .unwrap_or(10);

        let facts = self
            .graph
            .query_at(query, as_of_valid_ms, limit)
            .await
            .map_err(|e| ToolError::ExecutionFailed(e.to_string()))?;

        let payload = json!({
            "query": query,
            "as_of_valid_ms": as_of_valid_ms,
            "count": facts.len(),
            "facts": facts,
        });
        let body = serde_json::to_string_pretty(&payload)
            .map_err(|e| ToolError::ExecutionFailed(e.to_string()))?;
        Ok(ToolOutput::ok(body))
    }
}

/// Mutating `memory.assert` tool asserting bi-temporal facts and superseding prior edges.
#[derive(Debug, Clone)]
pub struct MemoryAssertTool {
    graph: BiTemporalStore,
}

impl MemoryAssertTool {
    /// Creates a `memory.assert` tool backed by `graph`.
    pub fn new(graph: BiTemporalStore) -> Self {
        Self { graph }
    }
}

#[async_trait]
impl Tool for MemoryAssertTool {
    fn name(&self) -> &str {
        "memory.assert"
    }

    fn description(&self) -> &str {
        "Assert a fact into the bi-temporal knowledge graph, invalidating prior active edges for (subject, predicate). Use only for facts true in every session: user preferences, stable environment facts, standing conventions. Search memory.search first; re-asserting the same (subject, predicate) corrects/updates the fact in place. Do not store procedures (use skill.create), task progress, or anything derivable from the code."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "subject": { "type": "string" },
                "predicate": { "type": "string" },
                "object": { "type": "string" },
                "confidence": { "type": "number", "minimum": 0.0, "maximum": 1.0, "default": 0.9 },
                "valid_from_ms": { "type": "integer", "minimum": 0 },
                "source_uri": { "type": "string" }
            },
            "required": ["subject", "predicate", "object"]
        })
    }

    fn effect_class(&self, _input: &Value) -> ToolEffectClass {
        ToolEffectClass::Mutating
    }

    fn conflict_key(&self, input: &Value) -> Option<String> {
        let subject = input.get("subject").and_then(|v| v.as_str())?;
        let predicate = input.get("predicate").and_then(|v| v.as_str())?;
        Some(format!("kg:{subject}:{predicate}"))
    }

    async fn execute(&self, input: Value, ctx: ToolContext) -> Result<ToolOutput, ToolError> {
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }

        let subject = require_non_empty(&input, "subject")?;
        let predicate = require_non_empty(&input, "predicate")?;
        let object = input
            .get("object")
            .and_then(|v| v.as_str())
            .ok_or_else(|| {
                ToolError::InvalidArguments("missing string field `object`".to_owned())
            })?;

        let confidence = input
            .get("confidence")
            .and_then(|v| v.as_f64())
            .unwrap_or(0.9);
        if !confidence.is_finite() || !(0.0..=1.0).contains(&confidence) {
            return Err(ToolError::InvalidArguments(format!(
                "confidence `{confidence}` must be finite and within [0.0, 1.0]"
            )));
        }

        let now = now_ms();
        let valid_from_ms = input
            .get("valid_from_ms")
            .and_then(|v| v.as_u64())
            .unwrap_or(now);

        let source_uri = input
            .get("source_uri")
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| format!("session://{}", ctx.session_id));

        let fact = self
            .graph
            .assert_fact(
                subject,
                predicate,
                object,
                confidence,
                valid_from_ms,
                now,
                &source_uri,
            )
            .await
            .map_err(|err| match err {
                MemoryError::InvalidInput(msg) => ToolError::InvalidArguments(msg),
                other => ToolError::ExecutionFailed(other.to_string()),
            })?;

        let body = serde_json::to_string_pretty(&fact)
            .map_err(|e| ToolError::ExecutionFailed(e.to_string()))?;
        Ok(ToolOutput::ok(body))
    }
}

fn require_non_empty<'a>(input: &'a Value, field: &str) -> Result<&'a str, ToolError> {
    input
        .get(field)
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            ToolError::InvalidArguments(format!("missing non-empty string field `{field}`"))
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::Arc;
    use tokio_util::sync::CancellationToken;
    use vikram_kernel::{CapabilityLease, KernelStore};
    use vikram_loop::{FileStampTracker, PathLockTable};

    async fn test_ctx(store: KernelStore) -> ToolContext {
        let now = now_ms();
        ToolContext {
            session_id: "ses-mem-tool".to_owned(),
            step_seq: 1,
            workspace_root: PathBuf::from("."),
            cancel: CancellationToken::new(),
            store,
            locks: Arc::new(PathLockTable::new()),
            stamps: Arc::new(FileStampTracker::new()),
            lease: CapabilityLease::new_root(now, now + 60_000, None, Vec::new(), false, 1),
            pre_approved: false,
        }
    }

    #[tokio::test]
    async fn memory_assert_and_search_round_trip_and_supersede_prior_fact() {
        let graph = BiTemporalStore::open_in_memory().await.unwrap();
        let store = KernelStore::open_in_memory().await.unwrap();
        let assert_tool = MemoryAssertTool::new(graph.clone());
        let search_tool = MemorySearchTool::new(graph.clone());

        assert_eq!(
            assert_tool.effect_class(&json!({})),
            ToolEffectClass::Mutating
        );
        assert_eq!(
            search_tool.effect_class(&json!({})),
            ToolEffectClass::PureRead
        );

        let ctx = test_ctx(store.clone()).await;

        let res1 = assert_tool
            .execute(
                json!({
                    "subject": "gateway",
                    "predicate": "listen_port",
                    "object": "7720",
                    "confidence": 0.95,
                    "valid_from_ms": 1_000
                }),
                ctx.clone(),
            )
            .await
            .unwrap();
        assert!(!res1.is_error);
        assert!(res1.text.contains("7720"));

        let res2 = assert_tool
            .execute(
                json!({
                    "subject": "gateway",
                    "predicate": "listen_port",
                    "object": "8820",
                    "confidence": 0.99,
                    "valid_from_ms": 2_000
                }),
                ctx.clone(),
            )
            .await
            .unwrap();
        assert!(!res2.is_error);

        let current = search_tool
            .execute(
                json!({ "query": "gateway", "as_of_valid_ms": 3_000 }),
                ctx.clone(),
            )
            .await
            .unwrap();
        let parsed_cur: Value = serde_json::from_str(&current.text).unwrap();
        assert_eq!(parsed_cur["count"], 1);
        assert_eq!(parsed_cur["facts"][0]["object"], "8820");
        assert_eq!(parsed_cur["facts"][0]["confidence"], 0.99);

        let historical = search_tool
            .execute(json!({ "query": "gateway", "as_of_valid_ms": 1_500 }), ctx)
            .await
            .unwrap();
        let parsed_hist: Value = serde_json::from_str(&historical.text).unwrap();
        assert_eq!(parsed_hist["count"], 1);
        assert_eq!(parsed_hist["facts"][0]["object"], "7720");

        graph.shutdown().await.unwrap();
        store.shutdown().await.unwrap();
    }
}
