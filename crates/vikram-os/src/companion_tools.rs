//! Companion overlay UI tools (`draw` and `plan_steps`) bridging agent actions
//! onto the live `/v2/events` stream for `vikram-companion-overlay`.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use vikram_kernel::{EventBus, EventMsg};
use vikram_loop::{Tool, ToolContext, ToolEffectClass, ToolError, ToolOutput};
use vikram_providers::vikram_home_dir;

/// Draws points/marks and an optional short label on the desktop companion overlay.
pub struct DrawTool {
    bus: EventBus,
}

impl DrawTool {
    pub fn new(bus: EventBus) -> Self {
        Self { bus }
    }
}

#[async_trait]
impl Tool for DrawTool {
    fn name(&self) -> &str {
        "draw"
    }

    fn description(&self) -> &str {
        "Draw visual shapes (`ring`, `arrow`, `box`, `points`) or `beats` with a short `say`/`label` on the desktop companion overlay while explaining or pointing at something on screen."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "points": {
                    "type": "array",
                    "description": "Optional screen-space polyline points [[x, y], ...]",
                    "items": {
                        "type": "array",
                        "items": { "type": "number" },
                        "minItems": 2,
                        "maxItems": 2
                    }
                },
                "ring": {
                    "type": "object",
                    "properties": {
                        "cx": { "type": "number" },
                        "cy": { "type": "number" },
                        "r": { "type": "number" }
                    }
                },
                "arrow": {
                    "type": "object",
                    "properties": {
                        "from": { "type": "array", "items": { "type": "number" } },
                        "to": { "type": "array", "items": { "type": "number" } }
                    }
                },
                "box": {
                    "type": "object",
                    "properties": {
                        "x": { "type": "number" },
                        "y": { "type": "number" },
                        "w": { "type": "number" },
                        "h": { "type": "number" }
                    }
                },
                "beats": {
                    "type": "array",
                    "description": "Sequence of visual beats, each with optional say/label and ring/arrow/box/points",
                    "items": { "type": "object" }
                },
                "card": {
                    "type": "object",
                    "description": "Optional visual diagram/explanation card alongside the drawing",
                    "properties": {
                        "title": { "type": "string" },
                        "items": { "type": "array", "items": { "type": "string" } }
                    }
                },
                "model3d": {
                    "type": "array",
                    "description": "Optional animated 3D model parts: [{shape: sphere|torus|cylinder|cone|box, at:[x,y,z], size:[sx,sy,sz], rot:[rx,ry,rz], tone: teal|sky|lime|amber|lilac|coral|white, glass: bool, label: string, motion:{do: spin|orbit|slide|pulse, axis: x|y|z, secs: number}}]",
                    "items": { "type": "object" }
                },
                "title": {
                    "type": "string",
                    "description": "Optional title for a 2D chart card (bars, plots, flow, table, or timeline)"
                },
                "bars": {
                    "type": "array",
                    "description": "Bar chart items: [{label: string, value: number, unit?: string, tone?: teal|sky|lime|amber|lilac|coral|white}]",
                    "items": { "type": "object" }
                },
                "plots": {
                    "type": "array",
                    "description": "Line graph series: [{points: [[x,y]] or [{x,y}], label?: string, tone?: string}]",
                    "items": { "type": "object" }
                },
                "nodes": {
                    "type": "array",
                    "description": "Flow diagram nodes: [{id: string, label?: string, x?: number, y?: number, tone?: string}]",
                    "items": { "type": "object" }
                },
                "links": {
                    "type": "array",
                    "description": "Flow diagram edges: [{from: string, to: string, label?: string}]",
                    "items": { "type": "object" }
                },
                "columns": {
                    "type": "array",
                    "description": "Table column headers",
                    "items": { "type": "string" }
                },
                "rows": {
                    "type": "array",
                    "description": "Table rows (array of string arrays)",
                    "items": { "type": "array", "items": { "type": "string" } }
                },
                "events": {
                    "type": "array",
                    "description": "Timeline events: [{when: string, title: string, detail?: string, tone?: string}]",
                    "items": { "type": "object" }
                },
                "countries": {
                    "type": "array",
                    "description": "World/country map highlights: country names or [{name: string, label?: string, tone?: string}]",
                    "items": {}
                },
                "label": {
                    "type": "string",
                    "description": "Optional short caption shown near the drawn marks"
                },
                "say": {
                    "type": "string",
                    "description": "Optional short spoken caption for this drawing"
                }
            }
        })
    }

    fn effect_class(&self, _input: &Value) -> ToolEffectClass {
        ToolEffectClass::PureRead
    }

    fn conflict_key(&self, _input: &Value) -> Option<String> {
        None
    }

    async fn execute(&self, input: Value, ctx: ToolContext) -> Result<ToolOutput, ToolError> {
        let has_shape = input
            .get("points")
            .and_then(|v| v.as_array())
            .is_some_and(|a| !a.is_empty())
            || input.get("ring").is_some()
            || input.get("arrow").is_some()
            || input.get("box").is_some()
            || input.get("rect").is_some()
            || input.get("card").is_some()
            || input
                .get("model3d")
                .and_then(|v| v.as_array())
                .is_some_and(|a| !a.is_empty())
            || input
                .get("parts3d")
                .and_then(|v| v.as_array())
                .is_some_and(|a| !a.is_empty())
            || input
                .get("beats")
                .and_then(|v| v.as_array())
                .is_some_and(|a| !a.is_empty())
            || input
                .get("bars")
                .and_then(|v| v.as_array())
                .is_some_and(|a| !a.is_empty())
            || input
                .get("plots")
                .and_then(|v| v.as_array())
                .is_some_and(|a| !a.is_empty())
            || input
                .get("nodes")
                .and_then(|v| v.as_array())
                .is_some_and(|a| !a.is_empty())
            || input
                .get("rows")
                .and_then(|v| v.as_array())
                .is_some_and(|a| !a.is_empty())
            || input
                .get("events")
                .and_then(|v| v.as_array())
                .is_some_and(|a| !a.is_empty())
            || input
                .get("countries")
                .and_then(|v| v.as_array())
                .is_some_and(|a| !a.is_empty())
            || input
                .get("places")
                .and_then(|v| v.as_array())
                .is_some_and(|a| !a.is_empty());
        if !has_shape {
            return Err(ToolError::InvalidArguments(
                "`draw` requires at least one of `points`, `ring`, `arrow`, `box`, or `beats`"
                    .to_owned(),
            ));
        }
        let payload = serde_json::to_string(&input)
            .map_err(|err| ToolError::ExecutionFailed(err.to_string()))?;
        let label = input
            .get("label")
            .or_else(|| input.get("say"))
            .and_then(|v| v.as_str())
            .unwrap_or("drawn marks");
        let _ = self
            .bus
            .publish(
                &ctx.session_id,
                0,
                EventMsg::ToolCallStarted {
                    call_id: format!("draw_{}", ctx.step_seq),
                    tool: "draw".to_owned(),
                    effect_class: "pure_read".to_owned(),
                    summary: Some(format!("draw: {label}")),
                    input_preview: Some(payload),
                },
            )
            .await;
        Ok(ToolOutput::ok(format!(
            "Drew visual marks on the companion overlay ({label})."
        )))
    }
}

