//! `<1ms` sandboxed multi-step batch pipeline DSL (`code.execute`).
//!
//! Dispatches `PureRead` / `IdempotentDryRun` tool calls (with optional parallel fan-out)
//! directly against the scoped `ToolRegistry`, filters/aggregates intermediate payloads
//! in memory, and returns only a compact distilled summary to the model.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use tokio::task::JoinSet;
use vikram_loop::{Tool, ToolContext, ToolEffectClass, ToolError, ToolOutput, ToolRegistry};

const MAX_PARALLEL_CONCURRENCY: usize = 16;

#[derive(Debug, Clone, Deserialize)]
pub struct CodeCallSpec {
    #[serde(alias = "name")]
    pub tool: String,
    #[serde(default, alias = "arguments", alias = "input")]
    pub args: serde_json::Value,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct TransformSpec {
    #[serde(default)]
    pub filter_contains: Option<String>,
    #[serde(default)]
    pub max_lines: Option<usize>,
    #[serde(default)]
    pub count_only: bool,
    #[serde(default)]
    pub pick_fields: Option<Vec<String>>,
}

#[derive(Debug, Clone, Deserialize)]
struct StepSpec {
    #[serde(default, alias = "name")]
    tool: Option<String>,
    #[serde(default, alias = "arguments", alias = "input")]
    args: Option<serde_json::Value>,
    #[serde(default)]
    parallel: Option<Vec<CodeCallSpec>>,
    #[serde(default)]
    transform: Option<TransformSpec>,
}

#[derive(Debug, Clone, Deserialize)]
struct CodeExecuteInput {
    #[serde(default)]
    steps: Option<Vec<StepSpec>>,
    #[serde(default)]
    parallel: Option<Vec<CodeCallSpec>>,
    #[serde(default)]
    transform: Option<TransformSpec>,
    #[serde(default)]
    allow_mutations: bool,
}

#[derive(Debug, Clone, Serialize)]
struct DistilledItem {
    index: usize,
    tool: String,
    is_error: bool,
    line_count: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    fields: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Serialize)]
struct DistilledSummary {
    total_calls: usize,
    total_lines: usize,
    results: Vec<DistilledItem>,
}

/// Executes batched/parallel read-only pipelines inside the scoped `ToolRegistry`
/// and distills outputs in memory before returning to the model.
#[derive(Clone)]
pub struct CodeExecuteTool {
    registry: ToolRegistry,
}

impl CodeExecuteTool {
    pub fn new(registry: ToolRegistry) -> Self {
        Self { registry }
    }
}

#[async_trait]
impl Tool for CodeExecuteTool {
    fn name(&self) -> &str {
        "code.execute"
    }

    fn description(&self) -> &str {
        "Run a batch DSL of read-only tool calls (`parallel` and/or ordered `steps`) in memory with optional transforms (filter_contains, max_lines, pick_fields, count_only) and return a distilled JSON summary with line counts instead of raw output. Use to fan out many independent read-only calls without flooding context; skip for a single tool call or when you need the untouched raw output. Recursive code.execute is forbidden, mutating subtools require allow_mutations=true and still pass lease and approval checks, and at most 16 calls run at once."
    }

