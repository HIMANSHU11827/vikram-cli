//! Jobs: what is scheduled, when it next runs, and what happened when it did.
//!
//! This layer owns the decisions a store cannot make — what the next slot of a schedule is, whether
//! an overdue job is still worth running, when a retry comes back — and leaves every write to
//! [`ScheduleStore`]. Nothing here runs anything: the worker does that, and the daemon decides when
//! to hand it work.
//!
//! Two rules shape the whole file:
//!
//! * **A slot runs at most once.** Claiming moves `next_run_ms` forward in a single compare-and-set,
//!   so two ticks (or two daemons that think they are alone) cannot both take the same slot.
//! * **A retry is a new slot, not a replay.** The run rows keep the failed attempt and the retry both,
//!   which is the honest record; re-running the same slot under the same key would hide the failure.

use crate::cron::{Schedule, ScheduleError};
use crate::runner::{self, ScriptOptions};
use crate::store::{Delivery, Job, JobMode, Run, RunStatus, ScheduleStore, StoreError};
use crate::time::{Millis, Zone};
use crate::triggers::{EVENT_DEDUP_MS, Trigger, TriggerKind};

/// A job as the operator describes it, before it has an id or a next wake-up.
#[derive(Debug, Clone, Default)]
pub struct NewJob {
    pub name: String,
    pub description: String,
    pub schedule: String,
    pub timezone: String,
    pub mode: JobMode,
    pub payload: String,
    pub target: String,
    pub agent: String,
    pub bot: String,
    pub timeout_ms: Option<Millis>,
    pub retries: u32,
    pub priority: i64,
    /// How a team job runs its members: `parallel` or `sequential`.
    pub order: String,
    pub enabled: bool,
    /// Whether a trigger may start this job's agent turn without an approval step.
    pub auto_approve: bool,
    /// Explicit environment for a script job, as `KEY=VALUE` pairs.
    pub env: Vec<(String, String)>,
    /// Where a script job's full stdout and stderr are appended, when it asks for a file.
    pub output_file: Option<String>,
    /// The shell check an agent job's session must pass before a `Completed` answer is
    /// delivered. Only agent jobs carry one.
    pub verify_command: Option<String>,
}

impl NewJob {
    pub fn new(name: impl Into<String>, schedule: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            schedule: schedule.into(),
            timezone: "local".into(),
            mode: JobMode::Agent,
            target: "local".into(),
            order: "parallel".into(),
            enabled: true,
            ..Self::default()
        }
    }

    pub fn payload(mut self, payload: impl Into<String>) -> Self {
        self.payload = payload.into();
        self
    }

    pub fn mode(mut self, mode: JobMode) -> Self {
        self.mode = mode;
        self
    }

    pub fn target(mut self, target: impl Into<String>) -> Self {
        self.target = target.into();
        self
    }

    pub fn timezone(mut self, timezone: impl Into<String>) -> Self {
        self.timezone = timezone.into();
        self
    }

    pub fn retries(mut self, retries: u32) -> Self {
        self.retries = retries;
        self
    }

    pub fn description(mut self, description: impl Into<String>) -> Self {
        self.description = description.into();
        self
    }

    pub fn agent(mut self, agent: impl Into<String>) -> Self {
        self.agent = agent.into();
        self
    }

    pub fn bot(mut self, bot: impl Into<String>) -> Self {
        self.bot = bot.into();
        self
    }

    pub fn timeout_ms(mut self, timeout: Millis) -> Self {
        self.timeout_ms = Some(timeout);
        self
    }

    pub fn priority(mut self, priority: i64) -> Self {
        self.priority = priority;
        self
    }

    pub fn enabled(mut self, enabled: bool) -> Self {
        self.enabled = enabled;
        self
    }

    pub fn order(mut self, order: impl Into<String>) -> Self {
        self.order = order.into();
        self
    }

    /// Say yes on the job's behalf where the approval boundary is concerned: a trigger may
    /// start this job's agent turn. Anything else — the default — keeps the boundary shut.
    pub fn auto_approve(mut self, auto_approve: bool) -> Self {
        self.auto_approve = auto_approve;
        self
    }

    /// Add an explicit environment entry for a script job.
    pub fn env(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.env.push((key.into(), value.into()));
        self
    }

    /// Append a script job's full output to `path` while keeping the capped run record.
    pub fn output_file(mut self, path: impl Into<String>) -> Self {
        self.output_file = Some(path.into());
        self
    }

    /// Declare the shell check the job's session must pass before a `Completed` answer is
    /// delivered.
    pub fn verify_command(mut self, command: Option<String>) -> Self {
        self.verify_command = command;
        self
    }
}

