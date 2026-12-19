//! CAS spilled-artifact reader (`output.read`) and kernel plan persistence (`plan.update`).

use async_trait::async_trait;
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use vikram_kernel::{BlackboardTuple, now_ms};
use vikram_loop::{Tool, ToolContext, ToolEffectClass, ToolError, ToolOutput};

const DEFAULT_OUTPUT_LIMIT: usize = 200;

/// Reads spilled `cas://<sha256>` artifacts from `KernelStore` with offset, limit, and find filtering.
#[derive(Debug, Default, Clone, Copy)]
pub struct OutputReadTool;

#[async_trait]
impl Tool for OutputReadTool {
    fn name(&self) -> &str {
        "output.read"
    }

    fn description(&self) -> &str {
        "Page a spilled cas://<sha256> artifact from the kernel store with 1-based line offset, limit (default 200), and an optional `find` filter matched as a regex or substring. Use when a tool output was truncated to a cas:// URI and you need the full text, a later slice, or matching lines; use fs.read for workspace files instead."
    }

    fn input_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "uri": { "type": "string", "description": "CAS artifact URI (cas://<sha256>)" },
                "offset": { "type": "integer", "minimum": 1, "default": 1 },
                "limit": { "type": "integer", "minimum": 1, "default": 200 },
                "find": { "type": "string", "description": "Optional regex or substring filter" }
            },
            "required": ["uri"]
        })
    }

    fn effect_class(&self, _input: &serde_json::Value) -> ToolEffectClass {
        ToolEffectClass::PureRead
    }

    fn conflict_key(&self, _input: &serde_json::Value) -> Option<String> {
        None
    }

    async fn execute(
        &self,
        input: serde_json::Value,
        ctx: ToolContext,
    ) -> Result<ToolOutput, ToolError> {
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }

        let uri = input
            .get("uri")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ToolError::InvalidArguments("missing string field `uri`".to_owned()))?;
        if !uri.starts_with("cas://") || uri.len() <= "cas://".len() {
            return Err(ToolError::InvalidArguments(format!(
                "invalid CAS URI `{uri}`: expected `cas://<sha256>`"
            )));
        }

        let offset = input
            .get("offset")
            .and_then(|v| v.as_u64())
            .map(|n| n.max(1) as usize)
            .unwrap_or(1);
        let limit = input
            .get("limit")
            .and_then(|v| v.as_u64())
            .map(|n| n.max(1) as usize)
            .unwrap_or(DEFAULT_OUTPUT_LIMIT);
        let find = input.get("find").and_then(|v| v.as_str());

        let Some(bytes) = ctx.store.get_artifact(uri).await? else {
            return Ok(ToolOutput::error(format!("artifact `{uri}` not found")));
        };

        let text = String::from_utf8_lossy(&bytes);
        let matcher = find.map(|pat| (pat, Regex::new(pat).ok()));

        let filtered: Vec<String> = text
            .lines()
            .enumerate()
            .filter(|(_, line)| match &matcher {
                None => true,
                Some((_, Some(re))) => re.is_match(line),
                Some((raw, None)) => line.contains(raw),
            })
            .skip(offset.saturating_sub(1))
            .take(limit)
            .map(|(idx, line)| format!("L{}: {line}", idx + 1))
            .collect();

        Ok(ToolOutput::ok(filtered.join("\n")))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanStepInput {
    pub id: String,
    pub title: String,
    pub status: String,
}

#[derive(Debug, Deserialize)]
struct PlanUpdateInput {
    /// Checklist steps. Absent means "leave the checklist tuple untouched"; an empty array clears it.
    #[serde(default)]
    steps: Option<Vec<PlanStepInput>>,
    /// Optional markdown plan document stored alongside the checklist.
    #[serde(default)]
    document: Option<String>,
}

const VALID_PLAN_STATUSES: &[&str] = &[
    "pending",
    "in_progress",
    "done",
    "completed",
    "skipped",
    "failed",
];

const PLAN_TTL_MS: u64 = 24 * 60 * 60 * 1_000;

/// Maximum accepted length of the markdown plan document, in characters.
const MAX_PLAN_DOCUMENT_CHARS: usize = 8_000;

/// Validates and stores structured plan steps and/or a markdown plan document in `KernelStore`
/// under the `"plans"` space (`plan` checklist tuple plus an optional `plan_doc` artifact tuple).
#[derive(Debug, Default, Clone, Copy)]
pub struct PlanUpdateTool;

#[async_trait]
impl Tool for PlanUpdateTool {
    fn name(&self) -> &str {
        "plan.update"
    }

    fn description(&self) -> &str {
        "Record or update the session task plan: `steps` is the structured checklist (pending/in_progress/done) kept current as work starts and finishes, and `document` is an optional markdown plan artifact (summary, scope, steps, tests/acceptance, risks) for a complex task. Provide `steps` and/or `document`. Update step statuses as work starts and finishes. Use when the task needs 3+ steps, touches multiple files, has ambiguous requirements, or has multiple valid approaches; skip for trivial single-step or fully-specified tasks. The turn cannot end while any step is still pending or in_progress, so keep the checklist truthful."
    }

