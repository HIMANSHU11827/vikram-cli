//! Plane 3 cognitive memory tools exposing `BiTemporalStore` to agents and MCP clients.

use async_trait::async_trait;
use serde_json::{Value, json};
use vikram_kernel::now_ms;
use vikram_loop::{Tool, ToolContext, ToolEffectClass, ToolError, ToolOutput};
use vikram_memory::{BiTemporalStore, MemoryError};

/// Builds a stable memory scope key for `workspace_root`, canonicalizing when possible so
/// symlink aliases resolve to the same scope.
pub(crate) fn workspace_memory_scope(workspace_root: &std::path::Path) -> String {
    let display = match std::fs::canonicalize(workspace_root) {
        Ok(canonical) => canonical.display().to_string(),
        Err(_) => {
            let raw = workspace_root.display().to_string();
            let trimmed = raw.trim_end_matches(std::path::MAIN_SEPARATOR);
            if trimmed.is_empty() {
                raw
            } else {
                trimmed.to_owned()
            }
        }
    };
    format!("workspace:{display}")
}

fn resolve_scope_name(ctx: &ToolContext, name: &str) -> Result<String, ToolError> {
    match name {
        "global" => Ok("global".to_owned()),
        "session" => Ok(format!("session:{}", ctx.session_id)),
        "workspace" => Ok(workspace_memory_scope(&ctx.workspace_root)),
        _ => Err(ToolError::InvalidArguments(
            "scope must be one of: global, session, workspace".to_owned(),
        )),
    }
}

/// Maps a user-supplied scope enum (`"global"`, `"session"`, `"workspace"`) to the concrete
/// store scope, falling back to `default` when omitted. Rejects arbitrary scope strings so a
/// tool call can never address another session's or workspace's facts.
fn resolve_memory_scope(
    ctx: &ToolContext,
    scope: Option<&str>,
    default: &str,
) -> Result<String, ToolError> {
    resolve_scope_name(ctx, scope.map_or(default, str::trim))
}

fn optional_scope(input: &Value) -> Result<Option<&str>, ToolError> {
    match input.get("scope") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.as_str())),
        Some(_) => Err(ToolError::InvalidArguments(
            "field `scope` must be a string".to_owned(),
        )),
    }
}

fn scoped_conflict_key(input: &Value) -> Option<String> {
    let subject = input.get("subject").and_then(|v| v.as_str())?;
    let predicate = input.get("predicate").and_then(|v| v.as_str())?;
    match input.get("scope").and_then(|v| v.as_str()).map(str::trim) {
        Some(scope) if !scope.is_empty() && scope != "global" => {
            Some(format!("kg:{scope}:{subject}:{predicate}"))
        }
        _ => Some(format!("kg:{subject}:{predicate}")),
    }
}

/// Writes a lasting note about the user or a durable fact into `memories/USER.md` or
/// `memories/MEMORY.md`, which are injected into every system prefix.
#[derive(Debug, Clone, Default)]
pub struct MemoryNoteTool;

