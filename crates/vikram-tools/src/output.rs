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
        "Read a spilled cas://<sha256> artifact with optional line offset, limit, and substring/regex filter."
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
    steps: Vec<PlanStepInput>,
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

/// Validates and stores structured plan steps in `KernelStore` under the `"plans"` space.
#[derive(Debug, Default, Clone, Copy)]
pub struct PlanUpdateTool;

#[async_trait]
impl Tool for PlanUpdateTool {
    fn name(&self) -> &str {
        "plan.update"
    }

    fn description(&self) -> &str {
        "Record or update the session task plan as a structured checklist (pending/in_progress/done). Use when the task needs 3+ steps, touches multiple files, has ambiguous requirements, or has multiple valid approaches; update step statuses as work starts and finishes. Skip for single-step or fully-specified tasks. The turn cannot end while any step is still pending or in_progress, so keep the checklist truthful."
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
                }
            },
            "required": ["steps"]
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

        let mut seen_ids = HashSet::with_capacity(parsed.steps.len());
        for step in &parsed.steps {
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

        let created_ms = now_ms();
        let payload = serde_json::json!({
            "session_id": ctx.session_id,
            "step_seq": ctx.step_seq,
            "steps": parsed.steps,
        });

        ctx.store
            .put_tuple(BlackboardTuple {
                id: format!("plan-{}", ctx.session_id),
                space: "plans".to_owned(),
                kind: "plan".to_owned(),
                payload,
                owner: ctx.session_id.clone(),
                expires_ms: created_ms.saturating_add(PLAN_TTL_MS),
                created_ms,
            })
            .await?;

        let summary = parsed
            .steps
            .iter()
            .map(|s| format!("[{}] {}: {}", s.status, s.id, s.title))
            .collect::<Vec<_>>()
            .join("\n");

        Ok(ToolOutput::ok(if summary.is_empty() {
            "plan cleared (0 steps)".to_owned()
        } else {
            summary
        }))
    }
}
