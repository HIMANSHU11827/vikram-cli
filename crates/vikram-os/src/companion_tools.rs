//! Companion overlay UI tools (`draw` and `plan_steps`) bridging agent actions
//! onto the live `/v2/events` stream for `vikram-companion-overlay`.

use async_trait::async_trait;
use chrono::{Datelike, Duration as ChronoDuration, Local, TimeZone, Timelike, Weekday};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use vikram_kernel::{
    ActivityState, EntityActivityEvent, EntityType, EventBus, EventMsg, SharedBeliefStore,
};
use vikram_loop::{
    Provider, Tool, ToolContext, ToolEffectClass, ToolError, ToolOutput, ToolRegistry,
};
use vikram_memory::CommitmentStore;
use vikram_memory::commitments::{
    Commitment, CommitmentKind, CommitmentState, RepeatRule, parse_due, parse_repeat,
};
use vikram_providers::vikram_home_dir;
use vikram_sandbox::SandboxProfile;

struct CompanionAgentEntry {
    id: String,
    name: String,
    task: String,
    status: String,
    cancel: CancellationToken,
}

static COMPANION_AGENTS: LazyLock<Mutex<Vec<CompanionAgentEntry>>> =
    LazyLock::new(|| Mutex::new(Vec::new()));

#[derive(Clone)]
struct CompanionAgentRunner {
    provider: Arc<dyn Provider>,
    registry: Arc<ToolRegistry>,
    belief_store: SharedBeliefStore,
    sandbox_profile: SandboxProfile,
}

async fn publish_agent_activity(
    bus: &EventBus,
    session_id: &str,
    entity_id: &str,
    name: &str,
    activity: ActivityState,
    task: Option<String>,
) {
    let _ = bus
        .publish(
            session_id,
            0,
            EventMsg::EntityActivity(EntityActivityEvent {
                entity_id: entity_id.to_owned(),
                display_name: name.to_owned(),
                entity_type: EntityType::Agent,
                activity,
                task,
                timestamp_ms: vikram_kernel::now_ms(),
            }),
        )
        .await;
}

const FAR_FUTURE_MS: i64 = 10 * 365 * 86_400_000;

fn parse_time_of_day(lower: &str) -> Option<(u32, u32)> {
    if lower.contains("noon") {
        return Some((12, 0));
    }
    if lower.contains("midnight") {
        return Some((0, 0));
    }
    let bytes = lower.as_bytes();
    for i in 0..bytes.len() {
        if !bytes[i].is_ascii_digit() {
            continue;
        }
        if i > 0 && bytes[i - 1].is_ascii_digit() {
            continue;
        }
        let mut j = i;
        while j < bytes.len() && bytes[j].is_ascii_digit() {
            j += 1;
        }
        let hour: u32 = lower[i..j].parse().ok()?;
        let mut minute = 0u32;
        let mut cursor = j;
        if cursor + 2 < bytes.len()
            && bytes[cursor] == b':'
            && bytes[cursor + 1].is_ascii_digit()
            && bytes[cursor + 2].is_ascii_digit()
        {
            minute = lower[cursor + 1..cursor + 3].parse().ok()?;
            cursor += 3;
        }
        let tail = lower[cursor..].trim_start();
        let mut h = hour;
        if tail.starts_with("pm") {
            if h < 12 {
                h += 12;
            }
        } else if tail.starts_with("am") {
            if h == 12 {
                h = 0;
            }
        }
        if h <= 23 && minute <= 59 {
            return Some((h, minute));
        }
    }
    None
}

