//! Host-local access to the daemon's cron engine (see `docs/hermes-desktop-phase3.md` §1).
//!
//! The TUI precedent: open the shared `$VIKRAM_HOME/vikram.db` in this process and drive
//! `vikram_daemon::jobs::JobManager` directly. These are this machine's jobs — never route
//! them through `Client`; a remote hub's jobs are not visible here.

use vikram_daemon::jobs::JobManager;
use vikram_daemon::store::Job;

/// One scheduled job, flattened for display. `id` is the stable handle for enable/delete;
/// `name` is display text only (job names are not unique).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CronJobRow {
    pub id: String,
    pub name: String,
    pub schedule: String,
    pub prompt_preview: String,
    pub enabled: bool,
    pub last_run_ms: Option<i64>,
    pub next_run_ms: Option<i64>,
}

fn manager() -> Result<JobManager, String> {
    Ok(JobManager::new(vikram_daemon::cli::store()?))
}

pub fn list_jobs() -> Result<Vec<CronJobRow>, String> {
    list_jobs_from(&manager()?)
}

/// `name` may be a job id or an exact name (see `JobManager::find`); pass `CronJobRow::id`
/// to target one job unambiguously.
pub fn set_job_enabled(name: &str, enabled: bool) -> Result<(), String> {
    set_enabled_in(&manager()?, name, enabled)
}

/// `name` may be a job id or an exact name (see `JobManager::find`); pass `CronJobRow::id`
/// to target one job unambiguously.
pub fn delete_job(name: &str) -> Result<(), String> {
    delete_in(&manager()?, name)
}

/// Create an agent cron job (defaults mirror the CLI's `cron add`).
pub fn create_job(name: &str, schedule: &str, prompt: &str) -> Result<(), String> {
    let manager = manager()?;
    let job = vikram_daemon::jobs::NewJob::new(name, schedule).payload(prompt);
    manager
        .create(job, vikram_daemon::time::now_ms())
        .map_err(|err| err.to_string())?;
    Ok(())
}

fn list_jobs_from(manager: &JobManager) -> Result<Vec<CronJobRow>, String> {
    let jobs = manager.list().map_err(|err| err.to_string())?;
    Ok(jobs.iter().map(row_of).collect())
}

fn set_enabled_in(manager: &JobManager, name: &str, enabled: bool) -> Result<(), String> {
    let job = manager.find(name).map_err(|err| err.to_string())?;
    manager
        .enable(&job.id, enabled, vikram_daemon::time::now_ms())
        .map_err(|err| err.to_string())?;
    Ok(())
}

fn delete_in(manager: &JobManager, name: &str) -> Result<(), String> {
    let job = manager.find(name).map_err(|err| err.to_string())?;
    manager.remove(&job.id).map_err(|err| err.to_string())?;
    Ok(())
}

fn row_of(job: &Job) -> CronJobRow {
    CronJobRow {
        id: job.id.clone(),
        name: job.name.clone(),
        schedule: job.schedule.clone(),
        prompt_preview: prompt_preview(&job.payload),
        enabled: job.enabled,
        last_run_ms: job.last_run_ms,
        next_run_ms: job.next_run_ms,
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

        set_enabled_in(&manager, "nightly", false).unwrap();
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
}
