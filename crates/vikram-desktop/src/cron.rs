//! Host-local access to the daemon's cron engine.
//!
//! The TUI precedent: open the shared `$VIKRAM_HOME/vikram.db` in this process and drive
//! `vikram_daemon::jobs::JobManager` directly. These are this machine's jobs — never route
//! them through `Client`; a remote hub's jobs are not visible here.

use serde::{Deserialize, Serialize};
use vikram_daemon::jobs::JobManager;
use vikram_daemon::store::{Job, JobMode, Run};

/// One scheduled job, flattened for display. `id` is the stable handle for every action;
/// `name` is display text only (job names are not unique).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CronJobRow {
    pub id: String,
    pub name: String,
    pub schedule: String,
    pub schedule_explained: Option<String>,
    pub prompt_preview: String,
    pub prompt: String,
    pub description: String,
    pub mode: String,
    pub target: String,
    pub timezone: String,
    pub agent: String,
    pub bot: String,
    pub enabled: bool,
    pub auto_approve: bool,
    pub retries: u32,
    pub priority: i64,
    pub last_status: String,
    pub last_run_ms: Option<i64>,
    pub next_run_ms: Option<i64>,
    pub created_ms: i64,
    pub updated_ms: i64,
    pub verify_command: Option<String>,
}

/// One historical run of a job.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CronRunRow {
    pub id: String,
    pub job_id: String,
    pub slot_ms: i64,
    pub attempt: u32,
    pub started_ms: i64,
    pub finished_ms: Option<i64>,
    pub duration_ms: Option<u64>,
    pub status: String,
    pub session: Option<String>,
    pub output: String,
    pub error: String,
    pub delivery: String,
    pub delivery_note: String,
}

/// Partial update for an existing job. Every field left `None` keeps its current value.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct CronJobPatch {
    pub name: Option<String>,
    pub schedule: Option<String>,
    pub prompt: Option<String>,
    pub description: Option<String>,
    pub enabled: Option<bool>,
    pub auto_approve: Option<bool>,
    pub retries: Option<u32>,
    pub priority: Option<i64>,
}

fn manager() -> Result<JobManager, String> {
    Ok(JobManager::new(vikram_daemon::cli::store()?))
}

pub fn list_jobs() -> Result<Vec<CronJobRow>, String> {
    list_jobs_from(&manager()?)
}

pub fn get_job(needle: &str) -> Result<CronJobRow, String> {
    let manager = manager()?;
    let job = manager.find(needle).map_err(|err| err.to_string())?;
    Ok(row_of(&job))
}

/// `name` may be a job id or an exact name (see `JobManager::find`); pass `CronJobRow::id`
/// to target one job unambiguously.
pub fn set_job_enabled(name: &str, enabled: bool) -> Result<CronJobRow, String> {
    let manager = manager()?;
    let job = set_enabled_in(&manager, name, enabled)?;
    Ok(row_of(&job))
}

/// `name` may be a job id or an exact name (see `JobManager::find`); pass `CronJobRow::id`
/// to target one job unambiguously.
pub fn delete_job(name: &str) -> Result<(), String> {
    delete_in(&manager()?, name)
}

/// Create an agent cron job (defaults mirror the CLI's `cron add`).
pub fn create_job(name: &str, schedule: &str, prompt: &str) -> Result<CronJobRow, String> {
    let manager = manager()?;
    let job = create_in(&manager, name, schedule, prompt)?;
    Ok(row_of(&job))
}

/// Edit an existing job in place, preserving its run history. A changed schedule is validated
/// and its next wake-up is recomputed from now.
pub fn update_job(needle: &str, patch: CronJobPatch) -> Result<CronJobRow, String> {
    let manager = manager()?;
    let job = update_in(&manager, needle, patch)?;
    Ok(row_of(&job))
}

/// Bring a job's next run forward to now without disturbing its schedule.
pub fn run_job_now(needle: &str) -> Result<CronJobRow, String> {
    let manager = manager()?;
    let job = run_now_in(&manager, needle)?;
    Ok(row_of(&job))
}

/// Recent runs for one job, newest first.
pub fn job_history(needle: &str, limit: usize) -> Result<Vec<CronRunRow>, String> {
    let manager = manager()?;
    let job = manager.find(needle).map_err(|err| err.to_string())?;
    let limit = limit.clamp(1, 200);
    let runs = manager
        .history(&job.id, limit)
        .map_err(|err| err.to_string())?;
    Ok(runs.iter().map(run_row_of).collect())
}

fn list_jobs_from(manager: &JobManager) -> Result<Vec<CronJobRow>, String> {
    let jobs = manager.list().map_err(|err| err.to_string())?;
    Ok(jobs.iter().map(row_of).collect())
}