fn parse_weekday(lower: &str) -> Option<Weekday> {
    for (name, day) in [
        ("monday", Weekday::Mon),
        ("tuesday", Weekday::Tue),
        ("wednesday", Weekday::Wed),
        ("thursday", Weekday::Thu),
        ("friday", Weekday::Fri),
        ("saturday", Weekday::Sat),
        ("sunday", Weekday::Sun),
    ] {
        if lower.contains(name) {
            return Some(day);
        }
    }
    for (name, day) in [
        ("mon", Weekday::Mon),
        ("tue", Weekday::Tue),
        ("wed", Weekday::Wed),
        ("thu", Weekday::Thu),
        ("fri", Weekday::Fri),
        ("sat", Weekday::Sat),
        ("sun", Weekday::Sun),
    ] {
        if lower
            .split(|c: char| !c.is_ascii_alphabetic())
            .any(|t| t == name)
        {
            return Some(day);
        }
    }
    None
}

/// Parses a reminder `when` string into (due_at epoch ms, repeat rule).
/// Relative (`in 10 minutes`), absolute time (`3 PM`, `tomorrow 9 AM`), and weekday
/// (`every Friday at 9`) forms are accepted in local time.
pub fn parse_reminder_when(when: &str, now_ms: i64) -> (i64, RepeatRule) {
    let text = when.trim();
    if text.is_empty() {
        return (now_ms.saturating_add(FAR_FUTURE_MS), RepeatRule::None);
    }
    let lower = text.to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix("every ") {
        let mut num = String::new();
        for ch in rest.chars() {
            if ch.is_ascii_digit() {
                num.push(ch);
            } else if !num.is_empty() {
                break;
            }
        }
        if let Ok(n) = num.parse::<i64>() {
            let tail = rest.trim_start_matches(|c: char| c.is_ascii_digit() || c == ' ');
            if tail.starts_with("hour") && n > 0 {
                return (
                    now_ms.saturating_add(n * 3_600_000),
                    RepeatRule::EveryHours(n as u32),
                );
            }
            if tail.starts_with("minute") && n > 0 {
                return (now_ms.saturating_add(n * 60_000), RepeatRule::None);
            }
        }
    }
    let repeat = if lower.contains("every") || lower.contains("daily") || lower.contains("weekday")
    {
        let from_words = parse_repeat(&lower);
        if from_words != RepeatRule::None {
            from_words
        } else if let Some(day) = parse_weekday(&lower) {
            RepeatRule::Days(vec![day.num_days_from_sunday() as u8])
        } else {
            RepeatRule::None
        }
    } else {
        RepeatRule::None
    };
    if let Some(due) = parse_due(text, now_ms) {
        return (due, repeat);
    }
    let now_local = match now_ms > 0 {
        true => Local.timestamp_millis_opt(now_ms).single(),
        false => None,
    };
    let now_local = now_local.unwrap_or_else(|| {
        Local.timestamp_millis_opt(0).single().unwrap_or_else(|| {
            Local
                .with_ymd_and_hms(1970, 1, 1, 0, 0, 0)
                .single()
                .unwrap()
        })
    });
    let (hour, minute) = parse_time_of_day(&lower).unwrap_or((9, 0));
    let today = now_local.date_naive();
    let mut date = if lower.contains("tomorrow") {
        today + ChronoDuration::days(1)
    } else if let Some(day) = parse_weekday(&lower) {
        let delta = (day.num_days_from_monday() as i64
            - today.weekday().num_days_from_monday() as i64)
            .rem_euclid(7);
        let candidate = today + ChronoDuration::days(delta);
        if delta == 0 {
            let t = candidate.and_hms_opt(hour, minute, 0).unwrap();
            let dt = Local.from_local_datetime(&t).single();
            if dt.is_some_and(|d| d.timestamp_millis() > now_ms) {
                candidate
            } else {
                today + ChronoDuration::days(7)
            }
        } else {
            candidate
        }
    } else {
        today
    };
    let mut dt = Local
        .from_local_datetime(
            &date
                .and_hms_opt(hour, minute, 0)
                .unwrap_or_else(|| date.and_hms_opt(0, 0, 0).unwrap()),
        )
        .single();
    if !lower.contains("tomorrow")
        && parse_weekday(&lower).is_none()
        && dt.is_some_and(|d| d.timestamp_millis() <= now_ms)
    {
        date += ChronoDuration::days(1);
        dt = Local
            .from_local_datetime(
                &date
                    .and_hms_opt(hour, minute, 0)
                    .unwrap_or_else(|| date.and_hms_opt(0, 0, 0).unwrap()),
            )
            .single();
    }
    (
        dt.map(|d| d.timestamp_millis())
            .unwrap_or(now_ms.saturating_add(3_600_000)),
        repeat,
    )
}

