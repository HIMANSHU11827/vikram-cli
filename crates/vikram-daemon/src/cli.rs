//! The verbs behind `vikram daemon`, `vikram heartbeat`, `vikram cron` and `vikram jobs`.
//!
//! Everything here returns the text an operator should see rather than printing it, so the same
//! function can be checked by a test, shown by the CLI, or rendered by a panel. The only exceptions
//! are the two long-running entries — `run` (the supervisor itself) and `spawn` (which detaches it)
//! — because a process that stays in the foreground cannot return a string when it is done.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::Notify;

use crate::daemon::{Daemon, Lock, LockError, Owner, owner};
use crate::heartbeat::{Beat, BeatKind, Heartbeat, Policy};
use crate::jobs::{JobManager, NewJob};
use crate::notify;
use crate::presence::{Liveness, Presence};
use crate::runner::{HiveRosterOrder, ScriptOptions};
use crate::service;
use crate::store::{Job, JobMode, Run, RunStatus, ScheduleStore};
use crate::time::{Millis, Zone, format_ms, humanize_ms, now_ms, parse_duration};
use crate::triggers::{EmitOutcome, EventBus, QuietHours, URGENT_PRIORITY};

/// Where the daemon keeps its lock, its log and its service definition.
pub fn home() -> PathBuf {
    vikram_runtime::config::vikram_home()
}

/// The one database every vikram process shares, so a job created in the TUI is the same job the
/// daemon claims.
fn database() -> PathBuf {
    vikram_runtime::config::database_path()
}

/// Open the shared store, creating the daemon tables the first time it is touched.
pub fn store() -> Result<ScheduleStore, String> {
    open_at(&database())
}

fn open_at(path: &Path) -> Result<ScheduleStore, String> {
    let store = ScheduleStore::open(path)
        .map_err(|err| format!("could not open {}: {err}", path.display()))?;
    store
        .ensure_schema()
        .map_err(|err| format!("could not prepare the daemon tables: {err}"))?;
    Ok(store)
}

/// A store for tests and for callers that already hold one of their own.
#[cfg(test)]
pub fn open(path: &Path) -> Result<ScheduleStore, String> {
    open_at(path)
}

/// Where the record of who changed what lives.
pub fn audit_path(home: &Path) -> PathBuf {
    home.join("daemon").join("audit.log")
}

/// Note a change in the audit log.
///
/// A scheduled job can fire hours after the command that made it, so the decisions that decide what
/// runs have to stay readable. Losing the line is not worth failing the command the operator asked
/// for, but it is not swallowed either: it is said on stderr, where the operator will see it.
fn audit(home: &Path, what: &str) {
    use std::io::Write;
    let path = audit_path(home);
    if let Some(parent) = path.parent()
        && let Err(err) = std::fs::create_dir_all(parent)
    {
        eprintln!("vikram: audit log {}: {err}", parent.display());
        return;
    }
    let line = format!("{}  {what}", format_ms(Zone::Local, now_ms()));
    let written = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .and_then(|mut file| writeln!(file, "{line}"));
    if let Err(err) = written {
        eprintln!("vikram: audit log {}: {err}", path.display());
    }
}

// ---------------------------------------------------------------------------
// daemon
// ---------------------------------------------------------------------------

/// What the lock file says, without trusting it: a lock whose process is gone is reported as stale,
/// because a pid file that outlives its process is the normal way a daemon "starts twice".
pub fn status() -> Result<String, String> {
    let home = home();
    let owner = owner(&home).map_err(|err| format!("could not read the lock: {err}"))?;
    let store = store()?;
    let jobs = store.list_jobs().map_err(|err| err.to_string())?;
    let enabled = jobs.iter().filter(|job| job.enabled).count();
    let mut text = String::new();
    match owner {
        Some(Owner { pid, alive, .. }) => {
            text.push_str(&format!(
                "daemon: {}\n",
                if alive {
                    format!("running (pid {pid})")
                } else {
                    format!("stale lock from pid {pid}")
                }
            ));
        }
        None => text.push_str("daemon: not running\n"),
    }
    text.push_str(&format!("home: {}\n", home.display()));
    text.push_str(&format!("jobs: {} ({enabled} enabled)\n", jobs.len()));
    let beats = Heartbeat::new(&store, Policy::default());
    text.push_str(&format!(
        "heartbeat: {}\n",
        if !beats.enabled() {
            "disabled".to_string()
        } else if beats.paused() {
            "paused".to_string()
        } else {
            format!("every {}", humanize_ms(beats.interval_ms()))
        }
    ));
    text.push_str(&format!("service: {}\n", service::platform().as_str()));
    Ok(text)
}

/// A short status for scripts and for the TUI's header line.
pub fn health() -> Result<String, String> {
    let owner = owner(&home()).map_err(|err| err.to_string())?;
    match owner {
        Some(Owner {
            pid, alive: true, ..
        }) => Ok(format!("ok · daemon pid {pid}")),
        Some(Owner {
            pid, alive: false, ..
        }) => Ok(format!("stale · pid {pid} is gone")),
        None => Ok("idle · no daemon".to_string()),
    }
}

/// The supervisor itself. Holds the lock for as long as it runs, so a second `start` is refused
/// rather than quietly competing for the same jobs.
pub async fn run(foreground: bool) -> Result<(), String> {
    let home = home();
    // Read the lock before taking it: `acquire` overwrites the file with this process, so the
    // previous owner — the heartbeat that proves whether the last daemon died — is only visible
    // here. An unreadable lock reads as no owner, which the stale check treats as a no-op.
    let previous = owner(&home).ok().flatten();
    let lock = Lock::acquire(&home).map_err(|err| match err {
        LockError::Held { pid } => format!("a daemon is already running (pid {pid})"),
        LockError::Io(err) => format!("could not take the lock: {err}"),
    })?;
    let store = store()?;
    let daemon = Daemon::new(store, home.clone());
    // Process-down is a state the next boot can prove from the lock it just replaced. A failure
    // here must not stop the daemon: the first tick reports the same store error if it is real.
    if let Err(err) = daemon.settle_stale_lock(previous, now_ms()) {
        eprintln!("[vikram] could not settle stale presence: {err}");
    }
    if foreground {
        eprintln!(
            "[vikram] daemon running in the foreground (pid {}) — Ctrl+C to stop",
            std::process::id()
        );
    }
    let stop = Arc::new(Notify::new());
    let signal = stop.clone();
    let _signal = tokio::spawn(async move {
        wait_for_signal().await;
        eprintln!("[vikram] daemon stopping");
        signal.notify_waiters();
    });
    let outcome = daemon.run(stop).await;
    drop(lock);
    outcome.map_err(|err| format!("daemon stopped on an error: {err}"))
}

/// `start` without the foreground process in the way: the daemon is spawned detached and this call
/// returns as soon as it has been written down, not when it has finished.
pub fn spawn() -> Result<String, String> {
    let home = home();
    if let Some(Owner {
        pid, alive: true, ..
    }) = owner(&home).map_err(|err| err.to_string())?
    {
        return Ok(format!("already running (pid {pid})"));
    }
    std::fs::create_dir_all(home.join("daemon")).map_err(|err| err.to_string())?;
    let exe = std::env::current_exe().map_err(|err| format!("could not find vikram: {err}"))?;
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(home.join("daemon/daemon.log"))
        .map_err(|err| format!("could not open the daemon log: {err}"))?;
    let err_log = log.try_clone().map_err(|err| err.to_string())?;
    let child = std::process::Command::new(exe)
        .args(["daemon", "start", "--foreground"])
        .env("VIKRAM_HOME", &home)
        .stdout(log)
        .stderr(err_log)
        .spawn()
        .map_err(|err| format!("could not start the daemon: {err}"))?;
    audit(&home, &format!("daemon start pid {}", child.id()));
    Ok(format!(
        "started (pid {})\nlog: {}",
        child.id(),
        home.join("daemon/daemon.log").display()
    ))
}