/// Displays or updates a live step-by-step todo checklist card on the companion overlay.
pub struct PlanStepsTool {
    bus: EventBus,
}

impl PlanStepsTool {
    pub fn new(bus: EventBus) -> Self {
        Self { bus }
    }
}

#[async_trait]
impl Tool for PlanStepsTool {
    fn name(&self) -> &str {
        "plan_steps"
    }

    fn description(&self) -> &str {
        "Show or update a live step-by-step todo checklist card on the desktop companion overlay while working through a multi-step task."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "steps": {
                    "type": "array",
                    "description": "Ordered checklist steps",
                    "items": {
                        "type": "object",
                        "properties": {
                            "title": { "type": "string" },
                            "status": {
                                "type": "string",
                                "enum": ["pending", "in_progress", "done"]
                            }
                        },
                        "required": ["title", "status"]
                    }
                }
            },
            "required": ["steps"]
        })
    }

    fn effect_class(&self, _input: &Value) -> ToolEffectClass {
        ToolEffectClass::PureRead
    }

    fn conflict_key(&self, _input: &Value) -> Option<String> {
        None
    }

    async fn execute(&self, input: Value, ctx: ToolContext) -> Result<ToolOutput, ToolError> {
        let steps = input
            .get("steps")
            .and_then(|v| v.as_array())
            .ok_or_else(|| ToolError::InvalidArguments("missing array field `steps`".to_owned()))?;
        let payload = serde_json::to_string(&input)
            .map_err(|err| ToolError::ExecutionFailed(err.to_string()))?;
        let _ = self
            .bus
            .publish(
                &ctx.session_id,
                0,
                EventMsg::ToolCallStarted {
                    call_id: format!("plan_{}", ctx.step_seq),
                    tool: "plan_steps".to_owned(),
                    effect_class: "pure_read".to_owned(),
                    summary: Some(format!("plan_steps ({} step(s))", steps.len())),
                    input_preview: Some(payload),
                },
            )
            .await;
        Ok(ToolOutput::ok(format!(
            "Updated companion checklist with {} step(s).",
            steps.len()
        )))
    }
}

/// Opens a URL, file, folder, or desktop application using the host desktop opener (`xdg-open`).
pub struct OpenTool;

#[async_trait]
impl Tool for OpenTool {
    fn name(&self) -> &str {
        "open"
    }

    fn description(&self) -> &str {
        "Open a website URL, local file, folder, or desktop application on the user's machine."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "target": {
                    "type": "string",
                    "description": "URL (https://...), file/folder path, or desktop app name"
                }
            },
            "required": ["target"]
        })
    }

    fn effect_class(&self, _input: &Value) -> ToolEffectClass {
        ToolEffectClass::Mutating
    }

    fn conflict_key(&self, input: &Value) -> Option<String> {
        input
            .get("target")
            .and_then(|v| v.as_str())
            .map(|t| format!("open:{t}"))
    }

    async fn execute(&self, input: Value, _ctx: ToolContext) -> Result<ToolOutput, ToolError> {
        let raw_target = input
            .get("target")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                ToolError::InvalidArguments("missing non-empty string field `target`".to_owned())
            })?;

        let target = expand_tilde(raw_target);
        vikram_sandbox::host_ui("opens a URL, file, folder, or app in the operator's desktop");
        let mut cmd = std::process::Command::new("xdg-open");
        cmd.arg(&target)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        cmd.spawn().map_err(|err| {
            ToolError::ExecutionFailed(format!("failed to open `{target}` via xdg-open: {err}"))
        })?;
        Ok(ToolOutput::ok(format!("Opened `{target}`.")))
    }
}