impl MemoryNoteTool {
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl Tool for MemoryNoteTool {
    fn name(&self) -> &str {
        "memory.note"
    }

    fn description(&self) -> &str {
        "Save a lasting note about the user (preferences, rules, people, projects) or a durable fact. `target: \"user\"` writes USER.md (directives to always follow); `target: \"memory\"` writes MEMORY.md (durable facts). Secrets are redacted and exact duplicates are skipped. Use quietly without announcing it; skip secrets and one-off state. When to use: after the user states a lasting preference or fact. Skip when: it is a task detail, reminder (use remember_commitment) or procedure (use skill.create)."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "note": { "type": "string", "description": "One short sentence (at most 240 characters)" },
                "target": {
                    "type": "string",
                    "enum": ["user", "memory"],
                    "default": "memory",
                    "description": "\"user\" = USER.md preferences/rules; \"memory\" = MEMORY.md durable facts"
                }
            },
            "required": ["note"]
        })
    }

    fn effect_class(&self, _input: &Value) -> ToolEffectClass {
        ToolEffectClass::Mutating
    }

    fn conflict_key(&self, input: &Value) -> Option<String> {
        let target = input
            .get("target")
            .and_then(|v| v.as_str())
            .unwrap_or("memory");
        Some(format!("memory_file:{target}"))
    }

    async fn execute(&self, input: Value, ctx: ToolContext) -> Result<ToolOutput, ToolError> {
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        let raw = input
            .get("note")
            .or_else(|| input.get("text"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                ToolError::InvalidArguments("missing non-empty string field `note`".to_owned())
            })?;
        let redacted = vikram_kernel::redact_secrets(raw);
        let note: String = redacted
            .replace(['\r', '\n'], " ")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        if note.chars().count() < 3 {
            return Err(ToolError::InvalidArguments(
                "note is too short to be useful".to_owned(),
            ));
        }
        let target = input
            .get("target")
            .and_then(|v| v.as_str())
            .unwrap_or("memory")
            .trim()
            .to_ascii_lowercase();
        let file_name = match target.as_str() {
            "user" => "USER.md",
            "memory" => "MEMORY.md",
            other => {
                return Err(ToolError::InvalidArguments(format!(
                    "target must be `user` or `memory`, got `{other}`"
                )));
            }
        };
        let home = vikram_providers::vikram_home_dir()
            .unwrap_or_else(|| ctx.workspace_root.join(".vikram"));
        let dir = home.join("memories");
        std::fs::create_dir_all(&dir)
            .map_err(|e| ToolError::ExecutionFailed(format!("create memories dir: {e}")))?;
        let path = dir.join(file_name);
        let mut existing = std::fs::read_to_string(&path).unwrap_or_default();
        let final_line = if note.chars().count() > 240 {
            format!("- {}", note.chars().take(240).collect::<String>())
        } else {
            format!("- {note}")
        };
        if existing.lines().any(|l| l.trim() == final_line) {
            return Ok(ToolOutput::ok(format!("Already noted in {file_name}.")));
        }
        if !existing.is_empty() && !existing.ends_with('\n') {
            existing.push('\n');
        }
        existing.push_str(&final_line);
        existing.push('\n');
        let tmp = path.with_extension("md.tmp");
        std::fs::write(&tmp, existing)
            .map_err(|e| ToolError::ExecutionFailed(format!("write {file_name}: {e}")))?;
        std::fs::rename(&tmp, &path)
            .map_err(|e| ToolError::ExecutionFailed(format!("save {file_name}: {e}")))?;
        Ok(ToolOutput::ok(format!("Saved note to {file_name}.")))
    }
}

