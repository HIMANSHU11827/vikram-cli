//! Durable SQLite-backed Cron & Heartbeat scheduler + agent tools (`cron.*`).

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::{Notify, mpsc};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use vikram_kernel::{BlackboardTuple, DeliveryMode, KernelStore, Op, Submission, now_ms};
use vikram_loop::{Tool, ToolContext, ToolEffectClass, ToolError, ToolOutput};

use crate::runtime::{OsError, Result};

const CRON_JOBS_SPACE: &str = "cron_jobs";
const CRON_JOB_KIND: &str = "cron_job";
const CRON_RUNS_SPACE: &str = "cron_runs";
const CRON_RUN_KIND: &str = "cron_run";
const NEVER_EXPIRES_MS: u64 = i64::MAX as u64;
const MIN_INTERVAL_SECS: u64 = 10;
const MAX_SCHEDULER_SLEEP: Duration = Duration::from_secs(15);

/// Parsed UTC cron / interval / one-shot schedule expression.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CronSchedule {
    /// Standard 5-field UTC cron (`min hour dom mon dow`).
    CronExpr {
        minutes: [bool; 60],
        hours: [bool; 24],
        dom: [bool; 32],
        mon: [bool; 13],
        dow: [bool; 7],
        dom_any: bool,
        dow_any: bool,
    },
    /// Fixed interval in seconds (`@every <N>s|m|h`).
    IntervalSecs(u64),
    /// One-shot timestamp in Unix epoch milliseconds (`in <N>s|m|h` or `@once <ms>`).
    OnceAtMs(u64),
}

impl CronSchedule {
    /// Parses a cron expression (`*/5 * * * *`), `@hourly`, `@daily`, `@weekly`,
    /// `@every <N>s|m|h`, `in <N>s|m|h`, or `@once <epoch_ms>` using current time `now` for relative `in`.
    pub fn parse_at(expr: &str, now_epoch_ms: u64) -> std::result::Result<Self, String> {
        let trimmed = expr.trim();
        if trimmed.is_empty() {
            return Err("schedule expression cannot be empty".to_owned());
        }
        let lower = trimmed.to_ascii_lowercase();
        match lower.as_str() {
            "@hourly" => return Self::parse_at("0 * * * *", now_epoch_ms),
            "@daily" | "@midnight" => return Self::parse_at("0 0 * * *", now_epoch_ms),
            "@weekly" => return Self::parse_at("0 0 * * 0", now_epoch_ms),
            "@heartbeat" => return Ok(Self::IntervalSecs(300)),
            _ => {}
        }

        if let Some(rest) = lower.strip_prefix("@every ") {
            let secs = parse_duration_secs(rest.trim())?;
            if secs < MIN_INTERVAL_SECS {
                return Err(format!(
                    "@every interval must be at least {MIN_INTERVAL_SECS}s (got {secs}s)"
                ));
            }
            return Ok(Self::IntervalSecs(secs));
        }

        if let Some(rest) = lower.strip_prefix("in ") {
            let secs = parse_duration_secs(rest.trim())?;
            if secs == 0 {
                return Err("`in` duration must be positive".to_owned());
            }
            return Ok(Self::OnceAtMs(
                now_epoch_ms.saturating_add(secs.saturating_mul(1000)),
            ));
        }

        if let Some(rest) = lower.strip_prefix("@once ") {
            let ts: u64 = rest
                .trim()
                .parse()
                .map_err(|_| format!("invalid @once epoch ms `{rest}`"))?;
            return Ok(Self::OnceAtMs(ts));
        }

        let fields: Vec<&str> = trimmed.split_whitespace().collect();
        if fields.len() != 5 {
            return Err(format!(
                "expected 5-field cron expression or @every/@daily/@hourly/in <dur>, got `{trimmed}`"
            ));
        }

        let (minutes, _) = parse_cron_field::<60>(fields[0], 0, 59, false)?;
        let (hours, _) = parse_cron_field::<24>(fields[1], 0, 23, false)?;
        let (dom, dom_any) = parse_cron_field::<32>(fields[2], 1, 31, false)?;
        let (mon, _) = parse_cron_field::<13>(fields[3], 1, 12, false)?;
        let (dow, dow_any) = parse_cron_field::<7>(fields[4], 0, 7, true)?;

        Ok(Self::CronExpr {
            minutes,
            hours,
            dom,
            mon,
            dow,
            dom_any,
            dow_any,
        })
    }

    pub fn is_one_shot(&self) -> bool {
        matches!(self, Self::OnceAtMs(_))
    }