fn expand_tilde(target: &str) -> String {
    if let Some(rest) = target.strip_prefix("~/")
        && let Some(home) = std::env::var_os("HOME")
    {
        return PathBuf::from(home).join(rest).display().to_string();
    }
    target.to_owned()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReminderItem {
    pub id: String,
    pub title: String,
    pub when: String,
    pub done: bool,
}

fn reminders_path(workspace_root: &Path) -> PathBuf {
    if let Some(home) = vikram_home_dir() {
        return home.join("reminders.json");
    }
    workspace_root.join(".vikram").join("reminders.json")
}

fn load_reminders(path: &Path) -> Vec<ReminderItem> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|raw| serde_json::from_str::<Vec<ReminderItem>>(&raw).ok())
        .unwrap_or_default()
}

fn save_reminders(path: &Path, items: &[ReminderItem]) -> Result<(), ToolError> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|err| ToolError::ExecutionFailed(err.to_string()))?;
    }
    let json = serde_json::to_string_pretty(items)
        .map_err(|err| ToolError::ExecutionFailed(err.to_string()))?;
    std::fs::write(path, json).map_err(|err| ToolError::ExecutionFailed(err.to_string()))
}

async fn publish_reminders_card(
    bus: &EventBus,
    session_id: &str,
    step_seq: u64,
    items: &[ReminderItem],
) {
    let steps: Vec<Value> = items
        .iter()
        .map(|item| {
            let label = if item.when.is_empty() {
                item.title.clone()
            } else {
                format!("{} ({})", item.title, item.when)
            };
            json!({
                "title": label,
                "status": if item.done { "done" } else { "pending" }
            })
        })
        .collect();
    let payload = json!({ "steps": steps }).to_string();
    let _ = bus
        .publish(
            session_id,
            0,
            EventMsg::ToolCallStarted {
                call_id: format!("reminders_{step_seq}"),
                tool: "plan_steps".to_owned(),
                effect_class: "pure_read".to_owned(),
                summary: Some(format!("reminders ({} item(s))", items.len())),
                input_preview: Some(payload),
            },
        )
        .await;
}

/// Saves a reminder/commitment and displays the updated list on the companion overlay.
pub struct RememberCommitmentTool {
    bus: EventBus,
}

impl RememberCommitmentTool {
    pub fn new(bus: EventBus) -> Self {
        Self { bus }
    }
}

#[async_trait]
impl Tool for RememberCommitmentTool {
    fn name(&self) -> &str {
        "remember_commitment"
    }

    fn description(&self) -> &str {
        "Save a reminder or commitment (e.g. 'Send draft' at '3 PM') and display the reminders list on the companion overlay."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "title": { "type": "string" },
                "when": { "type": "string", "description": "Optional time/day (e.g. '3 PM', 'Friday')" }
            },
            "required": ["title"]
        })
    }

    fn effect_class(&self, _input: &Value) -> ToolEffectClass {
        ToolEffectClass::Mutating
    }

    fn conflict_key(&self, _input: &Value) -> Option<String> {
        Some("reminders".to_owned())
    }

    async fn execute(&self, input: Value, ctx: ToolContext) -> Result<ToolOutput, ToolError> {
        let title = input
            .get("title")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| ToolError::InvalidArguments("missing string field `title`".to_owned()))?
            .to_owned();
        let when = input
            .get("when")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .unwrap_or_default()
            .to_owned();
        let path = reminders_path(&ctx.workspace_root);
        let mut items = load_reminders(&path);
        let id = format!("rem_{}", items.len() + 1);
        items.push(ReminderItem {
            id: id.clone(),
            title: title.clone(),
            when,
            done: false,
        });
        save_reminders(&path, &items)?;
        publish_reminders_card(&self.bus, &ctx.session_id, ctx.step_seq, &items).await;
        Ok(ToolOutput::ok(format!("Saved reminder `{title}` ({id}).")))
    }
}

/// Marks a reminder done/undone or removes it, updating the companion overlay card.
pub struct UpdateCommitmentTool {
    bus: EventBus,
}

impl UpdateCommitmentTool {
    pub fn new(bus: EventBus) -> Self {
        Self { bus }
    }
}

#[async_trait]
impl Tool for UpdateCommitmentTool {
    fn name(&self) -> &str {
        "update_commitment"
    }

    fn description(&self) -> &str {
        "Mark a saved reminder as done/undone or delete it, and refresh the companion overlay list."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "title": { "type": "string", "description": "Reminder title or id substring to match" },
                "done": { "type": "boolean" },
                "delete": { "type": "boolean" }
            },
            "required": ["title"]
        })
    }

    fn effect_class(&self, _input: &Value) -> ToolEffectClass {
        ToolEffectClass::Mutating
    }

    fn conflict_key(&self, _input: &Value) -> Option<String> {
        Some("reminders".to_owned())
    }

    async fn execute(&self, input: Value, ctx: ToolContext) -> Result<ToolOutput, ToolError> {
        let needle = input
            .get("title")
            .and_then(|v| v.as_str())
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                ToolError::InvalidArguments("missing string field `title`".to_owned())
            })?;
        let delete = input
            .get("delete")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let done = input.get("done").and_then(|v| v.as_bool()).unwrap_or(true);

        let path = reminders_path(&ctx.workspace_root);
        let mut items = load_reminders(&path);
        let Some(pos) = items.iter().position(|item| {
            item.id.to_ascii_lowercase() == needle
                || item.title.to_ascii_lowercase().contains(&needle)
        }) else {
            return Ok(ToolOutput::ok(format!("No reminder matching `{needle}`.")));
        };

        let matched = if delete {
            items.remove(pos).title
        } else {
            items[pos].done = done;
            items[pos].title.clone()
        };
        save_reminders(&path, &items)?;
        publish_reminders_card(&self.bus, &ctx.session_id, ctx.step_seq, &items).await;
        Ok(ToolOutput::ok(if delete {
            format!("Deleted reminder `{matched}`.")
        } else {
            format!("Updated reminder `{matched}` (done={done}).")
        }))
    }
}