fn create_in(
    manager: &JobManager,
    name: &str,
    schedule: &str,
    prompt: &str,
) -> Result<Job, String> {
    let draft = vikram_daemon::jobs::NewJob::new(name.trim(), schedule.trim()).payload(prompt);
    manager
        .create(draft, vikram_daemon::time::now_ms())
        .map_err(|err| err.to_string())
}

fn set_enabled_in(manager: &JobManager, needle: &str, enabled: bool) -> Result<Job, String> {
    manager
        .enable(needle, enabled, vikram_daemon::time::now_ms())
        .map_err(|err| err.to_string())
}

fn delete_in(manager: &JobManager, needle: &str) -> Result<(), String> {
    let job = manager.find(needle).map_err(|err| err.to_string())?;
    manager
        .store()
        .delete_job(&job.id)
        .map_err(|err| err.to_string())?;
    Ok(())
}

fn run_now_in(manager: &JobManager, needle: &str) -> Result<Job, String> {
    manager
        .run_now(needle, vikram_daemon::time::now_ms())
        .map_err(|err| err.to_string())
}

fn update_in(manager: &JobManager, needle: &str, patch: CronJobPatch) -> Result<Job, String> {
    let now = vikram_daemon::time::now_ms();
    let mut job = manager.find(needle).map_err(|err| err.to_string())?;
    if let Some(name) = patch.name {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return Err("a job needs a name".to_string());
        }
        job.name = trimmed.to_string();
    }
    if let Some(description) = patch.description {
        job.description = description;
    }
    if let Some(prompt) = patch.prompt {
        job.payload = prompt;
    }
    if let Some(auto_approve) = patch.auto_approve {
        job.auto_approve = auto_approve;
    }
    if let Some(retries) = patch.retries {
        job.retries = retries;
    }
    if let Some(priority) = patch.priority {
        job.priority = priority;
    }
    let mut reschedule = false;
    if let Some(schedule) = patch.schedule {
        let trimmed = schedule.trim().to_string();
        if trimmed.is_empty() {
            return Err("a job needs a schedule".to_string());
        }
        if trimmed != job.schedule {
            job.schedule = trimmed;
            reschedule = true;
        }
    }
    if reschedule {
        let parsed = manager
            .schedule_of(&job, now)
            .map_err(|err| err.to_string())?;
        job.next_run_ms = parsed.next_after(now);
        if job.next_run_ms.is_none()
            && !matches!(parsed, vikram_daemon::cron::Schedule::Event { .. })
        {
            return Err("that schedule is already in the past".to_string());
        }
    }
    if let Some(enabled) = patch.enabled
        && enabled != job.enabled
    {
        job.enabled = enabled;
        if enabled {
            job.next_run_ms = manager.next_slot(&job, now);
        }
    }
    if job.mode != JobMode::Agent {
        job.verify_command = None;
    }
    job.updated_ms = now;
    manager
        .store()
        .update_job(&job)
        .map_err(|err| err.to_string())?;
    Ok(job)
}

fn row_of(job: &Job) -> CronJobRow {
    CronJobRow {
        id: job.id.clone(),
        name: job.name.clone(),
        schedule: job.schedule.clone(),
        schedule_explained: vikram_daemon::jobs::explain_schedule(&job.schedule),
        prompt_preview: prompt_preview(&job.payload),
        prompt: job.payload.clone(),
        description: job.description.clone(),
        mode: job.mode.as_str().to_string(),
        target: job.target.clone(),
        timezone: job.timezone.clone(),
        agent: job.agent.clone(),
        bot: job.bot.clone(),
        enabled: job.enabled,
        auto_approve: job.auto_approve,
        retries: job.retries,
        priority: job.priority,
        last_status: job.last_status.clone(),
        last_run_ms: job.last_run_ms,
        next_run_ms: job.next_run_ms,
        created_ms: job.created_ms,
        updated_ms: job.updated_ms,
        verify_command: job.verify_command.clone(),
    }
}

fn run_row_of(run: &Run) -> CronRunRow {
    CronRunRow {
        id: run.id.clone(),
        job_id: run.job_id.clone(),
        slot_ms: run.slot_ms,
        attempt: run.attempt,
        started_ms: run.started_ms,
        finished_ms: run.finished_ms,
        duration_ms: run.duration_ms(),
        status: run.status.as_str().to_string(),
        session: run.session.clone(),
        output: truncate_text(&run.output, 8_000),
        error: truncate_text(&run.error, 4_000),
        delivery: run.delivery.as_str().to_string(),
        delivery_note: run.delivery_note.clone(),
    }
}

fn truncate_text(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        text.to_string()
    } else {
        let mut out: String = text.chars().take(max_chars).collect();
        out.push_str("...");
        out
    }
}

