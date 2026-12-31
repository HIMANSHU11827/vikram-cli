//! Gateway cron persistence compatible with `vikram-os`'s `CronRegistry`.
//!
//! Tuples use the exact spaces/kinds/ids the runtime scheduler reads
//! (`cron_jobs`/`cron_job`/`cron:<id>` and `cron_runs`/`cron_run`/`cron-run:<id>`
//! with the `CronJob` / `CronRunRecord` JSON shapes), so jobs created or toggled
//! from the desktop UI are picked up by the real scheduler instead of a shadow
//! store. Schedule parsing mirrors the runtime's accepted grammar.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::mpsc;
use uuid::Uuid;
use vikram_kernel::{BlackboardTuple, DeliveryMode, KernelStore, Op, Submission, now_ms};

const CRON_JOBS_SPACE: &str = "cron_jobs";
const CRON_JOB_KIND: &str = "cron_job";
const CRON_RUNS_SPACE: &str = "cron_runs";
const CRON_RUN_KIND: &str = "cron_run";
const NEVER_EXPIRES_MS: u64 = i64::MAX as u64;
const MIN_INTERVAL_SECS: u64 = 10;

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

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CronRunRecord {
    pub run_id: String,
    pub job_id: String,
    pub session_id: String,
    pub triggered_ms: u64,
    pub status: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CronSchedule {
    CronExpr {
        minutes: [bool; 60],
        hours: [bool; 24],
        dom: [bool; 32],
        mon: [bool; 13],
        dow: [bool; 7],
        dom_any: bool,
        dow_any: bool,
    },
    IntervalSecs(u64),
    OnceAtMs(u64),
}

impl CronSchedule {
    pub fn parse_at(expr: &str, now_epoch_ms: u64) -> Result<Self, String> {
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
                    cur_min = ((day_idx + 1) as u64) * 1440;
                    checked_days += 1;
                }
                None
            }
        }
    }
}