/// What settling a run changed, so the daemon can say it out loud instead of guessing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settled {
    /// When the retry was scheduled for, if one was.
    pub retry_at: Option<Millis>,
    /// True when the job has nothing left to do and was switched off.
    pub disabled: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum ManagerError {
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error("schedule: {0}")]
    Schedule(#[from] ScheduleError),
    #[error("script: {0}")]
    Script(String),
    #[error("no job matches `{0}`")]
    Missing(String),
    #[error("`{0}` matches more than one job: {1}")]
    Ambiguous(String, String),
    #[error("a one-time job cannot be scheduled in the past")]
    PastDeadline,
}

/// A claimed slot: the job as it now stands, the run row that records the attempt, and the slot the
/// run is for.
#[derive(Debug, Clone)]
pub struct Claimed {
    pub job: Job,
    pub run: Run,
    pub slot: Millis,
    /// The `last_run_ms` before the claim moved it, so a refused dispatch can put the job back
    /// exactly as it was.
    pub previous_last_run: Option<Millis>,
}

pub struct JobManager {
    store: ScheduleStore,
}

impl JobManager {
    pub fn new(store: ScheduleStore) -> Self {
        Self { store }
    }

    pub fn store(&self) -> &ScheduleStore {
        &self.store
    }

    /// The schedule a job carries, resolved against its own timezone.
    pub fn schedule_of(&self, job: &Job, now: Millis) -> Result<Schedule, ManagerError> {
        let zone = Zone::parse(&job.timezone).unwrap_or(Zone::Local);
        Ok(Schedule::parse(&job.schedule, zone, now)?)
    }

    /// The first slot strictly after `after`, or `None` when the job will never run again.
    pub fn next_slot(&self, job: &Job, after: Millis) -> Option<Millis> {
        self.schedule_of(job, after).ok()?.next_after(after)
    }

    /// The event subscription a job carries, when its schedule is `on <trigger>`.
    pub fn trigger_of(&self, job: &Job) -> Option<Trigger> {
        match self.schedule_of(job, 0).ok()? {
            Schedule::Event { trigger } => Some(trigger),
            _ => None,
        }
    }

    /// Whether the job waits on events rather than a clock.
    pub fn event_driven(&self, job: &Job) -> bool {
        self.trigger_of(job).is_some()
    }

    pub fn create(&self, draft: NewJob, now: Millis) -> Result<Job, ManagerError> {
        if draft.name.trim().is_empty() {
            return Err(ManagerError::Missing("a job needs a name".into()));
        }
        let mut job = Job::new(
            id_for(&draft.name, now),
            draft.name.trim().to_string(),
            draft.schedule.trim().to_string(),
        );
        job.description = draft.description;
        job.timezone = if draft.timezone.trim().is_empty() {
            "local".into()
        } else {
            draft.timezone
        };
        job.mode = draft.mode;
        job.payload = draft.payload;
        job.target = draft.target;
        job.agent = draft.agent;
        job.bot = draft.bot;
        job.timeout_ms = draft.timeout_ms;
        job.retries = draft.retries;
        job.priority = draft.priority;
        job.order = if draft.order.trim().is_empty() {
            "parallel".into()
        } else {
            draft.order
        };
        job.enabled = draft.enabled;
        job.auto_approve = draft.auto_approve;
        job.verify_command = draft
            .verify_command
            .map(|command| command.trim().to_string())
            .filter(|command| !command.is_empty());
        // The check runs on the job's own session, which only an agent job opens.
        if job.mode != JobMode::Agent && job.verify_command.is_some() {
            return Err(ManagerError::Script(
                "--verify-command is for an agent job".to_string(),
            ));
        }
        // Script-only options live in the payload envelope: the job row has no column for them,
        // and this needs no migration. Refuse them on other modes rather than silently ignore.
        if job.mode == JobMode::Script {
            if !draft.env.is_empty() || draft.output_file.is_some() {
                for (key, _) in &draft.env {
                    if !runner::env_key_ok(key) {
                        return Err(ManagerError::Script(format!(
                            "`{key}` is not an environment variable name"
                        )));
                    }
                }
                if let Some(path) = &draft.output_file {
                    let cwd =
                        (!job.agent.trim().is_empty()).then(|| std::path::Path::new(&job.agent));
                    runner::check_output_path(path, cwd).map_err(ManagerError::Script)?;
                }
                job.payload = runner::encode_script_payload(
                    &job.payload,
                    &ScriptOptions {
                        env: draft.env.clone(),
                        output_file: draft.output_file.clone(),
                    },
                );
            }
        } else if !draft.env.is_empty() || draft.output_file.is_some() {
            return Err(ManagerError::Script(
                "only a script job takes --env or --output-file".to_string(),
            ));
        }
        job.created_ms = now;
        job.updated_ms = now;

        // Parsing before inserting means a typo is refused now, not discovered by a scheduler that
        // silently never fires.
        let mut schedule = self.schedule_of(&job, now)?;
        // `in 30m` is a delay from the moment it was typed, so it is frozen into an absolute instant
        // here. Left relative, every later read would push the job another 30 minutes away.
        if let Schedule::Once { at } = schedule
            && relative(&job.schedule)
        {
            job.schedule = format!("at {at}");
            schedule = Schedule::Once { at };
        }
        job.next_run_ms = match schedule.next_after(now) {
            Some(at) => Some(at),
            // An event-driven job has no next slot: it is armed (`enabled`, no wake-up) until a
            // matching event arrives, which is not the same as a schedule that ran out.
            None if matches!(schedule, Schedule::Event { .. }) => None,
            None => return Err(ManagerError::PastDeadline),
        };
        job.last_status = "never".into();
        self.store.insert_job(&job)?;
        Ok(job)
    }