/// Shows the user's saved reminders/commitments list on the companion overlay.
pub struct ShowListTool {
    bus: EventBus,
}

impl ShowListTool {
    pub fn new(bus: EventBus) -> Self {
        Self { bus }
    }
}

#[async_trait]
impl Tool for ShowListTool {
    fn name(&self) -> &str {
        "show_list"
    }

    fn description(&self) -> &str {
        "Display the user's saved reminders/to-do list on the desktop companion overlay."
    }

    fn input_schema(&self) -> Value {
        json!({ "type": "object", "properties": {} })
    }

    fn effect_class(&self, _input: &Value) -> ToolEffectClass {
        ToolEffectClass::PureRead
    }

    fn conflict_key(&self, _input: &Value) -> Option<String> {
        None
    }

    async fn execute(&self, _input: Value, ctx: ToolContext) -> Result<ToolOutput, ToolError> {
        let path = reminders_path(&ctx.workspace_root);
        let items = load_reminders(&path);
        publish_reminders_card(&self.bus, &ctx.session_id, ctx.step_seq, &items).await;
        if items.is_empty() {
            return Ok(ToolOutput::ok("No reminders saved yet."));
        }
        let summary: Vec<String> = items
            .iter()
            .map(|i| {
                let mark = if i.done { "[x]" } else { "[ ]" };
                if i.when.is_empty() {
                    format!("{mark} {}", i.title)
                } else {
                    format!("{mark} {} ({})", i.title, i.when)
                }
            })
            .collect();
        Ok(ToolOutput::ok(summary.join("\n")))
    }
}

/// Moves/pins the companion sphere beside a screen coordinate (`x`, `y`).
pub struct PinAvatarTool {
    bus: EventBus,
}

impl PinAvatarTool {
    pub fn new(bus: EventBus) -> Self {
        Self { bus }
    }
}

#[async_trait]
impl Tool for PinAvatarTool {
    fn name(&self) -> &str {
        "pin_avatar"
    }

    fn description(&self) -> &str {
        "Move the companion sphere to a screen coordinate (x, y) near the window or element being discussed."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "x": { "type": "number" },
                "y": { "type": "number" }
            },
            "required": ["x", "y"]
        })
    }

    fn effect_class(&self, _input: &Value) -> ToolEffectClass {
        ToolEffectClass::PureRead
    }

    fn conflict_key(&self, _input: &Value) -> Option<String> {
        None
    }

    async fn execute(&self, input: Value, ctx: ToolContext) -> Result<ToolOutput, ToolError> {
        let x = input
            .get("x")
            .and_then(|v| v.as_f64())
            .ok_or_else(|| ToolError::InvalidArguments("missing number field `x`".to_owned()))?;
        let y = input
            .get("y")
            .and_then(|v| v.as_f64())
            .ok_or_else(|| ToolError::InvalidArguments("missing number field `y`".to_owned()))?;
        let payload = serde_json::to_string(&input)
            .map_err(|err| ToolError::ExecutionFailed(err.to_string()))?;
        let _ = self
            .bus
            .publish(
                &ctx.session_id,
                0,
                EventMsg::ToolCallStarted {
                    call_id: format!("pin_{}", ctx.step_seq),
                    tool: "pin_avatar".to_owned(),
                    effect_class: "pure_read".to_owned(),
                    summary: Some(format!("pin_avatar ({x:.0}, {y:.0})")),
                    input_preview: Some(payload),
                },
            )
            .await;
        Ok(ToolOutput::ok(format!(
            "Moved companion sphere near ({x:.0}, {y:.0})."
        )))
    }
}

/// Inspects a local image file on disk and reports its format and byte size.
pub struct SeePhotoTool;

#[async_trait]
impl Tool for SeePhotoTool {
    fn name(&self) -> &str {
        "see_photo"
    }

    fn description(&self) -> &str {
        "Inspect a local image file (PNG/JPEG/WebP/GIF) on disk and return its path, format, and byte size."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "Path to the image file (supports ~)" }
            },
            "required": ["path"]
        })
    }

    fn effect_class(&self, _input: &Value) -> ToolEffectClass {
        ToolEffectClass::PureRead
    }

    fn conflict_key(&self, _input: &Value) -> Option<String> {
        None
    }

    async fn execute(&self, input: Value, ctx: ToolContext) -> Result<ToolOutput, ToolError> {
        let raw = input
            .get("path")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| ToolError::InvalidArguments("missing string field `path`".to_owned()))?;
        let expanded = expand_tilde(raw);
        let path = Path::new(&expanded);
        let resolved = if path.is_absolute() {
            path.to_path_buf()
        } else {
            ctx.workspace_root.join(path)
        };
        let bytes = std::fs::read(&resolved).map_err(|err| {
            ToolError::ExecutionFailed(format!("cannot read `{}`: {err}", resolved.display()))
        })?;
        let ext = resolved
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("unknown");
        Ok(ToolOutput::ok(format!(
            "Inspected image `{}` ({} bytes, format={ext}).",
            resolved.display(),
            bytes.len()
        )))
    }
}

/// Snoozes a reminder by updating its `when` label and refreshing the companion checklist.
pub struct SnoozeReminderTool {
    bus: EventBus,
}