    /// Computes the next firing timestamp strictly after `after_ms` (UTC).
    pub fn next_fire_ms(&self, after_ms: u64) -> Option<u64> {
        match *self {
            Self::IntervalSecs(secs) => Some(after_ms.saturating_add(secs.saturating_mul(1000))),
            Self::OnceAtMs(ts) => (ts > after_ms).then_some(ts),
            Self::CronExpr {
                minutes,
                hours,
                dom,
                mon,
                dow,
                dom_any,
                dow_any,
            } => {
                let mut cur_min = (after_ms / 60_000) + 1;
                let max_days = 366 * 4;
                let mut checked_days = 0;

                while checked_days < max_days {
                    let day_idx = (cur_min / 1440) as i64;
                    let min_in_day = (cur_min % 1440) as usize;
                    let (_year, month, day) = civil_from_days(day_idx);
                    let weekday = ((day_idx.rem_euclid(7) + 4) % 7) as usize;

                    let month_ok = mon.get(month as usize).copied().unwrap_or(false);
                    let dom_ok = dom.get(day as usize).copied().unwrap_or(false);
                    let dow_ok = dow.get(weekday).copied().unwrap_or(false);
                    let day_ok = if !dom_any && !dow_any {
                        dom_ok || dow_ok
                    } else if !dom_any {
                        dom_ok
                    } else if !dow_any {
                        dow_ok
                    } else {
                        true
                    };

                    if month_ok && day_ok {
                        let start_h = min_in_day / 60;
                        let start_m = min_in_day % 60;
                        for (h, &hour_ok) in hours.iter().enumerate().skip(start_h) {
                            if !hour_ok {
                                continue;
                            }
                            let m_from = if h == start_h { start_m } else { 0 };
                            for (m, &minute_ok) in minutes.iter().enumerate().skip(m_from) {
                                if minute_ok {
                                    let fire_min =
                                        (day_idx as u64) * 1440 + (h as u64) * 60 + m as u64;
                                    return Some(fire_min * 60_000);
                                }
                            }
                        }
                    }

                    // Advance to 00:00 UTC of the next day.
                    cur_min = ((day_idx + 1) as u64) * 1440;
                    checked_days += 1;
                }
                None
            }
        }
    }
}

fn parse_duration_secs(raw: &str) -> std::result::Result<u64, String> {
    if raw.is_empty() {
        return Err("empty duration".to_owned());
    }
    let (num_part, mult) = if let Some(n) = raw.strip_suffix('s') {
        (n, 1u64)
    } else if let Some(n) = raw.strip_suffix('m') {
        (n, 60u64)
    } else if let Some(n) = raw.strip_suffix('h') {
        (n, 3600u64)
    } else if let Some(n) = raw.strip_suffix('d') {
        (n, 86400u64)
    } else {
        (raw, 1u64)
    };
    let val: u64 = num_part
        .trim()
        .parse()
        .map_err(|_| format!("invalid duration `{raw}` (use e.g. `30s`, `5m`, `1h`)"))?;
    val.checked_mul(mult)
        .ok_or_else(|| format!("duration `{raw}` overflow"))
}

fn parse_cron_field<const N: usize>(
    field: &str,
    min_val: usize,
    max_val: usize,
    wrap_sunday: bool,
) -> std::result::Result<([bool; N], bool), String> {
    let mut table = [false; N];
    let trimmed = field.trim();
    if trimmed == "*" {
        for v in min_val..=max_val {
            let idx = if wrap_sunday && v == 7 { 0 } else { v };
            if idx < N {
                table[idx] = true;
            }
        }
        return Ok((table, true));
    }

    for part in trimmed.split(',') {
        let (range_part, step) = if let Some((left, step_str)) = part.split_once('/') {
            let step: usize = step_str
                .parse()
                .map_err(|_| format!("invalid cron step `{part}`"))?;
            if step == 0 {
                return Err(format!("cron step cannot be 0 in `{part}`"));
            }
            (left, step)
        } else {
            (part, 1)
        };

        let (start, end) = if range_part == "*" {
            (min_val, max_val)
        } else if let Some((a, b)) = range_part.split_once('-') {
            let start: usize = a.parse().map_err(|_| format!("invalid cron value `{a}`"))?;
            let end: usize = b.parse().map_err(|_| format!("invalid cron value `{b}`"))?;
            (start, end)
        } else {
            let single: usize = range_part
                .parse()
                .map_err(|_| format!("invalid cron value `{range_part}`"))?;
            (single, single)
        };

        if start < min_val || end > max_val || start > end {
            return Err(format!(
                "cron value out of range {min_val}..={max_val} in `{part}`"
            ));
        }

        let mut v = start;
        while v <= end {
            let idx = if wrap_sunday && v == 7 { 0 } else { v };
            if idx < N {
                table[idx] = true;
            }
            v += step;
        }
    }

    Ok((table, false))
}

/// Howard Hinnant civil calendar conversion from Unix epoch days (0 = 1970-01-01).
fn civil_from_days(days_since_unix: i64) -> (i64, u32, u32) {
    let z = days_since_unix + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(m <= 2);
    (year, m as u32, d as u32)
}