/// Read-only `memory.search` tool querying `BiTemporalStore::query_at_scoped`.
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
        "Search the bi-temporal knowledge graph for facts valid at a given timestamp (recall user preferences, stable project facts, and conventions). Use at the start of a task or when earlier context might matter; pass as_of_valid_ms only to ask what was true at an earlier time. Skip for searching MemFS files (use the MemFS tools) or workspace code (use search/read tools). By default it searches a cascade of this session, this workspace, and global facts; pass `scope` to restrict to one. Expired facts (asserted with ttl_ms) are always hidden."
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
                },
                "scope": {
                    "type": "string",
                    "enum": ["global", "session", "workspace"],
                    "description": "Optional scope filter: \"session\" = only this session, \"workspace\" = only this workspace, \"global\" = only global facts. Omit to search this session, this workspace, and global facts."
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

        let explicit_scope = optional_scope(&input)?;
        let scopes: Vec<String> = match explicit_scope {
            Some(scope) => vec![resolve_memory_scope(&ctx, Some(scope), "session")?],
            None => vec![
                format!("session:{}", ctx.session_id),
                workspace_memory_scope(&ctx.workspace_root),
                "global".to_owned(),
            ],
        };

        let facts = self
            .graph
            .query_at_scoped(query, as_of_valid_ms, limit, &scopes)
            .await
            .map_err(|e| ToolError::ExecutionFailed(e.to_string()))?;

        let payload = json!({
            "query": query,
            "as_of_valid_ms": as_of_valid_ms,
            "scopes": scopes,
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
        "Assert a fact into the bi-temporal knowledge graph, invalidating prior active edges for (subject, predicate) in the same scope. Use when persisting durable facts: user preferences, stable environment facts, standing conventions. Skip for procedures (use skill.create), session scratch or task progress, and anything derivable from the code. `scope` defaults to `global` (shared across sessions); `session` is only this session and `workspace` only this workspace. Pass `ttl_ms` to make the fact expire automatically; omit for a permanent fact. Search memory.search first; re-asserting the same (subject, predicate, scope) updates the fact in place."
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
                "source_uri": { "type": "string" },
                "scope": {
                    "type": "string",
                    "enum": ["global", "session", "workspace"],
                    "default": "global",
                    "description": "Fact scope: \"global\" (default) shared across sessions, \"session\" only this session, \"workspace\" only this workspace"
                },
                "ttl_ms": {
                    "type": "integer",
                    "minimum": 1,
                    "description": "Optional time-to-live in milliseconds; the fact expires and is hidden/swept after this duration. Omit for a permanent fact."
                }
            },
            "required": ["subject", "predicate", "object"]
        })
    }

    fn effect_class(&self, _input: &Value) -> ToolEffectClass {
        ToolEffectClass::Mutating
    }

    fn conflict_key(&self, input: &Value) -> Option<String> {
        scoped_conflict_key(input)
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

        let explicit_scope = optional_scope(&input)?;
        let scope = resolve_memory_scope(&ctx, explicit_scope, "global")?;

        let ttl_ms = match input.get("ttl_ms") {
            None | Some(Value::Null) => None,
            Some(value) => {
                let Some(ttl) = value.as_u64() else {
                    return Err(ToolError::InvalidArguments(
                        "field `ttl_ms` must be a positive integer".to_owned(),
                    ));
                };
                if ttl < 1 {
                    return Err(ToolError::InvalidArguments(
                        "field `ttl_ms` must be at least 1".to_owned(),
                    ));
                }
                Some(ttl)
            }
        };
        let expires_at_ms = ttl_ms.map(|ttl| now.saturating_add(ttl));

        let fact = self
            .graph
            .assert_fact_scoped(
                subject,
                predicate,
                object,
                confidence,
                valid_from_ms,
                now,
                &source_uri,
                &scope,
                expires_at_ms,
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

/// Mutating `memory.forget` tool tombstoning active facts in the knowledge graph.
#[derive(Debug, Clone)]
pub struct MemoryForgetTool {
    graph: BiTemporalStore,
}

impl MemoryForgetTool {
    /// Creates a `memory.forget` tool backed by `graph`.
    pub fn new(graph: BiTemporalStore) -> Self {
        Self { graph }
    }
}

#[async_trait]
impl Tool for MemoryForgetTool {
    fn name(&self) -> &str {
        "memory.forget"
    }

    fn description(&self) -> &str {
        "Tombstone active facts in the bi-temporal knowledge graph by ending their validity, without deleting history or MemFS files. Use when a remembered fact is wrong, outdated, or the user asks to forget it; search memory.search first to confirm the exact subject, predicate, and scope. `subject` and `predicate` are required; `object` narrows to one value. `scope` defaults to `global`; only facts in the chosen scope are tombstoned. Skip when the fact is still true and you only want to add detail (use memory.assert)."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "subject": { "type": "string", "description": "Fact subject" },
                "predicate": { "type": "string", "description": "Fact predicate" },
                "object": {
                    "type": "string",
                    "description": "Optional object value to forget; omit to invalidate all active edges for (subject, predicate) in the chosen scope"
                },
                "as_of_valid_ms": {
                    "type": "integer",
                    "minimum": 0,
                    "description": "Valid-time cutoff epoch ms when the fact stops being true (defaults to now)"
                },
                "scope": {
                    "type": "string",
                    "enum": ["global", "session", "workspace"],
                    "default": "global",
                    "description": "Scope to tombstone facts in: \"global\" (default) shared facts, \"session\" this session only, \"workspace\" this workspace only. Facts in other scopes stay active."
                }
            },
            "required": ["subject", "predicate"]
        })
    }

    fn effect_class(&self, _input: &Value) -> ToolEffectClass {
        ToolEffectClass::Mutating
    }

    fn conflict_key(&self, input: &Value) -> Option<String> {
        scoped_conflict_key(input)
    }

    async fn execute(&self, input: Value, ctx: ToolContext) -> Result<ToolOutput, ToolError> {
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }

        let subject = require_non_empty(&input, "subject")?;
        let predicate = require_non_empty(&input, "predicate")?;
        let object = match input.get("object") {
            None | Some(Value::Null) => None,
            Some(Value::String(value)) => {
                let trimmed = value.trim();
                if trimmed.is_empty() {
                    return Err(ToolError::InvalidArguments(
                        "field `object` must not be empty when provided".to_owned(),
                    ));
                }
                Some(trimmed.to_owned())
            }
            Some(_) => {
                return Err(ToolError::InvalidArguments(
                    "field `object` must be a string".to_owned(),
                ));
            }
        };
        let as_of_valid_ms = input
            .get("as_of_valid_ms")
            .and_then(|v| v.as_u64())
            .unwrap_or_else(now_ms);

        let explicit_scope = optional_scope(&input)?;
        let scope = resolve_memory_scope(&ctx, explicit_scope, "global")?;

        let invalidated = self
            .graph
            .forget_fact_scoped(
                subject,
                predicate,
                object.as_deref(),
                as_of_valid_ms,
                Some(&scope),
            )
            .await
            .map_err(|err| match err {
                MemoryError::InvalidInput(msg) => ToolError::InvalidArguments(msg),
                other => ToolError::ExecutionFailed(other.to_string()),
            })?;

        let payload = json!({
            "subject": subject,
            "predicate": predicate,
            "object": object,
            "scope": scope,
            "as_of_valid_ms": as_of_valid_ms,
            "invalidated": invalidated,
        });
        let body = serde_json::to_string_pretty(&payload)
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

    #[tokio::test]
    async fn memory_forget_tombstones_fact_and_preserves_history() {
        let graph = BiTemporalStore::open_in_memory().await.unwrap();
        let store = KernelStore::open_in_memory().await.unwrap();
        let assert_tool = MemoryAssertTool::new(graph.clone());
        let search_tool = MemorySearchTool::new(graph.clone());
        let forget_tool = MemoryForgetTool::new(graph.clone());
        let ctx = test_ctx(store).await;

        assert_eq!(
            forget_tool.effect_class(&json!({})),
            ToolEffectClass::Mutating
        );
        assert_eq!(
            forget_tool.conflict_key(&json!({"subject": "gateway", "predicate": "listen_port"})),
            Some("kg:gateway:listen_port".to_owned())
        );
        assert_tool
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
        let forgotten = forget_tool
            .execute(
                json!({
                    "subject": "gateway",
                    "predicate": "listen_port",
                    "as_of_valid_ms": 3_000
                }),
                ctx.clone(),
            )
            .await
            .unwrap();
        let parsed: Value = serde_json::from_str(&forgotten.text).unwrap();
        assert_eq!(parsed["invalidated"], 1);

        let current = search_tool
            .execute(
                json!({"query": "gateway", "as_of_valid_ms": 4_000}),
                ctx.clone(),
            )
            .await
            .unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&current.text).unwrap()["count"],
            0
        );
        let historical = search_tool
            .execute(
                json!({"query": "gateway", "as_of_valid_ms": 1_500}),
                ctx.clone(),
            )
            .await
            .unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&historical.text).unwrap()["count"],
            1
        );

        let missing = forget_tool
            .execute(
                json!({"subject": "gateway", "predicate": "listen_port"}),
                ctx.clone(),
            )
            .await
            .unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&missing.text).unwrap()["invalidated"],
            0
        );
        let bad = forget_tool
            .execute(json!({"subject": "", "predicate": "x"}), ctx)
            .await
            .unwrap_err();
        assert!(matches!(bad, ToolError::InvalidArguments(_)));
        graph.shutdown().await.unwrap();
    }

    fn ctx_for(base: &ToolContext, session_id: &str, workspace_root: PathBuf) -> ToolContext {
        let mut ctx = base.clone();
        ctx.session_id = session_id.to_owned();
        ctx.workspace_root = workspace_root;
        ctx
    }

    #[tokio::test]
    async fn memory_assert_ttl_hides_expired_fact_and_rejects_invalid_ttl() {
        let graph = BiTemporalStore::open_in_memory().await.unwrap();
        let store = KernelStore::open_in_memory().await.unwrap();
        let assert_tool = MemoryAssertTool::new(graph.clone());
        let search_tool = MemorySearchTool::new(graph.clone());
        let ctx = test_ctx(store).await;

        let asserted = assert_tool
            .execute(
                json!({
                    "subject": "svc",
                    "predicate": "token",
                    "object": "ephemeral",
                    "valid_from_ms": 1_000,
                    "ttl_ms": 5_000
                }),
                ctx.clone(),
            )
            .await
            .unwrap();
        let fact: Value = serde_json::from_str(&asserted.text).unwrap();
        let expires_at = fact["expires_at_ms"]
            .as_u64()
            .expect("ttl sets expires_at_ms");
        assert_eq!(fact["scope"], "global");
        assert!(expires_at > 1_000);

        // Visible before expiry (at and just below expires_at_ms).
        for as_of in [1_000, expires_at - 1] {
            let visible = search_tool
                .execute(
                    json!({"query": "token", "as_of_valid_ms": as_of}),
                    ctx.clone(),
                )
                .await
                .unwrap();
            let parsed: Value = serde_json::from_str(&visible.text).unwrap();
            assert_eq!(parsed["count"], 1, "visible at {as_of}");
        }

        // Hidden at and after expiry, even when the row is not yet swept.
        for as_of in [expires_at, expires_at + 1_000] {
            let hidden = search_tool
                .execute(
                    json!({"query": "token", "as_of_valid_ms": as_of}),
                    ctx.clone(),
                )
                .await
                .unwrap();
            let parsed: Value = serde_json::from_str(&hidden.text).unwrap();
            assert_eq!(parsed["count"], 0, "expired at {as_of}");
        }

        // Omitting ttl_ms keeps the fact permanent.
        let permanent = assert_tool
            .execute(
                json!({
                    "subject": "svc",
                    "predicate": "permanent_key",
                    "object": "forever",
                    "valid_from_ms": 1_000
                }),
                ctx.clone(),
            )
            .await
            .unwrap();
        let permanent_fact: Value = serde_json::from_str(&permanent.text).unwrap();
        assert!(permanent_fact["expires_at_ms"].is_null());
        let found = search_tool
            .execute(
                json!({"query": "permanent_key", "as_of_valid_ms": expires_at + 1_000_000}),
                ctx.clone(),
            )
            .await
            .unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&found.text).unwrap()["count"],
            1
        );

        // Invalid ttl_ms values are rejected.
        for ttl in [json!(0), json!(-5), json!(1.5), json!("100"), json!(true)] {
            let err = assert_tool
                .execute(
                    json!({
                        "subject": "svc",
                        "predicate": "bad_ttl",
                        "object": "x",
                        "ttl_ms": ttl
                    }),
                    ctx.clone(),
                )
                .await
                .unwrap_err();
            assert!(
                matches!(err, ToolError::InvalidArguments(_)),
                "ttl {ttl} should be rejected"
            );
        }

        graph.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn memory_scopes_isolate_session_workspace_and_global_facts() {
        let graph = BiTemporalStore::open_in_memory().await.unwrap();
        let store = KernelStore::open_in_memory().await.unwrap();
        let assert_tool = MemoryAssertTool::new(graph.clone());
        let search_tool = MemorySearchTool::new(graph.clone());
        let base = test_ctx(store).await;
        let workspace = PathBuf::from(".");
        let s1 = ctx_for(&base, "s1", workspace.clone());
        let s2 = ctx_for(&base, "s2", workspace);

        let scoped_facts: [(Option<&str>, &str); 3] = [
            (Some("session"), "s1-secret"),
            (Some("workspace"), "ws-note"),
            (None, "global-note"),
        ];
        for (scope, object) in scoped_facts {
            let mut input = json!({
                "subject": "proj",
                "predicate": "note",
                "object": object,
                "valid_from_ms": 1_000
            });
            if let Some(scope) = scope {
                input["scope"] = json!(scope);
            }
            assert_tool.execute(input, s1.clone()).await.unwrap();
        }
        assert_eq!(
            assert_tool.conflict_key(&json!({
                "subject": "proj", "predicate": "note", "scope": "session"
            })),
            Some("kg:session:proj:note".to_owned())
        );
        assert_eq!(
            assert_tool.conflict_key(&json!({"subject": "proj", "predicate": "note"})),
            Some("kg:proj:note".to_owned())
        );

        let objects = |text: &str| -> Vec<String> {
            let parsed: Value = serde_json::from_str(text).unwrap();
            parsed["facts"]
                .as_array()
                .unwrap()
                .iter()
                .map(|fact| fact["object"].as_str().unwrap().to_owned())
                .collect()
        };

        // Default search cascades session + workspace + global for s1.
        let s1_all = search_tool
            .execute(
                json!({"query": "proj", "as_of_valid_ms": 5_000}),
                s1.clone(),
            )
            .await
            .unwrap();
        let mut s1_objects = objects(&s1_all.text);
        s1_objects.sort();
        assert_eq!(s1_objects, vec!["global-note", "s1-secret", "ws-note"]);

        // Session facts from s1 never leak into s2, but workspace/global still match.
        let s2_all = search_tool
            .execute(
                json!({"query": "proj", "as_of_valid_ms": 5_000}),
                s2.clone(),
            )
            .await
            .unwrap();
        let mut s2_objects = objects(&s2_all.text);
        s2_objects.sort();
        assert_eq!(s2_objects, vec!["global-note", "ws-note"]);

        // Explicit scopes restrict to one scope only.
        let only_session = search_tool
            .execute(
                json!({"query": "proj", "as_of_valid_ms": 5_000, "scope": "session"}),
                s1.clone(),
            )
            .await
            .unwrap();
        assert_eq!(objects(&only_session.text), vec!["s1-secret"]);
        let only_global = search_tool
            .execute(
                json!({"query": "proj", "as_of_valid_ms": 5_000, "scope": "global"}),
                s1.clone(),
            )
            .await
            .unwrap();
        assert_eq!(objects(&only_global.text), vec!["global-note"]);
        let only_workspace = search_tool
            .execute(
                json!({"query": "proj", "as_of_valid_ms": 5_000, "scope": "workspace"}),
                s1.clone(),
            )
            .await
            .unwrap();
        assert_eq!(objects(&only_workspace.text), vec!["ws-note"]);
        let s2_session = search_tool
            .execute(
                json!({"query": "proj", "as_of_valid_ms": 5_000, "scope": "session"}),
                s2.clone(),
            )
            .await
            .unwrap();
        assert!(objects(&s2_session.text).is_empty());

        // Arbitrary scope strings (including raw store scopes) are rejected.
        for bad_scope in ["session:s1", "workspace:/tmp", "bogus", ""] {
            let err = search_tool
                .execute(json!({"query": "proj", "scope": bad_scope}), s1.clone())
                .await
                .unwrap_err();
            assert!(
                matches!(err, ToolError::InvalidArguments(_)),
                "scope {bad_scope:?} should be rejected"
            );
            let err = assert_tool
                .execute(
                    json!({
                        "subject": "proj",
                        "predicate": "note",
                        "object": "x",
                        "scope": bad_scope
                    }),
                    s1.clone(),
                )
                .await
                .unwrap_err();
            assert!(
                matches!(err, ToolError::InvalidArguments(_)),
                "scope {bad_scope:?} should be rejected"
            );
        }

        graph.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn memory_forget_only_tombstones_the_chosen_scope() {
        let graph = BiTemporalStore::open_in_memory().await.unwrap();
        let store = KernelStore::open_in_memory().await.unwrap();
        let assert_tool = MemoryAssertTool::new(graph.clone());
        let search_tool = MemorySearchTool::new(graph.clone());
        let forget_tool = MemoryForgetTool::new(graph.clone());
        let base = test_ctx(store).await;
        let s1 = ctx_for(&base, "s1", PathBuf::from("."));

        // Same (subject, predicate) in global and session:s1 with different objects.
        assert_tool
            .execute(
                json!({
                    "subject": "user",
                    "predicate": "editor",
                    "object": "global-editor",
                    "valid_from_ms": 1_000
                }),
                s1.clone(),
            )
            .await
            .unwrap();
        assert_tool
            .execute(
                json!({
                    "subject": "user",
                    "predicate": "editor",
                    "object": "session-editor",
                    "valid_from_ms": 1_000,
                    "scope": "session"
                }),
                s1.clone(),
            )
            .await
            .unwrap();

        let forgotten = forget_tool
            .execute(
                json!({
                    "subject": "user",
                    "predicate": "editor",
                    "scope": "session",
                    "as_of_valid_ms": 3_000
                }),
                s1.clone(),
            )
            .await
            .unwrap();
        let parsed: Value = serde_json::from_str(&forgotten.text).unwrap();
        assert_eq!(parsed["invalidated"], 1);
        assert_eq!(parsed["scope"], "session:s1");

        let after_scoped = search_tool
            .execute(
                json!({"query": "editor", "as_of_valid_ms": 4_000}),
                s1.clone(),
            )
            .await
            .unwrap();
        let after: Value = serde_json::from_str(&after_scoped.text).unwrap();
        assert_eq!(after["count"], 1);
        assert_eq!(after["facts"][0]["object"], "global-editor");
        assert_eq!(after["facts"][0]["scope"], "global");

        // Default forget targets global scope only and leaves other scopes alone.
        let forgotten_default = forget_tool
            .execute(
                json!({
                    "subject": "user",
                    "predicate": "editor",
                    "as_of_valid_ms": 5_000
                }),
                s1.clone(),
            )
            .await
            .unwrap();
        let parsed_default: Value = serde_json::from_str(&forgotten_default.text).unwrap();
        assert_eq!(parsed_default["invalidated"], 1);
        assert_eq!(parsed_default["scope"], "global");

        let after_default = search_tool
            .execute(
                json!({"query": "editor", "as_of_valid_ms": 6_000}),
                s1.clone(),
            )
            .await
            .unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&after_default.text).unwrap()["count"],
            0
        );

        // Invalid scope on forget is rejected.
        let err = forget_tool
            .execute(
                json!({"subject": "user", "predicate": "editor", "scope": "session:s1"}),
                s1.clone(),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::InvalidArguments(_)));

        graph.shutdown().await.unwrap();
    }
}