    pub fn list(&self) -> Result<Vec<Job>, ManagerError> {
        Ok(self.store.list_jobs()?)
    }

    /// Find a job by id, by exact name, or by a prefix of either — the way an operator types it.
    pub fn find(&self, needle: &str) -> Result<Job, ManagerError> {
        let needle = needle.trim();
        if let Some(job) = self.store.get_job(needle)? {
            return Ok(job);
        }
        let jobs = self.store.list_jobs()?;
        if let Some(job) = jobs.iter().find(|job| job.name == needle) {
            return Ok(job.clone());
        }
        let matches: Vec<&Job> = jobs
            .iter()
            .filter(|job| job.name.starts_with(needle) || job.id.starts_with(needle))
            .collect();
        match matches.len() {
            0 => Err(ManagerError::Missing(needle.to_string())),
            1 => Ok(matches[0].clone()),
            _ => Err(ManagerError::Ambiguous(
                needle.to_string(),
                matches
                    .iter()
                    .map(|job| job.name.clone())
                    .collect::<Vec<_>>()
                    .join(", "),
            )),
        }
    }

    pub fn enable(&self, needle: &str, on: bool, now: Millis) -> Result<Job, ManagerError> {
        let mut job = self.find(needle)?;
        // Re-enabling recomputes the wake-up: a job paused for a week must not fire the moment it is
        // switched back on.
        if on {
            job.next_run_ms = self.next_slot(&job, now);
        }
        if !self
            .store
            .set_enabled_next(&job.id, on, job.next_run_ms, now)?
        {
            return Err(ManagerError::Missing(job.id.clone()));
        }
        job.enabled = on;
        job.updated_ms = now;
        Ok(job)
    }

    /// Bring the next run forward to now without disturbing the schedule.
    pub fn run_now(&self, needle: &str, now: Millis) -> Result<Job, ManagerError> {
        let mut job = self.find(needle)?;
        if !self.store.set_enabled_next(&job.id, true, Some(now), now)? {
            return Err(ManagerError::Missing(job.id.clone()));
        }
        job.next_run_ms = Some(now);
        job.enabled = true;
        job.updated_ms = now;
        Ok(job)
    }

    pub fn remove(&self, needle: &str) -> Result<Job, ManagerError> {
        let job = self.find(needle)?;
        self.store.delete_job(&job.id)?;
        Ok(job)
    }

    pub fn due(&self, now: Millis) -> Result<Vec<Job>, ManagerError> {
        Ok(self.store.due_jobs(now)?)
    }