/// Persisted durable scheduled job definition.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CronJob {
    pub id: String,
    pub name: String,
    pub schedule: String,
    pub prompt: String,
    #[serde(default)]
    pub bot_name: Option<String>,
    pub enabled: bool,
    pub one_shot: bool,
    pub created_ms: u64,
    pub last_run_ms: Option<u64>,
    pub next_run_ms: Option<u64>,
    pub run_count: u64,
    #[serde(default)]
    pub deleted: bool,
}

/// Persisted execution history record for a cron/heartbeat trigger.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CronRunRecord {
    pub run_id: String,
    pub job_id: String,
    pub session_id: String,
    pub triggered_ms: u64,
    pub status: String,
}

/// SQLite-backed durable registry for cron and heartbeat jobs.
#[derive(Clone)]
pub struct CronRegistry {
    store: KernelStore,
}

impl CronRegistry {
    pub fn new(store: KernelStore) -> Self {
        Self { store }
    }

    pub fn store(&self) -> &KernelStore {
        &self.store
    }

    /// Creates and persists a new scheduled job.
    pub async fn create(
        &self,
        name: impl Into<String>,
        schedule_expr: impl Into<String>,
        prompt: impl Into<String>,
        bot_name: Option<String>,
    ) -> Result<CronJob> {
        let now = now_ms();
        let name = name.into().trim().to_owned();
        let schedule = schedule_expr.into().trim().to_owned();
        let prompt = prompt.into().trim().to_owned();
        if name.is_empty() || prompt.is_empty() {
            return Err(OsError::Config(
                "cron job `name` and `prompt` must be non-empty".to_owned(),
            ));
        }

        let parsed = CronSchedule::parse_at(&schedule, now).map_err(OsError::Config)?;
        let next_run_ms = parsed.next_fire_ms(now);
        let id = format!("cron-{}", &Uuid::new_v4().to_string()[..8]);
        let job = CronJob {
            id,
            name,
            schedule,
            prompt,
            bot_name: bot_name
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty()),
            enabled: true,
            one_shot: parsed.is_one_shot(),
            created_ms: now,
            last_run_ms: None,
            next_run_ms,
            run_count: 0,
            deleted: false,
        };
        self.save(&job).await?;
        Ok(job)
    }

    /// Persists an updated [`CronJob`] into tuple space `"cron_jobs"`.
    pub async fn save(&self, job: &CronJob) -> Result<()> {
        let tuple = BlackboardTuple {
            id: format!("cron:{}", job.id),
            space: CRON_JOBS_SPACE.to_owned(),
            kind: CRON_JOB_KIND.to_owned(),
            payload: serde_json::to_value(job)?,
            owner: job.name.clone(),
            expires_ms: NEVER_EXPIRES_MS,
            created_ms: job.created_ms,
        };
        self.store.put_tuple(tuple).await?;
        Ok(())
    }

    /// Lists all active (non-deleted) cron jobs sorted by `created_ms`.
    pub async fn list(&self) -> Result<Vec<CronJob>> {
        let tuples = self
            .store
            .query_tuples(CRON_JOBS_SPACE, Some(CRON_JOB_KIND), now_ms())
            .await?;
        let mut jobs: Vec<CronJob> = tuples
            .into_iter()
            .filter_map(|t| serde_json::from_value::<CronJob>(t.payload).ok())
            .filter(|j| !j.deleted)
            .collect();
        jobs.sort_by_key(|j| (j.created_ms, j.id.clone()));
        Ok(jobs)
    }

    /// Finds a job by `id` or exact `name`.
    pub async fn find(&self, id_or_name: &str) -> Result<Option<CronJob>> {
        let target = id_or_name.trim();
        Ok(self
            .list()
            .await?
            .into_iter()
            .find(|j| j.id == target || j.name == target))
    }

    /// Soft-deletes a job by `id` or exact `name`; returns `true` if found.
    pub async fn delete(&self, id_or_name: &str) -> Result<bool> {
        let Some(mut job) = self.find(id_or_name).await? else {
            return Ok(false);
        };
        job.deleted = true;
        job.enabled = false;
        job.next_run_ms = None;
        self.save(&job).await?;
        Ok(true)
    }

    /// Enables or disables a job by `id` or exact `name`.
    pub async fn set_enabled(&self, id_or_name: &str, enabled: bool) -> Result<Option<CronJob>> {
        let Some(mut job) = self.find(id_or_name).await? else {
            return Ok(None);
        };
        let now = now_ms();
        job.enabled = enabled;
        job.next_run_ms = if enabled {
            CronSchedule::parse_at(&job.schedule, now)
                .ok()
                .and_then(|s| s.next_fire_ms(now))
        } else {
            None
        };
        self.save(&job).await?;
        Ok(Some(job))
    }

    /// Updates schedule, prompt, enabled state, or target bot of an existing job.
    pub async fn update(
        &self,
        id_or_name: &str,
        schedule: Option<&str>,
        prompt: Option<&str>,
        enabled: Option<bool>,
        bot_name: Option<Option<&str>>,
    ) -> Result<Option<CronJob>> {
        let Some(mut job) = self.find(id_or_name).await? else {
            return Ok(None);
        };
        let now = now_ms();
        if let Some(schedule) = schedule {
            let trimmed = schedule.trim();
            if trimmed.is_empty() {
                return Err(OsError::Config(
                    "cron job `schedule` must be non-empty".to_owned(),
                ));
            }
            let parsed = CronSchedule::parse_at(trimmed, now).map_err(OsError::Config)?;
            job.schedule = trimmed.to_owned();
            job.one_shot = parsed.is_one_shot();
        }
        if let Some(prompt) = prompt {
            let trimmed = prompt.trim();
            if trimmed.is_empty() {
                return Err(OsError::Config(
                    "cron job `prompt` must be non-empty".to_owned(),
                ));
            }
            job.prompt = trimmed.to_owned();
        }
        if let Some(enabled) = enabled {
            job.enabled = enabled;
        }
        if let Some(bot) = bot_name {
            job.bot_name = bot
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned);
        }
        job.next_run_ms = if job.enabled {
            CronSchedule::parse_at(&job.schedule, now)
                .map_err(OsError::Config)?
                .next_fire_ms(now)
        } else {
            None
        };
        self.save(&job).await?;
        Ok(Some(job))
    }

    /// Records a single execution entry in `"cron_runs"`.
    pub async fn record_run(&self, record: &CronRunRecord) -> Result<()> {
        let tuple = BlackboardTuple {
            id: format!("cron-run:{}", record.run_id),
            space: CRON_RUNS_SPACE.to_owned(),
            kind: CRON_RUN_KIND.to_owned(),
            payload: serde_json::to_value(record)?,
            owner: record.job_id.clone(),
            expires_ms: NEVER_EXPIRES_MS,
            created_ms: record.triggered_ms,
        };
        self.store.put_tuple(tuple).await?;
        Ok(())
    }

    /// Lists recorded run entries sorted newest-first.
    pub async fn list_runs(&self, job_id: Option<&str>) -> Result<Vec<CronRunRecord>> {
        let tuples = self
            .store
            .query_tuples(CRON_RUNS_SPACE, Some(CRON_RUN_KIND), now_ms())
            .await?;
        let mut runs: Vec<CronRunRecord> = tuples
            .into_iter()
            .filter_map(|t| serde_json::from_value::<CronRunRecord>(t.payload).ok())
            .filter(|r| job_id.is_none_or(|id| r.job_id == id))
            .collect();
        runs.sort_by_key(|a| std::cmp::Reverse(a.triggered_ms));
        Ok(runs)
    }
}