fn due_text(c: &Commitment) -> String {
    let now = vikram_kernel::now_ms() as i64;
    if c.due_at > now.saturating_add(FAR_FUTURE_MS / 2) {
        return String::new();
    }
    Local
        .timestamp_millis_opt(c.due_at)
        .single()
        .map(|dt| {
            format!(
                "{} {:02}:{:02}",
                dt.format("%a %d %b"),
                dt.hour(),
                dt.minute()
            )
        })
        .unwrap_or_default()
}

async fn open_commitments(
    ctx: &ToolContext,
) -> Result<vikram_memory::KernelCommitmentStore, ToolError> {
    vikram_memory::KernelCommitmentStore::open(ctx.store.clone(), &ctx.session_id)
        .await
        .map_err(|e| ToolError::ExecutionFailed(format!("open commitments: {e}")))
}

fn parse_reminder_for_cron(cadence: &str, now_ms: u64) -> Result<String, String> {
    let raw = cadence.trim();
    let lower = raw.to_ascii_lowercase();
    if raw.split_whitespace().count() == 5 || lower.starts_with('@') || lower.starts_with("in ") {
        crate::cron::CronSchedule::parse_at(raw, now_ms).map(|_| raw.to_owned())?;
        return Ok(raw.to_owned());
    }
    let every_hours = lower
        .strip_prefix("every ")
        .and_then(|s| s.strip_suffix(" hours").or_else(|| s.strip_suffix(" hour")));
    if let Some(n) = every_hours.and_then(|s| s.trim().parse::<u64>().ok()) {
        return Ok(format!("@every {n}h"));
    }
    let every_mins = lower.strip_prefix("every ").and_then(|s| {
        s.strip_suffix(" minutes")
            .or_else(|| s.strip_suffix(" minute"))
    });
    if let Some(n) = every_mins.and_then(|s| s.trim().parse::<u64>().ok()) {
        return Ok(format!("@every {n}m"));
    }
    let (hour, minute) = parse_time_of_day(&lower).unwrap_or((9, 0));
    if lower.contains("weekday") || lower.contains("weekdays") {
        return Ok(format!("{minute} {hour} * * 1-5"));
    }
    if let Some(day) = parse_weekday(&lower) {
        let dow = match day {
            Weekday::Sun => 0,
            Weekday::Mon => 1,
            Weekday::Tue => 2,
            Weekday::Wed => 3,
            Weekday::Thu => 4,
            Weekday::Fri => 5,
            Weekday::Sat => 6,
        };
        return Ok(format!("{minute} {hour} * * {dow}"));
    }
    if lower.contains("daily") || lower.contains("every day") || lower.contains("everyday") {
        return Ok(format!("{minute} {hour} * * *"));
    }
    Err(format!(
        "unsupported cadence `{cadence}`: use a 5-field cron expression, @daily/@hourly/@weekly, @every <n>s|m|h, or `daily HH:MM`, `weekdays at HH:MM`, `every Friday at HH:MM`"
    ))
}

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