    fn input_schema(&self) -> serde_json::Value {
        let transform_schema = serde_json::json!({
            "type": "object",
            "properties": {
                "filter_contains": { "type": "string" },
                "max_lines": { "type": "integer", "minimum": 0 },
                "count_only": { "type": "boolean", "default": false },
                "pick_fields": { "type": "array", "items": { "type": "string" } }
            }
        });
        let call_schema = serde_json::json!({
            "type": "object",
            "properties": {
                "tool": { "type": "string" },
                "args": { "type": "object" }
            },
            "required": ["tool"]
        });
        serde_json::json!({
            "type": "object",
            "properties": {
                "parallel": { "type": "array", "items": call_schema },
                "steps": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "tool": { "type": "string" },
                            "args": { "type": "object" },
                            "parallel": { "type": "array", "items": call_schema },
                            "transform": transform_schema
                        }
                    }
                },
                "transform": transform_schema,
                "allow_mutations": { "type": "boolean", "default": false }
            }
        })
    }

    fn effect_class(&self, input: &serde_json::Value) -> ToolEffectClass {
        if input
            .get("allow_mutations")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
        {
            ToolEffectClass::Mutating
        } else {
            ToolEffectClass::PureRead
        }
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

        let parsed: CodeExecuteInput = serde_json::from_value(input)
            .map_err(|e| ToolError::InvalidArguments(format!("invalid code.execute DSL: {e}")))?;

        let mut all_items: Vec<DistilledItem> = Vec::new();
        let mut all_edited_paths = Vec::new();
        let mut any_verified_pass = false;
        let mut any_error = false;

        if let Some(parallel) = parsed.parallel {
            if parallel.is_empty() {
                return Err(ToolError::InvalidArguments(
                    "`parallel` list must not be empty".to_owned(),
                ));
            }
            let mut batch =
                execute_batch(&self.registry, parallel, &ctx, parsed.allow_mutations).await?;
            any_verified_pass |= batch.verified_pass;
            any_error |= batch.has_error;
            all_items.append(&mut batch.items);
            all_edited_paths.append(&mut batch.edited_paths);
        }

        if let Some(steps) = parsed.steps {
            if steps.is_empty() && all_items.is_empty() {
                return Err(ToolError::InvalidArguments(
                    "`steps` list must not be empty".to_owned(),
                ));
            }
            for step in steps {
                if ctx.cancel.is_cancelled() {
                    return Err(ToolError::Cancelled);
                }
                if let Some(parallel) = step.parallel {
                    let mut batch =
                        execute_batch(&self.registry, parallel, &ctx, parsed.allow_mutations)
                            .await?;
                    if let Some(tr) = &step.transform {
                        apply_transform(&mut batch.items, tr);
                    }
                    any_verified_pass |= batch.verified_pass;
                    any_error |= batch.has_error;
                    all_items.append(&mut batch.items);
                    all_edited_paths.append(&mut batch.edited_paths);
                } else if let Some(tool_name) = step.tool {
                    let call = CodeCallSpec {
                        tool: tool_name,
                        args: step.args.unwrap_or_else(|| serde_json::json!({})),
                    };
                    let mut batch =
                        execute_batch(&self.registry, vec![call], &ctx, parsed.allow_mutations)
                            .await?;
                    if let Some(tr) = &step.transform {
                        apply_transform(&mut batch.items, tr);
                    }
                    any_verified_pass |= batch.verified_pass;
                    any_error |= batch.has_error;
                    all_items.append(&mut batch.items);
                    all_edited_paths.append(&mut batch.edited_paths);
                } else if let Some(tr) = &step.transform {
                    apply_transform(&mut all_items, tr);
                } else {
                    return Err(ToolError::InvalidArguments(
                        "step must specify `tool`, `parallel`, or `transform`".to_owned(),
                    ));
                }
            }
        }

        if all_items.is_empty() {
            return Err(ToolError::InvalidArguments(
                "code.execute requires `parallel` or `steps`".to_owned(),
            ));
        }

        for (idx, item) in all_items.iter_mut().enumerate() {
            item.index = idx;
        }

        if let Some(tr) = &parsed.transform {
            apply_transform(&mut all_items, tr);
        }

        let total_calls = all_items.len();
        let total_lines = all_items.iter().map(|i| i.line_count).sum();
        let summary = DistilledSummary {
            total_calls,
            total_lines,
            results: all_items,
        };

        let body = serde_json::to_string(&summary)
            .map_err(|e| ToolError::ExecutionFailed(format!("failed to serialize summary: {e}")))?;

        Ok(ToolOutput::ok(body)
            .with_edited_paths(all_edited_paths)
            .with_verified_pass(any_verified_pass && !any_error))
    }
}

struct BatchOutcome {
    items: Vec<DistilledItem>,
    edited_paths: Vec<std::path::PathBuf>,
    verified_pass: bool,
    has_error: bool,
}