    fn input_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "steps": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "id": { "type": "string" },
                            "title": { "type": "string" },
                            "status": {
                                "type": "string",
                                "enum": ["pending", "in_progress", "done", "completed", "skipped", "failed"]
                            }
                        },
                        "required": ["id", "title", "status"]
                    }
                },
                "document": {
                    "type": "string",
                    "description": "Markdown plan document (summary, scope, steps, tests/acceptance, risks)"
                }
            },
            "anyOf": [
                { "required": ["steps"] },
                { "required": ["document"] }
            ]
        })
    }

    fn effect_class(&self, _input: &serde_json::Value) -> ToolEffectClass {
        ToolEffectClass::IdempotentDryRun
    }

    fn conflict_key(&self, _input: &serde_json::Value) -> Option<String> {
        Some("plan.update".to_owned())
    }

    async fn execute(
        &self,
        input: serde_json::Value,
        ctx: ToolContext,
    ) -> Result<ToolOutput, ToolError> {
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }

        let parsed: PlanUpdateInput = serde_json::from_value(input)
            .map_err(|e| ToolError::InvalidArguments(format!("invalid plan payload: {e}")))?;

        if parsed.steps.is_none() && parsed.document.is_none() {
            return Err(ToolError::InvalidArguments(
                "provide `steps` and/or `document`".to_owned(),
            ));
        }

        if let Some(steps) = &parsed.steps {
            let mut seen_ids = HashSet::with_capacity(steps.len());
            for step in steps {
                if step.id.trim().is_empty() {
                    return Err(ToolError::InvalidArguments(
                        "plan step `id` must not be empty".to_owned(),
                    ));
                }
                if step.title.trim().is_empty() {
                    return Err(ToolError::InvalidArguments(format!(
                        "plan step `{}` `title` must not be empty",
                        step.id
                    )));
                }
                if !VALID_PLAN_STATUSES.contains(&step.status.as_str()) {
                    return Err(ToolError::InvalidArguments(format!(
                        "invalid status `{}` for step `{}`; expected one of: {}",
                        step.status,
                        step.id,
                        VALID_PLAN_STATUSES.join(", ")
                    )));
                }
                if !seen_ids.insert(step.id.clone()) {
                    return Err(ToolError::InvalidArguments(format!(
                        "duplicate plan step id `{}`",
                        step.id
                    )));
                }
            }
        }

        let document = match parsed.document.as_deref() {
            None => None,
            Some(raw) => {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    return Err(ToolError::InvalidArguments(
                        "plan `document` must not be empty".to_owned(),
                    ));
                }
                let char_count = trimmed.chars().count();
                if char_count > MAX_PLAN_DOCUMENT_CHARS {
                    return Err(ToolError::InvalidArguments(format!(
                        "plan `document` is too long ({char_count} chars); max {MAX_PLAN_DOCUMENT_CHARS} chars"
                    )));
                }
                Some(trimmed.to_owned())
            }
        };

        let created_ms = now_ms();
        let expires_ms = created_ms.saturating_add(PLAN_TTL_MS);
        let mut lines: Vec<String> = Vec::new();

        if let Some(steps) = &parsed.steps {
            let payload = serde_json::json!({
                "session_id": ctx.session_id,
                "step_seq": ctx.step_seq,
                "steps": steps,
            });

            ctx.store
                .put_tuple(BlackboardTuple {
                    id: format!("plan-{}", ctx.session_id),
                    space: "plans".to_owned(),
                    kind: "plan".to_owned(),
                    payload,
                    owner: ctx.session_id.clone(),
                    expires_ms,
                    created_ms,
                })
                .await?;

            let summary = steps
                .iter()
                .map(|s| format!("[{}] {}: {}", s.status, s.id, s.title))
                .collect::<Vec<_>>()
                .join("\n");
            lines.push(if summary.is_empty() {
                "plan cleared (0 steps)".to_owned()
            } else {
                summary
            });
        }

        if let Some(document) = &document {
            let payload = serde_json::json!({
                "session_id": ctx.session_id,
                "step_seq": ctx.step_seq,
                "document": document,
            });

            ctx.store
                .put_tuple(BlackboardTuple {
                    id: format!("plan-doc-{}", ctx.session_id),
                    space: "plans".to_owned(),
                    kind: "plan_doc".to_owned(),
                    payload,
                    owner: ctx.session_id.clone(),
                    expires_ms,
                    created_ms,
                })
                .await?;

            lines.push(format!(
                "plan document stored ({} chars)",
                document.chars().count()
            ));
        }

        Ok(ToolOutput::ok(lines.join("\n")))
    }
}