fn prompt_preview(payload: &str) -> String {
    const MAX_CHARS: usize = 120;
    let flat = payload.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= MAX_CHARS {
        return flat;
    }
    let mut preview: String = flat.chars().take(MAX_CHARS).collect();
    preview.push_str("...");
    preview
}

#[cfg(test)]
mod tests {
    use super::*;
    use vikram_daemon::jobs::NewJob;
    use vikram_daemon::store::ScheduleStore;
    use vikram_daemon::time::now_ms;

    #[test]
    fn listing_an_empty_store_is_ok_and_empty() {
        let manager = JobManager::new(ScheduleStore::open_in_memory().unwrap());
        let rows = list_jobs_from(&manager).unwrap();
        assert!(rows.is_empty(), "{rows:?}");
    }

    #[test]
    fn a_created_job_round_trips_through_list_toggle_and_delete() {
        let dir = tempfile::tempdir().unwrap();
        let store = ScheduleStore::open(&dir.path().join("vikram.db")).unwrap();
        let manager = JobManager::new(store);
        let created = manager
            .create(
                NewJob::new("nightly", "every 1h").payload("summarise the night"),
                now_ms(),
            )
            .unwrap();

        let rows = list_jobs_from(&manager).unwrap();
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0].id, created.id);
        assert_eq!(rows[0].name, "nightly");
        assert_eq!(rows[0].schedule, "every 1h");
        assert_eq!(rows[0].prompt_preview, "summarise the night");
        assert!(rows[0].enabled);
        assert_eq!(rows[0].last_run_ms, None);
        assert!(rows[0].next_run_ms.is_some(), "{rows:?}");

        let paused = set_enabled_in(&manager, "nightly", false).unwrap();
        assert!(!paused.enabled);
        let rows = list_jobs_from(&manager).unwrap();
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert!(!rows[0].enabled, "{rows:?}");

        delete_in(&manager, "nightly").unwrap();
        assert!(list_jobs_from(&manager).unwrap().is_empty());
    }

    #[test]
    fn toggling_or_deleting_a_missing_job_is_an_error_not_a_panic() {
        let manager = JobManager::new(ScheduleStore::open_in_memory().unwrap());
        assert!(set_enabled_in(&manager, "ghost", true).is_err());
        assert!(delete_in(&manager, "ghost").is_err());
    }

    #[test]
    fn a_preview_flattens_whitespace_and_caps_its_length() {
        assert_eq!(prompt_preview("  hello\n world  "), "hello world");
        assert_eq!(prompt_preview(""), "");
        let long = prompt_preview(&"x".repeat(200));
        assert_eq!(long.chars().count(), 123, "{long}");
        assert!(long.ends_with("..."), "{long}");
    }

    #[test]
    fn update_edits_fields_in_place_and_validates_schedule() {
        let manager = JobManager::new(ScheduleStore::open_in_memory().unwrap());
        let created = create_in(&manager, "digest", "every 1h", "old prompt").unwrap();
        let updated = update_in(
            &manager,
            &created.id,
            CronJobPatch {
                name: Some("daily digest".into()),
                schedule: Some("every 2h".into()),
                prompt: Some("new prompt".into()),
                ..CronJobPatch::default()
            },
        )
        .unwrap();
        assert_eq!(updated.id, created.id);
        assert_eq!(updated.name, "daily digest");
        assert_eq!(updated.schedule, "every 2h");
        assert_eq!(updated.payload, "new prompt");
        assert!(manager.history(&created.id, 10).unwrap().is_empty());

        assert!(
            update_in(
                &manager,
                &created.id,
                CronJobPatch {
                    name: Some("   ".into()),
                    ..CronJobPatch::default()
                },
            )
            .is_err()
        );
        assert!(
            update_in(
                &manager,
                &created.id,
                CronJobPatch {
                    schedule: Some("not a schedule".into()),
                    ..CronJobPatch::default()
                },
            )
            .is_err()
        );
        assert_eq!(manager.find(&created.id).unwrap().schedule, "every 2h");
    }

    #[test]
    fn run_now_moves_the_next_run_to_now() {
        let manager = JobManager::new(ScheduleStore::open_in_memory().unwrap());
        let created = create_in(&manager, "soon", "every 6h", "work").unwrap();
        let before = created.next_run_ms.unwrap();
        let triggered = run_now_in(&manager, &created.id).unwrap();
        assert_eq!(triggered.next_run_ms, Some(triggered.updated_ms));
        assert!(!triggered.enabled || triggered.next_run_ms.is_some());
        assert!(manager.find(&created.id).unwrap().next_run_ms.unwrap() <= before);
    }
}