async fn execute_batch(
    registry: &ToolRegistry,
    calls: Vec<CodeCallSpec>,
    ctx: &ToolContext,
    allow_mutations: bool,
) -> Result<BatchOutcome, ToolError> {
    // Validate every call upfront before spawning.
    let mut prepared = Vec::with_capacity(calls.len());
    for call in calls {
        if call.tool == "code.execute" {
            return Err(ToolError::CapabilityDenied(
                "recursive `code.execute` invocation is forbidden".to_owned(),
            ));
        }
        if !ctx.lease.allows_tool(&call.tool) {
            return Err(ToolError::CapabilityDenied(format!(
                "capability lease denies tool `{}`",
                call.tool
            )));
        }
        let tool = registry
            .get(&call.tool)
            .ok_or_else(|| ToolError::NotFound(call.tool.clone()))?;

        let args = if call.args.is_null() {
            serde_json::json!({})
        } else {
            call.args
        };
        if tool.effect_class(&args) == ToolEffectClass::Mutating && !allow_mutations {
            return Err(ToolError::CapabilityDenied(format!(
                "mutating tool `{}` is forbidden unless `allow_mutations` is true",
                call.tool
            )));
        }
        prepared.push((call.tool, tool, args));
    }

    let total = prepared.len();
    let mut names = Vec::with_capacity(total);
    for (name, _, _) in &prepared {
        names.push(name.clone());
    }

    let mut ordered: Vec<Option<ToolOutput>> = vec![None; total];
    let mut iter = prepared.into_iter().enumerate();
    let mut join_set = JoinSet::new();

    for _ in 0..MAX_PARALLEL_CONCURRENCY {
        if let Some((idx, (_, tool, args))) = iter.next() {
            let sub_ctx = ctx.clone();
            join_set.spawn(async move { (idx, tool.execute(args, sub_ctx).await) });
        }
    }

    while let Some(joined) = tokio::select! {
        biased;
        _ = ctx.cancel.cancelled() => {
            join_set.abort_all();
            return Err(ToolError::Cancelled);
        }
        res = join_set.join_next() => res,
    } {
        let (idx, res) = joined
            .map_err(|e| ToolError::ExecutionFailed(format!("parallel subtask panicked: {e}")))?;
        ordered[idx] = Some(res?);

        if let Some((next_idx, (_, tool, args))) = iter.next() {
            let sub_ctx = ctx.clone();
            join_set.spawn(async move { (next_idx, tool.execute(args, sub_ctx).await) });
        }
    }

    let mut items = Vec::with_capacity(total);
    let mut edited_paths = Vec::new();
    let mut verified_pass = false;
    let mut has_error = false;
    for (idx, maybe_out) in ordered.into_iter().enumerate() {
        let out = maybe_out.ok_or_else(|| {
            ToolError::ExecutionFailed("missing parallel subtask output".to_owned())
        })?;
        has_error |= out.is_error;
        verified_pass |= out.verified_pass && !out.is_error;
        edited_paths.extend(out.edited_paths);
        let line_count = out.text.lines().count();
        items.push(DistilledItem {
            index: idx,
            tool: names[idx].clone(),
            is_error: out.is_error,
            line_count,
            text: Some(out.text),
            fields: None,
        });
    }

    Ok(BatchOutcome {
        items,
        edited_paths,
        verified_pass,
        has_error,
    })
}

fn apply_transform(items: &mut [DistilledItem], tr: &TransformSpec) {
    for item in items.iter_mut() {
        if let Some(raw_text) = item.text.as_deref() {
            let mut lines: Vec<&str> = raw_text.lines().collect();

            if let Some(needle) = &tr.filter_contains {
                lines.retain(|line| line.contains(needle.as_str()));
            }

            item.line_count = lines.len();

            if let Some(max_lines) = tr.max_lines
                && lines.len() > max_lines
            {
                lines.truncate(max_lines);
            }

            if let Some(pick) = &tr.pick_fields {
                if let Ok(val) = serde_json::from_str::<serde_json::Value>(raw_text) {
                    item.fields = Some(project_json_fields(&val, pick));
                } else {
                    let mut map = serde_json::Map::new();
                    for field in pick {
                        match field.as_str() {
                            "tool" => {
                                map.insert("tool".to_owned(), serde_json::json!(item.tool));
                            }
                            "is_error" => {
                                map.insert("is_error".to_owned(), serde_json::json!(item.is_error));
                            }
                            "line_count" => {
                                map.insert(
                                    "line_count".to_owned(),
                                    serde_json::json!(item.line_count),
                                );
                            }
                            "text" => {
                                map.insert("text".to_owned(), serde_json::json!(lines.join("\n")));
                            }
                            _ => {}
                        }
                    }
                    item.fields = Some(serde_json::Value::Object(map));
                }
            }

            if tr.count_only {
                item.text = None;
                item.fields = None;
            } else if item.fields.is_some() {
                item.text = None;
            } else {
                item.text = Some(lines.join("\n"));
            }
        } else if tr.count_only {
            item.fields = None;
        }
    }
}

fn project_json_fields(val: &serde_json::Value, fields: &[String]) -> serde_json::Value {
    match val {
        serde_json::Value::Object(obj) => {
            let mut out = serde_json::Map::new();
            for key in fields {
                if let Some(v) = obj.get(key) {
                    out.insert(key.clone(), v.clone());
                }
            }
            serde_json::Value::Object(out)
        }
        serde_json::Value::Array(arr) => serde_json::Value::Array(
            arr.iter()
                .map(|elem| project_json_fields(elem, fields))
                .collect(),
        ),
        other => other.clone(),
    }
}