async fn publish_reminders_card(
    bus: &EventBus,
    session_id: &str,
    step_seq: u64,
    items: &[Commitment],
) {
    let steps: Vec<Value> = items
        .iter()
        .map(|item| {
            let when = due_text(item);
            let label = if when.is_empty() {
                item.text.clone()
            } else {
                format!("{} ({})", item.text, when)
            };
            json!({
                "title": label,
                "status": if item.state == CommitmentState::Done { "done" } else { "pending" }
            })
        })
        .collect();
    let reminders: Vec<Value> = items
        .iter()
        .map(|item| {
            json!({
                "id": item.id,
                "text": item.text,
                "done": item.state == CommitmentState::Done,
                "when": due_text(item),
            })
        })
        .collect();
    let payload = json!({ "steps": steps, "reminders": reminders }).to_string();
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
        "Save a reminder or commitment and show the updated list on the desktop companion overlay. `when` accepts `in 10 minutes`, `tomorrow 9 AM`, `3 PM`, `every weekday at 8`, `every Friday at 9`, or a weekday/time. Omit `when` for a commitment with no alert. Use when the user asks to be reminded or promises to do something later; skip for scheduled agent work (use schedule_job)."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "title": { "type": "string", "description": "What to remember or be reminded about" },
                "when": { "type": "string", "description": "Optional local time: 'in 10 minutes', 'tomorrow 9 AM', '3 PM', 'every weekday at 8'" }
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
        let now = vikram_kernel::now_ms() as i64;
        let (due_at, repeat) = parse_reminder_when(&when, now);
        let store = open_commitments(&ctx).await?;
        let id = format!("rem-{}", &Uuid::new_v4().to_string()[..8]);
        let commitment = Commitment {
            id: id.clone(),
            kind: if when.is_empty() {
                CommitmentKind::Commitment
            } else {
                CommitmentKind::Reminder
            },
            text: title.clone(),
            due_at,
            repeat,
            state: CommitmentState::Open,
        };
        store
            .add_commitment(&commitment)
            .await
            .map_err(|e| ToolError::ExecutionFailed(format!("save reminder: {e}")))?;
        let items = store.list_open().await;
        publish_reminders_card(&self.bus, &ctx.session_id, ctx.step_seq, &items).await;
        let when_note = if when.is_empty() {
            String::new()
        } else {
            format!(" (when: {when})")
        };
        Ok(ToolOutput::ok(format!(
            "Saved reminder `{title}` ({id}){when_note}."
        )))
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

        let store = open_commitments(&ctx).await?;
        let items = store.list_open().await;
        let Some(mut found) = items.into_iter().find(|item| {
            item.id.to_ascii_lowercase() == needle
                || item.text.to_ascii_lowercase().contains(&needle)
        }) else {
            return Ok(ToolOutput::ok(format!("No reminder matching `{needle}`.")));
        };
        let matched = found.text.clone();
        if delete {
            found.state = CommitmentState::Dropped;
        } else if done {
            found.state = CommitmentState::Done;
        } else {
            found.state = CommitmentState::Open;
        }
        store.update(found.clone()).await;
        let open = store.list_open().await;
        publish_reminders_card(&self.bus, &ctx.session_id, ctx.step_seq, &open).await;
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
        let store = open_commitments(&ctx).await?;
        let items = store.list_open().await;
        publish_reminders_card(&self.bus, &ctx.session_id, ctx.step_seq, &items).await;
        if items.is_empty() {
            return Ok(ToolOutput::ok("No reminders saved yet."));
        }
        let summary: Vec<String> = items
            .iter()
            .map(|i| {
                let when = due_text(i);
                if when.is_empty() {
                    format!("[ ] {}", i.text)
                } else {
                    format!("[ ] {} ({when})", i.text)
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

/// Loads a local image file and attaches it to the conversation so the model can see it.
pub struct SeePhotoTool;

#[async_trait]
impl Tool for SeePhotoTool {
    fn name(&self) -> &str {
        "see_photo"
    }

    fn description(&self) -> &str {
        "Open a local image file (PNG/JPEG/WebP/GIF) and attach it to the conversation so you can see and answer questions about it, not just its metadata."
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
        let images = crate::commands::load_image_attachments(std::slice::from_ref(&resolved))
            .map_err(|err| {
                ToolError::ExecutionFailed(format!("cannot attach `{}`: {err}", resolved.display()))
            })?;
        let ext = resolved
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("unknown");
        let bytes = std::fs::metadata(&resolved)
            .map(|m| m.len())
            .unwrap_or_default();
        Ok(ToolOutput::ok(format!(
            "Attached image `{}` ({} bytes, format={ext}); it is attached to this conversation.",
            resolved.display(),
            bytes
        ))
        .with_images(images))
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
        let store = open_commitments(&ctx).await?;
        let items = store.list_open().await;
        let Some(mut found) = items.into_iter().find(|item| {
            item.id.to_ascii_lowercase() == needle
                || item.text.to_ascii_lowercase().contains(&needle)
        }) else {
            return Ok(ToolOutput::ok(format!("No reminder matching `{needle}`.")));
        };
        let title = found.text.clone();
        let now = vikram_kernel::now_ms() as i64;
        let (due_at, repeat) = parse_reminder_when(&until, now);
        found.due_at = due_at;
        found.repeat = repeat;
        found.state = CommitmentState::Open;
        store.update(found).await;
        let open = store.list_open().await;
        publish_reminders_card(&self.bus, &ctx.session_id, ctx.step_seq, &open).await;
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
        let store = open_commitments(&ctx).await?;
        let items = store.list_open().await;
        if items.is_empty() {
            return Ok(ToolOutput::ok("No commitments or reminders saved."));
        }
        let lines: Vec<String> = items
            .iter()
            .map(|i| {
                let when = due_text(i);
                if when.is_empty() {
                    format!("{} {}", i.id, i.text)
                } else {
                    format!("{} {} ({when})", i.id, i.text)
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
        ToolEffectClass::Mutating
    }

    fn conflict_key(&self, _input: &Value) -> Option<String> {
        Some("companion_focus".to_owned())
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
        ToolEffectClass::Mutating
    }

    fn conflict_key(&self, _input: &Value) -> Option<String> {
        Some("companion_focus".to_owned())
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
        "Schedule recurring background agent work (e.g. 'every weekday at 8, summarize tech news'). This creates a real Cron job that runs an agent and reports back. `cadence` accepts a 5-field cron expression (UTC), @daily/@hourly/@weekly, @every <n>s|m|h, `daily HH:MM`, `weekdays at HH:MM`, or `every Friday at HH:MM`. Use for work the agent performs, not simple reminders (use remember_commitment)."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "name": { "type": "string", "description": "Short job name (default: first words of prompt)" },
                "prompt": { "type": "string", "description": "Self-contained instructions for each run" },
                "cadence": { "type": "string", "description": "Schedule: cron expression, @daily/@hourly/@weekly, @every 2h, daily 08:00, weekdays at 8" }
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

    async fn execute(&self, input: Value, ctx: ToolContext) -> Result<ToolOutput, ToolError> {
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
        let now = vikram_kernel::now_ms();
        let cron_expr =
            parse_reminder_for_cron(cadence, now).map_err(ToolError::InvalidArguments)?;
        let name = input
            .get("name")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| {
                prompt
                    .split_whitespace()
                    .take(5)
                    .collect::<Vec<_>>()
                    .join(" ")
            });
        let registry = crate::cron::CronRegistry::new(ctx.store.clone());
        let job = registry
            .create(name, cron_expr, prompt, None)
            .await
            .map_err(|e| ToolError::ExecutionFailed(format!("schedule job: {e}")))?;
        Ok(ToolOutput::ok(format!(
            "Scheduled {}: {} (every `{}`, next run at {})",
            job.id,
            job.prompt,
            job.schedule,
            job.next_run_ms
                .map(|ms| ms.to_string())
                .unwrap_or_else(|| "unknown".to_owned())
        )))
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

    async fn execute(&self, _input: Value, ctx: ToolContext) -> Result<ToolOutput, ToolError> {
        let registry = crate::cron::CronRegistry::new(ctx.store.clone());
        let jobs = registry
            .list()
            .await
            .map_err(|e| ToolError::ExecutionFailed(format!("list jobs: {e}")))?;
        if jobs.is_empty() {
            return Ok(ToolOutput::ok("No scheduled jobs."));
        }
        let lines: Vec<String> = jobs
            .into_iter()
            .map(|j| {
                let state = if j.enabled { "on" } else { "paused" };
                format!(
                    "{} [{state}] {} (schedule: `{}`, next: {})",
                    j.id,
                    j.prompt,
                    j.schedule,
                    j.next_run_ms
                        .map(|ms| ms.to_string())
                        .unwrap_or_else(|| "none".to_owned())
                )
            })
            .collect();
        Ok(ToolOutput::ok(lines.join("\n")))
    }
}

/// Explains Vikram Companion capabilities on demand (`about_vikram`).
pub struct AboutCompanionTool;

#[async_trait]
impl Tool for AboutCompanionTool {
    fn name(&self) -> &str {
        "about_vikram"
    }

    fn description(&self) -> &str {
        "Explain what the Vikram desktop companion can do (looks, voice, screen drawing, reminders, focus, scheduled jobs, background agents) and how to change its settings. Use first whenever the user asks about capabilities or settings; never invent features."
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
            "Vikram Companion runs the Roamies desktop UI over Vikram's gateway and agent runtime. Looks: classic (Roamie), jarvis, glayos, ultren, an anime/sarah/adrian/rita. Switch with `vikram companion --look <name>` or right-click the companion to cycle looks; Shift+right-click cycles size. Modes: --mode docked, cursor, notch, or both. Input: double-click the companion or Ctrl+Alt/Cmd+Alt+Space opens the ask bar; voice listens continuously with live conversation mode ('let's talk' … 'bye'). Screen: `computer.*` and `browser.*` tools capture/read/click/type, and `computer.guide` overlays rings/rects/callouts. Drawing: `draw` renders ink, charts, tables, flow diagrams, maps, 3D models and cards; `plan_steps` shows a live checklist. Memory: `memory.search` / `memory.note` (USER.md/MEMORY.md) / `memory.assert` / `memory.forget`. Reminders: `remember_commitment` (kernel-scheduled, with repeats and snooze), `update_commitment`, `list_commitments`, `show_list`. Jobs: `schedule_job` creates real cron jobs; `list_jobs` shows them. Focus: `start_focus` / `stop_focus`. Background work: `send_agent`, `agent_report`, `stop_agent`, or `subagent.spawn`. Settings live in `~/.vikram/config.json`; permissions use the 7 postures (`ask`, `accept edit`, `plan`, `auto`, `unattended`, `bypass`, `allow list`).",
        ))
    }
}

/// Spawns a real background subagent (`send_agent`) tracked in the Agent Home panel.
pub struct SendAgentTool {
    bus: EventBus,
    runner: Option<CompanionAgentRunner>,
}

impl SendAgentTool {
    pub fn new(bus: EventBus) -> Self {
        Self { bus, runner: None }
    }

    pub fn with_runner(
        mut self,
        provider: Arc<dyn Provider>,
        registry: Arc<ToolRegistry>,
        belief_store: SharedBeliefStore,
        sandbox_profile: SandboxProfile,
    ) -> Self {
        self.runner = Some(CompanionAgentRunner {
            provider,
            registry,
            belief_store,
            sandbox_profile,
        });
        self
    }
}

#[async_trait]
impl Tool for SendAgentTool {
    fn name(&self) -> &str {
        "send_agent"
    }

    fn description(&self) -> &str {
        "Start a real background subagent (own context, narrowed lease) for a self-contained task and show it in the Agent Home panel. Use for work that can run without blocking the chat or produces files/answers to report later; skip quick lookups or tasks that need this conversation's context (use subagent.spawn for a short inline subtask). Track with agent_report, stop with stop_agent."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "name": { "type": "string", "description": "Short agent label" },
                "task": { "type": "string", "description": "Self-contained instructions for the background agent" }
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
            .ok_or_else(|| ToolError::InvalidArguments("`task` is required".to_owned()))?
            .to_owned();
        let name = input
            .get("name")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("Agent")
            .to_owned();
        let Some(runner) = self.runner.clone() else {
            return Err(ToolError::ExecutionFailed(
                "background agent runner is not configured in this process; use subagent.spawn instead"
                    .to_owned(),
            ));
        };
        let id = format!("agent-{}", &Uuid::new_v4().to_string()[..8]);
        let cancel = CancellationToken::new();
        let cancel_watch = cancel.clone();
        COMPANION_AGENTS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(CompanionAgentEntry {
                id: id.clone(),
                name: name.clone(),
                task: task.clone(),
                status: "running".to_owned(),
                cancel: cancel.clone(),
            });
        publish_agent_activity(
            &self.bus,
            &ctx.session_id,
            &id,
            &name,
            ActivityState::Working,
            Some(task.clone()),
        )
        .await;
        let spawn = vikram_hive::SubagentSpawnTool::new(
            runner.provider,
            runner.registry,
            self.bus.clone(),
            runner.belief_store,
            runner.sandbox_profile,
        );
        let mut sub_ctx = ctx.clone();
        sub_ctx.session_id = format!("subagent-{id}");
        sub_ctx.step_seq = 0;
        sub_ctx.cancel = cancel;
        let bus = self.bus.clone();
        let session_id = ctx.session_id.clone();
        let id_task = id.clone();
        let name_task = name.clone();
        let task_text = task.clone();
        tokio::spawn(async move {
            let result = spawn
                .execute(
                    json!({
                        "name": name_task,
                        "objective": task_text
                    }),
                    sub_ctx,
                )
                .await;
            let (status, activity, note) = if cancel_watch.is_cancelled() {
                ("stopped", ActivityState::Cancelled, "Stopped".to_owned())
            } else {
                match result {
                    Ok(out) => ("done", ActivityState::Completed, out.text),
                    Err(err) => ("failed", ActivityState::Failed, err.to_string()),
                }
            };
            {
                let mut list = COMPANION_AGENTS.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(entry) = list.iter_mut().find(|a| a.id == id_task) {
                    entry.status = status.to_owned();
                }
            }
            publish_agent_activity(
                &bus,
                &session_id,
                &id_task,
                &name_task,
                activity,
                Some(note.chars().take(240).collect()),
            )
            .await;
        });
        Ok(ToolOutput::ok(format!(
            "Started background agent {id} ({name}): {task}"
        )))
    }
}

/// Stops a running background companion agent (`stop_agent`).
pub struct StopAgentTool {
    bus: EventBus,
}

impl StopAgentTool {
    pub fn new(bus: EventBus) -> Self {
        Self { bus }
    }
}

#[async_trait]
impl Tool for StopAgentTool {
    fn name(&self) -> &str {
        "stop_agent"
    }

    fn description(&self) -> &str {
        "Stop a running background companion agent by id (cancels its turn and marks it stopped)."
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
        let mut name: Option<String> = None;
        {
            let mut list = COMPANION_AGENTS.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = list.iter_mut().find(|a| a.id == id) {
                entry.cancel.cancel();
                entry.status = "stopped".to_owned();
                name = Some(entry.name.clone());
            }
        }
        let Some(name) = name else {
            return Ok(ToolOutput::ok(format!("No background agent `{id}`.")));
        };
        publish_agent_activity(
            &self.bus,
            &ctx.session_id,
            id,
            &name,
            ActivityState::Cancelled,
            Some("Stopped".to_owned()),
        )
        .await;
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
        "List background companion agents and their status (running, done, failed, stopped)."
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
        let list = COMPANION_AGENTS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .map(|a| format!("{} [{}] {}: {}", a.id, a.status, a.name, a.task))
            .collect::<Vec<_>>();
        if list.is_empty() {
            return Ok(ToolOutput::ok("No background companion agents recorded."));
        }
        Ok(ToolOutput::ok(list.join("\n")))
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
        let ev = rx.recv().await.expect("remember event");
        match ev.msg {
            EventMsg::ToolCallStarted { input_preview, .. } => {
                let raw = input_preview.expect("payload");
                assert!(raw.contains("reminders"));
                assert!(raw.contains("Send draft"));
            }
            other => panic!("unexpected event: {other:?}"),
        }

        let s0 = show
            .execute(json!({}), ctx.clone())
            .await
            .expect("show_list");
        assert!(s0.text.contains("Send draft"));
        let _ = rx.recv().await.expect("show event");

        let u1 = update
            .execute(json!({ "title": "Send draft", "done": true }), ctx.clone())
            .await
            .expect("update");
        assert!(u1.text.contains("done=true"));
        let _ = rx.recv().await.expect("update event");

        let list = ListCommitmentsTool
            .execute(json!({}), ctx)
            .await
            .expect("list");
        assert!(list.text.contains("No commitments or reminders saved."));
    }

    #[test]
    fn parses_relative_and_absolute_reminder_times() {
        let now = 1_700_000_000_000_i64;
        let (due, repeat) = parse_reminder_when("in 10 minutes", now);
        assert_eq!(due - now, 600_000);
        assert_eq!(repeat, RepeatRule::None);
        let (due2, repeat2) = parse_reminder_when("every weekday at 8", now);
        assert!(due2 > now);
        assert_eq!(repeat2, RepeatRule::Weekdays);
        let (due3, repeat3) = parse_reminder_when("tomorrow 9 AM", now);
        assert!(due3 > now);
        assert_eq!(repeat3, RepeatRule::None);
        let (due4, _) = parse_reminder_when("", now);
        assert!(due4 > now);
        let (due5, repeat5) = parse_reminder_when("every 2 hours", now);
        assert_eq!(due5 - now, 2 * 3_600_000);
        assert_eq!(repeat5, RepeatRule::EveryHours(2));
    }

    #[tokio::test]
    async fn see_photo_attaches_image_bytes_for_the_model() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let (_, ctx) = test_env().await;
        let path = dir.path().join("photo.png");
        let raw = b"\x89PNG\r\n\x1a\nfake-image-bytes";
        std::fs::write(&path, raw).expect("write png");

        let out = SeePhotoTool
            .execute(json!({ "path": path.to_string_lossy() }), ctx)
            .await
            .expect("see_photo succeeds");
        assert!(out.text.contains("Attached image"));
        assert_eq!(out.images.len(), 1);
        assert_eq!(out.images[0].media_type, "image/png");
        assert_eq!(out.images[0].label.as_deref(), Some("photo.png"));
        use base64::Engine as _;
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(&out.images[0].data_base64)
            .expect("valid base64");
        assert_eq!(decoded.as_slice(), raw);
    }

    #[tokio::test]
    async fn see_photo_rejects_unsupported_format() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let (_, ctx) = test_env().await;
        let path = dir.path().join("notes.txt");
        std::fs::write(&path, b"hello").expect("write file");

        let err = SeePhotoTool
            .execute(json!({ "path": path.to_string_lossy() }), ctx)
            .await
            .expect_err("unsupported format rejected");
        assert!(err.to_string().contains("unsupported image format"));
    }

    #[test]
    fn translates_human_cadence_to_cron() {
        let now = 1_700_000_000_000_u64;
        assert_eq!(
            parse_reminder_for_cron("daily 08:30", now).unwrap(),
            "30 8 * * *"
        );
        assert_eq!(
            parse_reminder_for_cron("weekdays at 8", now).unwrap(),
            "0 8 * * 1-5"
        );
        assert_eq!(
            parse_reminder_for_cron("every Friday at 9", now).unwrap(),
            "0 9 * * 5"
        );
        assert_eq!(
            parse_reminder_for_cron("every 2 hours", now).unwrap(),
            "@every 2h"
        );
        assert!(parse_reminder_for_cron("whenever", now).is_err());
    }
}