    /// Take a job's slot. Returns `None` when another tick got there first, which is how a duplicate
    /// run is prevented without a lock around the whole scheduler.
    pub fn claim(
        &self,
        job: &Job,
        slot: Millis,
        now: Millis,
    ) -> Result<Option<Claimed>, ManagerError> {
        let next = self.next_slot(job, slot);
        let previous_last_run = job.last_run_ms;
        let Some(run) = self
            .store
            .claim_begin_run(&job.id, slot, next, job, slot, None)?
        else {
            return Ok(None);
        };
        let mut job = job.clone();
        job.next_run_ms = next;
        job.last_run_ms = Some(slot);
        job.updated_ms = now;
        Ok(Some(Claimed {
            job,
            run,
            slot,
            previous_last_run,
        }))
    }

    /// Record how a run ended and decide what the job does next.
    pub fn settle(
        &self,
        job: &Job,
        run: &Run,
        ok: bool,
        output: &str,
        error: &str,
        now: Millis,
    ) -> Result<Settled, StoreError> {
        let status = if ok { RunStatus::Ok } else { RunStatus::Failed };
        // A retry is a new slot, not a replay: the run rows keep the failed attempt and the
        // retry both. It comes back sooner than the schedule says, on its own backoff.
        //
        // The retry budget is a property of the failure chain, not of one slot: a
        // retry lands in a new slot, so `run.attempt` is 1 for every retry and
        // `run.attempt <= job.retries` retried forever at the first step of the
        // ladder. Count the failures since the last run that did not fail.
        let failures = if ok {
            0
        } else {
            // The chain so far, plus the failure this settle is recording.
            self.store.consecutive_failures(&job.id)? + 1
        };
        let retry_at = if !ok && failures <= job.retries {
            Some(now + retry_delay_ms(failures))
        } else {
            None
        };
        // A one-time job has no next slot, so it is switched off rather than left enabled with
        // nothing to do. An event-driven job is the exception: `None` is its resting state — it
        // stays armed for the next matching event.
        let event_driven = self.event_driven(job);
        let disabled = retry_at.is_none() && job.next_run_ms.is_none() && !event_driven;
        self.store.settle_run(
            &run.id,
            status,
            output,
            error,
            delivery_for(job, ok),
            &job.id,
            retry_at,
            disabled.then_some(false),
            now,
        )?;
        // A failure is a signal in its own right, so `on job.failed:<name>` can wake exactly
        // then — not on an ok run and not on an operator cancellation. The row goes through the
        // same store and the same dedup window every other trigger uses; it is picked up by the
        // daemon's next event drain.
        if !ok {
            self.store.emit_event(
                TriggerKind::JobFailed.as_str(),
                &job.id,
                "failed",
                EVENT_DEDUP_MS,
                now,
            )?;
        }
        Ok(Settled { retry_at, disabled })
    }

    /// A run the operator cancelled is not a failure, so it earns no retry and no alert — but the
    /// job still has a status of its own and a one-time job still switches itself off.
    pub fn settle_cancelled(
        &self,
        job: &Job,
        run: &Run,
        output: &str,
        error: &str,
        now: Millis,
    ) -> Result<Settled, StoreError> {
        let event_driven = self.event_driven(job);
        let disabled = job.next_run_ms.is_none() && !event_driven;
        self.store.settle_run(
            &run.id,
            RunStatus::Cancelled,
            output,
            error,
            Delivery::None,
            &job.id,
            None,
            disabled.then_some(false),
            now,
        )?;
        Ok(Settled {
            retry_at: None,
            disabled,
        })
    }

    pub fn history(&self, job_id: &str, limit: usize) -> Result<Vec<Run>, ManagerError> {
        Ok(self.store.runs_for(job_id, limit)?)
    }
}

/// Delivery is only ever claimed as delivered by the code that delivered it; a job that has nowhere
/// to send its output records that instead of pretending.
fn delivery_for(job: &Job, ok: bool) -> Delivery {
    let target = job.target.trim();
    if target.is_empty() || target == "none" {
        return Delivery::None;
    }
    if ok {
        Delivery::Pending
    } else {
        Delivery::Failed
    }
}

/// Backoff a retry waits, indexed by the attempt that just failed.
pub fn retry_delay_ms(attempt: u32) -> Millis {
    match attempt {
        0 | 1 => 30_000,
        2 => 60_000,
        3 => 300_000,
        4 => 900_000,
        _ => 3_600_000,
    }
}