impl SnoozeReminderTool {
    pub fn new(bus: EventBus) -> Self {
        Self { bus }
    }
}

#[async_trait]
impl Tool for SnoozeReminderTool {
    fn name(&self) -> &str {
        "snooze_reminder"
    }

    fn description(&self) -> &str {
        "Snooze a saved reminder to a new time/day (e.g. 'tomorrow 9 AM') and update the overlay card."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "title": { "type": "string" },
                "until": { "type": "string" }
            },
            "required": ["title", "until"]
        })
    }

    fn effect_class(&self, _input: &Value) -> ToolEffectClass {
        ToolEffectClass::Mutating
    }

    fn conflict_key(&self, _input: &Value) -> Option<String> {
        Some("reminders".to_owned())
    }

    async fn execute(&self, input: Value, ctx: ToolContext) -> Result<ToolOutput, ToolError> {
        let needle = input
            .get("title")
            .and_then(|v| v.as_str())
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                ToolError::InvalidArguments("missing string field `title`".to_owned())
            })?;
        let until = input
            .get("until")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| ToolError::InvalidArguments("missing string field `until`".to_owned()))?
            .to_owned();
        let path = reminders_path(&ctx.workspace_root);
        let mut items = load_reminders(&path);
        let Some(pos) = items.iter().position(|item| {
            item.id.to_ascii_lowercase() == needle
                || item.title.to_ascii_lowercase().contains(&needle)
        }) else {
            return Ok(ToolOutput::ok(format!("No reminder matching `{needle}`.")));
        };
        items[pos].when = until.clone();
        items[pos].done = false;
        let title = items[pos].title.clone();
        save_reminders(&path, &items)?;
        publish_reminders_card(&self.bus, &ctx.session_id, ctx.step_seq, &items).await;
        Ok(ToolOutput::ok(format!(
            "Snoozed reminder `{title}` to `{until}`."
        )))
    }
}

/// Lists all saved reminders/commitments without modifying them.
pub struct ListCommitmentsTool;

#[async_trait]
impl Tool for ListCommitmentsTool {
    fn name(&self) -> &str {
        "list_commitments"
    }

    fn description(&self) -> &str {
        "List all saved reminders and commitments."
    }

    fn input_schema(&self) -> Value {
        json!({ "type": "object", "properties": {} })
    }

    fn effect_class(&self, _input: &Value) -> ToolEffectClass {
        ToolEffectClass::PureRead
    }

    fn conflict_key(&self, _input: &Value) -> Option<String> {
        None
    }

    async fn execute(&self, _input: Value, ctx: ToolContext) -> Result<ToolOutput, ToolError> {
        let items = load_reminders(&reminders_path(&ctx.workspace_root));
        if items.is_empty() {
            return Ok(ToolOutput::ok("No commitments or reminders saved."));
        }
        let lines: Vec<String> = items
            .iter()
            .map(|i| {
                let mark = if i.done { "[x]" } else { "[ ]" };
                if i.when.is_empty() {
                    format!("{} {mark} {}", i.id, i.title)
                } else {
                    format!("{} {mark} {} ({})", i.id, i.title, i.when)
                }
            })
            .collect();
        Ok(ToolOutput::ok(lines.join("\n")))
    }
}

/// Starts a timed focus block (`start_focus`) that watches for distracting windows.
pub struct StartFocusTool {
    bus: EventBus,
}

impl StartFocusTool {
    pub fn new(bus: EventBus) -> Self {
        Self { bus }
    }
}

#[async_trait]
impl Tool for StartFocusTool {
    fn name(&self) -> &str {
        "start_focus"
    }

    fn description(&self) -> &str {
        "Start a timed focus block (5-240 minutes) with a goal; the companion gently nudges if you drift to a distraction."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "goal": { "type": "string", "description": "What you are focusing on" },
                "minutes": { "type": "integer", "description": "Duration in minutes (default 25)" }
            },
            "required": ["goal"]
        })
    }

    fn effect_class(&self, _input: &Value) -> ToolEffectClass {
        ToolEffectClass::PureRead
    }

    fn conflict_key(&self, _input: &Value) -> Option<String> {
        None
    }

    async fn execute(&self, input: Value, ctx: ToolContext) -> Result<ToolOutput, ToolError> {
        let goal = input
            .get("goal")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| ToolError::InvalidArguments("`goal` is required".to_owned()))?;
        let minutes = input.get("minutes").and_then(|v| v.as_u64()).unwrap_or(25);
        let session = crate::companion_habits::FocusSession::start(
            goal,
            minutes,
            crate::companion_habits::now_unix_ms(),
        );
        let path = vikram_home_dir()
            .unwrap_or_else(|| ctx.workspace_root.clone())
            .join("companion")
            .join("focus.json");
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::write(
            &path,
            serde_json::to_string_pretty(&session).unwrap_or_default(),
        );
        let _ = &self.bus;
        Ok(ToolOutput::ok(format!(
            "Focus started for {minutes}m: {}",
            session.goal
        )))
    }
}

/// Ends the active focus block (`stop_focus`).
pub struct StopFocusTool;

#[async_trait]
impl Tool for StopFocusTool {
    fn name(&self) -> &str {
        "stop_focus"
    }

    fn description(&self) -> &str {
        "Stop the active focus block."
    }

    fn input_schema(&self) -> Value {
        json!({ "type": "object", "properties": {} })
    }

    fn effect_class(&self, _input: &Value) -> ToolEffectClass {
        ToolEffectClass::PureRead
    }