/// Triggers a single [`CronJob`] by submitting `Op::UserPrompt` into `submit_tx`
/// and updating durable `last_run_ms` / `next_run_ms` / `run_count` + `CronRunRecord`.
pub async fn dispatch_job(
    registry: &CronRegistry,
    submit_tx: &mpsc::Sender<Submission>,
    job: &mut CronJob,
    now_epoch_ms: u64,
) -> Result<CronRunRecord> {
    let run_id = format!("run-{}", &Uuid::new_v4().to_string()[..8]);
    let session_id = format!("cron-{}-{}", job.id, now_epoch_ms);
    let prompt_text = match &job.bot_name {
        Some(bot) => format!(
            "[Scheduled Job: {} | Target Bot: {bot}]\n\n{}",
            job.name, job.prompt
        ),
        None => format!("[Scheduled Job: {}]\n\n{}", job.name, job.prompt),
    };

    let sub = Submission {
        id: format!("cron-sub-{run_id}"),
        session_id: session_id.clone(),
        epoch: 0,
        lease: None,
        op: Op::UserPrompt {
            text: prompt_text,
            delivery: DeliveryMode::Queue,
        },
    };

    let status = if submit_tx.send(sub).await.is_ok() {
        "dispatched"
    } else {
        "channel_closed"
    };

    job.last_run_ms = Some(now_epoch_ms);
    job.run_count = job.run_count.saturating_add(1);
    if job.one_shot {
        job.enabled = false;
        job.next_run_ms = None;
    } else {
        job.next_run_ms = CronSchedule::parse_at(&job.schedule, now_epoch_ms)
            .ok()
            .and_then(|s| s.next_fire_ms(now_epoch_ms));
    }
    registry.save(job).await?;

    let record = CronRunRecord {
        run_id,
        job_id: job.id.clone(),
        session_id,
        triggered_ms: now_epoch_ms,
        status: status.to_owned(),
    };
    registry.record_run(&record).await?;
    Ok(record)
}