/// Explain a schedule in one short sentence, or `None` when it is not a valid schedule.
///
/// Pure and deterministic: relative shapes are anchored at the epoch and absolute instants are
/// read in UTC, so the same text always explains itself the same way. The parser is the only
/// authority on what is valid — this function never accepts anything it would refuse.
pub fn explain_schedule(spec: &str) -> Option<String> {
    let spec = spec.trim();
    let schedule = Schedule::parse(spec, Zone::Utc, 0).ok()?;
    Some(match schedule {
        Schedule::Every { period, .. } => format!("every {}", human_period(period)),
        Schedule::Once { at } => {
            let lower = spec.to_ascii_lowercase();
            let relative = lower
                .strip_prefix("in ")
                .or_else(|| lower.strip_prefix("once "));
            match relative {
                Some(delay) => {
                    let period = crate::time::parse_duration(delay)?;
                    format!("once, {} from creation", human_period(period))
                }
                None => format!("once, at {}", crate::time::format_ms(Zone::Utc, at)),
            }
        }
        Schedule::Cron { fields, .. } => {
            let source = fields.source();
            match cron_explanation(source) {
                Some(detail) => format!("cron {source} ({detail})"),
                None => format!("cron {source}"),
            }
        }
        Schedule::Event { trigger } => format!("when {} fires", trigger.describe()),
    })
}

/// A span in the words a sentence needs: `10 minutes`, `1 hour 30 minutes`, `2 days`.
fn human_period(ms: Millis) -> String {
    const SECOND: Millis = 1_000;
    const MINUTE: Millis = 60 * SECOND;
    const HOUR: Millis = 60 * MINUTE;
    const DAY: Millis = 24 * HOUR;
    const WEEK: Millis = 7 * DAY;

    let mut left = ms.max(0);
    let mut parts = Vec::new();
    for (unit_ms, singular, plural) in [
        (WEEK, "week", "weeks"),
        (DAY, "day", "days"),
        (HOUR, "hour", "hours"),
        (MINUTE, "minute", "minutes"),
        (SECOND, "second", "seconds"),
    ] {
        if left >= unit_ms {
            let count = left / unit_ms;
            left %= unit_ms;
            let unit = if count == 1 { singular } else { plural };
            parts.push(format!("{count} {unit}"));
        }
    }
    if parts.is_empty() {
        "0 seconds".to_string()
    } else {
        parts.join(" ")
    }
}

/// The parenthesis for a cron expression, only for the shapes that can be said without guessing.
fn cron_explanation(source: &str) -> Option<String> {
    let fields: Vec<&str> = source.split_whitespace().collect();
    if fields.len() != 5 {
        return None;
    }
    let (minute, hour, day, month, weekday) =
        (fields[0], fields[1], fields[2], fields[3], fields[4]);

    // `*/N * * * *` is only "every N minutes" when N divides the hour; otherwise the last gap is
    // shorter than the others and the sentence would be a lie.
    if let Some(step) = minute.strip_prefix("*/")
        && [hour, day, month, weekday] == ["*", "*", "*", "*"]
        && let Ok(step) = step.parse::<u32>()
        && step > 0
        && step < 60
        && 60 % step == 0
    {
        return Some(if step == 1 {
            "every minute".to_string()
        } else {
            format!("every {step} minutes")
        });
    }

    let minute: u32 = minute.parse().ok()?;
    let hour: u32 = hour.parse().ok()?;
    if day != "*" || month != "*" {
        return None;
    }
    let clock = format!("{hour:02}:{minute:02}");
    if weekday == "*" {
        Some(format!("{clock} daily"))
    } else if matches!(weekday.to_ascii_lowercase().as_str(), "1-5" | "mon-fri") {
        Some(format!("{clock} weekdays"))
    } else {
        None
    }
}

/// Whether a schedule text is measured from now rather than pinned to a wall clock reading.
fn relative(spec: &str) -> bool {
    let lower = spec.trim().to_ascii_lowercase();
    lower.starts_with("in ") || lower.starts_with("once ")
}