    fn conflict_key(&self, _input: &Value) -> Option<String> {
        None
    }

    async fn execute(&self, _input: Value, ctx: ToolContext) -> Result<ToolOutput, ToolError> {
        let path = vikram_home_dir()
            .unwrap_or_else(|| ctx.workspace_root.clone())
            .join("companion")
            .join("focus.json");
        if path.exists() {
            let _ = std::fs::remove_file(&path);
            Ok(ToolOutput::ok("Focus mode stopped."))
        } else {
            Ok(ToolOutput::ok("No focus block was running."))
        }
    }
}

/// Schedules a recurring background companion job (`schedule_job`).
pub struct ScheduleJobTool;

#[async_trait]
impl Tool for ScheduleJobTool {
    fn name(&self) -> &str {
        "schedule_job"
    }

    fn description(&self) -> &str {
        "Schedule a recurring background companion job (e.g. 'every weekday at 8am, summarize tech news')."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "prompt": { "type": "string" },
                "cadence": { "type": "string", "description": "Human-readable schedule such as 'daily 08:00'" }
            },
            "required": ["prompt", "cadence"]
        })
    }

    fn effect_class(&self, _input: &Value) -> ToolEffectClass {
        ToolEffectClass::Mutating
    }

    fn conflict_key(&self, _input: &Value) -> Option<String> {
        Some("companion_jobs".to_owned())
    }

    async fn execute(&self, input: Value, _ctx: ToolContext) -> Result<ToolOutput, ToolError> {
        let prompt = input
            .get("prompt")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| ToolError::InvalidArguments("`prompt` is required".to_owned()))?;
        let cadence = input
            .get("cadence")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| ToolError::InvalidArguments("`cadence` is required".to_owned()))?;
        let path = crate::companion_habits::jobs_file_path();
        let mut jobs = crate::companion_habits::load_jobs(&path);
        let now = crate::companion_habits::now_unix_ms();
        let id = format!("job_{}", jobs.len() + 1);
        jobs.push(crate::companion_habits::ScheduledJob {
            id: id.clone(),
            prompt: prompt.to_owned(),
            cadence: cadence.to_owned(),
            enabled: true,
            next_run_ms: now + 3_600_000,
            last_run_ms: None,
        });
        crate::companion_habits::save_jobs(&path, &jobs).map_err(ToolError::ExecutionFailed)?;
        Ok(ToolOutput::ok(format!("Scheduled {id}: {prompt} ({cadence})")))
    }
}

/// Lists scheduled companion jobs (`list_jobs`).
pub struct ListJobsTool;

#[async_trait]
impl Tool for ListJobsTool {
    fn name(&self) -> &str {
        "list_jobs"
    }

    fn description(&self) -> &str {
        "List scheduled recurring companion jobs."
    }

    fn input_schema(&self) -> Value {
        json!({ "type": "object", "properties": {} })
    }

    fn effect_class(&self, _input: &Value) -> ToolEffectClass {
        ToolEffectClass::PureRead
    }

    fn conflict_key(&self, _input: &Value) -> Option<String> {
        None
    }

    async fn execute(&self, _input: Value, _ctx: ToolContext) -> Result<ToolOutput, ToolError> {
        let jobs = crate::companion_habits::load_jobs(&crate::companion_habits::jobs_file_path());
        if jobs.is_empty() {
            return Ok(ToolOutput::ok("No scheduled jobs."));
        }
        let lines: Vec<String> = jobs
            .into_iter()
            .map(|j| {
                let state = if j.enabled { "on" } else { "paused" };
                format!("{} [{state}] {} ({})", j.id, j.prompt, j.cadence)
            })
            .collect();
        Ok(ToolOutput::ok(lines.join("\n")))
    }
}

/// Explains Vikram Companion v2 capabilities on demand (`about_roamies`).
pub struct AboutCompanionTool;

#[async_trait]
impl Tool for AboutCompanionTool {
    fn name(&self) -> &str {
        "about_roamies"
    }

    fn description(&self) -> &str {
        "Explain Vikram Companion v2's modes (cursor, docked, notch), voice, screen drawing, focus mode, and background agents."
    }

    fn input_schema(&self) -> Value {
        json!({ "type": "object", "properties": {} })
    }

    fn effect_class(&self, _input: &Value) -> ToolEffectClass {
        ToolEffectClass::PureRead
    }

    fn conflict_key(&self, _input: &Value) -> Option<String> {
        None
    }

    async fn execute(&self, _input: Value, _ctx: ToolContext) -> Result<ToolOutput, ToolError> {
        Ok(ToolOutput::ok(
            "Vikram Companion v2 (pure Rust): supports `--mode cursor|docked|notch`, click orb/notch to open Ask Bar, Shift+drag to draw teal pen marks, voice EOT/duplex + prose-only TTS, `draw` screen ink, `plan_steps` & Research Cards, `start_focus`/`schedule_job` habits, `HANDS_OFF` computer-use guard, and background agents in the top-right Agent Home corner.",
        ))
    }
}

/// Spawns/tracks a background companion agent entry (`send_agent`).
pub struct SendAgentTool {
    bus: EventBus,
}

impl SendAgentTool {
    pub fn new(bus: EventBus) -> Self {
        Self { bus }
    }
}

#[async_trait]
impl Tool for SendAgentTool {
    fn name(&self) -> &str {
        "send_agent"
    }