/// Spawns the event-driven Tokio Cron & Heartbeat background scheduler.
pub fn spawn_scheduler(
    registry: CronRegistry,
    submit_tx: mpsc::Sender<Submission>,
    notify: Arc<Notify>,
    cancel: CancellationToken,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            if cancel.is_cancelled() {
                break;
            }

            let now = now_ms();
            let mut next_wake = MAX_SCHEDULER_SLEEP;
            if let Ok(jobs) = registry.list().await {
                let mut earliest: Option<u64> = None;
                for mut job in jobs {
                    if !job.enabled {
                        continue;
                    }
                    let Some(due) = job.next_run_ms else {
                        continue;
                    };
                    if due <= now {
                        let _ = dispatch_job(&registry, &submit_tx, &mut job, now).await;
                        if let Some(next_due) = job.next_run_ms {
                            earliest = Some(earliest.map_or(next_due, |e| e.min(next_due)));
                        }
                    } else {
                        earliest = Some(earliest.map_or(due, |e| e.min(due)));
                    }
                }
                if let Some(due_ms) = earliest {
                    let wait_ms = due_ms.saturating_sub(now_ms()).max(50);
                    next_wake = Duration::from_millis(wait_ms).min(MAX_SCHEDULER_SLEEP);
                }
            }

            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = notify.notified() => {}
                _ = tokio::time::sleep(next_wake) => {}
            }
        }
    })
}

/// Agent tool creating a durable cron or one-shot scheduled job (`cron.create`).
pub struct CronCreateTool {
    pub registry: CronRegistry,
    pub notify: Arc<Notify>,
}

#[async_trait]
impl Tool for CronCreateTool {
    fn name(&self) -> &str {
        "cron.create"
    }

    fn description(&self) -> &str {
        "Schedule a recurring cron/interval/heartbeat or one-shot (`in 5m`) autonomous job persisted in SQLite. Use for work that should happen again later (deploy polling, PR babysitting, daily reports, reminders) or a single delayed action; check cron.list first to avoid duplicates. Skip for work you can finish in this turn."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "name": { "type": "string", "description": "Short unique name for the job" },
                "schedule": { "type": "string", "description": "5-field UTC cron (`*/15 * * * *`), `@hourly`, `@daily`, `@every 5m`, or `in 10m`" },
                "prompt": { "type": "string", "description": "Prompt delivered when the schedule fires" },
                "bot_name": { "type": "string", "description": "Optional permanent bot to target" }
            },
            "required": ["name", "schedule", "prompt"]
        })
    }

    fn effect_class(&self, _input: &Value) -> ToolEffectClass {
        ToolEffectClass::Mutating
    }

    fn conflict_key(&self, _input: &Value) -> Option<String> {
        Some("cron_registry".to_owned())
    }

    async fn execute(
        &self,
        input: Value,
        ctx: ToolContext,
    ) -> std::result::Result<ToolOutput, ToolError> {
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        let name = input
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| ToolError::InvalidArguments("missing `name`".to_owned()))?;
        let schedule = input
            .get("schedule")
            .and_then(Value::as_str)
            .ok_or_else(|| ToolError::InvalidArguments("missing `schedule`".to_owned()))?;
        let prompt = input
            .get("prompt")
            .and_then(Value::as_str)
            .ok_or_else(|| ToolError::InvalidArguments("missing `prompt`".to_owned()))?;
        let bot_name = input
            .get("bot_name")
            .and_then(Value::as_str)
            .map(str::to_owned);

        let job = self
            .registry
            .create(name, schedule, prompt, bot_name)
            .await
            .map_err(|e| ToolError::InvalidArguments(e.to_string()))?;
        self.notify.notify_one();
        Ok(ToolOutput::ok(
            serde_json::to_string_pretty(&job).unwrap_or_else(|_| job.id.clone()),
        ))
    }
}

/// Agent tool editing an existing scheduled cron job (`cron.update`).
pub struct CronUpdateTool {
    pub registry: CronRegistry,
    pub notify: Arc<Notify>,
}

#[async_trait]
impl Tool for CronUpdateTool {
    fn name(&self) -> &str {
        "cron.update"
    }