fn parse_duration_secs(raw: &str) -> Result<u64, String> {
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
) -> Result<([bool; N], bool), String> {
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

pub async fn save(store: &KernelStore, job: &CronJob) -> Result<(), String> {
    let payload = serde_json::to_value(job).map_err(|e| e.to_string())?;
    store
        .put_tuple(BlackboardTuple {
            id: format!("cron:{}", job.id),
            space: CRON_JOBS_SPACE.to_owned(),
            kind: CRON_JOB_KIND.to_owned(),
            payload,
            owner: job.name.clone(),
            expires_ms: NEVER_EXPIRES_MS,
            created_ms: job.created_ms,
        })
        .await
        .map_err(|e| e.to_string())
}

pub async fn list(store: &KernelStore) -> Result<Vec<CronJob>, String> {
    let tuples = store
        .query_tuples(CRON_JOBS_SPACE, Some(CRON_JOB_KIND), now_ms())
        .await
        .map_err(|e| e.to_string())?;
    let mut jobs: Vec<CronJob> = tuples
        .into_iter()
        .filter_map(|t| serde_json::from_value::<CronJob>(t.payload).ok())
        .filter(|j| !j.deleted)
        .collect();
    jobs.sort_by_key(|j| (j.created_ms, j.id.clone()));
    Ok(jobs)
}

pub async fn find(store: &KernelStore, id_or_name: &str) -> Result<Option<CronJob>, String> {
    let target = id_or_name.trim();
    Ok(list(store)
        .await?
        .into_iter()
        .find(|j| j.id == target || j.name == target))
}

pub async fn create(
    store: &KernelStore,
    name: &str,
    schedule_expr: &str,
    prompt: &str,
    bot_name: Option<String>,
) -> Result<CronJob, String> {
    let now = now_ms();
    let name = name.trim();
    let schedule = schedule_expr.trim();
    let prompt = prompt.trim();
    if name.is_empty() || prompt.is_empty() {
        return Err("cron job `name` and `prompt` must be non-empty".to_owned());
    }
    let parsed = CronSchedule::parse_at(schedule, now)?;
    let next_run_ms = parsed.next_fire_ms(now);
    let job = CronJob {
        id: format!("cron-{}", &Uuid::new_v4().to_string()[..8]),
        name: name.to_owned(),
        schedule: schedule.to_owned(),
        prompt: prompt.to_owned(),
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
    save(store, &job).await?;
    Ok(job)
}

pub async fn set_enabled(
    store: &KernelStore,
    id_or_name: &str,
    enabled: bool,
) -> Result<Option<CronJob>, String> {
    let Some(mut job) = find(store, id_or_name).await? else {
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
    save(store, &job).await?;
    Ok(Some(job))
}

pub async fn update(
    store: &KernelStore,
    id_or_name: &str,
    updates: &Value,
) -> Result<Option<CronJob>, String> {
    let Some(mut job) = find(store, id_or_name).await? else {
        return Ok(None);
    };
    let now = now_ms();
    if let Some(name) = updates.get("name").and_then(Value::as_str) {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return Err("cron job `name` must be non-empty".to_owned());
        }
        job.name = trimmed.to_owned();
    }
    if let Some(schedule) = updates.get("schedule").and_then(Value::as_str) {
        let trimmed = schedule.trim();
        if trimmed.is_empty() {
            return Err("cron job `schedule` must be non-empty".to_owned());
        }
        let parsed = CronSchedule::parse_at(trimmed, now)?;
        job.schedule = trimmed.to_owned();
        job.one_shot = parsed.is_one_shot();
    }
    if let Some(prompt) = updates.get("prompt").and_then(Value::as_str) {
        let trimmed = prompt.trim();
        if trimmed.is_empty() {
            return Err("cron job `prompt` must be non-empty".to_owned());
        }
        job.prompt = trimmed.to_owned();
    }
    if let Some(enabled) = updates.get("enabled").and_then(Value::as_bool) {
        job.enabled = enabled;
    }
    if let Some(bot) = updates.get("bot_name") {
        job.bot_name = bot
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
    }
    job.next_run_ms = if job.enabled {
        CronSchedule::parse_at(&job.schedule, now)?.next_fire_ms(now)
    } else {
        None
    };
    save(store, &job).await?;
    Ok(Some(job))
}

pub async fn delete(store: &KernelStore, id_or_name: &str) -> Result<bool, String> {
    let Some(mut job) = find(store, id_or_name).await? else {
        return Ok(false);
    };
    job.deleted = true;
    job.enabled = false;
    job.next_run_ms = None;
    save(store, &job).await?;
    Ok(true)
}

pub async fn list_runs(store: &KernelStore, job_id: &str) -> Result<Vec<CronRunRecord>, String> {
    let tuples = store
        .query_tuples(CRON_RUNS_SPACE, Some(CRON_RUN_KIND), now_ms())
        .await
        .map_err(|e| e.to_string())?;
    let mut runs: Vec<CronRunRecord> = tuples
        .into_iter()
        .filter_map(|t| serde_json::from_value::<CronRunRecord>(t.payload).ok())
        .filter(|r| job_id.is_empty() || r.job_id == job_id)
        .collect();
    runs.sort_by_key(|a| std::cmp::Reverse(a.triggered_ms));
    Ok(runs)
}

pub async fn dispatch(
    store: &KernelStore,
    submit_tx: &mpsc::Sender<Submission>,
    mut job: CronJob,
) -> Result<(CronJob, CronRunRecord), String> {
    let now = now_ms();
    let run_id = format!("run-{}", &Uuid::new_v4().to_string()[..8]);
    let session_id = format!("cron-{}-{}", job.id, now);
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
    job.last_run_ms = Some(now);
    job.run_count = job.run_count.saturating_add(1);
    if job.one_shot {
        job.enabled = false;
        job.next_run_ms = None;
    } else {
        job.next_run_ms = CronSchedule::parse_at(&job.schedule, now)
            .ok()
            .and_then(|s| s.next_fire_ms(now));
    }
    save(store, &job).await?;
    let record = CronRunRecord {
        run_id,
        job_id: job.id.clone(),
        session_id,
        triggered_ms: now,
        status: status.to_owned(),
    };
    let payload = serde_json::to_value(&record).map_err(|e| e.to_string())?;
    store
        .put_tuple(BlackboardTuple {
            id: format!("cron-run:{}", record.run_id),
            space: CRON_RUNS_SPACE.to_owned(),
            kind: CRON_RUN_KIND.to_owned(),
            payload,
            owner: record.job_id.clone(),
            expires_ms: NEVER_EXPIRES_MS,
            created_ms: record.triggered_ms,
        })
        .await
        .map_err(|e| e.to_string())?;
    Ok((job, record))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_cron_and_interval_schedules() {
        let now = 1_735_689_600_000;
        assert!(CronSchedule::parse_at("*/5 * * * *", now).is_ok());
        assert!(CronSchedule::parse_at("@daily", now).is_ok());
        assert!(CronSchedule::parse_at("@every 30s", now).is_ok());
        assert!(CronSchedule::parse_at("bad expr", now).is_err());
        assert!(CronSchedule::parse_at("@every 1s", now).is_err());
        let next = CronSchedule::parse_at("@every 60s", now)
            .unwrap()
            .next_fire_ms(now)
            .unwrap();
        assert_eq!(next, now + 60_000);
    }
}