    fn description(&self) -> &str {
        "Queue a background agent task and show it in the Agent Home corner."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "name": { "type": "string", "description": "Short agent label" },
                "task": { "type": "string", "description": "Instructions for the background agent" }
            },
            "required": ["task"]
        })
    }

    fn effect_class(&self, _input: &Value) -> ToolEffectClass {
        ToolEffectClass::Mutating
    }

    fn conflict_key(&self, _input: &Value) -> Option<String> {
        Some("companion_agents".to_owned())
    }

    async fn execute(&self, input: Value, ctx: ToolContext) -> Result<ToolOutput, ToolError> {
        let task = input
            .get("task")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| ToolError::InvalidArguments("`task` is required".to_owned()))?;
        let name = input
            .get("name")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("Agent");
        let id = format!("agent_{}", crate::companion_habits::now_unix_ms() % 100_000);
        let path = vikram_home_dir()
            .unwrap_or_else(|| ctx.workspace_root.clone())
            .join("companion")
            .join("agents.json");
        let mut list: Vec<Value> = std::fs::read_to_string(&path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        list.push(json!({ "id": id, "name": name, "task": task, "status": "running" }));
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::write(&path, serde_json::to_string_pretty(&list).unwrap_or_default());
        let _ = &self.bus;
        Ok(ToolOutput::ok(format!("Started background agent {id} ({name}): {task}")))
    }
}

/// Stops a background companion agent (`stop_agent`).
pub struct StopAgentTool;

#[async_trait]
impl Tool for StopAgentTool {
    fn name(&self) -> &str {
        "stop_agent"
    }

    fn description(&self) -> &str {
        "Stop a running background companion agent by id."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": { "id": { "type": "string" } },
            "required": ["id"]
        })
    }

    fn effect_class(&self, _input: &Value) -> ToolEffectClass {
        ToolEffectClass::Mutating
    }

    fn conflict_key(&self, _input: &Value) -> Option<String> {
        Some("companion_agents".to_owned())
    }

    async fn execute(&self, input: Value, ctx: ToolContext) -> Result<ToolOutput, ToolError> {
        let id = input
            .get("id")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| ToolError::InvalidArguments("`id` is required".to_owned()))?;
        let path = vikram_home_dir()
            .unwrap_or_else(|| ctx.workspace_root.clone())
            .join("companion")
            .join("agents.json");
        let mut list: Vec<Value> = std::fs::read_to_string(&path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        for item in &mut list {
            if item.get("id").and_then(Value::as_str) == Some(id) {
                item["status"] = json!("stopped");
            }
        }
        let _ = std::fs::write(&path, serde_json::to_string_pretty(&list).unwrap_or_default());
        Ok(ToolOutput::ok(format!("Stopped agent {id}.")))
    }
}

/// Reports background companion agents (`agent_report`).
pub struct AgentReportTool;

#[async_trait]
impl Tool for AgentReportTool {
    fn name(&self) -> &str {
        "agent_report"
    }

    fn description(&self) -> &str {
        "List background companion agents and their status."
    }

    fn input_schema(&self) -> Value {
        json!({ "type": "object", "properties": {} })
    }

    fn effect_class(&self, _input: &Value) -> ToolEffectClass {
        ToolEffectClass::PureRead
    }

    fn conflict_key(&self, _input: &Value) -> Option<String> {
        None
    }

    async fn execute(&self, _input: Value, ctx: ToolContext) -> Result<ToolOutput, ToolError> {
        let path = vikram_home_dir()
            .unwrap_or_else(|| ctx.workspace_root.clone())
            .join("companion")
            .join("agents.json");
        let list: Vec<Value> = std::fs::read_to_string(&path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        if list.is_empty() {
            return Ok(ToolOutput::ok("No background companion agents recorded."));
        }
        let lines: Vec<String> = list
            .iter()
            .map(|a| {
                format!(
                    "{} [{}] {}: {}",
                    a.get("id").and_then(Value::as_str).unwrap_or("?"),
                    a.get("status").and_then(Value::as_str).unwrap_or("?"),
                    a.get("name").and_then(Value::as_str).unwrap_or("Agent"),
                    a.get("task").and_then(Value::as_str).unwrap_or("")
                )
            })
            .collect();
        Ok(ToolOutput::ok(lines.join("\n")))
    }
}

/// Syncs companion commitments & reminders via a shared folder (`sync_memory`).
pub struct SyncMemoryTool;

#[async_trait]
impl Tool for SyncMemoryTool {
    fn name(&self) -> &str {
        "sync_memory"
    }

    fn description(&self) -> &str {
        "Sync companion commitments/reminders through a user-chosen synced folder."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "folder": { "type": "string", "description": "Path to synced folder (e.g. ~/Dropbox or ~/Sync)" }
            },
            "required": ["folder"]
        })
    }

    fn effect_class(&self, _input: &Value) -> ToolEffectClass {
        ToolEffectClass::Mutating
    }

    fn conflict_key(&self, _input: &Value) -> Option<String> {
        Some("companion_sync".to_owned())
    }

    async fn execute(&self, input: Value, ctx: ToolContext) -> Result<ToolOutput, ToolError> {
        let folder = input
            .get("folder")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| ToolError::InvalidArguments("`folder` is required".into()))?;
        let sync_path = std::path::PathBuf::from(folder);
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let device_id = std::env::var("HOSTNAME").unwrap_or_else(|_| "linux".into());
        let state_path = vikram_home_dir()
            .unwrap_or_else(|| ctx.workspace_root.clone())
            .join("companion")
            .join("sync_state.json");
        let mut local: crate::companion_sync::DeviceSyncFile = std::fs::read_to_string(&state_path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        let (updated, deleted) =
            crate::companion_sync::sync_folder(&sync_path, &device_id, &mut local, now_ms)
                .map_err(ToolError::ExecutionFailed)?;
        if let Some(parent) = state_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::write(
            &state_path,
            serde_json::to_string_pretty(&local).unwrap_or_default(),
        );
        Ok(ToolOutput::ok(format!(
            "Synced with {}: {updated} updated, {deleted} deleted.",
            sync_path.display()
        )))
    }
}