fn id_for(name: &str, now: Millis) -> String {
    let mut slug = String::new();
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
        } else if !slug.ends_with('-') && !slug.is_empty() {
            slug.push('-');
        }
        if slug.len() >= 24 {
            break;
        }
    }
    let slug = slug.trim_matches('-');
    if slug.is_empty() {
        format!("job-{now}")
    } else {
        format!("{slug}-{now}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::time::{Civil, Zone, instant_of};

    fn at(hour: u32, minute: u32) -> Millis {
        instant_of(
            Zone::Utc,
            Civil {
                year: 2026,
                month: 11,
                day: 4,
                hour,
                minute,
                second: 0,
            },
        )
    }

    fn manager() -> JobManager {
        let store = ScheduleStore::open_in_memory().unwrap();
        store.ensure_schema().unwrap();
        JobManager::new(store)
    }

    #[test]
    fn a_new_job_knows_when_it_runs_next() {
        let jobs = manager();
        let job = jobs
            .create(
                NewJob::new("nightly report", "0 9 * * *")
                    .timezone("UTC")
                    .payload("summarise the night"),
                at(8, 0),
            )
            .unwrap();
        assert_eq!(job.next_run_ms, Some(at(9, 0)));
        assert!(job.enabled);
        assert_eq!(jobs.find("night").unwrap().id, job.id);
    }

    #[test]
    fn a_script_job_carries_its_environment_and_output_file_in_the_payload() {
        let jobs = manager();
        let job = jobs
            .create(
                NewJob::new("scripted", "every 1h")
                    .mode(JobMode::Script)
                    .payload("echo hi")
                    .env("TOKEN", "abc")
                    .env("EMPTY", "")
                    .output_file("target/daemon-test-output.log"),
                at(8, 0),
            )
            .unwrap();
        let (command, options) = runner::decode_script_payload(&job.payload)
            .unwrap()
            .expect("a script with options is an envelope");
        assert_eq!(command, "echo hi");
        let mut env = options.env;
        env.sort();
        assert_eq!(
            env,
            vec![
                ("EMPTY".to_string(), String::new()),
                ("TOKEN".to_string(), "abc".to_string()),
            ],
            "the envelope keeps every declared entry (the JSON object sorts them)"
        );
        assert_eq!(
            options.output_file.as_deref(),
            Some("target/daemon-test-output.log")
        );
        assert_eq!(
            jobs.find("scripted").unwrap().payload,
            job.payload,
            "the envelope is persisted, not just returned"
        );
    }

    #[test]
    fn script_options_are_refused_on_other_modes_and_bad_env_names_are_caught() {
        let jobs = manager();
        let wrong_mode = jobs
            .create(
                NewJob::new("agent job", "every 1h")
                    .payload("check")
                    .env("TOKEN", "abc"),
                at(8, 0),
            )
            .unwrap_err();
        assert!(
            wrong_mode.to_string().contains("only a script job"),
            "{wrong_mode}"
        );

        let bad_key = jobs
            .create(
                NewJob::new("bad env", "every 1h")
                    .mode(JobMode::Script)
                    .payload("true")
                    .env("1BAD", "x"),
                at(8, 0),
            )
            .unwrap_err();
        assert!(bad_key.to_string().contains("1BAD"), "{bad_key}");
        assert!(jobs.list().unwrap().is_empty());
    }

    #[test]
    fn a_typo_in_a_schedule_is_refused_at_creation() {
        let jobs = manager();
        let err = jobs
            .create(NewJob::new("bad", "0 25 * * *"), at(8, 0))
            .unwrap_err();
        assert!(err.to_string().contains("hour"), "{err}");
        assert!(jobs.list().unwrap().is_empty());
    }

    #[test]
    fn a_slot_is_taken_once_even_if_two_ticks_see_it() {
        let jobs = manager();
        let job = jobs
            .create(NewJob::new("check", "every 10m").payload("ping"), at(8, 0))
            .unwrap();
        let slot = job.next_run_ms.unwrap();
        let first = jobs.claim(&job, slot, at(8, 10)).unwrap();
        assert!(first.is_some());
        let second = jobs.claim(&job, slot, at(8, 10)).unwrap();
        assert!(second.is_none(), "the same slot must not run twice");
    }

    #[test]
    fn a_failure_comes_back_on_its_own_schedule() {
        let jobs = manager();
        let job = jobs
            .create(
                NewJob::new("flaky", "every 1h").payload("check").retries(2),
                at(8, 0),
            )
            .unwrap();
        let slot = job.next_run_ms.unwrap();
        let claimed = jobs.claim(&job, slot, at(8, 1)).unwrap().unwrap();
        let settled = jobs
            .settle(&claimed.job, &claimed.run, false, "", "boom", at(8, 2))
            .unwrap();
        assert_eq!(settled.retry_at, Some(at(8, 2) + 30_000));
        let stored = jobs.find("flaky").unwrap();
        assert_eq!(stored.next_run_ms, settled.retry_at);
        assert!(stored.enabled, "a job with retries left stays armed");
    }

    #[test]
    fn only_a_failed_settle_emits_the_job_failed_signal() {
        let jobs = manager();
        let job = jobs
            .create(NewJob::new("source", "every 1h").payload("check"), at(8, 0))
            .unwrap();

        // An ok run is not a failure.
        let slot = job.next_run_ms.unwrap();
        let ok = jobs.claim(&job, slot, at(8, 1)).unwrap().unwrap();
        jobs.settle(&ok.job, &ok.run, true, "fine", "", at(8, 2))
            .unwrap();
        assert!(
            !jobs
                .store()
                .events_after(0)
                .unwrap()
                .iter()
                .any(|row| row.kind == "job.failed"),
            "an ok settle must not wake `on job.failed`"
        );

        // A failed settle is one, named by the job id the subscription uses.
        let job = jobs.find("source").unwrap();
        let slot = job.next_run_ms.unwrap();
        let bad = jobs.claim(&job, slot, at(9, 0)).unwrap().unwrap();
        jobs.settle(&bad.job, &bad.run, false, "", "boom", at(9, 1))
            .unwrap();
        let events = jobs.store().events_after(0).unwrap();
        let failed: Vec<_> = events
            .iter()
            .filter(|row| row.kind == "job.failed")
            .collect();
        assert_eq!(failed.len(), 1, "{events:?}");
        assert_eq!(failed[0].subject, bad.job.id);

        // Cancellation is an operator decision, not a failure, so it stays silent too.
        let other = jobs
            .create(NewJob::new("other", "every 1h").payload("check"), at(8, 0))
            .unwrap();
        let slot = other.next_run_ms.unwrap();
        let cancelled = jobs.claim(&other, slot, at(9, 0)).unwrap().unwrap();
        jobs.settle_cancelled(&cancelled.job, &cancelled.run, "", "cancelled", at(9, 1))
            .unwrap();
        assert!(
            !jobs
                .store()
                .events_after(0)
                .unwrap()
                .iter()
                .any(|row| row.kind == "job.failed" && row.subject == other.id)
        );
    }

    #[test]
    fn retries_climb_the_backoff_ladder_and_stop_after_the_budget() {
        let jobs = manager();
        let job = jobs
            .create(
                NewJob::new("ladder", "every 1h")
                    .payload("check")
                    .retries(2),
                at(8, 0),
            )
            .unwrap();
        let slot = job.next_run_ms.unwrap();
        let first = jobs.claim(&job, slot, at(8, 1)).unwrap().unwrap();
        let first = jobs
            .settle(&first.job, &first.run, false, "", "boom", at(8, 2))
            .unwrap();
        assert_eq!(first.retry_at, Some(at(8, 2) + 30_000));

        // A retry is a new slot, so it must be claimed as the retry slot rather
        // than the original one; the attempt budget still has to advance.
        let retry_job = jobs.find("ladder").unwrap();
        let second = jobs
            .claim(&retry_job, first.retry_at.unwrap(), at(8, 3))
            .unwrap()
            .unwrap();
        let second = jobs
            .settle(&second.job, &second.run, false, "", "boom", at(8, 4))
            .unwrap();
        assert_eq!(
            second.retry_at,
            Some(at(8, 4) + 60_000),
            "the second retry waits longer instead of the first step forever"
        );

        let retry_job = jobs.find("ladder").unwrap();
        let third = jobs
            .claim(&retry_job, second.retry_at.unwrap(), at(8, 5))
            .unwrap()
            .unwrap();
        let third = jobs
            .settle(&third.job, &third.run, false, "", "boom", at(8, 6))
            .unwrap();
        assert_eq!(third.retry_at, None, "the retry budget is spent");
    }

    #[test]
    fn a_one_time_job_switches_itself_off_when_it_is_done() {
        let jobs = manager();
        let now = at(8, 0);
        let job = jobs
            .create(NewJob::new("remind", "in 30m").payload("stand up"), now)
            .unwrap();
        assert_eq!(job.next_run_ms, Some(now + 1_800_000));
        let slot = job.next_run_ms.unwrap();
        let claimed = jobs.claim(&job, slot, at(8, 30)).unwrap().unwrap();
        let settled = jobs
            .settle(&claimed.job, &claimed.run, true, "done", "", at(8, 31))
            .unwrap();
        assert!(settled.disabled);
        assert!(!jobs.find("remind").unwrap().enabled);
    }

    #[test]
    fn pausing_and_resuming_does_not_fire_the_old_backlog() {
        let jobs = manager();
        let job = jobs
            .create(NewJob::new("poll", "every 10m").payload("ping"), at(8, 0))
            .unwrap();
        jobs.enable(&job.id, false, at(8, 1)).unwrap();
        let resumed = jobs.enable("poll", true, at(12, 0)).unwrap();
        assert_eq!(resumed.next_run_ms, Some(at(12, 10)));
        assert!(resumed.enabled);
    }

    #[test]
    fn an_ambiguous_prefix_names_the_jobs_it_could_mean() {
        let jobs = manager();
        jobs.create(
            NewJob::new("report morning", "0 9 * * *").payload("a"),
            at(8, 0),
        )
        .unwrap();
        jobs.create(
            NewJob::new("report evening", "0 21 * * *").payload("b"),
            at(8, 0),
        )
        .unwrap();
        let err = jobs.find("report").unwrap_err();
        assert!(matches!(err, ManagerError::Ambiguous(..)), "{err}");
        assert!(err.to_string().contains("report morning"), "{err}");
    }

    #[test]
    fn running_now_brings_the_next_slot_forward() {
        let jobs = manager();
        let job = jobs
            .create(NewJob::new("poll", "every 1h").payload("ping"), at(8, 0))
            .unwrap();
        let moved = jobs.run_now("poll", at(8, 5)).unwrap();
        assert_eq!(moved.next_run_ms, Some(at(8, 5)));
        assert_eq!(jobs.find(&job.id).unwrap().next_run_ms, Some(at(8, 5)));
    }

    #[test]
    fn an_event_job_is_armed_without_a_slot_and_stays_armed_after_it_runs() {
        let jobs = manager();
        let job = jobs
            .create(
                NewJob::new("on mail", "on postbox:ses_1")
                    .mode(JobMode::Script)
                    .payload("echo hi"),
                at(8, 0),
            )
            .unwrap();
        assert!(job.enabled);
        assert!(job.next_run_ms.is_none(), "no clock slot for an event job");
        let trigger = jobs.trigger_of(&job).unwrap();
        assert_eq!(trigger.describe(), "postbox:ses_1");

        // A fire claims a slot like any other, and settling must not retire the subscription.
        store_run_and_settle(&jobs, &job);
        let after = jobs.find(&job.id).unwrap();
        assert!(after.enabled, "an event job is never done waiting");
        assert!(after.next_run_ms.is_none());
    }

    #[test]
    fn a_schedule_explains_itself_in_one_sentence() {
        for (spec, expected) in [
            ("every 10m", "every 10 minutes"),
            ("every 90m", "every 1 hour 30 minutes"),
            ("in 30m", "once, 30 minutes from creation"),
            ("once 2h", "once, 2 hours from creation"),
            ("at 2026-11-05 09:00", "once, at 2026-11-05 09:00"),
            ("0 9 * * *", "cron 0 9 * * * (09:00 daily)"),
            ("*/15 * * * *", "cron */15 * * * * (every 15 minutes)"),
            ("0 9 * * 1-5", "cron 0 9 * * 1-5 (09:00 weekdays)"),
            ("0 9 * * mon-fri", "cron 0 9 * * mon-fri (09:00 weekdays)"),
            ("0 9 1 * *", "cron 0 9 1 * *"),
            ("*/7 * * * *", "cron */7 * * * *"),
            ("on postbox", "when postbox fires"),
            (
                "on file.changed:/tmp/Notes.TXT",
                "when file.changed:/tmp/Notes.TXT fires",
            ),
        ] {
            assert_eq!(
                explain_schedule(spec),
                Some(expected.to_string()),
                "explaining `{spec}`"
            );
        }

        for spec in [
            "",
            "every 0m",
            "in 0m",
            "0 25 * * *",
            "* * *",
            "at next tuesday",
            "on smoke-signal",
            "*/10 * * * * *",
        ] {
            assert_eq!(explain_schedule(spec), None, "`{spec}` is not a schedule");
        }
    }

    fn store_run_and_settle(jobs: &JobManager, job: &crate::store::Job) {
        let slot = at(8, 30);
        // What the daemon does when the event lands: arm the job, then claim the slot it woke for.
        jobs.store()
            .set_next_run(&job.id, Some(slot), slot)
            .unwrap();
        let armed = jobs.find(&job.id).unwrap();
        let claimed = jobs
            .claim(&armed, slot, slot)
            .unwrap()
            .expect("the armed slot is claimable");
        jobs.settle(&claimed.job, &claimed.run, true, "ok", "", slot)
            .unwrap();
    }
}