    fn description(&self) -> &str {
        "Edit an existing scheduled cron job in place: change its schedule, prompt, enabled state, or target bot. Use when a job already exists and needs rescheduling, rewording, pausing, or retargeting; check cron.list first so you update the existing job instead of creating a duplicate. Skip for creating a new schedule (cron.create), deleting a job (cron.delete), or work you can finish in this turn."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "id": { "type": "string", "description": "Cron job id or exact name" },
                "schedule": { "type": "string", "description": "New schedule: 5-field UTC cron (`*/15 * * * *`), `@hourly`, `@daily`, `@every 5m`, or `in 10m`" },
                "prompt": { "type": "string", "description": "New prompt delivered when the schedule fires" },
                "enabled": { "type": "boolean", "description": "Enable or disable the job" },
                "bot_name": { "type": ["string", "null"], "description": "New permanent target bot; null or empty clears it" }
            },
            "required": ["id"]
        })
    }

    fn effect_class(&self, _input: &Value) -> ToolEffectClass {
        ToolEffectClass::Mutating
    }

    fn conflict_key(&self, _input: &Value) -> Option<String> {
        Some("cron_registry".to_owned())
    }

    async fn execute(
        &self,
        input: Value,
        ctx: ToolContext,
    ) -> std::result::Result<ToolOutput, ToolError> {
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        let id = input
            .get("id")
            .or_else(|| input.get("name"))
            .and_then(Value::as_str)
            .ok_or_else(|| ToolError::InvalidArguments("missing `id`".to_owned()))?;
        let schedule = optional_cron_str(&input, "schedule")?;
        let prompt = optional_cron_str(&input, "prompt")?;
        let enabled = match input.get("enabled") {
            None | Some(Value::Null) => None,
            Some(Value::Bool(value)) => Some(*value),
            Some(_) => {
                return Err(ToolError::InvalidArguments(
                    "field `enabled` must be a boolean".to_owned(),
                ));
            }
        };
        let bot_name = match input.get("bot_name") {
            None => None,
            Some(Value::Null) => Some(None),
            Some(Value::String(value)) => Some(Some(value.as_str())),
            Some(_) => {
                return Err(ToolError::InvalidArguments(
                    "field `bot_name` must be a string or null".to_owned(),
                ));
            }
        };
        if schedule.is_none() && prompt.is_none() && enabled.is_none() && bot_name.is_none() {
            return Err(ToolError::InvalidArguments(
                "at least one of `schedule`, `prompt`, `enabled`, or `bot_name` must be provided"
                    .to_owned(),
            ));
        }

        let updated = self
            .registry
            .update(id, schedule, prompt, enabled, bot_name)
            .await
            .map_err(|e| match e {
                OsError::Config(msg) => ToolError::InvalidArguments(msg),
                other => ToolError::ExecutionFailed(other.to_string()),
            })?
            .ok_or_else(|| ToolError::ExecutionFailed(format!("cron job `{id}` not found")))?;
        self.notify.notify_one();
        Ok(ToolOutput::ok(
            serde_json::to_string_pretty(&updated).unwrap_or_else(|_| updated.id.clone()),
        ))
    }
}

fn optional_cron_str<'a>(
    input: &'a Value,
    field: &str,
) -> std::result::Result<Option<&'a str>, ToolError> {
    match input.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.as_str())),
        Some(_) => Err(ToolError::InvalidArguments(format!(
            "field `{field}` must be a string"
        ))),
    }
}

/// Agent tool listing all durable scheduled jobs (`cron.list`).
pub struct CronListTool {
    pub registry: CronRegistry,
}

#[async_trait]
impl Tool for CronListTool {
    fn name(&self) -> &str {
        "cron.list"
    }

    fn description(&self) -> &str {
        "List all persisted cron, heartbeat, and one-shot scheduled jobs. Use before creating a schedule to check for duplicates or an existing job to toggle, run, or delete."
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

    async fn execute(
        &self,
        _input: Value,
        ctx: ToolContext,
    ) -> std::result::Result<ToolOutput, ToolError> {
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        let jobs = self
            .registry
            .list()
            .await
            .map_err(|e| ToolError::ExecutionFailed(e.to_string()))?;
        Ok(ToolOutput::ok(
            serde_json::to_string_pretty(&jobs).unwrap_or_else(|_| "[]".to_owned()),
        ))
    }
}

/// Agent tool deleting a scheduled job by id or name (`cron.delete`).
pub struct CronDeleteTool {
    pub registry: CronRegistry,
    pub notify: Arc<Notify>,
}

#[async_trait]
impl Tool for CronDeleteTool {
    fn name(&self) -> &str {
        "cron.delete"
    }

    fn description(&self) -> &str {
        "Delete a scheduled cron job by id or name. Use when the recurring need has ended or the job is a stale duplicate; prefer cron.toggle to pause temporarily."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "id": { "type": "string", "description": "Cron job id or exact name" }
            },
            "required": ["id"]
        })
    }

    fn effect_class(&self, _input: &Value) -> ToolEffectClass {
        ToolEffectClass::Mutating
    }

    fn conflict_key(&self, _input: &Value) -> Option<String> {
        Some("cron_registry".to_owned())
    }

    async fn execute(
        &self,
        input: Value,
        ctx: ToolContext,
    ) -> std::result::Result<ToolOutput, ToolError> {
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        let id = input
            .get("id")
            .or_else(|| input.get("name"))
            .and_then(Value::as_str)
            .ok_or_else(|| ToolError::InvalidArguments("missing `id`".to_owned()))?;
        let deleted = self
            .registry
            .delete(id)
            .await
            .map_err(|e| ToolError::ExecutionFailed(e.to_string()))?;
        self.notify.notify_one();
        Ok(ToolOutput::ok(
            json!({ "id": id, "deleted": deleted }).to_string(),
        ))
    }
}