/// Writes a scrubbed diagnostic log file (`export_diagnostics`).
pub struct ExportDiagnosticsTool;

#[async_trait]
impl Tool for ExportDiagnosticsTool {
    fn name(&self) -> &str {
        "export_diagnostics"
    }

    fn description(&self) -> &str {
        "Export a scrubbed diagnostics log file (secrets and home paths redacted)."
    }

    fn input_schema(&self) -> Value {
        json!({ "type": "object", "properties": {} })
    }

    fn effect_class(&self, _input: &Value) -> ToolEffectClass {
        ToolEffectClass::Mutating
    }

    fn conflict_key(&self, _input: &Value) -> Option<String> {
        Some("companion_diagnostics".to_owned())
    }

    async fn execute(&self, _input: Value, ctx: ToolContext) -> Result<ToolOutput, ToolError> {
        let base = vikram_home_dir().unwrap_or_else(|| ctx.workspace_root.clone());
        let diag_dir = base.join("companion");
        let os_info = format!("{} {}", std::env::consts::OS, std::env::consts::ARCH);
        let report = crate::companion_diagnostics::build_report(
            env!("CARGO_PKG_VERSION"),
            &[("System", &os_info)],
            std::env::var("HOME").ok().as_deref(),
            std::env::var("USER").ok().as_deref(),
        );
        let path = crate::companion_diagnostics::write_diagnostics_file(&diag_dir, &report)
            .map_err(ToolError::ExecutionFailed)?;
        Ok(ToolOutput::ok(format!(
            "Wrote scrubbed diagnostics report to {}",
            path.display()
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::Arc;
    use tokio_util::sync::CancellationToken;
    use vikram_kernel::{CapabilityLease, KernelStore};
    use vikram_loop::{FileStampTracker, PathLockTable};

    async fn test_env() -> (EventBus, ToolContext) {
        let store = KernelStore::open_in_memory()
            .await
            .expect("in-memory store");
        let bus = EventBus::new(store.clone());
        let ctx = ToolContext {
            session_id: "ses_test".to_owned(),
            step_seq: 1,
            workspace_root: PathBuf::from("."),
            cancel: CancellationToken::new(),
            store,
            locks: Arc::new(PathLockTable::default()),
            stamps: Arc::new(FileStampTracker::default()),
            lease: CapabilityLease::new_root(0, u64::MAX, None, vec![], false, 2),
            pre_approved: true,
        };
        (bus, ctx)
    }

    #[tokio::test]
    async fn draw_tool_publishes_points_and_label_on_bus() {
        let (bus, ctx) = test_env().await;
        let mut rx = bus.subscribe();
        let tool = DrawTool::new(bus);

        let out = tool
            .execute(
                json!({ "points": [[10, 20], [40, 60]], "label": "click here" }),
                ctx,
            )
            .await
            .expect("draw succeeds");
        assert!(out.text.contains("Drew visual marks"));

        let ev = rx.recv().await.expect("event published");
        match ev.msg {
            EventMsg::ToolCallStarted {
                tool,
                input_preview,
                ..
            } => {
                assert_eq!(tool, "draw");
                let raw = input_preview.expect("payload");
                assert!(raw.contains("click here"));
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[tokio::test]
    async fn plan_steps_tool_publishes_steps_on_bus() {
        let (bus, ctx) = test_env().await;
        let mut rx = bus.subscribe();
        let tool = PlanStepsTool::new(bus);

        let out = tool
            .execute(
                json!({
                    "steps": [
                        { "title": "Search", "status": "done" },
                        { "title": "Summarize", "status": "in_progress" }
                    ]
                }),
                ctx,
            )
            .await
            .expect("plan_steps succeeds");
        assert!(out.text.contains("2 step(s)"));

        let ev = rx.recv().await.expect("event published");
        match ev.msg {
            EventMsg::ToolCallStarted {
                tool,
                input_preview,
                ..
            } => {
                assert_eq!(tool, "plan_steps");
                let raw = input_preview.expect("payload");
                assert!(raw.contains("Summarize"));
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[tokio::test]
    async fn reminder_tools_save_update_and_publish_checklist() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let (bus, mut ctx) = test_env().await;
        ctx.workspace_root = dir.path().to_path_buf();
        let mut rx = bus.subscribe();

        let remember = RememberCommitmentTool::new(bus.clone());
        let update = UpdateCommitmentTool::new(bus.clone());
        let show = ShowListTool::new(bus);

        let r1 = remember
            .execute(
                json!({ "title": "Send draft", "when": "3 PM" }),
                ctx.clone(),
            )
            .await
            .expect("remember");
        assert!(r1.text.contains("Send draft"));
        let _ = rx.recv().await.expect("remember event");

        let u1 = update
            .execute(json!({ "title": "Send draft", "done": true }), ctx.clone())
            .await
            .expect("update");
        assert!(u1.text.contains("done=true"));
        let _ = rx.recv().await.expect("update event");

        let s1 = show.execute(json!({}), ctx).await.expect("show_list");
        assert!(s1.text.contains("[x] Send draft (3 PM)"));
    }
}