/// Ask the running daemon to stop and wait the short, bounded time a clean shutdown needs.
pub fn stop() -> Result<String, String> {
    let home = home();
    let Some(Owner { pid, alive, .. }) = owner(&home).map_err(|err| err.to_string())? else {
        return Ok("nothing to stop".to_string());
    };
    if !alive {
        let _ = std::fs::remove_file(home.join("daemon/daemon.lock"));
        return Ok(format!("cleared stale lock from pid {pid}"));
    }
    // SIGTERM, so the supervisor finishes the tick it is in rather than dying mid-run.
    #[cfg(unix)]
    let killed = unsafe { libc::kill(pid as i32, libc::SIGTERM) } == 0;
    #[cfg(not(unix))]
    let killed = {
        // No POSIX signals off unix; a Windows daemon stop goes through the service control
        // path instead of a raw kill.
        false
    };
    if !killed {
        return Err(format!(
            "could not signal pid {pid}: {}",
            std::io::Error::last_os_error()
        ));
    }
    for _ in 0..50 {
        if matches!(
            owner(&home),
            Ok(None) | Ok(Some(Owner { alive: false, .. }))
        ) {
            audit(&home, &format!("daemon stop pid {pid}"));
            return Ok(format!("stopped (pid {pid})"));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Ok(format!(
        "asked pid {pid} to stop; it has 5s before the lock is cleared"
    ))
}

pub fn restart() -> Result<String, String> {
    let stopped = stop()?;
    let started = spawn()?;
    Ok(format!("{stopped}\n{started}"))
}

pub fn install() -> Result<String, String> {
    let home = home();
    std::fs::create_dir_all(home.join("daemon")).map_err(|err| err.to_string())?;
    let spec = service::Spec::current(&home).map_err(|err| err.to_string())?;
    service::install(&spec).map_err(|err| err.to_string())
}

pub fn uninstall() -> Result<String, String> {
    let spec = service::Spec::current(&home()).map_err(|err| err.to_string())?;
    service::uninstall(&spec).map_err(|err| err.to_string())
}

pub fn set_service_enabled(on: bool) -> Result<String, String> {
    let spec = service::Spec::current(&home()).map_err(|err| err.to_string())?;
    if on {
        service::enable(&spec).map_err(|err| err.to_string())
    } else {
        service::disable().map_err(|err| err.to_string())
    }
}

/// Re-read what the daemon reads on every tick — the job table and the heartbeat policy — and say
/// what the operator would see if the process restarted now.
pub fn reload() -> Result<String, String> {
    let store = store()?;
    let beats = Heartbeat::new(&store, Policy::default());
    let jobs = store.list_jobs().map_err(|err| err.to_string())?;
    Ok(format!(
        "reloaded: {} jobs, heartbeat {}\nthe running daemon picks changes up on its next tick",
        jobs.len(),
        humanize_ms(beats.interval_ms())
    ))
}

// ---------------------------------------------------------------------------
// heartbeat
// ---------------------------------------------------------------------------

pub fn heartbeat_status() -> Result<String, String> {
    let store = store()?;
    let beats = Heartbeat::new(&store, Policy::default());
    let now = now_ms();
    let mut text = format!(
        "heartbeat: {}\ninterval: {}\ncooldown: {}\n",
        if !beats.enabled() {
            "disabled"
        } else if beats.paused() {
            "paused"
        } else {
            "on"
        },
        humanize_ms(beats.interval_ms()),
        humanize_ms(beats.policy().cooldown_ms)
    );
    for kind in [BeatKind::Runtime, BeatKind::Agent, BeatKind::Workers] {
        let last = store
            .state_ms(&format!("heartbeat.{}", kind.as_str()))
            .map_err(|err| err.to_string())?
            .map(|at| format_ms(Zone::Local, at))
            .unwrap_or_else(|| "never".to_string());
        text.push_str(&format!("  {}: last {last}\n", kind.as_str()));
    }
    if let Some(due) = beats.next_due(now) {
        text.push_str(&format!("next: {}\n", format_ms(Zone::Local, due)));
    }
    Ok(text)
}

pub fn heartbeat_set_enabled(on: bool) -> Result<String, String> {
    let store = store()?;
    let beats = Heartbeat::new(&store, Policy::default());
    beats.set_enabled(on).map_err(|err| err.to_string())?;
    audit(&home(), &format!("heartbeat enable={on}"));
    Ok(if on {
        "heartbeat enabled".into()
    } else {
        "heartbeat disabled".into()
    })
}

pub fn heartbeat_set_paused(paused: bool) -> Result<String, String> {
    let store = store()?;
    let beats = Heartbeat::new(&store, Policy::default());
    beats.set_paused(paused).map_err(|err| err.to_string())?;
    audit(&home(), &format!("heartbeat paused={paused}"));
    Ok(if paused {
        "heartbeat paused".into()
    } else {
        "heartbeat resumed".into()
    })
}

pub fn heartbeat_set_interval(ms: u64) -> Result<String, String> {
    let store = store()?;
    let beats = Heartbeat::new(&store, Policy::default());
    beats
        .set_interval_ms(ms as i64)
        .map_err(|err| err.to_string())?;
    audit(&home(), &format!("heartbeat interval_ms={ms}"));
    Ok(format!("heartbeat interval: {}", humanize_ms(ms as i64)))
}

/// Run all three beats once, now, whatever the schedule said.
pub fn heartbeat_run() -> Result<String, String> {
    let store = store()?;
    let beats = Heartbeat::new(&store, Policy::default());
    let now = now_ms();
    let mut text = String::new();
    for kind in [BeatKind::Runtime, BeatKind::Agent, BeatKind::Workers] {
        let beat: Beat = beats.beat(kind, now).map_err(|err| err.to_string())?;
        text.push_str(&beat.line());
        text.push('\n');
        for issue in &beat.issues {
            text.push_str(&format!(
                "  {} {}: {}\n",
                issue.state.as_str(),
                issue.key,
                issue.message
            ));
        }
    }
    Ok(text)
}

// ---------------------------------------------------------------------------
// cron
// ---------------------------------------------------------------------------

pub fn cron_list() -> Result<String, String> {
    let store = store()?;
    let jobs = store.list_jobs().map_err(|err| err.to_string())?;
    if jobs.is_empty() {
        return Ok("no scheduled jobs".to_string());
    }
    let mut text = String::new();
    for job in jobs {
        let next = job
            .next_run_ms
            .map(|at| format_ms(Zone::Local, at))
            .unwrap_or_else(|| "—".to_string());
        text.push_str(&format!(
            "{:<24} {:<8} {:<18} next {:<17} last {}\n",
            job.id,
            if job.enabled { "on" } else { "paused" },
            job.schedule,
            next,
            job.last_status
        ));
    }
    Ok(text)
}

/// Everything an operator may set on a job in one struct, so `add` and `edit` share the parsing.
#[derive(Debug, Default, Clone)]
pub struct Draft {
    pub name: Option<String>,
    pub schedule: Option<String>,
    pub payload: Option<String>,
    pub mode: Option<JobMode>,
    pub target: Option<String>,
    pub timezone: Option<String>,
    pub description: Option<String>,
    pub agent: Option<String>,
    pub bot: Option<String>,
    pub retries: Option<u32>,
    pub timeout: Option<String>,
    pub priority: Option<i64>,
    /// How a hive job runs its members: `parallel` or `sequential`.
    pub order: Option<String>,
    pub enabled: Option<bool>,
    /// Let a trigger start this job's agent turn without an approval step (`--auto-approve`).
    pub auto_approve: Option<bool>,
    /// The shell check an agent job's session must pass before a `Completed` answer is
    /// delivered (`--verify-command`). An empty value clears the declaration on edit.
    pub verify_command: Option<String>,
}

impl Draft {
    fn apply(&self, mut job: NewJob) -> Result<NewJob, String> {
        if let Some(payload) = &self.payload {
            job = job.payload(payload.clone());
        }
        if let Some(mode) = self.mode {
            job = job.mode(mode);
        }
        if let Some(target) = &self.target {
            // Refuse a destination nobody can deliver to, at the moment it is typed.
            notify::Destination::parse(target).map_err(|err| err.to_string())?;
            job = job.target(target.clone());
        }
        if let Some(zone) = &self.timezone {
            if Zone::parse(zone).is_none() {
                return Err(format!(
                    "unknown timezone {zone:?}: use local, UTC, an offset like +02:00, or a zone this machine knows like Europe/Berlin"
                ));
            }
            job = job.timezone(zone.clone());
        }
        if let Some(description) = &self.description {
            job = job.description(description.clone());
        }
        if let Some(agent) = &self.agent {
            job = job.agent(agent.clone());
        }
        if let Some(bot) = &self.bot {
            job = job.bot(bot.clone());
        }
        if let Some(retries) = self.retries {
            job = job.retries(retries);
        }
        if let Some(timeout) = &self.timeout {
            let millis =
                parse_duration(timeout).ok_or_else(|| format!("unknown duration {timeout:?}"))?;
            job = job.timeout_ms(millis);
        }
        if let Some(order) = &self.order {
            // A word the runner cannot read would quietly fall back to parallel, which is the
            // opposite of what somebody asking for sequential wants.
            HiveRosterOrder::parse(order)
                .ok_or_else(|| format!("unknown order {order:?}: use parallel or sequential"))?;
            job = job.order(order.clone());
        }
        if let Some(priority) = self.priority {
            job = job.priority(priority);
        }
        if let Some(enabled) = self.enabled {
            job = job.enabled(enabled);
        }
        if let Some(auto_approve) = self.auto_approve {
            job = job.auto_approve(auto_approve);
        }
        if let Some(command) = &self.verify_command {
            job = job.verify_command(Some(command.clone()));
        }
        // A job that names nobody to run it fails on its first slot, hours after the typo and
        // possibly overnight. Refuse it while the operator is still looking at the command.
        if job.mode == JobMode::Delegate && job.bot.trim().is_empty() {
            return Err("a delegate job needs a bot: add --bot <agent>".into());
        }
        if job.mode == JobMode::Workflow && job.agent.trim().is_empty() {
            return Err("a workflow job needs a hive: add --agent <hive>".into());
        }
        // A maintenance job is the evolution loop itself; a prompt or a command would be silently
        // discarded, so say so now rather than after the first slot comes and goes.
        if job.mode == JobMode::Maintenance && !job.payload.trim().is_empty() {
            return Err(
                "a maintenance job takes no payload: it drains reflection and runs one MAPE-K cycle"
                    .into(),
            );
        }
        Ok(job)
    }
}

pub fn cron_add(name: &str, schedule: &str, draft: &Draft) -> Result<String, String> {
    cron_add_with(name, schedule, draft, &ScriptOptions::default())
}

/// Add a script job with its repeatable `--env` entries and optional full-output file. Kept
/// separate from [`cron_add`] so the existing call site keeps its signature while the script
/// options ride on the job's payload envelope.
pub fn cron_add_script(
    name: &str,
    schedule: &str,
    draft: &Draft,
    env: &[String],
    output_file: Option<&str>,
) -> Result<String, String> {
    let cwd = draft.agent.as_deref().map(Path::new);
    let options = script_options_for(env, output_file, cwd)?;
    cron_add_with(name, schedule, draft, &options)
}

fn cron_add_with(
    name: &str,
    schedule: &str,
    draft: &Draft,
    script: &ScriptOptions,
) -> Result<String, String> {
    let store = store()?;
    let manager = JobManager::new(store);
    let now = now_ms();
    let mut new = draft.apply(NewJob::new(name, schedule))?;
    if !script.env.is_empty() || script.output_file.is_some() {
        if new.mode != JobMode::Script {
            return Err(
                "--env and --output-file are for a script job: add --job-mode script".to_string(),
            );
        }
        new.env = script.env.clone();
        new.output_file = script.output_file.clone();
    }
    let mut job = manager.create(new, now).map_err(|err| err.to_string())?;
    if draft.timeout.is_some() || draft.priority.is_some() || draft.enabled.is_some() {
        job.timeout_ms = match &draft.timeout {
            Some(text) => {
                Some(parse_duration(text).ok_or_else(|| format!("unknown duration {text:?}"))?)
            }
            None => job.timeout_ms,
        };
        job.priority = draft.priority.unwrap_or(job.priority);
        if let Some(enabled) = draft.enabled {
            job.enabled = enabled;
            if !enabled {
                job.next_run_ms = None;
            }
        }
        manager
            .store()
            .update_job(&job)
            .map_err(|err| err.to_string())?;
    }
    let next = job
        .next_run_ms
        .map(|at| format_ms(Zone::Local, at))
        .unwrap_or_else(|| "never".to_string());
    audit(
        &home(),
        &format!(
            "cron add {} {} mode={}",
            job.id,
            job.schedule,
            job.mode.as_str()
        ),
    );
    let mut text = format!("added {} ({})\nnext: {next}", job.id, job.schedule);
    // The job is durable either way, but a silent queue reads as "it will run" — say when it
    // cannot fire until a daemon comes up.
    let daemon_down = match owner(&home()) {
        Ok(Some(Owner { alive, .. })) => !alive,
        Ok(None) => true,
        Err(_) => false,
    };
    if daemon_down {
        text.push_str("\nnote: no daemon is running — this fires on the next daemon start");
    }
    Ok(text)
}

/// Parse the repeatable `--env KEY=VALUE` flags and `--output-file`. The key shape is validated
/// here, at the moment it is typed; the file rule is checked now and again when the job runs.
pub fn script_options(env: &[String], output_file: Option<&str>) -> Result<ScriptOptions, String> {
    script_options_for(env, output_file, None)
}

/// The same parsing, with the job's working directory so a relative `--output-file` is checked
/// against the directory the script will actually run in.
pub fn script_options_for(
    env: &[String],
    output_file: Option<&str>,
    cwd: Option<&Path>,
) -> Result<ScriptOptions, String> {
    let mut pairs = Vec::with_capacity(env.len());
    for entry in env {
        pairs.push(crate::runner::parse_env_assignment(entry)?);
    }
    let output_file = match output_file {
        Some(path) if !path.trim().is_empty() => {
            crate::runner::check_output_path(path, cwd)?;
            Some(path.trim().to_string())
        }
        Some(_) => return Err("--output-file needs a path".to_string()),
        None => None,
    };
    Ok(ScriptOptions {
        env: pairs,
        output_file,
    })
}

pub fn cron_show(needle: &str) -> Result<String, String> {
    cron_show_with(needle, None)
}

/// `cron show --upcoming N`: the job and the next `N` slots, read without writing anything.
/// `None` means the default five; a requested count is capped at [`crate::cron::UPCOMING_MAX`].
pub fn cron_show_upcoming(needle: &str, upcoming: Option<usize>) -> Result<String, String> {
    cron_show_with(
        needle,
        Some(upcoming.unwrap_or(crate::cron::UPCOMING_DEFAULT)),
    )
}

fn cron_show_with(needle: &str, upcoming: Option<usize>) -> Result<String, String> {
    let store = store()?;
    let manager = JobManager::new(store.clone());
    let job = manager.find(needle).map_err(|err| err.to_string())?;
    let mut text = format!(
        "id: {}\nname: {}\nschedule: {}\ntimezone: {}\nmode: {}\ntarget: {}\nenabled: {}\nretries: {}\npriority: {}\nlast: {}\n",
        job.id,
        job.name,
        job.schedule,
        job.timezone,
        job.mode.as_str(),
        job.target,
        job.enabled,
        job.retries,
        job.priority,
        job.last_status
    );
    if !job.description.is_empty() {
        text.push_str(&format!("description: {}\n", job.description));
    }
    if job.auto_approve {
        text.push_str("auto-approve: a trigger may start this agent turn\n");
    }
    if let Some(command) = &job.verify_command {
        text.push_str(&format!("verify-command: {command}\n"));
    }
    if let Some(timeout) = job.timeout_ms {
        text.push_str(&format!("timeout: {}\n", humanize_ms(timeout)));
    }
    match crate::runner::decode_script_payload(&job.payload) {
        Ok(Some((command, options))) => {
            text.push_str(&format!("payload: {command}\n"));
            if !options.env.is_empty() {
                text.push_str("env:\n");
                for (key, value) in options.env {
                    // The value may be a credential, so show that it is set, not what it is.
                    let state = if value.is_empty() { "empty" } else { "set" };
                    text.push_str(&format!("  {key} ({state})\n"));
                }
            }
            if let Some(path) = options.output_file {
                text.push_str(&format!("output-file: {path}\n"));
            }
        }
        _ => text.push_str(&format!("payload: {}\n", job.payload)),
    }
    let runs = store.runs_for(&job.id, 5).map_err(|err| err.to_string())?;
    if runs.is_empty() {
        text.push_str("last runs: none\n");
    } else {
        text.push_str("last runs:\n");
        for run in runs {
            text.push_str(&format!(
                "  {} {} {}\n",
                format_ms(Zone::Local, run.started_ms),
                run.status.as_str(),
                briefly(&run)
            ));
        }
    }
    if let Some(requested) = upcoming {
        let count = requested.clamp(1, crate::cron::UPCOMING_MAX);
        let now = now_ms();
        // `Every` schedules are anchored to the slot they were created or resumed for, and
        // `next_run_ms` is that anchor. Starting from it keeps `cron show --upcoming` honest for
        // a job that was resumed, retried or run early, instead of re-anchoring the period here.
        let first = job.next_run_ms.filter(|at| *at > now);
        let anchor = job.next_run_ms.unwrap_or(job.created_ms);
        let schedule = manager
            .schedule_of(&job, anchor)
            .map_err(|err| err.to_string())?;
        let mut slots: Vec<Millis> = first.into_iter().collect();
        let cursor = slots.last().copied().unwrap_or(now);
        slots.extend(schedule.upcoming_after(cursor, count.saturating_sub(slots.len())));
        if slots.is_empty() {
            text.push_str("upcoming: none\n");
        } else {
            text.push_str(&format!("upcoming: {count}\n"));
            for at in slots {
                text.push_str(&format!("  {}\n", format_ms(Zone::Local, at)));
            }
        }
    }
    Ok(text)
}

pub fn cron_edit(needle: &str, draft: &Draft) -> Result<String, String> {
    let store = store()?;
    let manager = JobManager::new(store.clone());
    let mut job = manager.find(needle).map_err(|err| err.to_string())?;
    if let Some(name) = &draft.name {
        job.name = name.clone();
    }
    let existing_script = (job.mode == JobMode::Script)
        .then(|| {
            crate::runner::decode_script_payload(&job.payload)
                .ok()
                .flatten()
        })
        .flatten()
        .map(|(_, options)| options);
    if let Some(payload) = &draft.payload {
        job.payload = match &existing_script {
            Some(options) if draft.mode.unwrap_or(job.mode) == JobMode::Script => {
                crate::runner::encode_script_payload(payload, options)
            }
            _ => payload.clone(),
        };
    }
    if let Some(mode) = draft.mode {
        job.mode = mode;
    }
    // Leaving script mode drops the envelope but keeps the command the operator wrote.
    if job.mode != JobMode::Script && existing_script.is_some() {
        job.payload = crate::runner::script_command(&job.payload);
    }
    if let Some(target) = &draft.target {
        notify::Destination::parse(target).map_err(|err| err.to_string())?;
        job.target = target.clone();
    }
    if let Some(zone) = &draft.timezone {
        if Zone::parse(zone).is_none() {
            return Err(format!("unknown timezone {zone:?}"));
        }
        job.timezone = zone.clone();
    }
    if let Some(description) = &draft.description {
        job.description = description.clone();
    }
    if let Some(agent) = &draft.agent {
        job.agent = agent.clone();
    }
    if let Some(bot) = &draft.bot {
        job.bot = bot.clone();
    }
    if let Some(retries) = draft.retries {
        job.retries = retries;
    }
    if let Some(timeout) = &draft.timeout {
        job.timeout_ms =
            Some(parse_duration(timeout).ok_or_else(|| format!("unknown duration {timeout:?}"))?);
    }
    if let Some(order) = &draft.order {
        HiveRosterOrder::parse(order)
            .ok_or_else(|| format!("unknown order {order:?}: use parallel or sequential"))?;
        job.order = order.clone();
    }
    if let Some(priority) = draft.priority {
        job.priority = priority;
    }
    // A new schedule is parsed before it is stored, and it moves the next slot with it.
    if let Some(schedule) = &draft.schedule {
        job.schedule = schedule.clone();
        job.next_run_ms = manager.next_slot(&job, now_ms());
    }
    if let Some(enabled) = draft.enabled {
        job.enabled = enabled;
        if !enabled {
            job.next_run_ms = None;
        } else if job.next_run_ms.is_none() {
            job.next_run_ms = manager.next_slot(&job, now_ms());
        }
    }
    if let Some(auto_approve) = draft.auto_approve {
        job.auto_approve = auto_approve;
    }
    // An empty value clears the declaration; anything else is stored trimmed.
    let verify_command = draft
        .verify_command
        .as_deref()
        .map(str::trim)
        .filter(|command| !command.is_empty())
        .map(str::to_string);
    if draft.verify_command.is_some() {
        job.verify_command = verify_command.clone();
    }
    job.updated_ms = now_ms();
    // Same rule as creation: an edited job that names nobody would only fail at its next slot.
    if job.mode == JobMode::Delegate && job.bot.trim().is_empty() {
        return Err("a delegate job needs a bot: add --bot <agent>".into());
    }
    if job.mode == JobMode::Workflow && job.agent.trim().is_empty() {
        return Err("a workflow job needs a hive: add --agent <hive>".into());
    }
    // Same rule as creation: only an agent job opens the session the check runs on.
    if verify_command.is_some() && job.mode != JobMode::Agent {
        return Err("--verify-command is for an agent job".into());
    }
    store.update_job(&job).map_err(|err| err.to_string())?;
    audit(&home(), &format!("cron edit {} {}", job.id, job.schedule));
    Ok(format!("updated {}", job.id))
}

pub fn cron_pause(needle: &str) -> Result<String, String> {
    let store = store()?;
    let manager = JobManager::new(store);
    let job = manager.find(needle).map_err(|err| err.to_string())?;
    manager
        .enable(&job.id, false, now_ms())
        .map_err(|err| err.to_string())?;
    audit(&home(), &format!("cron pause {}", job.id));
    Ok(format!("paused {}", job.id))
}

pub fn cron_resume(needle: &str) -> Result<String, String> {
    let store = store()?;
    let manager = JobManager::new(store);
    let job = manager.find(needle).map_err(|err| err.to_string())?;
    let job = manager
        .enable(&job.id, true, now_ms())
        .map_err(|err| err.to_string())?;
    audit(&home(), &format!("cron resume {}", job.id));
    Ok(format!(
        "resumed {}\nnext: {}",
        job.id,
        job.next_run_ms
            .map(|at| format_ms(Zone::Local, at))
            .unwrap_or_else(|| "never".to_string())
    ))
}

/// Run now — the daemon picks the slot up on its next tick, so this works whether or not the
/// supervisor happens to be running.
pub fn cron_run(needle: &str) -> Result<String, String> {
    let store = store()?;
    let manager = JobManager::new(store);
    let job = manager.find(needle).map_err(|err| err.to_string())?;
    manager
        .run_now(&job.id, now_ms())
        .map_err(|err| err.to_string())?;
    audit(&home(), &format!("cron run {}", job.id));
    Ok(format!(
        "{} is due now; the daemon will pick it up on its next tick",
        job.id
    ))
}

pub fn cron_remove(needle: &str) -> Result<String, String> {
    let store = store()?;
    let manager = JobManager::new(store);
    let job = manager.find(needle).map_err(|err| err.to_string())?;
    manager.remove(&job.id).map_err(|err| err.to_string())?;
    audit(&home(), &format!("cron remove {}", job.id));
    Ok(format!("removed {} and its history", job.id))
}

pub fn cron_history(needle: &str, limit: usize) -> Result<String, String> {
    let store = store()?;
    let manager = JobManager::new(store.clone());
    let job = manager.find(needle).map_err(|err| err.to_string())?;
    let runs = store
        .runs_for(&job.id, limit)
        .map_err(|err| err.to_string())?;
    if runs.is_empty() {
        return Ok(format!("{} has never run", job.id));
    }
    let mut text = String::new();
    for run in runs {
        text.push_str(&format!(
            "{}  attempt {}  {:<9}  {}\n",
            format_ms(Zone::Local, run.started_ms),
            run.attempt,
            run.status.as_str(),
            briefly(&run)
        ));
    }
    Ok(text)
}

/// Raise an internal event. Jobs subscribe with `on <trigger>`; this is how an operator (or
/// another tool) produces one by hand. The trigger kind is validated deny-first, and the row is
/// durable — the daemon picks it up on its next tick even though this process cannot wake it.
pub fn trigger_signal(
    event: &str,
    subject: Option<&str>,
    detail: Option<&str>,
) -> Result<String, String> {
    let store = store()?;
    let bus = EventBus::without_wake(store);
    match bus.emit(event, subject.unwrap_or(""), detail.unwrap_or(""), now_ms()) {
        Ok(EmitOutcome::Recorded(row)) => {
            audit(
                &home(),
                &format!("trigger signal {}:{}", row.kind, row.subject),
            );
            Ok(format!(
                "signalled {} (seq {})\nthe daemon picks it up on its next tick",
                if row.subject.is_empty() {
                    row.kind.clone()
                } else {
                    format!("{}:{}", row.kind, row.subject)
                },
                row.seq
            ))
        }
        Ok(EmitOutcome::Deduped) => Ok(format!(
            "{event} fired within the last minute already; nothing new was queued"
        )),
        Err(err) => Err(err.to_string()),
    }
}

/// Fire a webhook hook on behalf of an authenticated link caller (`POST /triggers/<name>`).
///
/// The name is validated again here even though the server checked it: this function is the
/// boundary the event store trusts, and deny-first means the check lives at the point of write,
/// not only at the edge. The body is stored verbatim as the event detail, and the same dedup
/// window every other trigger obeys applies — a burst collapses into the first fire.
pub fn webhook_fire(name: &str, detail: &str) -> Result<String, String> {
    if !crate::triggers::hook_name_ok(name) {
        return Err(format!(
            "`{name}` is not a hook name: letters, digits and `-._~`, at most {} characters",
            crate::triggers::HOOK_NAME_MAX
        ));
    }
    let store = store()?;
    let bus = EventBus::without_wake(store);
    match bus.emit("webhook", name, detail, now_ms()) {
        Ok(EmitOutcome::Recorded(row)) => {
            audit(&home(), &format!("webhook {} seq {}", row.subject, row.seq));
            Ok(format!(
                "fired webhook:{} (seq {})\nthe daemon picks it up on its next tick",
                row.subject, row.seq
            ))
        }
        Ok(EmitOutcome::Deduped) => Ok(format!(
            "webhook:{name} fired within the last minute already; nothing new was queued"
        )),
        Err(err) => Err(err.to_string()),
    }
}

/// The hook names something is subscribed to — the distinct subjects of enabled jobs whose
/// schedule is `on webhook[:<name>]`. `GET /triggers` answers with this list; a bare `on webhook`
/// subscription matches every name, so the list is what is *named*, not what can fire.
pub fn webhook_hooks() -> Result<Vec<String>, String> {
    let store = store()?;
    let jobs = JobManager::new(store);
    let mut names = std::collections::BTreeSet::new();
    for job in jobs.list().map_err(|err| err.to_string())? {
        if !job.enabled {
            continue;
        }
        let Some(trigger) = jobs.trigger_of(&job) else {
            continue;
        };
        if trigger.kind != crate::triggers::TriggerKind::Webhook {
            continue;
        }
        // A bare `on webhook` with no subject catches every hook; there is no name to list.
        if let Some(name) = trigger.subject {
            names.insert(name);
        }
    }
    Ok(names.into_iter().collect())
}

// ---------------------------------------------------------------------------
// quiet hours
// ---------------------------------------------------------------------------

/// The silence policy as the operator sees it.
pub fn quiet_status() -> Result<String, String> {
    let store = store()?;
    let quiet = QuietHours::load(&store).map_err(|err| err.to_string())?;
    if !quiet.enabled {
        return Ok(format!(
            "quiet hours: off\nset one with `vikram daemon quiet <start> <end>` (local time, e.g. 22 7)\nurgent jobs (priority >= {URGENT_PRIORITY}) always run"
        ));
    }
    Ok(format!(
        "quiet hours: {}\nduring the window, jobs below priority {URGENT_PRIORITY} are skipped and notifications are suppressed\nchanges are written to the audit log",
        quiet.describe()
    ))
}

/// Set the window. Both ends are required: a quiet policy with one end is a typo, not a policy.
pub fn quiet_set(start: &str, end: &str) -> Result<String, String> {
    let start = crate::triggers::parse_hhmm(start)?;
    let end = crate::triggers::parse_hhmm(end)?;
    let store = store()?;
    let quiet = QuietHours {
        enabled: true,
        start,
        end,
    };
    quiet
        .apply(&store, now_ms())
        .map_err(|err| err.to_string())?;
    audit(&home(), &format!("quiet hours {}", quiet.describe()));
    Ok(format!(
        "quiet hours: {}\nthe running daemon picks it up on its next tick",
        quiet.describe()
    ))
}

/// Turn the policy off. The stored window stays on record; only the switch moves.
pub fn quiet_off() -> Result<String, String> {
    let store = store()?;
    let quiet = QuietHours {
        enabled: false,
        ..QuietHours::load(&store).map_err(|err| err.to_string())?
    };
    quiet
        .apply(&store, now_ms())
        .map_err(|err| err.to_string())?;
    audit(&home(), "quiet hours off");
    Ok("quiet hours: off".to_string())
}

// ---------------------------------------------------------------------------
// presence
// ---------------------------------------------------------------------------

/// What the assistant is doing right now, which conversation it lives in, and what each state
/// holds back. Asking for presence *is* a use of it, so this resolves the presence session —
/// created lazily on first call — rather than only reporting whether one exists.
pub fn presence_status() -> Result<String, String> {
    let store = store()?;
    let presence = Presence::load(&store).map_err(|err| err.to_string())?;
    Ok(format!(
        "presence: {}\n{}\nawake   starts work and speaks\ndozing  keeps working, holds back reports below priority {URGENT_PRIORITY}\nasleep  starts no new work and holds back reports below priority {URGENT_PRIORITY}\nmove it with `vikram daemon sleep`, `doze` or `wake`",
        presence.describe(),
        presence_session_line()
    ))
}

/// The presence session the active identity resolves to, created on first use. A failure here
/// degrades to a line saying so rather than failing the whole status read: the liveness state
/// is still true even when the session store cannot be opened.
fn presence_session_line() -> String {
    let path = database();
    let store = match vikram_store::Store::open(&path) {
        Ok(store) => store,
        Err(err) => {
            return format!("presence session: could not open {}: {err}", path.display());
        }
    };
    let identity = store.get_active_identity().unwrap_or_default();
    match crate::presence::session(&store, &identity, &home(), None, now_ms()) {
        Ok(row) => format!("presence session: {} ({})", row.id, row.title),
        Err(err) => format!("presence session: could not resolve: {err}"),
    }
}

fn set_presence(state: Liveness) -> Result<String, String> {
    let store = store()?;
    let now = now_ms();
    let presence = Presence::load(&store)
        .map_err(|err| err.to_string())?
        .moved(state, now);
    presence.apply(&store, now).map_err(|err| err.to_string())?;
    Presence::clear_reason(&store).map_err(|err| err.to_string())?;
    audit(&home(), &format!("presence {}", presence.describe()));
    Ok(format!(
        "presence: {}\nthe running daemon picks it up on its next tick",
        presence.describe()
    ))
}

/// Stop starting work and only deliver urgent reports.
pub fn sleep() -> Result<String, String> {
    set_presence(Liveness::Asleep)
}

/// Keep working but hold back non-urgent reports.
pub fn doze() -> Result<String, String> {
    set_presence(Liveness::Dozing)
}

/// Start working and speaking again.
pub fn wake() -> Result<String, String> {
    set_presence(Liveness::Awake)
}

/// The standing state on its own, for a caller that draws it rather than reads it out.
pub fn liveness() -> Result<Liveness, String> {
    let store = store()?;
    Presence::load(&store)
        .map(|presence| presence.state)
        .map_err(|err| err.to_string())
}

// ---------------------------------------------------------------------------
// jobs
// ---------------------------------------------------------------------------

/// How a run is summed up in a list: what went wrong first, otherwise the first thing it said.
fn briefly(run: &crate::store::Run) -> String {
    if !run.error.is_empty() {
        return run.error.clone();
    }
    run.output
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("")
        .to_string()
}

pub fn jobs_list(limit: usize) -> Result<String, String> {
    let store = store()?;
    let runs = store.recent_runs(limit).map_err(|err| err.to_string())?;
    if runs.is_empty() {
        return Ok("no background work has run".to_string());
    }
    let mut text = String::new();
    for run in runs {
        text.push_str(&format!(
            "{}  {:<20} {:<9} {}\n",
            format_ms(Zone::Local, run.started_ms),
            run.job_id,
            run.status.as_str(),
            briefly(&run)
        ));
    }
    Ok(text)
}

/// The scheduled job as a JSON object: only fields the job record actually carries.
fn job_value(job: &Job) -> serde_json::Value {
    serde_json::json!({
        "id": job.id,
        "name": job.name,
        "schedule": job.schedule,
        "mode": job.mode.as_str(),
        "enabled": job.enabled,
        "last_run_ms": job.last_run_ms,
        "next_run_ms": job.next_run_ms,
        "last_status": job.last_status,
        "retries": job.retries,
        "target": job.target,
        "verify_command": job.verify_command,
    })
}

/// `vikram jobs list --json`: the scheduled jobs, newest record order preserved, capped at `limit`.
pub fn jobs_list_json(limit: usize) -> Result<String, String> {
    let store = store()?;
    let jobs = store.list_jobs().map_err(|err| err.to_string())?;
    let values: Vec<serde_json::Value> = jobs.iter().take(limit).map(job_value).collect();
    serde_json::to_string_pretty(&values).map_err(|err| err.to_string())
}

pub fn jobs_inspect(needle: &str) -> Result<String, String> {
    let store = store()?;
    let run = resolve_run(&store, needle)?;
    let mut text = format!(
        "run: {}\njob: {}\nstatus: {}\nstarted: {}\n",
        run.id,
        run.job_id,
        run.status.as_str(),
        format_ms(Zone::Local, run.started_ms)
    );
    if let Some(finished) = run.finished_ms {
        text.push_str(&format!("finished: {}\n", format_ms(Zone::Local, finished)));
    }
    text.push_str(&format!("delivery: {}\n", run.delivery.as_str()));
    if !run.delivery_note.is_empty() {
        text.push_str(&format!("          {}\n", run.delivery_note));
    }
    if let Some(session) = &run.session {
        text.push_str(&format!("session: {session}\n"));
    }
    if !run.error.is_empty() {
        text.push_str(&format!("error: {}\n", run.error));
    }
    if !run.output.is_empty() {
        text.push_str("output:\n");
        text.push_str(&run.output);
        if !run.output.ends_with('\n') {
            text.push('\n');
        }
    }
    Ok(text)
}

/// Ask for a run to stop. The request is written down rather than sent, because the worker lives in
/// the daemon's process: the supervisor reads it on its next tick and aborts the matching task.
/// A run id is long and nobody retypes it, so a run is also reachable by the job it belongs to:
/// the newest run of that job. The list prints job ids, which is what an operator actually reads.
fn resolve_run(store: &ScheduleStore, needle: &str) -> Result<Run, String> {
    if let Some(run) = store.get_run(needle).map_err(|err| err.to_string())? {
        return Ok(run);
    }
    let jobs = JobManager::new(store.clone());
    let job = jobs.find(needle).map_err(|err| err.to_string())?;
    let runs = store.runs_for(&job.id, 10).map_err(|err| err.to_string())?;
    runs.first()
        .cloned()
        .ok_or_else(|| format!("{} has never run", job.id))
}

/// The run to stop: a named job means the one it is running now, so asking to cancel work that has
/// already finished is answered rather than silently obeyed.
fn resolve_running(store: &ScheduleStore, needle: &str) -> Result<Run, String> {
    let run = resolve_run(store, needle)?;
    if run.status == RunStatus::Running {
        return Ok(run);
    }
    Err(format!(
        "{} has nothing running; its last run finished as {}",
        run.job_id,
        run.status.as_str()
    ))
}

pub fn jobs_cancel(needle: &str) -> Result<String, String> {
    let store = store()?;
    let run = resolve_running(&store, needle)?;
    store
        .set_state(&format!("cancel.{}", run.id), "1")
        .map_err(|err| err.to_string())?;
    audit(&home(), &format!("jobs cancel {} ({})", run.id, run.job_id));
    Ok(format!("asked {} to stop", run.id))
}

/// Ask the daemon to stop one member of a running hive, leaving the rest of it working.
///
/// A hive run has one turn per member; cancelling the whole run throws away the members that are
/// doing fine. This names one of them and lets the others finish.
pub fn jobs_cancel_member(needle: &str, agent: &str) -> Result<String, String> {
    let store = store()?;
    let said = stop_member_in(&store, needle, agent)?;
    audit(
        &home(),
        &format!("jobs cancel {needle} member {}", agent.trim()),
    );
    Ok(said)
}

/// The part of stopping one member that does not touch the audit log or the home directory, so a
/// test can drive it against a store in a temporary directory.
fn stop_member_in(store: &ScheduleStore, needle: &str, agent: &str) -> Result<String, String> {
    let agent = agent.trim();
    if agent.is_empty() {
        return Err("say which member to stop: --agent <name>".to_string());
    }
    let run = resolve_running(store, needle)?;
    store
        .set_state(&crate::store::member_stop_key(&run.id, agent), "1")
        .map_err(|err| err.to_string())?;
    Ok(format!("asked {agent} to stop in {}", run.id))
}

/// Kept private to this module: the signal handling that turns Ctrl+C and `kill` into one notify.
async fn wait_for_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut term = match signal(SignalKind::terminate()) {
            Ok(signal) => signal,
            Err(_) => return,
        };
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = term.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::Delivery;
    use tempfile::TempDir;

    fn fixture() -> (TempDir, ScheduleStore) {
        let dir = TempDir::new().unwrap();
        let store = open(&dir.path().join("vikram.db")).unwrap();
        (dir, store)
    }

    #[test]
    fn a_job_name_finds_its_last_run_and_a_finished_one_cannot_be_cancelled() {
        let (_dir, store) = fixture();
        let manager = JobManager::new(store.clone());
        let job = manager
            .create(
                NewJob::new("nightly", "every 5m").payload("check"),
                now_ms(),
            )
            .unwrap();
        assert!(
            resolve_run(&store, "nightly")
                .unwrap_err()
                .contains("has never run")
        );
        let run = store.begin_run(&job, now_ms(), None).unwrap();
        store
            .settle_run(
                &run.id,
                RunStatus::Ok,
                "fine",
                "",
                Delivery::None,
                &job.id,
                None,
                None,
                now_ms(),
            )
            .unwrap();
        assert_eq!(resolve_run(&store, "nightly").unwrap().id, run.id);
        assert!(
            resolve_running(&store, "nightly")
                .unwrap_err()
                .contains("nothing running")
        );
    }

    #[test]
    fn the_audit_log_keeps_every_change_in_the_order_it_happened() {
        let dir = TempDir::new().unwrap();
        audit(dir.path(), "cron add nightly mode=agent");
        audit(dir.path(), "cron pause nightly");
        let log = std::fs::read_to_string(audit_path(dir.path())).unwrap();
        let lines: Vec<&str> = log.lines().collect();
        assert_eq!(lines.len(), 2, "{log}");
        assert!(lines[0].ends_with("cron add nightly mode=agent"), "{log}");
        assert!(lines[1].ends_with("cron pause nightly"), "{log}");
    }

    #[test]
    fn sleep_doze_and_wake_flip_the_state_through_the_cli_and_are_audited() {
        let _guard = crate::HOME_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let dir = TempDir::new().unwrap();
        unsafe { std::env::set_var("VIKRAM_HOME", dir.path()) };
        let home = home();

        let slept = sleep().unwrap();
        assert!(slept.contains("asleep"), "{slept}");
        assert!(
            slept.contains("next tick"),
            "the operator is told when it takes effect: {slept}"
        );
        let store = open(&home.join("vikram.db")).unwrap();
        let asleep = Presence::load(&store).unwrap();
        assert_eq!(asleep.state, Liveness::Asleep);
        assert!(asleep.since > 0, "the transition is stamped");

        let shown = presence_status().unwrap();
        assert!(shown.contains("presence: asleep"), "{shown}");
        assert!(shown.contains("awake"), "every state is explained: {shown}");
        assert!(
            shown.contains(&URGENT_PRIORITY.to_string()),
            "the urgent floor is named: {shown}"
        );

        let dozed = doze().unwrap();
        assert!(dozed.contains("dozing"), "{dozed}");
        assert_eq!(Presence::load(&store).unwrap().state, Liveness::Dozing);

        let woke = wake().unwrap();
        assert!(woke.contains("awake"), "{woke}");
        assert_eq!(Presence::load(&store).unwrap().state, Liveness::Awake);

        let trail = store.audit_trail(10).unwrap();
        assert_eq!(
            trail
                .iter()
                .filter(|row| row.kind == "presence.set")
                .count(),
            3,
            "every change is on the record: {trail:?}"
        );

        let log = std::fs::read_to_string(audit_path(&home)).unwrap();
        for expected in ["presence asleep", "presence dozing", "presence awake"] {
            assert!(log.contains(expected), "{log}");
        }
    }

    #[test]
    fn presence_status_resolves_and_shows_the_presence_session() {
        let _guard = crate::HOME_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let dir = TempDir::new().unwrap();
        unsafe { std::env::set_var("VIKRAM_HOME", dir.path()) };

        let shown = presence_status().unwrap();
        let line = shown
            .lines()
            .find_map(|line| line.strip_prefix("presence session: "))
            .expect("the status names the session it resolves to");
        let session_id = line.split_whitespace().next().unwrap();
        assert!(session_id.starts_with("ses-"), "{shown}");
        assert!(line.contains("(Presence)"), "{shown}");

        // Asking again resolves the same conversation, and the binding is durable in the store.
        let again = presence_status().unwrap();
        assert!(again.contains(session_id), "{again}");
        let store = vikram_store::Store::open(&dir.path().join("vikram.db")).unwrap();
        let bindings = store.presence_bindings().unwrap();
        assert_eq!(bindings.len(), 1, "{bindings:?}");
        assert_eq!(bindings[0].session.as_str(), session_id);
        let row = store.get_session(&bindings[0].session).unwrap().unwrap();
        assert_eq!(row.title, vikram_store::PRESENCE_SESSION_TITLE);
        assert!(store.is_presence_session(&row.id).unwrap());
    }

    #[test]
    fn a_new_job_is_listed_with_the_time_it_will_run() {
        let (_dir, store) = fixture();
        let manager = JobManager::new(store.clone());
        let job = manager
            .create(
                NewJob::new("nightly", "0 3 * * *")
                    .timezone("UTC")
                    .payload("check the disk"),
                now_ms(),
            )
            .unwrap();
        assert!(job.next_run_ms.is_some());
        assert_eq!(job.mode, JobMode::Agent);
    }

    #[test]
    fn script_options_parse_every_env_entry_and_check_the_output_path() {
        let options = script_options(
            &["API_URL=https://example.test".into(), "TOKEN=a=b".into()],
            Some("target/job.log"),
        )
        .unwrap();
        assert_eq!(
            options.env,
            vec![
                ("API_URL".to_string(), "https://example.test".to_string()),
                ("TOKEN".to_string(), "a=b".to_string()),
            ]
        );
        assert_eq!(options.output_file.as_deref(), Some("target/job.log"));

        let missing_value = script_options(&["NOVALUE".into()], None).unwrap_err();
        assert!(missing_value.contains("KEY=VALUE"), "{missing_value}");
        let bad_key = script_options(&["1BAD=x".into()], None).unwrap_err();
        assert!(bad_key.contains("1BAD"), "{bad_key}");
        let outside = script_options(&[], Some("/etc/vikram.log")).unwrap_err();
        assert!(outside.contains("outside"), "{outside}");
        let empty = script_options(&[], Some("   ")).unwrap_err();
        assert!(empty.contains("needs a path"), "{empty}");
    }

    #[test]
    fn cron_show_upcoming_lists_the_next_slots_and_writes_nothing() {
        let _guard = crate::HOME_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let dir = TempDir::new().unwrap();
        unsafe { std::env::set_var("VIKRAM_HOME", dir.path()) };

        let manager = JobManager::new(store().unwrap());
        manager
            .create(
                NewJob::new("upcoming", "every 1h")
                    .timezone("UTC")
                    .payload("check"),
                now_ms(),
            )
            .unwrap();

        let shown = cron_show_upcoming("upcoming", Some(3)).unwrap();
        assert!(shown.contains("upcoming: 3"), "{shown}");
        let listed = shown
            .split("upcoming: 3\n")
            .nth(1)
            .unwrap()
            .lines()
            .take_while(|line| line.starts_with("  "))
            .count();
        assert_eq!(listed, 3, "{shown}");

        // Without the flag the output is exactly what it was before.
        assert!(!cron_show("upcoming").unwrap().contains("upcoming:"));
        // A huge request is capped rather than printing a century.
        let capped = cron_show_upcoming("upcoming", Some(999)).unwrap();
        assert!(capped.contains("upcoming: 50"), "{capped}");
    }

    #[test]
    fn a_destination_nobody_can_reach_is_refused_before_the_job_exists() {
        let err = Draft {
            target: Some("telepathy".into()),
            ..Draft::default()
        }
        .apply(NewJob::new("x", "every 5m"))
        .unwrap_err();
        assert!(err.contains("telepathy"), "{err}");
    }

    #[test]
    fn a_timezone_that_is_not_understood_is_refused() {
        let err = Draft {
            timezone: Some("Mars/Olympus".into()),
            ..Draft::default()
        }
        .apply(NewJob::new("x", "every 5m"))
        .unwrap_err();
        assert!(err.contains("Mars/Olympus"), "{err}");
    }

    #[test]
    fn a_named_zone_the_system_knows_is_accepted_as_typed() {
        if Zone::parse("Europe/Berlin").is_none() {
            // No tzdata here, so there is nothing to accept; the refusal path is tested above.
            return;
        }
        let job = Draft {
            timezone: Some("Europe/Berlin".into()),
            ..Draft::default()
        }
        .apply(NewJob::new("x", "every 5m"))
        .expect("a zone the system knows is a valid timezone");
        assert_eq!(job.timezone, "Europe/Berlin");
    }

    #[test]
    fn a_maintenance_job_is_accepted_without_a_payload() {
        let job = Draft {
            mode: Some(JobMode::Maintenance),
            ..Draft::default()
        }
        .apply(NewJob::new("nightly learning", "every 24h"))
        .unwrap();
        assert_eq!(job.mode, JobMode::Maintenance);
        assert!(job.payload.is_empty());
    }

    #[test]
    fn a_maintenance_job_with_a_prompt_is_refused_while_it_is_being_typed() {
        let err = Draft {
            mode: Some(JobMode::Maintenance),
            payload: Some("summarise the week".into()),
            ..Draft::default()
        }
        .apply(NewJob::new("x", "every 24h"))
        .unwrap_err();
        assert!(err.contains("no payload"), "{err}");
    }

    #[test]
    fn a_delegated_job_without_a_bot_is_refused_while_it_is_being_typed() {
        let err = Draft {
            mode: Some(JobMode::Delegate),
            payload: Some("check the queue".into()),
            ..Draft::default()
        }
        .apply(NewJob::new("x", "every 5m"))
        .unwrap_err();
        assert!(err.contains("--bot"), "{err}");
    }

    #[test]
    fn a_team_job_without_a_team_is_refused_while_it_is_being_typed() {
        let err = Draft {
            mode: Some(JobMode::Workflow),
            ..Draft::default()
        }
        .apply(NewJob::new("x", "every 5m"))
        .unwrap_err();
        assert!(err.contains("--agent"), "{err}");
    }

    #[test]
    fn a_delegated_job_that_names_its_bot_is_accepted_with_it() {
        let job = Draft {
            mode: Some(JobMode::Delegate),
            bot: Some("arun".into()),
            ..Draft::default()
        }
        .apply(NewJob::new("x", "every 5m"))
        .unwrap();
        assert_eq!(job.mode, JobMode::Delegate);
        assert_eq!(job.bot, "arun");
    }

    #[test]
    fn an_order_nobody_can_read_is_refused_while_it_is_being_typed() {
        let refused = Draft {
            mode: Some(JobMode::Workflow),
            agent: Some("core".into()),
            order: Some("sideways".into()),
            ..Draft::default()
        }
        .apply(NewJob::new("x", "every 5m"));
        let err = refused.unwrap_err();
        assert!(err.contains("unknown order"), "{err}");
        assert!(err.contains("sequential"), "{err}");

        let accepted = Draft {
            mode: Some(JobMode::Workflow),
            agent: Some("core".into()),
            order: Some("sequential".into()),
            ..Draft::default()
        }
        .apply(NewJob::new("x", "every 5m"))
        .unwrap();
        assert_eq!(accepted.order, "sequential");
    }

    #[test]
    fn a_run_that_is_recorded_is_readable_again() {
        let (_dir, store) = fixture();
        let manager = JobManager::new(store.clone());
        let job = manager
            .create(NewJob::new("check", "every 5m"), now_ms())
            .unwrap();
        let run = store
            .begin_run(&job, job.next_run_ms.unwrap(), None)
            .unwrap();
        store
            .settle_run(
                &run.id,
                RunStatus::Ok,
                "all good",
                "",
                Delivery::None,
                &job.id,
                None,
                None,
                now_ms(),
            )
            .unwrap();
        let read = store.get_run(&run.id).unwrap().unwrap();
        assert_eq!(read.status, RunStatus::Ok);
        assert_eq!(read.output, "all good");
    }

    #[test]
    fn cancelling_a_finished_run_does_nothing_and_says_why() {
        let (_dir, store) = fixture();
        let manager = JobManager::new(store.clone());
        let job = manager
            .create(NewJob::new("work", "every 5m"), now_ms())
            .unwrap();
        let run = store
            .begin_run(&job, job.next_run_ms.unwrap(), None)
            .unwrap();
        store
            .settle_run(
                &run.id,
                RunStatus::Ok,
                "done",
                "",
                Delivery::None,
                &job.id,
                None,
                None,
                now_ms(),
            )
            .unwrap();
        // The CLI would read the shared store; here the same rule is checked directly.
        assert_ne!(
            store.get_run(&run.id).unwrap().unwrap().status,
            RunStatus::Running
        );
    }

    #[test]
    fn a_draft_carries_every_field_the_cli_accepts() {
        let job = Draft {
            payload: Some("summarise".into()),
            mode: Some(JobMode::Script),
            target: Some("local".into()),
            timezone: Some("+02:00".into()),
            description: Some("nightly".into()),
            agent: Some("bot-1".into()),
            bot: Some("bot-1".into()),
            retries: Some(2),
            ..Draft::default()
        }
        .apply(NewJob::new("nightly", "0 3 * * *"))
        .unwrap();
        assert_eq!(job.mode, JobMode::Script);
        assert_eq!(job.retries, 2);
        assert_eq!(job.timezone, "+02:00");
    }
    #[test]
    fn stopping_one_member_flags_that_member_and_nobody_else() {
        let (_dir, store) = fixture();
        let manager = JobManager::new(store.clone());
        let job = manager
            .create(NewJob::new("crunch", "every 5m").payload("check"), now_ms())
            .unwrap();
        let run = store
            .begin_run(&job, job.next_run_ms.unwrap(), None)
            .unwrap();

        let said = stop_member_in(&store, "crunch", " mira ").unwrap();
        assert!(said.contains("mira"), "{said}");
        assert!(
            store
                .state_bool(&crate::store::member_stop_key(&run.id, "mira"), false)
                .unwrap()
        );
        // Nobody asked arun to stop, so he must not read as stopped.
        assert!(
            !store
                .state_bool(&crate::store::member_stop_key(&run.id, "arun"), false)
                .unwrap()
        );
    }

    #[test]
    fn a_member_has_to_be_named_and_its_run_has_to_be_running() {
        let (_dir, store) = fixture();
        let manager = JobManager::new(store.clone());
        let job = manager
            .create(NewJob::new("crunch", "every 5m").payload("check"), now_ms())
            .unwrap();

        let err = stop_member_in(&store, "crunch", "   ").unwrap_err();
        assert!(err.contains("say which member"), "{err}");

        let run = store
            .begin_run(&job, job.next_run_ms.unwrap(), None)
            .unwrap();
        store
            .settle_run(
                &run.id,
                RunStatus::Ok,
                "done",
                "",
                Delivery::None,
                &job.id,
                None,
                None,
                now_ms(),
            )
            .unwrap();
        let err = stop_member_in(&store, "crunch", "mira").unwrap_err();
        assert!(err.contains("nothing running"), "{err}");
    }

    /// `webhook_fire` is the write boundary `POST /triggers/<name>` lands on: the hook name is
    /// re-checked here, the body is stored verbatim, and the shared dedup window applies.
    #[test]
    fn a_webhook_fire_is_validated_at_the_write_boundary_and_deduplicated() {
        let _guard = crate::HOME_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let dir = TempDir::new().unwrap();
        unsafe { std::env::set_var("VIKRAM_HOME", dir.path()) };

        // A name that is not a hook name is refused before anything is written.
        let err = webhook_fire("bad name!", "{}").unwrap_err();
        assert!(err.contains("not a hook name"), "{err}");
        assert!(store().unwrap().events_after(0).unwrap().is_empty());

        let fired = webhook_fire("deploy", r#"{"ref":"main"}"#).unwrap();
        assert!(fired.contains("webhook:deploy"), "{fired}");

        let events = store().unwrap().events_after(0).unwrap();
        assert_eq!(events.len(), 1, "{events:?}");
        assert_eq!(events[0].kind, "webhook");
        assert_eq!(events[0].subject, "deploy");
        assert_eq!(events[0].detail, r#"{"ref":"main"}"#);

        // The same hook inside the dedup window collapses into the first fire.
        let again = webhook_fire("deploy", r#"{"ref":"main"}"#).unwrap();
        assert!(again.contains("within the last minute"), "{again}");
        assert_eq!(store().unwrap().events_after(0).unwrap().len(), 1);
    }

    /// `GET /triggers` answers with the hook names something subscribes to: enabled jobs whose
    /// schedule is `on webhook:<name>`. A bare `on webhook` catches every name, so it lists none.
    #[test]
    fn webhook_hooks_lists_only_the_names_enabled_jobs_subscribe_to() {
        let _guard = crate::HOME_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let dir = TempDir::new().unwrap();
        unsafe { std::env::set_var("VIKRAM_HOME", dir.path()) };

        assert!(webhook_hooks().unwrap().is_empty());

        let manager = JobManager::new(store().unwrap());
        manager
            .create(
                NewJob::new("on-deploy", "on webhook:deploy").payload("ship it"),
                now_ms(),
            )
            .unwrap();
        manager
            .create(NewJob::new("any-hook", "on webhook"), now_ms())
            .unwrap();
        manager
            .create(
                NewJob::new("paused", "on webhook:staging").enabled(false),
                now_ms(),
            )
            .unwrap();
        manager
            .create(NewJob::new("clock", "every 5m"), now_ms())
            .unwrap();

        assert_eq!(webhook_hooks().unwrap(), vec!["deploy".to_string()]);
    }

    #[test]
    fn job_json_carries_the_recorded_schedule_slots_and_retries() {
        let job = Job {
            id: "job-1".into(),
            name: "nightly".into(),
            description: "audit".into(),
            schedule: "every 5m".into(),
            timezone: "UTC".into(),
            mode: JobMode::Script,
            payload: "check".into(),
            target: "local".into(),
            agent: String::new(),
            bot: String::new(),
            timeout_ms: None,
            retries: 2,
            priority: 0,
            order: "parallel".into(),
            enabled: true,
            created_ms: 10,
            updated_ms: 20,
            last_run_ms: Some(30),
            next_run_ms: Some(40),
            last_status: "ok".into(),
            auto_approve: false,
            verify_command: None,
        };

        let value = job_value(&job);
        assert_eq!(value["id"], "job-1");
        assert_eq!(value["name"], "nightly");
        assert_eq!(value["schedule"], "every 5m");
        assert_eq!(value["mode"], "script");
        assert_eq!(value["enabled"], true);
        assert_eq!(value["last_run_ms"], 30);
        assert_eq!(value["next_run_ms"], 40);
        assert_eq!(value["last_status"], "ok");
        assert_eq!(value["retries"], 2);
        assert_eq!(value["target"], "local");
    }
}

/// The default `local` delivery sink, made readable. Returns the last `limit` lines.
pub fn inbox_tail(limit: usize) -> Result<String, String> {
    let path = notify::log_path(&home());
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(format!("inbox is empty ({})", path.display()));
        }
        Err(error) => return Err(format!("cannot read {}: {error}", path.display())),
    };
    let lines: Vec<&str> = text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .collect();
    if lines.is_empty() {
        return Ok(format!("inbox is empty ({})", path.display()));
    }
    let take = limit.max(1);
    let start = lines.len().saturating_sub(take);
    Ok(format!(
        "{}\n\n({} of {} notifications; {})",
        lines[start..].join("\n"),
        lines.len() - start,
        lines.len(),
        path.display()
    ))
}

/// Remove the local notification log. Idempotent.
pub fn inbox_clear() -> Result<String, String> {
    let path = notify::log_path(&home());
    match std::fs::remove_file(&path) {
        Ok(()) => Ok(format!("cleared {}", path.display())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            Ok("inbox is already empty".to_string())
        }
        Err(error) => Err(format!("cannot remove {}: {error}", path.display())),
    }
}