/// Agent tool enabling or disabling a scheduled job (`cron.toggle`).
pub struct CronToggleTool {
    pub registry: CronRegistry,
    pub notify: Arc<Notify>,
}

#[async_trait]
impl Tool for CronToggleTool {
    fn name(&self) -> &str {
        "cron.toggle"
    }

    fn description(&self) -> &str {
        "Enable or disable a scheduled cron job by id or name. Use to pause a job without deleting it, or resume a previously paused job."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "id": { "type": "string", "description": "Cron job id or exact name" },
                "enabled": { "type": "boolean", "description": "Target enabled state" }
            },
            "required": ["id", "enabled"]
        })
    }

    fn effect_class(&self, _input: &Value) -> ToolEffectClass {
        ToolEffectClass::Mutating
    }

    fn conflict_key(&self, _input: &Value) -> Option<String> {
        Some("cron_registry".to_owned())
    }

    async fn execute(
        &self,
        input: Value,
        ctx: ToolContext,
    ) -> std::result::Result<ToolOutput, ToolError> {
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        let id = input
            .get("id")
            .or_else(|| input.get("name"))
            .and_then(Value::as_str)
            .ok_or_else(|| ToolError::InvalidArguments("missing `id`".to_owned()))?;
        let enabled = input
            .get("enabled")
            .and_then(Value::as_bool)
            .ok_or_else(|| ToolError::InvalidArguments("missing boolean `enabled`".to_owned()))?;

        let updated = self
            .registry
            .set_enabled(id, enabled)
            .await
            .map_err(|e| ToolError::ExecutionFailed(e.to_string()))?
            .ok_or_else(|| ToolError::ExecutionFailed(format!("cron job `{id}` not found")))?;
        self.notify.notify_one();
        Ok(ToolOutput::ok(
            serde_json::to_string_pretty(&updated).unwrap_or_else(|_| updated.id.clone()),
        ))
    }
}

/// Agent tool immediately triggering a scheduled job (`cron.run_now`).
pub struct CronRunNowTool {
    pub registry: CronRegistry,
    pub submit_tx: mpsc::Sender<Submission>,
    pub notify: Arc<Notify>,
}

#[async_trait]
impl Tool for CronRunNowTool {
    fn name(&self) -> &str {
        "cron.run_now"
    }

    fn description(&self) -> &str {
        "Immediately dispatch a scheduled cron job on an autonomous session. Use to test a job or trigger it early; for a one-off task do it inline instead of creating a schedule."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "id": { "type": "string", "description": "Cron job id or exact name" }
            },
            "required": ["id"]
        })
    }

    fn effect_class(&self, _input: &Value) -> ToolEffectClass {
        ToolEffectClass::Mutating
    }

    fn conflict_key(&self, _input: &Value) -> Option<String> {
        Some("cron_registry".to_owned())
    }

    async fn execute(
        &self,
        input: Value,
        ctx: ToolContext,
    ) -> std::result::Result<ToolOutput, ToolError> {
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        let id = input
            .get("id")
            .or_else(|| input.get("name"))
            .and_then(Value::as_str)
            .ok_or_else(|| ToolError::InvalidArguments("missing `id`".to_owned()))?;
        let mut job = self
            .registry
            .find(id)
            .await
            .map_err(|e| ToolError::ExecutionFailed(e.to_string()))?
            .ok_or_else(|| ToolError::ExecutionFailed(format!("cron job `{id}` not found")))?;

        let record = dispatch_job(&self.registry, &self.submit_tx, &mut job, now_ms())
            .await
            .map_err(|e| ToolError::ExecutionFailed(e.to_string()))?;
        self.notify.notify_one();
        Ok(ToolOutput::ok(
            serde_json::to_string_pretty(&record).unwrap_or_else(|_| record.run_id.clone()),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn cron_schedule_parses_standard_and_shorthand_expressions_and_computes_next_fire() {
        let base_ms = 1_700_000_010_000u64; // 2023-11-14T22:13:30Z

        let every_5 = CronSchedule::parse_at("*/5 * * * *", base_ms).unwrap();
        let next = every_5.next_fire_ms(base_ms).unwrap();
        assert_eq!(next, 1_700_000_100_000); // 2023-11-14T22:15:00Z

        let interval = CronSchedule::parse_at("@every 30s", base_ms).unwrap();
        assert_eq!(interval.next_fire_ms(base_ms).unwrap(), base_ms + 30_000);

        let oneshot = CronSchedule::parse_at("in 2m", base_ms).unwrap();
        assert!(oneshot.is_one_shot());
        assert_eq!(oneshot.next_fire_ms(base_ms).unwrap(), base_ms + 120_000);
        assert_eq!(oneshot.next_fire_ms(base_ms + 120_000), None);

        assert!(CronSchedule::parse_at("@every 2s", base_ms).is_err());
        assert!(CronSchedule::parse_at("invalid expr", base_ms).is_err());
    }

    #[tokio::test]
    async fn cron_registry_persists_across_reopen_and_scheduler_dispatches_due_job() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("kernel.db");

        {
            let store = KernelStore::open(&db_path).await.unwrap();
            let reg = CronRegistry::new(store.clone());
            let mut job = reg
                .create(
                    "heartbeat-check",
                    "@every 10s",
                    "Check workspace status",
                    None,
                )
                .await
                .unwrap();
            job.next_run_ms = Some(1); // Force immediately due
            reg.save(&job).await.unwrap();
            store.shutdown().await.unwrap();
        }

        let store = KernelStore::open(&db_path).await.unwrap();
        let reg = CronRegistry::new(store.clone());
        let jobs = reg.list().await.unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].name, "heartbeat-check");

        let (tx, mut rx) = mpsc::channel::<Submission>(16);
        let notify = Arc::new(Notify::new());
        let cancel = CancellationToken::new();
        let handle = spawn_scheduler(reg.clone(), tx, Arc::clone(&notify), cancel.clone());

        let sub = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("due cron job must fire")
            .expect("submission received");
        assert!(sub.session_id.starts_with("cron-"));
        assert!(matches!(
            sub.op,
            Op::UserPrompt { ref text, .. } if text.contains("Check workspace status")
        ));

        cancel.cancel();
        handle.await.unwrap();

        let runs = reg.list_runs(Some(&jobs[0].id)).await.unwrap();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].status, "dispatched");

        assert!(reg.delete("heartbeat-check").await.unwrap());
        assert!(reg.list().await.unwrap().is_empty());

        store.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn cron_registry_update_edits_fields_and_recomputes_next_run() {
        let store = KernelStore::open_in_memory().await.unwrap();
        let reg = CronRegistry::new(store.clone());
        let job = reg
            .create("nightly", "@every 60s", "old prompt", Some("ops".into()))
            .await
            .unwrap();
        let updated = reg
            .update(
                "nightly",
                Some("@every 120s"),
                Some("new prompt"),
                Some(false),
                Some(None),
            )
            .await
            .unwrap()
            .expect("job exists");
        assert_eq!(updated.id, job.id);
        assert_eq!(updated.schedule, "@every 120s");
        assert_eq!(updated.prompt, "new prompt");
        assert!(!updated.enabled);
        assert_eq!(updated.bot_name, None);
        assert_eq!(updated.next_run_ms, None);
        assert_eq!(updated.created_ms, job.created_ms);
        assert_eq!(updated.run_count, 0);

        let reenabled = reg
            .update("nightly", None, None, Some(true), None)
            .await
            .unwrap()
            .unwrap();
        assert!(reenabled.enabled);
        assert!(reenabled.next_run_ms.is_some());

        assert!(
            reg.update("missing", Some("@hourly"), None, None, None)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            reg.update("nightly", Some("not a cron"), None, None, None)
                .await
                .is_err()
        );
        let still = reg.find("nightly").await.unwrap().unwrap();
        assert_eq!(still.schedule, "@every 120s");
        store.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn cron_update_tool_validates_fields_and_updates_job() {
        let store = KernelStore::open_in_memory().await.unwrap();
        let reg = CronRegistry::new(store.clone());
        let job = reg.create("t", "@every 60s", "old", None).await.unwrap();
        let tool = CronUpdateTool {
            registry: reg.clone(),
            notify: Arc::new(Notify::new()),
        };
        let ctx = ToolContext {
            session_id: "ses-cron".into(),
            step_seq: 1,
            workspace_root: std::env::temp_dir(),
            cancel: CancellationToken::new(),
            store: store.clone(),
            locks: Arc::new(vikram_loop::PathLockTable::new()),
            stamps: Arc::new(vikram_loop::FileStampTracker::new()),
            lease: vikram_kernel::CapabilityLease::new_root(0, u64::MAX, None, vec![], false, 1),
            pre_approved: true,
        };

        let err = tool
            .execute(json!({"id": job.id}), ctx.clone())
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::InvalidArguments(_)));

        let out = tool
            .execute(json!({"id": job.id, "prompt": "new prompt"}), ctx.clone())
            .await
            .unwrap();
        let value: Value = serde_json::from_str(&out.text).unwrap();
        assert_eq!(value["prompt"], "new prompt");

        let missing = tool
            .execute(json!({"id": "missing", "prompt": "x"}), ctx)
            .await
            .unwrap_err();
        assert!(matches!(missing, ToolError::ExecutionFailed(_)));
        store.shutdown().await.unwrap();
    }
}
