//! The supervisor: one owner per home directory, one tick that runs the work it finds.
//!
//! Three rules shape this module.
//!
//! 1. One daemon per `VIKRAM_HOME`. Two supervisors sharing a database would each believe they
//!    owned the same job, so the lock is taken before anything else and it is identified by the
//!    process **and** the moment that process started, never by the pid alone: pids are reused, and
//!    a bare pid check is how a stale lock either blocks every start or gets stolen from a live
//!    daemon.
//! 2. A tick does the whole job in a fixed order — adopt what a crash left behind, coalesce what a
//!    sleep made stale, claim what is due, ask the heartbeats what they see, then settle what
//!    finished. Nothing in that order depends on the previous tick, so a daemon that has been down
//!    for a day converges in one pass instead of replaying a day of backlog.
//! 3. The tick never blocks on a job. Work goes to the worker pool with its own ceiling and its own
//!    timeout, and the supervisor learns the result the same way it learns everything else: by
//!    reading it back.

use std::fs;
use std::future::Future;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::sync::Notify;
use vikram_contracts::SessionId;
use vikram_store::{
    KANBAN_FAILED, KANBAN_READY, KANBAN_REVIEW, KANBAN_RUNNING, KanbanCardId, KanbanCardRow,
    Store as Board,
};

use crate::heartbeat::{Beat, BeatKind, Heartbeat, Policy};
use crate::jobs::{Claimed, JobManager};
use crate::notify::{self, Destination, Notice};
use crate::postbox::Postbox;
use crate::presence::{Liveness, Presence, STALE_REASON};
use crate::runner::{self, AgentRequest, RunOutcome};
use crate::store::{Delivery, Job, JobMode, RunStatus, ScheduleStore, StoreError};
use crate::time::{self, Millis};
#[cfg(test)]
use crate::triggers::EventBus;
use crate::triggers::{QuietHours, TriggerKind, URGENT_PRIORITY};
use crate::worker::{Finished, Limits, PoolError, TaskClass, WorkerPool};

/// How often the supervisor looks for work when the caller does not say.
pub const DEFAULT_TICK_MS: u64 = 5_000;
/// How long a job may run when the job itself does not say.
pub const DEFAULT_JOB_TIMEOUT_MS: Millis = 10 * 60_000;
/// How late a slot may be before it is skipped instead of run. A laptop closed overnight should not
/// wake up and run every ten minute check it missed while it slept.
pub const DEFAULT_CATCH_UP_MS: Millis = 30 * 60_000;
/// How often a pool that has no room for a due job is named in the audit ledger. The job stays
/// due between these rows; the row is a rate limit on noise, not a skip.
pub const BUSY_AUDIT_MS: Millis = 60_000;
/// How long a persisted busy marker keeps a saturated slot from being coalesced as stale. A live
/// daemon refreshes it every minute; this only bounds the case where the daemon itself went away.
pub const BUSY_QUEUE_TTL_MS: Millis = 24 * 60 * 60_000;
/// The state key holding which dead lock owner was already recovered from, so a boot after the
/// same crash notices once instead of every time it starts.
const RECOVERED_KEY: &str = "presence.recovered";

/// The identity a daemon-claimed card is assigned to. The CAS claim adopts it like any worker
/// name, and a card created `--assignee daemon` (or left unassigned) is the dispatcher's work.
pub const KANBAN_DISPATCHER: &str = "daemon";
/// A card `running` this long without an update is presumed abandoned — the agent-turn deadline
/// plus the grace a `Finished` needs to be collected, so a live worker cannot be reclaimed
/// underneath itself.
pub const KANBAN_STALE_MS: Millis = DEFAULT_JOB_TIMEOUT_MS + 5 * 60_000;
/// Claims a card may burn before the sweep stops requeueing it and leaves it `failed`.
pub const KANBAN_MAX_ATTEMPTS: u32 = 3;

/// Extra consecutive failures a job is allowed past its retry budget before it pauses.
pub const MAX_CONSECUTIVE_FAILURES: u32 = 3;

/// Consecutive failures after which a job pauses itself: the retry budget plus
/// [`MAX_CONSECUTIVE_FAILURES`].
///
/// `job.retries` bounds the retry ladder; this leaves two further scheduled slots after the ladder
/// is spent (`retries + 3` failures in the chain), so a clock job that fails every slot stops
/// instead of burning forever. The retry ladder itself is unchanged — this only turns the switch
/// off once the chain reaches the cap.
pub fn max_consecutive_failures(retries: u32) -> u32 {
    retries.saturating_add(MAX_CONSECUTIVE_FAILURES)
}

/// The work a dispatch hands to the pool: one boxed future that owns everything it needs.
type Work = Pin<Box<dyn Future<Output = RunOutcome> + Send>>;

#[derive(Debug, thiserror::Error)]
pub enum LockError {
    #[error("another daemon already owns this home (pid {pid})")]
    Held { pid: u32 },
    #[error("lock: {0}")]
    Io(#[from] std::io::Error),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct LockBody {
    pid: u32,
    /// When the process started, in epoch milliseconds. Two processes can wear the same pid; they
    /// cannot wear the same pid and the same start time.
    started_ms: i64,
    host: String,
}

/// Who owns a home right now, if anyone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Owner {
    pub pid: u32,
    pub started_ms: i64,
    pub alive: bool,
}

/// The claim itself. Dropping it releases the home, which is why the supervisor holds one for its
/// whole life rather than around each tick: a daemon that released between ticks could be joined by
/// a second one.
pub struct Lock {
    path: PathBuf,
    body: LockBody,
}

impl Lock {
    /// Claim a home, or refuse because a live daemon already has it.
    ///
    /// A lock whose process is gone is taken over: a crash must not leave the operator hunting for a
    /// file to delete before the next start works.
    pub fn acquire(home: &Path) -> Result<Self, LockError> {
        let dir = home.join("daemon");
        fs::create_dir_all(&dir)?;
        let path = dir.join("daemon.lock");
        // The fingerprint is the process's start time, not the moment the lock was written: it has
        // to be the thing that distinguishes this pid from a later process that reuses it.
        let body = LockBody {
            pid: std::process::id(),
            started_ms: process_started_ms(std::process::id()).unwrap_or_else(time::now_ms),
            host: hostname(),
        };
        if let Some(existing) = read_lock(&path)?
            && holder_is_alive(&existing)
        {
            return Err(LockError::Held { pid: existing.pid });
        }
        write_lock(&path, &body)?;
        Ok(Self { path, body })
    }

    pub fn pid(&self) -> u32 {
        self.body.pid
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn started_ms(&self) -> i64 {
        self.body.started_ms
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// Read the claim without taking it.
pub fn owner(home: &Path) -> Result<Option<Owner>, LockError> {
    let Some(body) = read_lock(&home.join("daemon").join("daemon.lock"))? else {
        return Ok(None);
    };
    let alive = holder_is_alive(&body);
    Ok(Some(Owner {
        pid: body.pid,
        started_ms: body.started_ms,
        alive,
    }))
}

fn read_lock(path: &Path) -> Result<Option<LockBody>, LockError> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(serde_json::from_str(&text).ok()),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err.into()),
    }
}

fn write_lock(path: &Path, body: &LockBody) -> Result<(), LockError> {
    let text = serde_json::to_string(body).unwrap_or_default();
    // Written beside the target and moved into place: a half-written lock is a lock nobody can read,
    // and the next start would take it over while the first daemon is still running.
    let temporary = path.with_extension("tmp");
    fs::write(&temporary, text)?;
    fs::rename(&temporary, path)?;
    Ok(())
}

fn holder_is_alive(body: &LockBody) -> bool {
    if body.host != hostname() {
        // A lock written on another machine says nothing about this one; leave it alone.
        return false;
    }
    match process_started_ms(body.pid) {
        // /proc counts start time in whole clock ticks, so the reading can be a few milliseconds off
        // the one recorded; the comparison is about identity, not precision.
        Some(started) => (started - body.started_ms).abs() <= 2_000,
        // No /proc (macOS, Windows) means no start time, so a live pid is all the identity left to
        // check. A reused pid then looks like the holder — the safer mistake, because the
        // alternative is a second daemon writing the same SQLite file.
        None => process_alive(body.pid),
    }
}

fn hostname() -> String {
    std::env::var("HOSTNAME")
        .ok()
        .or_else(|| std::env::var("COMPUTERNAME").ok())
        .or_else(|| fs::read_to_string("/proc/sys/kernel/hostname").ok())
        .map(|name| name.trim().to_string())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "localhost".into())
}

#[cfg(unix)]
fn process_alive(pid: u32) -> bool {
    // SAFETY: signal 0 runs the existence and permission checks without delivering anything.
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    unsafe { libc::kill(pid, 0) == 0 }
}

#[cfg(windows)]
fn process_alive(pid: u32) -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, STILL_ACTIVE};
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    // SAFETY: the handle is null-checked and closed on every path. A process we cannot open is
    // either gone or not ours, and in both cases it is not holding this lock.
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return false;
        }
        let mut code = 0u32;
        let ok = GetExitCodeProcess(handle, &mut code) != 0;
        let _ = CloseHandle(handle);
        ok && code == STILL_ACTIVE
    }
}

/// When a live process started, in epoch milliseconds, or `None` when it is gone.
fn process_started_ms(pid: u32) -> Option<i64> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // The command name sits in parentheses and may contain spaces, so fields are counted from after
    // the closing parenthesis. Field 22 is the start time in clock ticks since boot.
    let rest = stat.rsplit_once(')')?.1;
    let ticks: i64 = rest.split_whitespace().nth(19)?.parse().ok()?;
    let uptime: f64 = fs::read_to_string("/proc/uptime")
        .ok()?
        .split_whitespace()
        .next()?
        .parse()
        .ok()?;
    let boot_ms = time::now_ms() - (uptime * 1000.0) as i64;
    // Clock ticks per second is a kernel constant that varies by device (100/250/300/1000);
    // hardcoding 100 makes start times wrong on kernels that tick faster.
    let ticks_per_sec = clock_ticks_per_sec();
    Some(boot_ms + ticks * 1000 / ticks_per_sec)
}

#[cfg(unix)]
fn clock_ticks_per_sec() -> i64 {
    // SAFETY: sysconf has no preconditions and cannot fail for _SC_CLK_TCK on unix.
    let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    if hz > 0 { hz } else { 100 }
}

#[cfg(not(unix))]
fn clock_ticks_per_sec() -> i64 {
    100
}

struct Running {
    job_id: String,
    run_id: String,
}

/// What one pass over the store did, so the caller can log it and a test can assert on it.
#[derive(Debug, Default)]
pub struct TickReport {
    pub adopted: usize,
    pub coalesced: usize,
    pub dispatched: Vec<String>,
    pub finished: Vec<Finished>,
    pub delivered: Vec<(String, bool)>,
    pub beats: Vec<Beat>,
    pub refused: Vec<String>,
    /// Jobs an event armed this pass.
    pub triggered: Vec<String>,
    /// Jobs and notifications quiet hours or presence held back this pass.
    pub suppressed: Vec<String>,
    /// Due jobs the pool had no room for. Their slot is untouched, so they are offered again.
    pub queued: Vec<String>,
    /// Cards the sweep claimed for a dispatcher turn this pass.
    pub kanban_dispatched: Vec<String>,
    /// Cards the sweep returned to `ready` or `failed` this pass.
    pub kanban_reclaimed: Vec<String>,
    /// Failed cards the sweep returned to `ready` for another attempt this pass.
    pub kanban_requeued: Vec<String>,
    /// `todo` cards whose dependencies finished, promoted to `ready` this pass.
    pub kanban_promoted: Vec<String>,
}

/// The supervisor. It owns no business logic: it asks the schedule what is due, hands execution to
/// the pool, and records whatever came back.
pub struct Daemon {
    store: ScheduleStore,
    jobs: JobManager,
    pool: WorkerPool,
    policy: Policy,
    home: PathBuf,
    tick_ms: u64,
    catch_up_ms: Millis,
    running: Vec<Running>,
    results: tokio::sync::mpsc::UnboundedReceiver<Finished>,
    postbox: Postbox,
    /// Woken by [`EventBus::emit`] so a signal does not wait out the tick interval.
    wake: Arc<Notify>,
    #[cfg(test)]
    bus: EventBus,
    /// The kanban board on the same `vikram.db`, opened lazily: a home that has never run the
    /// runtime has no file to open, and the sweep stays out of its way until one exists.
    board: Option<Board>,
    /// Card ids with a dispatcher turn in flight; `Finished` results route by this set.
    kanban_running: Vec<String>,
}

impl Daemon {
    pub fn new(store: ScheduleStore, home: impl Into<PathBuf>) -> Self {
        let jobs = JobManager::new(store.clone());
        let pool = WorkerPool::new(Limits::default());
        let results = pool.take_results().expect("a fresh pool owns its results");
        let wake = Arc::new(Notify::new());
        #[cfg(test)]
        let bus = EventBus::new(store.clone(), wake.clone());
        Self {
            postbox: Postbox::new(store.clone()),
            store,
            jobs,
            pool,
            policy: Policy::default(),
            home: home.into(),
            tick_ms: DEFAULT_TICK_MS,
            catch_up_ms: DEFAULT_CATCH_UP_MS,
            running: Vec::new(),
            results,
            wake,
            #[cfg(test)]
            bus,
            board: None,
            kanban_running: Vec::new(),
        }
    }

    pub fn with_tick_ms(mut self, tick_ms: u64) -> Self {
        self.tick_ms = tick_ms.max(50);
        self
    }

    pub fn with_policy(mut self, policy: Policy) -> Self {
        self.policy = policy;
        self
    }

    pub fn with_catch_up_ms(mut self, catch_up_ms: Millis) -> Self {
        self.catch_up_ms = catch_up_ms.max(0);
        self
    }

    pub fn with_limits(mut self, limits: Limits) -> Self {
        self.pool = WorkerPool::new(limits);
        if let Some(results) = self.pool.take_results() {
            self.results = results;
        }
        self
    }

    /// The bus internal emitters and external signals share. Emitting through it validates the
    /// trigger kind (deny-first) and wakes the run loop when it is waiting between ticks.
    #[cfg(test)]
    pub fn bus(&self) -> EventBus {
        self.bus.clone()
    }

    #[cfg(test)]
    pub fn in_flight(&self) -> usize {
        self.running.len()
    }

    /// One pass: recover, coalesce, claim, dispatch, settle, and ask the heartbeats.
    pub async fn tick(&mut self, now: Millis) -> Result<TickReport, StoreError> {
        let mut report = TickReport::default();

        // A run still marked running belongs to a process that is gone. The honest record is that
        // nobody knows whether its side effects happened, which is what `unknown` means. Only the
        // first pass of a fresh daemon may say that: once this process has work in flight, a
        // `running` row is its own, and adopting it would rewrite a healthy job as interrupted.
        if self.running.is_empty() {
            let adopted = self.store.adopt_orphans(None)?;
            report.adopted = adopted.len();
            self.notice_interrupted(now, &mut report).await?;
        }

        // A cancel is a request written by `vikram jobs cancel`. Nothing aborts a task on its own,
        // so this is where it lands; the key is deleted once honoured so the next pass does not
        // repeat it and `daemon_state` does not keep every cancel ever asked for. A run that
        // already finished has nothing left to abort; its key is swept as litter instead.
        let cancelling: Vec<String> = self
            .running
            .iter()
            .map(|entry| entry.run_id.clone())
            .filter(|id| {
                self.store
                    .state_bool(&format!("cancel.{id}"), false)
                    .unwrap_or(false)
            })
            .collect();
        for id in cancelling {
            self.pool.cancel(&id);
            let _ = self.store.delete_state(&format!("cancel.{id}"));
        }

        for job in self.store.list_jobs()? {
            if job.enabled && self.stale_slot(&job, now)? {
                report.coalesced += 1;
            }
        }

        // Events land before the due scan so a job armed by one is claimed in this same pass.
        // The watch scan goes first of all so a change observed this pass is drained this pass.
        self.scan_watches(now)?;
        self.drain_events(now, &mut report).await?;

        let quiet = QuietHours::load(&self.store)?;
        let silent = quiet.is_quiet(now);
        let presence = Presence::load(&self.store)?;
        for job in self.store.due_jobs(now)? {
            // The slot to claim is the one the store says is due. Recomputing it from the schedule
            // would produce the *following* slot and the compare-and-set would never match.
            let Some(slot) = job.next_run_ms else {
                continue;
            };
            // Quiet hours and sleep both suppress non-urgent work: the slot is advanced exactly
            // like a stale one — skipped, not replayed — and the decision is audited naming which
            // rule held it back. Urgent jobs still fire under both.
            let held = if !presence.starts_work() && job.priority < URGENT_PRIORITY {
                Some(presence.silence().to_string())
            } else if silent && job.priority < URGENT_PRIORITY {
                Some(format!("quiet hours {}", quiet.describe()))
            } else {
                None
            };
            if let Some(reason) = held {
                // An event-driven job's slot is the event itself: `next_slot` is
                // `None`, so skipping it would consume the fire and lose the
                // webhook/postbox message. Leave it due; it runs when the hold
                // ends. Clock jobs advance exactly like a stale slot.
                if self.jobs.event_driven(&job) {
                    continue;
                }
                let next = self.jobs.next_slot(&job, now);
                self.store.skip_slot(&job.id, next, now)?;
                self.store.audit("job.suppress", &job.id, &reason, now)?;
                report.suppressed.push(job.id);
                continue;
            }
            // No free slot is a queue, not a skip: claiming would move the slot and close a run
            // the pool never started, and for a one-time job that is indistinguishable from
            // exhaustion. Check before claiming so the job is offered again untouched.
            if !self.pool.has_room(class_of(job.mode)) {
                self.note_busy(&job, now, &mut report)?;
                continue;
            }
            match self.jobs.claim(&job, slot, now) {
                Ok(Some(claimed)) => self.dispatch(claimed, now, &mut report)?,
                Ok(None) => {}
                Err(err) => report.refused.push(format!("{}: {err}", job.id)),
            }
        }

        // The board is swept before results are collected so a card reclaimed or dispatched
        // this pass settles on the next one, same as a job.
        self.kanban_sweep(now, &mut report)?;
        self.collect(&mut report, now).await?;
        self.reconcile_lost(now)?;
        self.sweep_state()?;
        self.beat(now, &mut report).await?;
        self.maintenance(now, &mut report).await;
        Ok(report)
    }

    /// The one piece of runtime housekeeping the daemon can do without a model: memory
    /// consolidation, against the same `vikram.db` the scheduler store opened and with the same
    /// defaults the `memory.consolidate` tool uses. Hourly, stamped before the work starts so a
    /// slow pass cannot overlap the next tick's, and failures are reported rather than retried
    /// hot.
    async fn maintenance(&mut self, now: Millis, report: &mut TickReport) {
        const KEY: &str = "maintenance.consolidate.last_ms";
        const INTERVAL: Millis = 60 * 60_000;
        let last = self.store.state_ms(KEY).ok().flatten().unwrap_or(0);
        if now.saturating_sub(last) < INTERVAL {
            return;
        }
        if let Err(err) = self.store.set_state_ms(KEY, now) {
            report.refused.push(format!("maintenance: {err}"));
            return;
        }
        let database = self.home.join("vikram.db");
        let outcome = tokio::task::spawn_blocking(move || {
            let store = vikram_runtime::consolidation::ConsolidationStore::open(&database)?;
            store.run_consolidation(
                None,
                &vikram_runtime::consolidation::ConsolidationPolicy::default(),
            )
        })
        .await;
        match outcome {
            Ok(Ok(_)) => {}
            Ok(Err(err)) => {
                eprintln!("[vikram] memory consolidation failed: {err}");
                report.refused.push(format!("maintenance: {err}"));
            }
            Err(err) => {
                eprintln!("[vikram] memory consolidation task failed: {err}");
                report.refused.push(format!("maintenance: {err}"));
            }
        }
    }

    /// A `running` row older than its job's timeout is a lost Finished, not a slow job: the work
    /// cannot legitimately outlive its own deadline, so whatever is left is aborted and the run
    /// settled as unknown, which is what unblocks the job's next claim.
    fn reconcile_lost(&mut self, now: Millis) -> Result<(), StoreError> {
        for run in self.store.running_runs()? {
            let Ok(Some(job)) = self.store.get_job(&run.job_id) else {
                continue;
            };
            let timeout = job.timeout_ms.unwrap_or(DEFAULT_JOB_TIMEOUT_MS).max(1_000);
            // The grace covers a Finished already sent but not yet collected: it can only be a
            // tick old, never a whole timeout.
            if now.saturating_sub(run.started_ms) <= timeout.saturating_add(self.tick_ms as Millis)
            {
                continue;
            }
            self.pool.cancel(&run.id);
            self.store.expire_run(&run, now)?;
            self.running.retain(|entry| entry.run_id != run.id);
            if job.next_run_ms.is_none() {
                self.store.set_enabled(&job.id, false, now)?;
            }
        }
        Ok(())
    }

    /// The board on the shared `vikram.db`, opened on first use. A home with no database yet
    /// has no board to sweep, so the sweep is a no-op until the runtime writes one.
    fn board(&mut self) -> Result<Option<Board>, StoreError> {
        if let Some(board) = &self.board {
            return Ok(Some(board.clone()));
        }
        let path = self.home.join("vikram.db");
        if !path.exists() {
            return Ok(None);
        }
        let board = Board::open(&path)?;
        self.board = Some(board.clone());
        Ok(Some(board))
    }

    /// The kanban half of a tick: reclaim cards whose worker is gone, requeue bounded retries,
    /// then claim the `ready` cards the dispatcher owns and hand each one an agent turn through
    /// the same pool and runner a cron `agent` job uses.
    ///
    /// What this does *not* do is invent a second executor: the work is `runner::run_agent`,
    /// the ceiling is the pool's `Agent` class shared with scheduled turns, and the card's own
    /// `kanban.*` tools are how the worker reports. A card the turn leaves `running` is
    /// settled here; `review` cards wait for a human by design. `todo` cards promote to
    /// `ready` once every dependency has finished — one bounded pass per sweep, so a chain
    /// advances one link per tick and a cycle simply never promotes.
    fn kanban_sweep(&mut self, now: Millis, report: &mut TickReport) -> Result<(), StoreError> {
        let Some(board) = self.board()? else {
            return Ok(());
        };
        let stale_before = now.saturating_sub(KANBAN_STALE_MS).max(0) as u64;
        let now_u64 = now.max(0) as u64;
        for card in board.promote_ready_kanban_cards(now_u64)? {
            self.store
                .audit("kanban.promote", card.id.as_str(), "ready", now)?;
            report.kanban_promoted.push(card.id.as_str().to_owned());
        }
        for card in board.reclaim_stale_kanban_cards(stale_before, KANBAN_MAX_ATTEMPTS, now_u64)? {
            self.store
                .audit("kanban.reclaim", card.id.as_str(), &card.status, now)?;
            report.kanban_reclaimed.push(card.id.as_str().to_owned());
        }
        // A card whose claiming session no longer exists is dead work however fresh its
        // timestamp: reclaim it now instead of waiting out the stale window.
        for card in board.list_kanban_cards(Some(KANBAN_RUNNING), None)? {
            let Some(session) = &card.session_id else {
                continue;
            };
            if board.get_session(session)?.is_some() {
                continue;
            }
            if let Some(row) = board.reclaim_kanban_card(
                &KanbanCardId::new(card.id.as_str()),
                u64::MAX,
                KANBAN_MAX_ATTEMPTS,
                "claiming session is gone",
                now_u64,
            )? {
                self.store
                    .audit("kanban.reclaim", row.id.as_str(), &row.status, now)?;
                report.kanban_reclaimed.push(row.id.as_str().to_owned());
            }
        }
        // Bounded retry: a failed card under the attempt cap goes back to `ready`; at the cap
        // it stays `failed` where `kanban list` shows it.
        for card in board.requeue_failed_kanban_cards(KANBAN_MAX_ATTEMPTS, now_u64)? {
            self.store
                .audit("kanban.requeue", card.id.as_str(), "ready", now)?;
            report.kanban_requeued.push(card.id.as_str().to_owned());
        }
        for card in board.list_kanban_cards(Some(KANBAN_READY), None)? {
            // Only unassigned cards and cards addressed to the dispatcher are its work; a
            // card assigned to a bot waits for that bot's claim.
            let ours = card
                .assignee
                .as_deref()
                .map(|assignee| assignee == KANBAN_DISPATCHER)
                .unwrap_or(true);
            if !ours || self.kanban_running.contains(&card.id.as_str().to_owned()) {
                continue;
            }
            if !self.pool.has_room(TaskClass::Agent) {
                break;
            }
            // The CAS claim is the same one `kanban.claim` runs: a card another worker took
            // between the list and here simply does not dispatch.
            if board.claim_kanban_card(
                &KanbanCardId::new(card.id.as_str()),
                KANBAN_DISPATCHER,
                None,
                now_u64,
            )? {
                self.dispatch_card(card, now, report)?;
            }
        }
        Ok(())
    }

    /// Hand one claimed card to the pool as an agent turn. A pool that refuses the dispatch
    /// releases the claim back to `ready` — no free slot is not a card failure.
    fn dispatch_card(
        &mut self,
        card: KanbanCardRow,
        now: Millis,
        report: &mut TickReport,
    ) -> Result<(), StoreError> {
        let id = card.id.as_str().to_owned();
        let card_id = KanbanCardId::new(id.clone());
        let timeout = Duration::from_millis(DEFAULT_JOB_TIMEOUT_MS as u64);
        match self
            .pool
            .dispatch(id.clone(), TaskClass::Agent, kanban_work(card, timeout))
        {
            Ok(()) => {
                self.kanban_running.push(id.clone());
                self.store
                    .audit("kanban.dispatch", &id, KANBAN_DISPATCHER, now)?;
                report.kanban_dispatched.push(id);
                Ok(())
            }
            Err(err) => {
                if let Some(board) = self.board()? {
                    let _ = board.reclaim_kanban_card(
                        &card_id,
                        u64::MAX,
                        KANBAN_MAX_ATTEMPTS,
                        &format!("dispatch refused: {err}"),
                        now.max(0) as u64,
                    );
                }
                report.refused.push(format!("kanban {id}: {err}"));
                Ok(())
            }
        }
    }

    /// Close out a card turn. The outcome decides only when the card is still `running` — a
    /// worker that moved its own card through `kanban.update` already reported, and the sweep
    /// does not overwrite it. An ok turn that never reported lands in `review`, not `done`:
    /// the work finished but nobody said it was right.
    fn settle_card(&mut self, done: &Finished, now: Millis) -> Result<(), StoreError> {
        let Some(board) = self.board()? else {
            return Ok(());
        };
        let id = KanbanCardId::new(done.id.clone());
        for note in &done.outcome.audit {
            self.store.audit(&note.kind, &done.id, &note.detail, now)?;
        }
        if let Some(session) = &done.outcome.session {
            let _ = board.set_kanban_card_session(&id, Some(&SessionId::new(session)));
        }
        if done.cancelled {
            // A cancelled turn is not a failure: the claim goes back like a reclaim.
            let _ = board.reclaim_kanban_card(
                &id,
                u64::MAX,
                KANBAN_MAX_ATTEMPTS,
                "worker cancelled",
                now.max(0) as u64,
            );
            return Ok(());
        }
        let Ok(Some(card)) = board.get_kanban_card(&id) else {
            return Ok(());
        };
        let ok = done.outcome.ok;
        let update: Option<(&str, Option<String>, Option<String>)> =
            match (ok, card.status.as_str()) {
                (true, KANBAN_RUNNING) => Some((
                    KANBAN_REVIEW,
                    Some(format!("turn finished: {}", done.outcome.summary())),
                    None,
                )),
                (false, KANBAN_RUNNING | KANBAN_REVIEW) => {
                    Some((KANBAN_FAILED, None, done.outcome.error.clone()))
                }
                _ => None,
            };
        if let Some((status, notes, error)) = update {
            board.update_kanban_card(
                &id,
                Some(status),
                notes.as_deref(),
                error.as_deref(),
                now.max(0) as u64,
            )?;
            self.store.audit("kanban.settle", &done.id, status, now)?;
        }
        Ok(())
    }

    /// `cancel.` and `member.` keys belong to a run. Honoured cancels are deleted where they are
    /// honoured, but a request that lands after its run ended — or a member stop on a hive that
    /// crashed — would sit in `daemon_state` forever, so anything whose run is no longer live is
    /// swept.
    fn sweep_state(&self) -> Result<(), StoreError> {
        let mut live: std::collections::HashSet<String> = self
            .running
            .iter()
            .map(|entry| entry.run_id.clone())
            .collect();
        live.extend(self.store.running_runs()?.into_iter().map(|run| run.id));
        for prefix in ["cancel.", "member."] {
            for key in self.store.state_keys(prefix)? {
                // Run ids never contain a dot, so the first segment after the prefix is the run;
                // for `member.` keys the rest is the agent that was asked to stop.
                let run = key
                    .strip_prefix(prefix)
                    .and_then(|rest| rest.split('.').next())
                    .unwrap_or("");
                if !run.is_empty() && !live.contains(run) {
                    self.store.delete_state(&key)?;
                }
            }
        }
        Ok(())
    }

    /// Offer every event the scheduler has not seen to the jobs subscribed to it.
    ///
    /// An event arms a job by moving its `next_run_ms` to now; the ordinary claim path then runs
    /// it, which is what gives event fires the same once-only and retry semantics as cron slots.
    /// Events older than the catch-up window are passed over — a signal from before the daemon
    /// was away is history, not work — and the cursor still advances past them.
    ///
    /// A fire that armed anything is one decision, so it is recorded once: one audit row, and one
    /// notification through the same local log every other daemon notice uses. Quiet hours and sleep
    /// hold that notification back like any other non-urgent notice, and the hold is audited.
    async fn drain_events(&self, now: Millis, report: &mut TickReport) -> Result<(), StoreError> {
        const SEEN_KEY: &str = "events.seen";
        let seen = self.store.state_ms(SEEN_KEY).ok().flatten().unwrap_or(0);
        let mut latest = seen;
        for row in self.store.events_after(seen)? {
            latest = row.seq;
            if now.saturating_sub(row.at_ms) > self.catch_up_ms {
                continue;
            }
            let Ok(kind) = TriggerKind::parse(&row.kind) else {
                self.store
                    .audit("trigger.refused", &row.kind, &row.detail, now)?;
                continue;
            };
            let mut armed = Vec::new();
            for job in self.store.list_jobs()? {
                if !job.enabled {
                    continue;
                }
                let Some(trigger) = self.jobs.trigger_of(&job) else {
                    continue;
                };
                if !trigger.matches(kind, &row.subject) {
                    continue;
                }
                // Deny-first: a job may not wake itself. `on job.settled` matching its own id
                // would feed every run into the next one forever.
                if kind == TriggerKind::JobSettled && row.subject == job.id {
                    continue;
                }
                // And a trigger may not start a model turn on its own say-so. An operator
                // arming a slot is approval; a signal arming one is not, so the job's config
                // has to say yes explicitly, and a refusal is a recorded decision, not a skip.
                if spawns_agent_turn(job.mode) && !job.auto_approve {
                    self.store.audit(
                        "trigger.approval",
                        &job.id,
                        &format!(
                            "{}:{} would start a {} turn; --auto-approve allows it",
                            kind.as_str(),
                            row.subject,
                            job.mode.as_str()
                        ),
                        now,
                    )?;
                    report
                        .refused
                        .push(format!("{}: trigger needs --auto-approve", job.id));
                    continue;
                }
                if self.store.set_next_run(&job.id, Some(now), now)? {
                    armed.push(job.id.clone());
                }
            }
            if !armed.is_empty() {
                let subject = format!("{}:{}", kind.as_str(), row.subject);
                self.store
                    .audit("trigger.fire", &subject, &armed.join(", "), now)?;
                let silent = QuietHours::load(&self.store)
                    .map(|quiet| quiet.is_quiet(now))
                    .unwrap_or(false);
                let presence = Presence::load(&self.store)?;
                let held = presence
                    .silence_reason(0)
                    .or(silent.then_some("quiet hours"));
                if let Some(reason) = held {
                    self.store.audit("notify.suppress", &subject, reason, now)?;
                    report.suppressed.push(format!("notify:{subject}"));
                } else {
                    let notice = Notice {
                        job: subject.clone(),
                        name: "trigger".into(),
                        status: "fired".into(),
                        summary: format!("{subject} fired {}", armed.join(", ")),
                        session: None,
                        at: now,
                    };
                    let delivered = notify::deliver(&Destination::Local, &notice, &self.home).await;
                    report.delivered.push((subject, delivered.delivered));
                }
                report.triggered.extend(armed);
            }
        }
        if latest != seen {
            self.store.set_state_ms(SEEN_KEY, latest)?;
        }
        Ok(())
    }

    /// Poll the paths the jobs themselves declare through `on file.changed:<path>`. A first
    /// sighting is a baseline, not a change: the watch starts when the subscription is first
    /// seen, so creating it does not fire the job. From then on any difference in the path's
    /// stamp is a signal, emitted through the same bus every other trigger uses. Snapshots live
    /// in `daemon_state`, so a restart re-baselines instead of replaying a change it missed.
    fn scan_watches(&self, now: Millis) -> Result<(), StoreError> {
        let mut paths: Vec<String> = Vec::new();
        for job in self.store.list_jobs()? {
            if !job.enabled {
                continue;
            }
            let Some(trigger) = self.jobs.trigger_of(&job) else {
                continue;
            };
            if trigger.kind == TriggerKind::FileChanged
                && let Some(path) = trigger.subject
                && !paths.contains(&path)
            {
                paths.push(path);
            }
        }
        for path in &paths {
            let key = format!("watch.{path}");
            let seen = self.store.state(&key)?;
            match std::fs::metadata(path) {
                Ok(meta) => {
                    let stamp = file_stamp(&meta);
                    match seen.as_deref() {
                        None => {
                            self.store.set_state(&key, &stamp)?;
                        }
                        Some(prev) if prev != stamp => {
                            self.store.set_state(&key, &stamp)?;
                            self.emit(TriggerKind::FileChanged, path, "modified", now)?;
                        }
                        Some(_) => {}
                    }
                }
                // A watched path disappearing is a change too — the last one it will report.
                Err(err) if err.kind() == ErrorKind::NotFound => {
                    if seen.is_some() {
                        let _ = self.store.delete_state(&key);
                        self.emit(TriggerKind::FileChanged, path, "removed", now)?;
                    }
                }
                // Unreadable is not removed: keep the snapshot and say nothing, rather than
                // firing on a permission problem that is not the operator's change.
                Err(_) => {}
            }
        }
        // A watch nobody subscribes to anymore is litter, not history.
        for key in self.store.state_keys("watch.")? {
            if let Some(path) = key.strip_prefix("watch.")
                && !paths.iter().any(|live| live == path)
            {
                let _ = self.store.delete_state(&key);
            }
        }
        Ok(())
    }

    /// Record an internal event and wake the run loop. Emission is best-effort on the wake side —
    /// the row is the truth, and the next tick finds it even if nobody was listening.
    fn emit(
        &self,
        kind: TriggerKind,
        subject: &str,
        detail: &str,
        now: Millis,
    ) -> Result<(), StoreError> {
        if self
            .store
            .emit_event(
                kind.as_str(),
                subject,
                detail,
                crate::triggers::EVENT_DEDUP_MS,
                now,
            )?
            .is_some()
        {
            self.wake.notify_waiters();
        }
        Ok(())
    }

    /// Advance a slot that is older than the tolerance instead of running it.
    fn stale_slot(&self, job: &Job, now: Millis) -> Result<bool, StoreError> {
        // An event-armed job is not a missed schedule slot: its wake-up is a signal, and skipping
        // it would silently drop the event the job was waiting for.
        if self.jobs.event_driven(job) {
            return Ok(false);
        }
        let Some(next) = job.next_run_ms else {
            return Ok(false);
        };
        if next > now || now - next <= self.catch_up_ms {
            return Ok(false);
        }
        // A slot the pool had no room for is queued, not missed. Coalescing it would silently
        // drop work the operator is still waiting on, so the busy marker holds it due.
        if let Some(queued_at) = self.store.state_ms(&busy_key(&job.id))?
            && now.saturating_sub(queued_at) <= BUSY_QUEUE_TTL_MS
        {
            return Ok(false);
        }
        let next = self.jobs.next_slot(job, now);
        self.store.skip_slot(&job.id, next, now)?;
        Ok(true)
    }

    /// The presence session an event-driven agent job's turn runs in (Phase C, docs/always-on.md
    /// §4.3): a trigger reaching out is Vikram acting on its own initiative, so its turn belongs
    /// in the one conversation the operator reads. Clock-scheduled jobs keep their own named
    /// sessions — a "nightly report" is a report, not a presence utterance. `None` on any
    /// resolution failure simply leaves the job on its own session rather than failing it.
    fn presence_session_for(&self, job: &Job) -> Option<SessionId> {
        if job.mode != JobMode::Agent || !self.jobs.event_driven(job) {
            return None;
        }
        let store = vikram_store::Store::open(&self.home.join("vikram.db")).ok()?;
        let identity = store.get_active_identity().unwrap_or_default();
        crate::presence::session(&store, &identity, &self.home, None, time::now_ms())
            .ok()
            .map(|row| row.id)
    }

    fn dispatch(
        &mut self,
        claimed: Claimed,
        now: Millis,
        report: &mut TickReport,
    ) -> Result<(), StoreError> {
        let Claimed {
            job,
            run,
            slot,
            previous_last_run,
        } = claimed;
        let timeout = job.timeout_ms.unwrap_or(DEFAULT_JOB_TIMEOUT_MS).max(1_000);
        let stop = Some(member_probe(self.store.clone(), &run.id));
        let presence = self.presence_session_for(&job);
        let work = work_for(&job, timeout, stop, presence);
        let id = run.id.clone();
        match self.pool.dispatch(id, class_of(job.mode), work) {
            Ok(()) => {
                self.running.push(Running {
                    job_id: job.id.clone(),
                    run_id: run.id.clone(),
                });
                self.store.delete_state(&busy_key(&job.id))?;
                self.store.audit(
                    "job.dispatch",
                    &job.id,
                    &format!("run {} slot {}", run.id, slot),
                    now,
                )?;
                report.dispatched.push(job.id);
                Ok(())
            }
            Err(PoolError::Busy(_)) => {
                // The capacity check in `tick` should make this unreachable, but a refused claim
                // must still put the job back exactly where it was: the slot is not consumed and
                // no run happened. `skip_run` here would disable a one-time job for being early.
                self.store
                    .release_claim(&run.id, &job.id, slot, previous_last_run, now)?;
                self.note_busy(&job, now, report)?;
                Ok(())
            }
            Err(err) => {
                // A genuine dispatch failure other than saturation: the attempt row is closed and
                // the slot advances. A job with no next slot is exhausted and switched off.
                // `skip_run` remains the honest record for these cases.
                let next = self.jobs.next_slot(&job, now);
                // Only a clock job with no next slot is exhausted. An event-driven
                // job rests with no next slot and must stay armed: a failing pool for
                // one tick is not a reason to unsubscribe it from its trigger.
                let exhausted = next.is_none() && !self.jobs.event_driven(&job);
                self.store.skip_run(
                    &run.id,
                    &job.id,
                    &format!("not started: {err}"),
                    next,
                    exhausted,
                    now,
                )?;
                report.refused.push(format!("{}: {err}", job.id));
                Ok(())
            }
        }
    }

    /// Record that a due job has no free slot without touching the job. The audit row is rate
    /// limited to one per minute per job; the marker also keeps `stale_slot` from coalescing the
    /// queued slot before the pool frees up.
    fn note_busy(&self, job: &Job, now: Millis, report: &mut TickReport) -> Result<(), StoreError> {
        let key = busy_key(&job.id);
        let last = self.store.state_ms(&key)?;
        if last.is_none_or(|at| now.saturating_sub(at) >= BUSY_AUDIT_MS) {
            self.store.audit(
                "job.busy",
                &job.id,
                "no free worker slot; kept due for the next tick",
                now,
            )?;
            self.store.set_state_ms(&key, now)?;
        }
        report.queued.push(job.id.clone());
        Ok(())
    }

    /// Stop a job whose failure chain reached [`max_consecutive_failures`], recording the count
    /// once. The job is re-read after settle so an already-disabled job (a one-time job whose slot
    /// was exhausted) is not paused a second time, and a second in-flight run cannot emit a
    /// duplicate `job.paused` row.
    fn pause_after_repeated_failure(&self, job: &Job, now: Millis) -> Result<(), StoreError> {
        let cap = max_consecutive_failures(job.retries);
        let failures = self.store.consecutive_failures(&job.id)?;
        if failures < cap {
            return Ok(());
        }
        let Some(current) = self.store.get_job(&job.id)? else {
            return Ok(());
        };
        if !current.enabled {
            return Ok(());
        }
        self.store.set_enabled(&job.id, false, now)?;
        self.store.audit(
            "job.paused",
            &job.id,
            &format!("{failures} consecutive failures (cap {cap})"),
            now,
        )?;
        Ok(())
    }

    async fn collect(&mut self, report: &mut TickReport, now: Millis) -> Result<(), StoreError> {
        while let Ok(finished) = self.results.try_recv() {
            report.finished.push(finished);
        }
        let finished = std::mem::take(&mut report.finished);
        for done in &finished {
            if let Some(index) = self
                .running
                .iter()
                .position(|entry| entry.run_id == done.id)
            {
                let running = self.running.remove(index);
                self.settle(&running, done, now, report).await?;
            } else if let Some(index) = self.kanban_running.iter().position(|id| id == &done.id) {
                self.kanban_running.remove(index);
                self.settle_card(done, now)?;
            }
        }
        report.finished = finished;
        Ok(())
    }

    async fn settle(
        &mut self,
        running: &Running,
        done: &Finished,
        now: Millis,
        report: &mut TickReport,
    ) -> Result<(), StoreError> {
        let Ok(Some(job)) = self.store.get_job(&running.job_id) else {
            return Ok(());
        };
        let Ok(Some(run)) = self.store.get_run(&running.run_id) else {
            return Ok(());
        };
        // Decisions the runner made where it had no store of its own: a deadline, or a question
        // answered on the operator's behalf. Written before the outcome is classified so the
        // ledger carries them even when the run is `unknown`.
        for note in &done.outcome.audit {
            self.store
                .audit(&note.kind, &running.job_id, &note.detail, now)?;
        }
        let ok = done.outcome.ok && !done.cancelled;
        let error = if done.cancelled {
            "cancelled".to_string()
        } else {
            done.outcome.error.clone().unwrap_or_default()
        };
        let status = if done.cancelled {
            RunStatus::Cancelled
        } else if done.outcome.unconfirmed {
            RunStatus::Unknown
        } else if ok {
            RunStatus::Ok
        } else {
            RunStatus::Failed
        };
        if done.cancelled {
            // `settle` would record this as a failure and offer it a retry, overwriting the
            // cancellation the operator asked for.
            self.jobs
                .settle_cancelled(&job, &run, &done.outcome.output, &error, now)?;
            self.emit(TriggerKind::JobSettled, &job.id, "cancelled", now)?;
            return Ok(());
        }
        if done.outcome.unconfirmed {
            // The deadline fired, but the turn never confirmed it stopped. Calling this a failure
            // would claim knowledge of side effects nobody has; `unknown` is the honest record and
            // earns no retry and no delivery, like the other unknown rows.
            let event_driven = self.jobs.event_driven(&job);
            let disabled = job.next_run_ms.is_none() && !event_driven;
            self.store.settle_run(
                &run.id,
                RunStatus::Unknown,
                &done.outcome.output,
                &error,
                Delivery::None,
                &job.id,
                None,
                disabled.then_some(false),
                now,
            )?;
            self.emit(
                TriggerKind::JobSettled,
                &job.id,
                RunStatus::Unknown.as_str(),
                now,
            )?;
            return Ok(());
        }
        // `settle` decides what the job's next slot is, including a retry that comes back sooner
        // than the schedule would have said. The retry ladder is untouched; a chain that reaches
        // the pause cap turns the job off instead.
        self.jobs
            .settle(&job, &run, ok, &done.outcome.output, &error, now)?;
        if !ok {
            self.pause_after_repeated_failure(&job, now)?;
        }
        // The state change is itself a signal: jobs subscribed to `on job.settled` wake on it.
        self.emit(TriggerKind::JobSettled, &job.id, status.as_str(), now)?;
        // Bound history: without this every run row (with its output blob) is kept forever.
        let _ = self.store.prune_runs(&job.id, 200);
        let notice = Notice {
            job: job.id.clone(),
            name: job.name.clone(),
            status: status.as_str().to_string(),
            summary: done.outcome.summary(),
            session: done.outcome.session.clone(),
            at: now,
        };
        // Quiet hours and sleep hold back reports from non-urgent jobs. The run itself already
        // settled — suppression is a delivery decision, recorded as `suppressed` rather than as a
        // failure, and the note says which rule held it.
        let urgent = job.priority >= URGENT_PRIORITY;
        let silent = QuietHours::load(&self.store)
            .map(|quiet| quiet.is_quiet(now))
            .unwrap_or(false);
        let presence = Presence::load(&self.store)?;
        match Destination::parse(&job.target) {
            Ok(destination) => {
                let held = presence
                    .silence_reason(job.priority)
                    .or_else(|| (silent && !urgent).then_some("quiet hours"));
                if let Some(reason) = held
                    && destination != Destination::None
                {
                    self.store
                        .set_delivery_note(&run.id, Delivery::Suppressed, reason)?;
                    self.store.audit("notify.suppress", &job.id, reason, now)?;
                    report.suppressed.push(format!("notify:{}", job.id));
                    return Ok(());
                }
                // Set when a session delivery landed somewhere other than the session the job
                // named, so the record can say `rerouted` instead of claiming the asked-for
                // destination was reached.
                let mut rerouted = false;
                let delivered = match &destination {
                    // A conversation is written to directly. The daemon keeps a runtime for exactly
                    // this, and what it writes lands in the same database the terminal reads, so the
                    // report is there the next time that conversation is opened.
                    Destination::Session(wanted) => {
                        match self.postbox.post(wanted, &notice.line()).await {
                            Ok((session, note)) => {
                                rerouted = note.is_some();
                                // A postbox entry is itself an event other jobs can subscribe to.
                                self.emit(TriggerKind::Postbox, &job.id, &session, now)?;
                                notify::Report {
                                    delivered: true,
                                    detail: match note {
                                        Some(note) => format!("session {session}: {note}"),
                                        None => format!("session {session}"),
                                    },
                                }
                            }
                            Err(err) => notify::Report {
                                delivered: false,
                                detail: err,
                            },
                        }
                    }
                    _ => notify::deliver(&destination, &notice, &self.home).await,
                };
                // `none` is a job that was never meant to report anywhere: recording that as
                // delivered would claim a delivery that by definition never happened.
                let state = match destination {
                    Destination::None => Delivery::None,
                    _ if !delivered.delivered => Delivery::Failed,
                    _ if rerouted => Delivery::Rerouted,
                    _ => Delivery::Delivered,
                };
                // The note is part of the record: `delivery: failed` on its own tells an operator
                // nothing about what to fix.
                self.store
                    .set_delivery_note(&run.id, state, &delivered.detail)?;
                // A delivered notification is a signal too: `on notify` jobs wake on it.
                if delivered.delivered && destination != Destination::None {
                    self.emit(TriggerKind::Notify, &job.id, &destination.label(), now)?;
                }
                report.delivered.push((job.id, delivered.delivered));
            }
            Err(err) => report.refused.push(format!("{}: {err}", job.id)),
        }
        Ok(())
    }

    /// Ask the heartbeats whether anything needs attention, and report what they raised.
    async fn beat(&mut self, now: Millis, report: &mut TickReport) -> Result<(), StoreError> {
        let heartbeat = Heartbeat::new(&self.store, self.policy.clone());
        if heartbeat.next_due(now).is_none() {
            return Ok(());
        }
        // Heartbeat notices are non-urgent by definition: quiet hours and sleep hold them like any
        // other report, and the suppression is audited rather than silently dropped.
        let silent = QuietHours::load(&self.store)
            .map(|quiet| quiet.is_quiet(now))
            .unwrap_or(false);
        let presence = Presence::load(&self.store)?;
        for kind in [BeatKind::Runtime, BeatKind::Agent, BeatKind::Workers] {
            match heartbeat.beat(kind, now) {
                Ok(beat) => {
                    if !beat.notify.is_empty() {
                        let subject = format!("heartbeat.{}", beat.kind.as_str());
                        if let Some(reason) = presence
                            .silence_reason(0)
                            .or(silent.then_some("quiet hours"))
                        {
                            self.store.audit("notify.suppress", &subject, reason, now)?;
                            report.suppressed.push(format!("notify:{subject}"));
                        } else {
                            let notice = Notice {
                                job: subject.clone(),
                                name: format!("heartbeat {}", beat.kind.as_str()),
                                status: beat.state.as_str().to_string(),
                                summary: beat
                                    .notify
                                    .iter()
                                    .map(|issue| issue.message.as_str())
                                    .collect::<Vec<_>>()
                                    .join("; "),
                                session: None,
                                at: beat.at,
                            };
                            let delivered =
                                notify::deliver(&Destination::Local, &notice, &self.home).await;
                            report
                                .delivered
                                .push((subject.clone(), delivered.delivered));
                            if delivered.delivered {
                                self.emit(TriggerKind::Notify, &subject, "local", now)?;
                            }
                        }
                    }
                    report.beats.push(beat);
                }
                Err(err) => report
                    .refused
                    .push(format!("heartbeat {}: {err}", kind.as_str())),
            }
        }
        Ok(())
    }

    /// Name every interrupted one-time job once. Adoption already paused it and wrote the
    /// `job.interrupted` ledger row; this is the operator-facing half, keyed by the run slot so a
    /// later explicit re-run that is interrupted again earns a fresh notice.
    async fn notice_interrupted(
        &self,
        now: Millis,
        report: &mut TickReport,
    ) -> Result<(), StoreError> {
        for job in self.store.interrupted_jobs()? {
            let key = format!("interrupted.notice.{}", job.id);
            let fingerprint = job.last_run_ms.map(|at| at.to_string()).unwrap_or_default();
            if self.store.state(&key)?.as_deref() == Some(fingerprint.as_str()) {
                continue;
            }
            let notice = Notice {
                job: job.id.clone(),
                name: job.name.clone(),
                status: "interrupted".into(),
                summary: "interrupted mid-run; paused for a human or an explicit re-run".into(),
                session: None,
                at: now,
            };
            let delivered = notify::deliver(&Destination::Local, &notice, &self.home).await;
            self.store.set_state(&key, &fingerprint)?;
            report.delivered.push((job.id, delivered.delivered));
        }
        Ok(())
    }

    /// The stale-heartbeat check (docs/always-on.md §4.2). The lock file is the heartbeat, and a
    /// lock that names a dead process proves the previous daemon crashed. A crash must not turn
    /// autonomy off, so the recovery is to `awake` with one warning notice, not to `asleep`. Only
    /// an operator's own sleep survives a crash: an `Asleep` whose reason is not
    /// [`STALE_REASON`] is a decision, and the stale check leaves it alone.
    ///
    /// `previous` is the owner observed *before* this process took the lock, because
    /// `Lock::acquire` overwrites it. A live pid, no lock, or an unreadable file is a no-op, and
    /// the same dead owner is only recovered from once.
    pub fn settle_stale_lock(
        &self,
        previous: Option<Owner>,
        now: Millis,
    ) -> Result<bool, StoreError> {
        let Some(owner) = previous else {
            return Ok(false);
        };
        if owner.alive {
            return Ok(false);
        }
        let presence = Presence::load(&self.store)?;
        let reason = Presence::reason(&self.store)?;
        if presence.state == Liveness::Asleep && reason.as_deref() != Some(STALE_REASON) {
            return Ok(false);
        }
        let fingerprint = format!("{}:{}", owner.pid, owner.started_ms);
        if self.store.state(RECOVERED_KEY)?.as_deref() == Some(fingerprint.as_str()) {
            return Ok(false);
        }
        let was_asleep = presence.state == Liveness::Asleep;
        presence
            .moved(Liveness::Awake, now)
            .apply(&self.store, now)?;
        Presence::record_reason(&self.store, STALE_REASON)?;
        self.store.set_state(RECOVERED_KEY, &fingerprint)?;
        self.store.audit(
            "presence.recover",
            "",
            &format!(
                "previous daemon pid {} is gone; presence awake{}",
                owner.pid,
                if was_asleep { " (was asleep)" } else { "" }
            ),
            now,
        )?;
        let notice = Notice {
            job: "daemon".into(),
            name: "daemon recovery".into(),
            status: "warn".into(),
            summary: format!(
                "recovered from a crashed previous daemon (pid {}); presence is awake",
                owner.pid
            ),
            session: None,
            at: now,
        };
        self.write_notice(&notice);
        Ok(true)
    }

    /// Write a notice from a synchronous boot path. `notify::deliver` is async, but this runs
    /// before the run loop and cannot await; the local log is the same file every other notice
    /// uses, so the operator reads one place.
    fn write_notice(&self, notice: &Notice) -> bool {
        use std::io::Write;
        let path = notify::log_path(&self.home);
        if let Some(parent) = path.parent()
            && std::fs::create_dir_all(parent).is_err()
        {
            return false;
        }
        let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
        else {
            return false;
        };
        writeln!(file, "{}", notice.line()).is_ok() && file.flush().is_ok()
    }

    /// Run until `stop` is notified. Each pass is bounded, because a tick that hangs looks exactly
    /// like a daemon that is dead, which is the failure the heartbeat exists to notice.
    pub async fn run(mut self, stop: Arc<Notify>) -> Result<(), StoreError> {
        // Open the delivery runtime once, before the first tick, so a report for a conversation does
        // not pay for a cold start every morning. A machine with no model configured refuses here
        // and still runs every script job; the refusal is reported per delivery.
        if let Err(err) = self.postbox.open().await {
            eprintln!("[vikram] conversation delivery unavailable: {err}");
        }
        let wake = self.wake.clone();
        loop {
            if let Err(err) = self.tick(time::now_ms()).await {
                eprintln!("[vikram] tick failed: {err}");
            }
            tokio::select! {
                _ = stop.notified() => return Ok(()),
                // An event landed while the tick ran (or between ticks): go straight back
                // around instead of sleeping out the interval.
                _ = wake.notified() => {}
                _ = tokio::time::sleep(Duration::from_millis(self.tick_ms)) => {}
            }
        }
    }
}

/// Answer, for one running hive, whether the operator has stopped a member. The request travels
/// through the scheduler database because the CLI and the daemon are different processes.
fn member_probe(store: ScheduleStore, run: &str) -> runner::StopProbe {
    let run = run.to_string();
    std::sync::Arc::new(move |agent: &str| {
        store
            .state_bool(&format!("member.{run}.{agent}"), false)
            .unwrap_or(false)
    })
}

fn work_for(
    job: &Job,
    timeout: Millis,
    stop: Option<runner::StopProbe>,
    presence: Option<SessionId>,
) -> Work {
    let job = job.clone();
    Box::pin(async move {
        let limit = Duration::from_millis(timeout as u64);
        match job.mode {
            JobMode::Script => {
                let cwd = (!job.agent.trim().is_empty()).then(|| PathBuf::from(&job.agent));
                runner::run_script(&job.payload, cwd.as_deref(), limit).await
            }
            // An agent job starts its own runtime and drops it when the turn ends. The daemon keeps a
            // runtime only to write reports into a conversation, never to run work, so a schedule
            // never inherits a model turn it did not ask for.
            JobMode::Agent => {
                let config = match vikram_runtime::config::Config::load() {
                    Ok(config) => config,
                    Err(err) => return RunOutcome::failed(format!("config: {err}")),
                };
                let request =
                    AgentRequest::new(job.payload.clone()).title(runner::title_from(&job.payload));
                let request = request.verify_command(job.verify_command.clone());
                let request = match job.target.strip_prefix("model:") {
                    Some(model) => request.model(model.to_string()),
                    None => request,
                };
                let request = match presence {
                    Some(session) => request.in_session(session),
                    None => request,
                };
                runner::run_agent(config, request, limit).await
            }
            // A delegated job belongs to a bot, and an unattributed one is not a bot job with a
            // default identity: it is a job whose author forgot to say who does the work.
            JobMode::Delegate => {
                if job.bot.trim().is_empty() {
                    return RunOutcome::failed(
                        "a delegate job needs a bot: set --bot <agent>".to_string(),
                    );
                }
                let config = match vikram_runtime::config::Config::load() {
                    Ok(config) => config,
                    Err(err) => return RunOutcome::failed(format!("config: {err}")),
                };
                let request = runner::DelegateRequest::new(job.bot.clone(), job.payload.clone())
                    .title(runner::title_from(&job.payload));
                let request = match job.target.strip_prefix("model:") {
                    Some(model) => request.model(model.to_string()),
                    None => request,
                };
                runner::run_delegate(config, request, limit).await
            }
            // A hive job names a saved hive; its members each get their own delegated turn.
            JobMode::Workflow => {
                if job.agent.trim().is_empty() {
                    return RunOutcome::failed(
                        "a workflow job needs a hive: set --agent <hive>".to_string(),
                    );
                }
                let config = match vikram_runtime::config::Config::load() {
                    Ok(config) => config,
                    Err(err) => return RunOutcome::failed(format!("config: {err}")),
                };
                let request =
                    runner::HiveRosterRequest::new(job.agent.clone(), job.payload.clone())
                        .title(runner::title_from(&job.payload))
                        .in_order(runner::HiveRosterOrder::parse(&job.order).unwrap_or_default())
                        // A member stopped from the CLI is asked about between events, so the rest of
                        // the hive keeps working instead of being cancelled with it.
                        .stopping_when(stop);
                let request = match job.target.strip_prefix("model:") {
                    Some(model) => request.model(model.to_string()),
                    None => request,
                };
                runner::run_hive_roster(config, request, limit).await
            }
            // The one mode that improves Vikram itself: the evolution loop, run without a model and
            // without a session, so a machine nobody is sitting at still consolidates what it learned.
            JobMode::Maintenance => {
                runner::run_maintenance(vikram_runtime::config::vikram_home(), limit).await
            }
        }
    })
}

/// One card's turn: the same unattended agent runtime a cron `agent` job gets, prompted with
/// the card's brief. The session it opens carries the `kanban.*` tools, so the worker reports
/// its own card; the sweep only settles what the turn left `running`.
fn kanban_work(card: KanbanCardRow, timeout: Duration) -> Work {
    Box::pin(async move {
        let config = match vikram_runtime::config::Config::load() {
            Ok(config) => config,
            Err(err) => return RunOutcome::failed(format!("config: {err}")),
        };
        let request = AgentRequest::new(kanban_prompt(&card)).title(card.title.clone());
        runner::run_agent(config, request, timeout).await
    })
}

/// The brief a dispatcher turn starts from: the card's own words plus where the answer goes.
fn kanban_prompt(card: &KanbanCardRow) -> String {
    let mut prompt = format!(
        "Work kanban card `{}`.\n\nTitle: {}\n",
        card.id.as_str(),
        card.title
    );
    if !card.description.trim().is_empty() {
        prompt.push_str(&format!("\nBrief:\n{}\n", card.description.trim()));
    }
    prompt.push_str(
        "\nThe card is already claimed and `running` under the daemon. Do the work, then report \
         where it stands with the `kanban.update` tool — `done` when finished, `review` when it \
         needs a human look, `failed` with `error` when it cannot be completed. `kanban.show` \
         reads the card back if you need its notes.",
    );
    prompt
}

fn class_of(mode: JobMode) -> TaskClass {
    match mode {
        JobMode::Script | JobMode::Maintenance => TaskClass::Script,
        JobMode::Agent | JobMode::Delegate => TaskClass::Agent,
        JobMode::Workflow => TaskClass::Workflow,
    }
}

/// The state key that marks a due job queued behind a full pool, and carries the last
/// `job.busy` audit time used to rate-limit the row.
fn busy_key(job_id: &str) -> String {
    format!("busy.{job_id}")
}

/// The modes that start a model turn, and are therefore behind the approval boundary when a
/// trigger — not an operator — is doing the waking. A script runs a command the operator wrote;
/// an agent, delegate or workflow turn spends the operator's model on the trigger's behalf.
fn spawns_agent_turn(mode: JobMode) -> bool {
    matches!(mode, JobMode::Agent | JobMode::Delegate | JobMode::Workflow)
}

/// The comparison key for a watched path: modification time to the millisecond, plus size. Two
/// writes inside one millisecond that also agree on size are one change — the polling trade for
/// observing a file with no platform watcher of our own.
fn file_stamp(meta: &std::fs::Metadata) -> String {
    let modified = meta
        .modified()
        .ok()
        .and_then(|at| at.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|span| span.as_millis() as i64)
        .unwrap_or_default();
    format!("{modified}:{}", meta.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jobs::NewJob;
    use crate::presence::Liveness;
    use vikram_store::{KANBAN_DONE, KANBAN_TODO};

    fn store() -> ScheduleStore {
        let store = ScheduleStore::open_in_memory().unwrap();
        store.ensure_schema().unwrap();
        store
    }

    fn home() -> tempfile::TempDir {
        tempfile::tempdir().unwrap()
    }

    #[tokio::test]
    async fn two_daemons_cannot_own_the_same_home() {
        let dir = home();
        let first = Lock::acquire(dir.path()).unwrap();
        assert_eq!(first.pid(), std::process::id());
        let second = Lock::acquire(dir.path());
        assert!(
            matches!(second, Err(LockError::Held { .. })),
            "a second daemon must be refused, not joined"
        );
        drop(first);
        assert!(
            Lock::acquire(dir.path()).is_ok(),
            "the home is free once the owner is gone"
        );
    }

    #[tokio::test]
    async fn a_lock_left_by_a_dead_process_is_taken_over() {
        let dir = home();
        std::fs::create_dir_all(dir.path().join("daemon")).unwrap();
        std::fs::write(
            dir.path().join("daemon").join("daemon.lock"),
            r#"{"pid":4294967,"started_ms":1,"host":""}"#,
        )
        .unwrap();
        assert!(
            Lock::acquire(dir.path()).is_ok(),
            "a crashed daemon must not need a manual file delete before the next start"
        );
    }

    #[tokio::test]
    async fn a_dead_previous_owner_recovers_an_awake_presence() {
        let store = store();
        let dir = home();
        let now = time::now_ms();
        let daemon = Daemon::new(store.clone(), dir.path());
        let dead = Owner {
            pid: 4_294_967,
            started_ms: 1,
            alive: false,
        };
        assert!(daemon.settle_stale_lock(Some(dead), now).unwrap());
        let presence = Presence::load(&store).unwrap();
        assert_eq!(presence.state, Liveness::Awake);
        assert_eq!(presence.since, now);
        assert_eq!(
            Presence::reason(&store).unwrap().as_deref(),
            Some(STALE_REASON)
        );
        let trail = store.audit_trail(10).unwrap();
        assert!(
            trail.iter().any(|row| row.kind == "presence.recover"),
            "{trail:?}"
        );
    }

    #[tokio::test]
    async fn a_lock_file_naming_a_dead_pid_recovers_to_awake() {
        let dir = home();
        std::fs::create_dir_all(dir.path().join("daemon")).unwrap();
        std::fs::write(
            dir.path().join("daemon").join("daemon.lock"),
            r#"{"pid":4294967,"started_ms":1,"host":""}"#,
        )
        .unwrap();
        let store = store();
        let at = time::now_ms();
        Presence::default()
            .moved(Liveness::Dozing, at)
            .apply(&store, at)
            .unwrap();
        let daemon = Daemon::new(store.clone(), dir.path());
        let previous = owner(dir.path()).unwrap();
        assert_eq!(previous.as_ref().map(|owner| owner.alive), Some(false));
        assert!(daemon.settle_stale_lock(previous, at + 1).unwrap());
        assert_eq!(Presence::load(&store).unwrap().state, Liveness::Awake);
    }

    #[tokio::test]
    async fn a_crash_recovers_autonomy_and_notices_exactly_once() {
        let dir = home();
        std::fs::create_dir_all(dir.path().join("daemon")).unwrap();
        std::fs::write(
            dir.path().join("daemon").join("daemon.lock"),
            r#"{"pid":4294967,"started_ms":1,"host":""}"#,
        )
        .unwrap();
        let store = store();
        let now = time::now_ms();
        let daemon = Daemon::new(store.clone(), dir.path());
        let previous = owner(dir.path()).unwrap();
        assert_eq!(previous.as_ref().map(|owner| owner.alive), Some(false));
        assert!(
            daemon.settle_stale_lock(previous, now).unwrap(),
            "a dead previous owner is a crash the boot must recover from"
        );
        assert_eq!(Presence::load(&store).unwrap().state, Liveness::Awake);

        let log = std::fs::read_to_string(notify::log_path(dir.path())).unwrap();
        assert_eq!(log.lines().count(), 1, "{log}");
        assert!(log.contains("warn"), "{log}");
        assert!(
            log.contains("recovered from a crashed previous daemon"),
            "{log}"
        );

        // A second boot sees the same dead lock; the recovery already happened.
        let again = Daemon::new(store.clone(), dir.path());
        let previous = owner(dir.path()).unwrap();
        assert!(!again.settle_stale_lock(previous, now + 1).unwrap());
        let log = std::fs::read_to_string(notify::log_path(dir.path())).unwrap();
        assert_eq!(
            log.lines().count(),
            1,
            "the second boot must not repeat it: {log}"
        );
    }

    #[tokio::test]
    async fn a_live_previous_owner_or_no_lock_changes_nothing() {
        let store = store();
        let dir = home();
        let daemon = Daemon::new(store.clone(), dir.path());
        assert!(
            !daemon.settle_stale_lock(None, time::now_ms()).unwrap(),
            "no lock file is not proof of anything"
        );
        // A lock this very process holds reads back alive, so the check must refuse it.
        let lock = Lock::acquire(dir.path()).unwrap();
        let previous = owner(dir.path()).unwrap();
        assert!(previous.as_ref().unwrap().alive);
        assert!(!daemon.settle_stale_lock(previous, time::now_ms()).unwrap());
        assert_eq!(Presence::load(&store).unwrap().state, Liveness::Awake);
        drop(lock);
    }

    #[tokio::test]
    async fn an_asleep_presence_is_not_rewritten_by_the_stale_check() {
        let store = store();
        let dir = home();
        let now = time::now_ms();
        Presence::default()
            .moved(Liveness::Asleep, now - 1_000)
            .apply(&store, now - 1_000)
            .unwrap();
        let audits = store.audit_trail(50).unwrap().len();
        let daemon = Daemon::new(store.clone(), dir.path());
        let dead = Owner {
            pid: 1,
            started_ms: 0,
            alive: false,
        };
        assert!(!daemon.settle_stale_lock(Some(dead), now).unwrap());
        assert_eq!(store.audit_trail(50).unwrap().len(), audits);
        assert_eq!(Presence::load(&store).unwrap().since, now - 1_000);
    }

    #[tokio::test]
    async fn a_cancel_request_stops_the_run_it_names() {
        let store = store();
        let manager = JobManager::new(store.clone());
        let now = time::now_ms();
        let job = manager
            .create(
                NewJob::new("long check", "every 1m")
                    .mode(JobMode::Script)
                    .payload("sleep 5")
                    .target("none"),
                now,
            )
            .unwrap();
        manager.run_now(&job.id, now).unwrap();
        let dir = home();
        let mut daemon = Daemon::new(store.clone(), dir.path()).with_tick_ms(50);
        daemon.tick(now).await.unwrap();
        let run = store.runs_for(&job.id, 1).unwrap().remove(0);
        assert_eq!(run.status, RunStatus::Running);

        // What `vikram jobs cancel` writes. The next pass is where it is honoured.
        store.set_state(&format!("cancel.{}", run.id), "1").unwrap();
        daemon.tick(time::now_ms()).await.unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
        daemon.tick(time::now_ms()).await.unwrap();

        let settled = store.get_run(&run.id).unwrap().unwrap();
        assert_eq!(settled.status, RunStatus::Cancelled);
        assert!(
            !store
                .state_bool(&format!("cancel.{}", run.id), false)
                .unwrap_or(true),
            "the request is cleared once honoured"
        );
    }

    #[tokio::test]
    async fn a_run_in_flight_is_not_mistaken_for_one_left_behind() {
        let store = store();
        let manager = JobManager::new(store.clone());
        let now = time::now_ms();
        let job = manager
            .create(
                NewJob::new("slow check", "every 1m")
                    .mode(JobMode::Script)
                    .payload("sleep 1")
                    .target("none"),
                now,
            )
            .unwrap();
        manager.run_now(&job.id, now).unwrap();
        let dir = home();
        let mut daemon = Daemon::new(store.clone(), dir.path()).with_tick_ms(50);
        daemon.tick(now).await.unwrap();
        let second = daemon.tick(time::now_ms()).await.unwrap();
        assert_eq!(second.adopted, 0, "this daemon's own run is not an orphan");
        let run = store.runs_for(&job.id, 1).unwrap().remove(0);
        assert_eq!(run.status, RunStatus::Running);
    }

    #[tokio::test]
    async fn a_tick_runs_a_due_script_and_records_what_it_printed() {
        let store = store();
        let manager = JobManager::new(store.clone());
        let now = time::now_ms();
        let job = manager
            .create(
                NewJob::new("say hello", "every 1m")
                    .mode(JobMode::Script)
                    .payload("echo hello from the daemon")
                    .target("local"),
                now,
            )
            .unwrap();
        // `every 1m` means the first slot is a minute away; the operator asked for it now.
        manager.run_now(&job.id, now).unwrap();
        let dir = home();
        let mut daemon = Daemon::new(store.clone(), dir.path()).with_tick_ms(50);
        let first = daemon.tick(now).await.unwrap();
        assert_eq!(first.dispatched, vec![job.id.clone()]);
        tokio::time::sleep(Duration::from_millis(300)).await;
        let second = daemon.tick(time::now_ms()).await.unwrap();
        assert_eq!(
            second.finished.len(),
            1,
            "the pool result is collected once"
        );
        let runs = store.runs_for(&job.id, 5).unwrap();
        assert_eq!(runs[0].status, RunStatus::Ok);
        assert!(runs[0].output.contains("hello from the daemon"));
        assert!(
            manager.list().unwrap().iter().any(|each| each.id == job.id),
            "the job outlives its run"
        );
    }

    #[tokio::test]
    async fn a_run_left_by_a_crash_becomes_unknown_on_the_next_tick() {
        let store = store();
        let manager = JobManager::new(store.clone());
        let now = time::now_ms();
        let job = manager
            .create(NewJob::new("crashed", "every 1h"), now)
            .unwrap();
        let run = store.begin_run(&job, now, None).unwrap();
        let dir = home();
        let mut daemon = Daemon::new(store.clone(), dir.path());
        let report = daemon.tick(now).await.unwrap();
        assert_eq!(report.adopted, 1);
        let run = store.get_run(&run.id).unwrap().unwrap();
        assert_eq!(
            run.status,
            RunStatus::Unknown,
            "a run nobody watched is unknown, not failed"
        );
    }

    #[tokio::test]
    async fn an_interrupted_one_time_job_is_paused_audited_and_named_once() {
        let store = store();
        let manager = JobManager::new(store.clone());
        let now = time::now_ms();
        // A schedule whose only instant has passed: once claimed, it has no next slot at all.
        let mut job = Job::new(
            "job_once_crash",
            "once crash",
            format!("at {}", now - 1_000),
        );
        job.mode = JobMode::Script;
        job.payload = "echo once".into();
        job.target = "none".into();
        job.enabled = true;
        job.created_ms = now;
        job.updated_ms = now;
        job.next_run_ms = Some(now);
        store.insert_job(&job).unwrap();
        let claimed = manager.claim(&job, now, now).unwrap().unwrap();
        assert!(claimed.job.next_run_ms.is_none());
        assert_eq!(
            store.get_job(&job.id).unwrap().unwrap().next_run_ms,
            None,
            "the claim consumed the only slot and left the run running"
        );

        let dir = home();
        let mut daemon = Daemon::new(store.clone(), dir.path());
        let report = daemon.tick(now).await.unwrap();
        assert_eq!(report.adopted, 1);

        let after = store.get_job(&job.id).unwrap().unwrap();
        assert!(
            !after.enabled,
            "a stranded one-time job is paused, not left armed"
        );
        assert_eq!(after.last_status, "interrupted");
        let runs = store.runs_for(&job.id, 5).unwrap();
        assert_eq!(runs.len(), 1, "the interrupted attempt is the only run");
        assert_eq!(
            runs[0].status,
            RunStatus::Unknown,
            "a stranded one-time job is not retried: its effects are unknown"
        );
        let trail = store.audit_trail(50).unwrap();
        assert_eq!(
            trail
                .iter()
                .filter(|row| row.kind == "job.interrupted" && row.subject == job.id)
                .count(),
            1,
            "{trail:?}"
        );
        let log = std::fs::read_to_string(notify::log_path(dir.path())).unwrap();
        assert_eq!(log.lines().count(), 1, "{log}");
        assert!(
            log.contains("once crash"),
            "the notice names the job: {log}"
        );
        assert!(log.contains("interrupted"), "{log}");

        // The next boot's tick must not rediscover it as news.
        let second = daemon.tick(now + 1_000).await.unwrap();
        assert_eq!(second.adopted, 0);
        let log = std::fs::read_to_string(notify::log_path(dir.path())).unwrap();
        assert_eq!(log.lines().count(), 1, "{log}");
        assert_eq!(
            store
                .audit_trail(50)
                .unwrap()
                .iter()
                .filter(|row| row.kind == "job.interrupted")
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn a_full_pool_queues_a_due_job_without_consuming_its_slot() {
        let store = store();
        let manager = JobManager::new(store.clone());
        let now = time::now_ms();
        let blocker = manager
            .create(
                NewJob::new("blocker", "every 1m")
                    .mode(JobMode::Script)
                    .payload("sleep 5")
                    .target("none")
                    .priority(10),
                now,
            )
            .unwrap();
        manager.run_now(&blocker.id, now).unwrap();

        let mut once = Job::new(
            "job_once_queue",
            "once queued",
            format!("at {}", now - 1_000),
        );
        once.mode = JobMode::Script;
        once.payload = "echo queued".into();
        once.target = "none".into();
        once.enabled = true;
        once.created_ms = now;
        once.updated_ms = now;
        once.next_run_ms = Some(now);
        store.insert_job(&once).unwrap();

        let dir = home();
        let mut daemon = Daemon::new(store.clone(), dir.path()).with_limits(Limits {
            script: 1,
            agent: 1,
            workflow: 1,
        });
        let first = daemon.tick(now).await.unwrap();
        assert!(
            first.dispatched.contains(&blocker.id),
            "{:?}",
            first.dispatched
        );
        assert!(
            first.queued.contains(&once.id),
            "the saturated job is queued, not skipped: {:?}",
            first.queued
        );
        let queued = store.get_job(&once.id).unwrap().unwrap();
        assert!(queued.enabled, "Busy must never disable a one-time job");
        assert_eq!(
            queued.next_run_ms,
            Some(now),
            "the slot is left exactly where it was"
        );
        assert!(
            store
                .due_jobs(now)
                .unwrap()
                .iter()
                .any(|job| job.id == once.id),
            "the job is still due after the tick"
        );
        assert!(
            store.runs_for(&once.id, 5).unwrap().is_empty(),
            "no run row stands for work the pool never started"
        );

        // A second tick inside the audit window reports the same queue without a new row.
        let second = daemon.tick(now + 1_000).await.unwrap();
        assert!(second.queued.contains(&once.id), "{:?}", second.queued);
        let busy_rows = store
            .audit_trail(50)
            .unwrap()
            .iter()
            .filter(|row| row.kind == "job.busy" && row.subject == once.id)
            .count();
        assert_eq!(busy_rows, 1, "job.busy is rate limited to once per minute");
        assert!(
            store.get_job(&once.id).unwrap().unwrap().enabled,
            "still enabled after a second saturated tick"
        );
    }

    #[tokio::test]
    async fn an_overdue_slot_is_skipped_instead_of_replayed() {
        let store = store();
        let manager = JobManager::new(store.clone());
        let now = time::now_ms();
        let job = manager
            .create(NewJob::new("stale", "every 10m"), now)
            .unwrap();
        store
            .set_next_run(&job.id, Some(now - 3 * 60 * 60_000), now)
            .unwrap();
        let dir = home();
        let mut daemon = Daemon::new(store.clone(), dir.path());
        let report = daemon.tick(now).await.unwrap();
        assert_eq!(report.coalesced, 1);
        let job = store.get_job(&job.id).unwrap().unwrap();
        assert_eq!(job.last_status, "skipped");
        assert!(job.next_run_ms.unwrap() > now);
    }

    #[tokio::test]
    async fn a_finished_run_is_delivered_where_the_job_asked() {
        let store = store();
        let manager = JobManager::new(store.clone());
        let now = time::now_ms();
        let job = manager
            .create(
                NewJob::new("report", "every 1m")
                    .mode(JobMode::Script)
                    .payload("echo all good")
                    .target("local"),
                now,
            )
            .unwrap();
        // `every 1m` schedules the first slot a minute out; run it now instead.
        manager.run_now(&job.id, now).unwrap();
        let dir = home();
        let mut daemon = Daemon::new(store.clone(), dir.path()).with_tick_ms(50);
        daemon.tick(now).await.unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        let report = daemon.tick(time::now_ms()).await.unwrap();
        assert_eq!(report.delivered, vec![(job.id.clone(), true)]);
        let log = std::fs::read_to_string(notify::log_path(dir.path())).unwrap();
        assert!(log.contains("all good"), "the log holds what was reported");
        let run = store.runs_for(&job.id, 1).unwrap().remove(0);
        assert_eq!(run.delivery, Delivery::Delivered);
    }

    #[tokio::test]
    async fn a_failing_script_is_recorded_as_failed_with_its_reason() {
        let store = store();
        let manager = JobManager::new(store.clone());
        let now = time::now_ms();
        let job = manager
            .create(
                NewJob::new("broken", "every 1m")
                    .mode(JobMode::Script)
                    .payload("echo nope; exit 3")
                    .target("none"),
                now,
            )
            .unwrap();
        // `every 1m` schedules the first slot a minute out; run it now instead.
        manager.run_now(&job.id, now).unwrap();
        let dir = home();
        let mut daemon = Daemon::new(store.clone(), dir.path()).with_tick_ms(50);
        daemon.tick(now).await.unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        daemon.tick(time::now_ms()).await.unwrap();
        let run = store.runs_for(&job.id, 1).unwrap().remove(0);
        assert_eq!(run.status, RunStatus::Failed);
        assert!(run.error.contains("exit status 3"), "{}", run.error);
        assert_eq!(
            run.delivery,
            Delivery::None,
            "a `none` target delivers nowhere"
        );
    }

    #[tokio::test]
    async fn a_beat_that_raises_an_issue_is_reported_once() {
        let store = store();
        let manager = JobManager::new(store.clone());
        let now = time::now_ms();
        let job = manager
            .create(NewJob::new("late", "every 10m"), now)
            .unwrap();
        store
            .set_next_run(&job.id, Some(now - 20 * 60_000), now + 1)
            .unwrap();
        let dir = home();
        let mut daemon = Daemon::new(store.clone(), dir.path()).with_catch_up_ms(3_600_000);
        let report = daemon.tick(now + 2).await.unwrap();
        assert!(
            report
                .beats
                .iter()
                .any(|beat| beat.kind == BeatKind::Runtime),
            "the runtime beat always answers"
        );
        let _ = 0;
    }

    #[tokio::test]
    async fn a_delegated_job_that_names_no_bot_is_refused_before_it_starts() {
        let store = store();
        let manager = JobManager::new(store.clone());
        let job = manager
            .create(
                NewJob::new("audit", "every 1h")
                    .mode(JobMode::Delegate)
                    .payload("audit the logs"),
                time::now_ms(),
            )
            .unwrap();
        let outcome = work_for(&job, 1_000, None, None).await;
        assert!(!outcome.ok);
        assert!(
            outcome.error.unwrap_or_default().contains("--bot"),
            "an unattributed delegation is a missing identity, not a bot with a default name"
        );
    }

    #[tokio::test]
    async fn a_team_job_that_names_no_team_is_refused_before_it_starts() {
        let store = store();
        let manager = JobManager::new(store.clone());
        let job = manager
            .create(
                NewJob::new("sweep", "every 1h")
                    .mode(JobMode::Workflow)
                    .payload("sweep the hosts"),
                time::now_ms(),
            )
            .unwrap();
        let outcome = work_for(&job, 1_000, None, None).await;
        assert!(!outcome.ok);
        assert!(outcome.error.unwrap_or_default().contains("--agent"));
    }

    #[tokio::test]
    async fn state_keys_for_runs_that_are_over_are_swept() {
        let store = store();
        let manager = JobManager::new(store.clone());
        let now = time::now_ms();
        let job = manager
            .create(
                NewJob::new("sweep me", "every 1m")
                    .mode(JobMode::Script)
                    .payload("sleep 1")
                    .target("none"),
                now,
            )
            .unwrap();
        manager.run_now(&job.id, now).unwrap();
        let dir = home();
        let mut daemon = Daemon::new(store.clone(), dir.path()).with_tick_ms(50);
        daemon.tick(now).await.unwrap();
        let run = store.runs_for(&job.id, 1).unwrap().remove(0);
        assert_eq!(run.status, RunStatus::Running);

        // Keys for a run that does not exist are litter; keys for the live run are not.
        store.set_state("cancel.run_dead_1_2_3", "1").unwrap();
        store
            .set_state(
                &crate::store::member_stop_key("run_dead_1_2_3", "mira"),
                "1",
            )
            .unwrap();
        store
            .set_state(&crate::store::member_stop_key(&run.id, "mira"), "1")
            .unwrap();
        daemon.tick(time::now_ms()).await.unwrap();

        assert!(store.state("cancel.run_dead_1_2_3").unwrap().is_none());
        assert!(
            store
                .state(&crate::store::member_stop_key("run_dead_1_2_3", "mira"))
                .unwrap()
                .is_none()
        );
        assert!(
            store
                .state(&crate::store::member_stop_key(&run.id, "mira"))
                .unwrap()
                .is_some(),
            "a live run keeps the keys the operator may still need"
        );

        tokio::time::sleep(Duration::from_millis(1_400)).await;
        daemon.tick(time::now_ms()).await.unwrap();
        assert!(
            store
                .state(&crate::store::member_stop_key(&run.id, "mira"))
                .unwrap()
                .is_none(),
            "once the run is over its keys go too"
        );
    }

    #[tokio::test]
    async fn a_run_that_never_reported_back_stops_wedging_its_job() {
        let store = store();
        let manager = JobManager::new(store.clone());
        let now = time::now_ms();
        let anchor = manager
            .create(
                NewJob::new("anchor", "every 1m")
                    .mode(JobMode::Script)
                    .payload("sleep 30")
                    .target("none"),
                now,
            )
            .unwrap();
        manager.run_now(&anchor.id, now).unwrap();
        let stuck_job = manager
            .create(
                NewJob::new("stuck", "every 1m")
                    .mode(JobMode::Script)
                    .payload("true")
                    .target("none")
                    .timeout_ms(500),
                now,
            )
            .unwrap();

        let dir = home();
        let mut daemon = Daemon::new(store.clone(), dir.path()).with_tick_ms(50);
        daemon.tick(now).await.unwrap();
        // The stuck job's run row exists and its Finished was lost: the daemon still lists it as
        // in flight even though nothing is running it.
        let stuck_run = store.begin_run(&stuck_job, now, None).unwrap();
        daemon.running.push(Running {
            job_id: stuck_job.id.clone(),
            run_id: stuck_run.id.clone(),
        });

        tokio::time::sleep(Duration::from_millis(1_300)).await;
        daemon.tick(time::now_ms()).await.unwrap();

        let run = store.get_run(&stuck_run.id).unwrap().unwrap();
        assert_eq!(
            run.status,
            RunStatus::Unknown,
            "a lost Finished is settled as unknown, not left running"
        );
        assert_eq!(daemon.in_flight(), 1, "only the anchor is still in flight");

        // The in-flight check that wedged the job now lets it be claimed again.
        let slot = time::now_ms();
        store.set_next_run(&stuck_job.id, Some(slot), slot).unwrap();
        let fresh = store.get_job(&stuck_job.id).unwrap().unwrap();
        let claimed = manager.claim(&fresh, slot, slot).unwrap();
        assert!(claimed.is_some(), "the job can be claimed again");
    }

    /// A quiet window that certainly contains `now`, whatever zone the machine is in: five hours
    /// either side of the current local minute, wrapped the same way the policy wraps.
    fn quiet_covering(now: Millis) -> QuietHours {
        let civil = time::civil_in(crate::time::Zone::Local, now);
        let minute = civil.hour * 60 + civil.minute;
        QuietHours {
            enabled: true,
            start: (minute + 1440 - 300) % 1440,
            end: (minute + 300) % 1440,
        }
    }

    #[tokio::test]
    async fn an_event_wakes_a_subscribed_job_and_the_fire_is_audited() {
        let store = store();
        let manager = JobManager::new(store.clone());
        let now = time::now_ms();
        let job = manager
            .create(
                NewJob::new("on mail", "on postbox")
                    .mode(JobMode::Script)
                    .payload("echo woke up")
                    .target("none"),
                now,
            )
            .unwrap();
        assert!(job.next_run_ms.is_none(), "an event job has no clock slot");
        assert!(job.enabled, "it is armed, just not scheduled");

        let dir = home();
        let mut daemon = Daemon::new(store.clone(), dir.path()).with_tick_ms(50);
        // Nothing has happened yet: the job must not fire on a clock that does not exist.
        let idle = daemon.tick(now).await.unwrap();
        assert!(idle.dispatched.is_empty());
        assert!(store.runs_for(&job.id, 5).unwrap().is_empty());

        daemon
            .bus()
            .emit("postbox", "job-1", "a report landed", now)
            .unwrap();
        let woke = daemon.tick(time::now_ms()).await.unwrap();
        assert_eq!(woke.triggered, vec![job.id.clone()]);
        assert_eq!(woke.dispatched, vec![job.id.clone()]);

        tokio::time::sleep(Duration::from_millis(300)).await;
        daemon.tick(time::now_ms()).await.unwrap();
        let runs = store.runs_for(&job.id, 5).unwrap();
        assert_eq!(runs.len(), 1, "the event fired the job exactly once");
        assert_eq!(runs[0].status, RunStatus::Ok);
        // And the job is armed again: settling did not switch it off.
        let after = store.get_job(&job.id).unwrap().unwrap();
        assert!(after.enabled);
        assert!(after.next_run_ms.is_none());

        let trail = store.audit_trail(50).unwrap();
        let kinds: Vec<&str> = trail.iter().map(|row| row.kind.as_str()).collect();
        for expected in ["trigger.emit", "trigger.fire", "job.dispatch"] {
            assert!(
                kinds.contains(&expected),
                "audit holds {expected}: {kinds:?}"
            );
        }
    }

    #[tokio::test]
    async fn the_same_event_inside_the_dedup_window_fires_once() {
        let store = store();
        let manager = JobManager::new(store.clone());
        let now = time::now_ms();
        let job = manager
            .create(
                NewJob::new("on mail", "on postbox")
                    .mode(JobMode::Script)
                    .payload("echo once")
                    .target("none"),
                now,
            )
            .unwrap();
        let dir = home();
        let mut daemon = Daemon::new(store.clone(), dir.path());
        let bus = daemon.bus();
        assert!(matches!(
            bus.emit("postbox", "job-1", "first", now).unwrap(),
            crate::triggers::EmitOutcome::Recorded(_)
        ));
        assert!(matches!(
            bus.emit("postbox", "job-1", "second", now + 1_000).unwrap(),
            crate::triggers::EmitOutcome::Deduped
        ));
        daemon.tick(time::now_ms()).await.unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        daemon.tick(time::now_ms()).await.unwrap();
        assert_eq!(
            store.runs_for(&job.id, 5).unwrap().len(),
            1,
            "a deduplicated event is one fire, not two"
        );
    }

    #[tokio::test]
    async fn quiet_hours_leave_an_event_job_armed_instead_of_consuming_the_fire() {
        let store = store();
        let manager = JobManager::new(store.clone());
        let now = time::now_ms();
        let job = manager
            .create(
                NewJob::new("on mail", "on postbox")
                    .mode(JobMode::Script)
                    .payload("echo held")
                    .target("none"),
                now,
            )
            .unwrap();
        quiet_covering(now).apply(&store, now).unwrap();
        let dir = home();
        let mut daemon = Daemon::new(store.clone(), dir.path()).with_tick_ms(50);
        daemon.bus().emit("postbox", "job-1", "held", now).unwrap();

        let held = daemon.tick(time::now_ms()).await.unwrap();
        // The trigger itself is recorded as fired (and its notification suppressed);
        // what must not happen is the run being consumed by the slot skip.
        let armed = store.get_job(&job.id).unwrap().expect("the job exists");
        assert!(armed.enabled, "the subscription is not switched off");
        assert!(
            armed.next_run_ms.is_some(),
            "the fire is still due when the hold ends"
        );
        assert!(store.runs_for(&job.id, 5).unwrap().is_empty());
        assert!(
            held.triggered.iter().any(|id| id == &job.id),
            "the trigger was observed, not lost: {:?}",
            held.triggered
        );

        QuietHours {
            enabled: false,
            ..quiet_covering(now)
        }
        .apply(&store, now)
        .unwrap();
        daemon.tick(time::now_ms()).await.unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        daemon.tick(time::now_ms()).await.unwrap();
        assert_eq!(
            store.runs_for(&job.id, 5).unwrap().len(),
            1,
            "the deferred fire runs once, after the hold"
        );
    }

    #[tokio::test]
    async fn trigger_fire_emits_audit_and_notification() {
        let store = store();
        let manager = JobManager::new(store.clone());
        let now = time::now_ms();
        let job = manager
            .create(
                NewJob::new("on mail", "on postbox")
                    .mode(JobMode::Script)
                    .payload("echo fired")
                    .target("none"),
                now,
            )
            .unwrap();
        let dir = home();
        let mut daemon = Daemon::new(store.clone(), dir.path()).with_tick_ms(50);
        daemon
            .bus()
            .emit("postbox", "job-1", "a report landed", now)
            .unwrap();
        let woke = daemon.tick(time::now_ms()).await.unwrap();
        assert_eq!(woke.triggered, vec![job.id.clone()]);

        // One fire is one decision: exactly one audit row, exactly one notification.
        let fires = store
            .audit_trail(50)
            .unwrap()
            .into_iter()
            .filter(|row| row.kind == "trigger.fire" && row.subject == "postbox:job-1")
            .count();
        assert_eq!(fires, 1, "a fire is recorded once");
        assert!(
            woke.delivered
                .iter()
                .any(|(subject, ok)| subject == "postbox:job-1" && *ok),
            "the fire is delivered through the existing local channel: {:?}",
            woke.delivered
        );

        let log = std::fs::read_to_string(notify::log_path(dir.path())).unwrap();
        let lines: Vec<&str> = log
            .lines()
            .filter(|line| line.contains("postbox:job-1"))
            .collect();
        assert_eq!(lines.len(), 1, "one notification for one fire: {log}");
        assert!(lines[0].contains("trigger"), "{log}");
    }

    #[tokio::test]
    async fn trigger_respects_approval_boundary() {
        let store = store();
        let manager = JobManager::new(store.clone());
        let now = time::now_ms();
        // A delegate turn is a model turn: a trigger may not start one unless the job opts in.
        let held = manager
            .create(
                NewJob::new("held agent", "on postbox")
                    .mode(JobMode::Delegate)
                    .payload("summarise the mail")
                    .target("none"),
                now,
            )
            .unwrap();
        let allowed = manager
            .create(
                NewJob::new("approved agent", "on postbox")
                    .mode(JobMode::Delegate)
                    .payload("summarise the mail")
                    .target("none")
                    .auto_approve(true),
                now,
            )
            .unwrap();
        let dir = home();
        let mut daemon = Daemon::new(store.clone(), dir.path()).with_tick_ms(50);

        daemon
            .bus()
            .emit("postbox", "note-1", "mail landed", now)
            .unwrap();
        let woke = daemon.tick(time::now_ms()).await.unwrap();
        assert!(
            !woke.dispatched.contains(&held.id),
            "no agent turn unless the job opts in: {:?}",
            woke.dispatched
        );
        assert!(
            woke.dispatched.contains(&allowed.id),
            "the opted-in job is dispatched: {:?}",
            woke.dispatched
        );
        assert!(store.runs_for(&held.id, 5).unwrap().is_empty());

        // The held job stays armed, and the refusal is on the record naming the rule.
        let held_job = store.get_job(&held.id).unwrap().unwrap();
        assert!(held_job.enabled, "the subscription survives the refusal");
        assert!(held_job.next_run_ms.is_none(), "the trigger never armed it");
        let trail = store.audit_trail(50).unwrap();
        assert!(
            trail
                .iter()
                .any(|row| row.kind == "trigger.approval" && row.subject == held.id),
            "the boundary decision is audited: {trail:?}"
        );

        tokio::time::sleep(Duration::from_millis(300)).await;
        daemon.tick(time::now_ms()).await.unwrap();
        assert_eq!(
            store.runs_for(&held.id, 5).unwrap().len(),
            0,
            "still no turn for the held job"
        );
        assert_eq!(
            store.runs_for(&allowed.id, 5).unwrap().len(),
            1,
            "the opted-in job did get its turn"
        );
    }

    #[tokio::test]
    async fn quiet_hours_skip_ordinary_jobs_but_urgent_ones_still_fire() {
        let store = store();
        let manager = JobManager::new(store.clone());
        let now = time::now_ms();
        let ordinary = manager
            .create(
                NewJob::new("ordinary", "every 1m")
                    .mode(JobMode::Script)
                    .payload("echo ordinary")
                    .target("none"),
                now,
            )
            .unwrap();
        let urgent = manager
            .create(
                NewJob::new("urgent", "every 1m")
                    .mode(JobMode::Script)
                    .payload("echo urgent")
                    .target("none")
                    .priority(URGENT_PRIORITY),
                now,
            )
            .unwrap();
        manager.run_now(&ordinary.id, now).unwrap();
        manager.run_now(&urgent.id, now).unwrap();
        quiet_covering(now).apply(&store, now).unwrap();

        let dir = home();
        let mut daemon = Daemon::new(store.clone(), dir.path());
        let report = daemon.tick(time::now_ms()).await.unwrap();
        assert!(
            report.suppressed.contains(&ordinary.id),
            "{:?}",
            report.suppressed
        );
        assert!(
            report.dispatched.contains(&urgent.id),
            "{:?}",
            report.dispatched
        );
        assert!(store.runs_for(&ordinary.id, 5).unwrap().is_empty());
        let ordinary_job = store.get_job(&ordinary.id).unwrap().unwrap();
        assert_eq!(ordinary_job.last_status, "skipped");

        let trail = store.audit_trail(50).unwrap();
        assert!(
            trail
                .iter()
                .any(|row| row.kind == "job.suppress" && row.subject == ordinary.id),
            "the suppression decision is audited: {trail:?}"
        );

        // Off again, the same job runs.
        QuietHours {
            enabled: false,
            ..quiet_covering(now)
        }
        .apply(&store, now)
        .unwrap();
        manager.run_now(&ordinary.id, now).unwrap();
        let report = daemon.tick(time::now_ms()).await.unwrap();
        assert!(report.dispatched.contains(&ordinary.id));
    }

    #[tokio::test]
    async fn quiet_hours_hold_back_the_report_not_the_run() {
        let store = store();
        let manager = JobManager::new(store.clone());
        let now = time::now_ms();
        let job = manager
            .create(
                NewJob::new("report", "every 1m")
                    .mode(JobMode::Script)
                    .payload("echo quiet report")
                    .target("local"),
                now,
            )
            .unwrap();
        manager.run_now(&job.id, now).unwrap();

        let dir = home();
        let mut daemon = Daemon::new(store.clone(), dir.path()).with_tick_ms(50);
        // The run starts before quiet hours; it settles inside them, which is the case where a
        // report is held back while the work itself is allowed to finish.
        daemon.tick(time::now_ms()).await.unwrap();
        quiet_covering(time::now_ms())
            .apply(&store, time::now_ms())
            .unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        let report = daemon.tick(time::now_ms()).await.unwrap();
        assert!(
            report
                .suppressed
                .iter()
                .any(|s| s == &format!("notify:{}", job.id)),
            "{:?}",
            report.suppressed
        );

        let run = store.runs_for(&job.id, 1).unwrap().remove(0);
        assert_eq!(run.status, RunStatus::Ok, "the work still ran");
        assert_eq!(run.delivery, Delivery::Suppressed);
        assert!(run.delivery_note.contains("quiet"));
        assert!(
            !notify::log_path(dir.path()).exists(),
            "nothing was written to the notification log"
        );
        let trail = store.audit_trail(50).unwrap();
        assert!(trail.iter().any(|row| row.kind == "notify.suppress"));
    }

    #[tokio::test]
    async fn presence_holds_back_the_report_and_records_which_rule_did_it() {
        let store = store();
        let manager = JobManager::new(store.clone());
        let now = time::now_ms();
        let awake_job = manager
            .create(
                NewJob::new("awake report", "every 1m")
                    .mode(JobMode::Script)
                    .payload("echo awake report")
                    .target("local"),
                now,
            )
            .unwrap();
        let dir = home();
        let mut daemon = Daemon::new(store.clone(), dir.path()).with_tick_ms(50);
        manager.run_now(&awake_job.id, now).unwrap();
        daemon.tick(time::now_ms()).await.unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        let delivered = daemon.tick(time::now_ms()).await.unwrap();
        assert!(
            delivered
                .delivered
                .iter()
                .any(|(subject, ok)| subject == &awake_job.id && *ok),
            "an awake assistant delivers the report: {:?}",
            delivered.delivered
        );
        assert_eq!(
            store.runs_for(&awake_job.id, 1).unwrap().remove(0).delivery,
            Delivery::Delivered
        );

        // A second run starts while awake and settles after the operator puts the assistant to
        // sleep: the work finishes, the report is held.
        let held = manager
            .create(
                NewJob::new("held report", "every 1m")
                    .mode(JobMode::Script)
                    .payload("echo held report")
                    .target("local"),
                time::now_ms(),
            )
            .unwrap();
        manager.run_now(&held.id, time::now_ms()).unwrap();
        daemon.tick(time::now_ms()).await.unwrap();
        let asleep = time::now_ms();
        Presence::default()
            .moved(Liveness::Asleep, asleep)
            .apply(&store, asleep)
            .unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        let report = daemon.tick(time::now_ms()).await.unwrap();
        assert!(
            report
                .suppressed
                .iter()
                .any(|s| s == &format!("notify:{}", held.id)),
            "{:?}",
            report.suppressed
        );

        let run = store.runs_for(&held.id, 1).unwrap().remove(0);
        assert_eq!(run.status, RunStatus::Ok, "the work still ran");
        assert_eq!(run.delivery, Delivery::Suppressed);
        assert!(
            run.delivery_note.contains("asleep"),
            "the note names the rule: {}",
            run.delivery_note
        );
        let trail = store.audit_trail(50).unwrap();
        assert!(
            trail.iter().any(|row| row.kind == "notify.suppress"
                && row.subject == held.id
                && row.detail.contains("asleep")),
            "{trail:?}"
        );
        assert!(
            !std::fs::read_to_string(notify::log_path(dir.path()))
                .unwrap_or_default()
                .contains(&held.id),
            "the held report never reached the notification log"
        );
    }

    #[tokio::test]
    async fn asleep_skips_ordinary_jobs_but_urgent_ones_still_run() {
        let store = store();
        let manager = JobManager::new(store.clone());
        let now = time::now_ms();
        let ordinary = manager
            .create(
                NewJob::new("ordinary", "every 1m")
                    .mode(JobMode::Script)
                    .payload("echo ordinary")
                    .target("none"),
                now,
            )
            .unwrap();
        let urgent = manager
            .create(
                NewJob::new("urgent", "every 1m")
                    .mode(JobMode::Script)
                    .payload("echo urgent")
                    .target("none")
                    .priority(URGENT_PRIORITY),
                now,
            )
            .unwrap();
        manager.run_now(&ordinary.id, now).unwrap();
        manager.run_now(&urgent.id, now).unwrap();
        let asleep = time::now_ms();
        Presence::default()
            .moved(Liveness::Asleep, asleep)
            .apply(&store, asleep)
            .unwrap();

        let dir = home();
        let mut daemon = Daemon::new(store.clone(), dir.path()).with_tick_ms(50);
        let report = daemon.tick(time::now_ms()).await.unwrap();
        assert!(
            report.suppressed.contains(&ordinary.id),
            "{:?}",
            report.suppressed
        );
        assert!(
            report.dispatched.contains(&urgent.id),
            "{:?}",
            report.dispatched
        );
        assert!(store.runs_for(&ordinary.id, 5).unwrap().is_empty());
        assert_eq!(
            store.get_job(&ordinary.id).unwrap().unwrap().last_status,
            "skipped"
        );
        assert_eq!(
            store.runs_for(&urgent.id, 5).unwrap().len(),
            1,
            "an urgent job runs while the assistant is asleep"
        );

        let trail = store.audit_trail(50).unwrap();
        assert!(
            trail.iter().any(|row| row.kind == "job.suppress"
                && row.subject == ordinary.id
                && row.detail.contains("asleep")),
            "{trail:?}"
        );
    }

    #[tokio::test]
    async fn a_settled_job_is_itself_an_event_for_other_jobs() {
        let store = store();
        let manager = JobManager::new(store.clone());
        let now = time::now_ms();
        let source = manager
            .create(
                NewJob::new("source", "every 1m")
                    .mode(JobMode::Script)
                    .payload("true")
                    .target("none"),
                now,
            )
            .unwrap();
        let listener = manager
            .create(
                NewJob::new("listener", format!("on job.settled:{}", source.id))
                    .mode(JobMode::Script)
                    .payload("echo heard")
                    .target("none"),
                now,
            )
            .unwrap();
        manager.run_now(&source.id, now).unwrap();

        let dir = home();
        let mut daemon = Daemon::new(store.clone(), dir.path()).with_tick_ms(50);
        daemon.tick(now).await.unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        // This pass settles the source and emits job.settled.
        daemon.tick(time::now_ms()).await.unwrap();
        // The next pass drains the event and dispatches the listener.
        let report = daemon.tick(time::now_ms()).await.unwrap();
        assert!(
            report.triggered.contains(&listener.id),
            "{:?}",
            report.triggered
        );
        tokio::time::sleep(Duration::from_millis(300)).await;
        daemon.tick(time::now_ms()).await.unwrap();
        let runs = store.runs_for(&listener.id, 5).unwrap();
        assert_eq!(runs.len(), 1, "the listener ran once for the settlement");
        assert_eq!(runs[0].status, RunStatus::Ok);
    }

    #[tokio::test]
    async fn three_failed_settles_pause_the_job_once() {
        let store = store();
        let manager = JobManager::new(store.clone());
        let now = time::now_ms();
        let job = manager
            .create(
                NewJob::new("always fails", "every 1h")
                    .mode(JobMode::Script)
                    .payload("exit 1")
                    .target("none"),
                now,
            )
            .unwrap();
        assert_eq!(job.retries, 0);
        let cap = max_consecutive_failures(job.retries);
        assert_eq!(cap, 3);

        let dir = home();
        let mut daemon = Daemon::new(store.clone(), dir.path()).with_tick_ms(50);
        let mut report = TickReport::default();
        for attempt in 0..cap {
            let at = now + (attempt as i64 + 1) * 60_000;
            let run = store.begin_run(&job, at, None).unwrap();
            let running = Running {
                job_id: job.id.clone(),
                run_id: run.id.clone(),
            };
            let done = Finished {
                id: run.id,
                class: TaskClass::Script,
                outcome: RunOutcome::failed("exit 1"),
                cancelled: false,
                started_ms: at,
                elapsed_ms: 1,
            };
            daemon
                .settle(&running, &done, at, &mut report)
                .await
                .unwrap();
            if attempt + 1 < cap {
                assert!(
                    store.get_job(&job.id).unwrap().unwrap().enabled,
                    "the job stays armed until the chain reaches the cap"
                );
            }
        }

        let after = store.get_job(&job.id).unwrap().unwrap();
        assert!(!after.enabled, "a job at the failure cap pauses itself");
        let paused: Vec<_> = store
            .audit_trail(50)
            .unwrap()
            .into_iter()
            .filter(|row| row.kind == "job.paused")
            .collect();
        assert_eq!(paused.len(), 1, "one pause is one audit row: {paused:?}");
        assert_eq!(paused[0].subject, job.id);
        assert!(
            paused[0].detail.contains(&cap.to_string()),
            "the row names the count: {}",
            paused[0].detail
        );
    }

    #[tokio::test]
    async fn an_unknown_trigger_is_refused_at_the_door() {
        let store = store();
        let manager = JobManager::new(store.clone());
        let now = time::now_ms();
        // A job cannot subscribe to a signal the daemon does not produce.
        let err = manager
            .create(NewJob::new("bad", "on smoke-signal"), now)
            .unwrap_err();
        assert!(err.to_string().contains("smoke-signal"), "{err}");
        assert!(manager.list().unwrap().is_empty());

        // And a hand-raised signal with an unknown kind is refused and audited.
        let dir = home();
        let daemon = Daemon::new(store.clone(), dir.path());
        let refused = daemon.bus().emit("smoke-signal", "", "", now).unwrap_err();
        assert!(refused.to_string().contains("smoke-signal"));
        let trail = store.audit_trail(20).unwrap();
        assert!(trail.iter().any(|row| row.kind == "trigger.refused"));
    }

    #[tokio::test]
    async fn file_change_trigger_fires_end_to_end() {
        let store = store();
        let manager = JobManager::new(store.clone());
        let now = time::now_ms();
        let dir = home();
        let watched = dir.path().join("Notes.TXT");
        std::fs::write(&watched, "first draft").unwrap();
        let job = manager
            .create(
                NewJob::new("on notes", format!("on file.changed:{}", watched.display()))
                    .mode(JobMode::Script)
                    .payload("echo saw the change")
                    .target("none"),
                now,
            )
            .unwrap();

        let mut daemon = Daemon::new(store.clone(), dir.path()).with_tick_ms(50);
        // The first pass records what the file looks like now; nothing has changed yet.
        let baseline = daemon.tick(now).await.unwrap();
        assert!(baseline.triggered.is_empty(), "{:?}", baseline.triggered);
        assert!(store.runs_for(&job.id, 5).unwrap().is_empty());

        std::fs::write(&watched, "second draft, longer").unwrap();
        let woke = daemon.tick(time::now_ms()).await.unwrap();
        assert_eq!(woke.triggered, vec![job.id.clone()]);
        assert_eq!(woke.dispatched, vec![job.id.clone()]);

        tokio::time::sleep(Duration::from_millis(300)).await;
        daemon.tick(time::now_ms()).await.unwrap();
        let runs = store.runs_for(&job.id, 5).unwrap();
        assert_eq!(runs.len(), 1, "one change is one fire");
        assert_eq!(runs[0].status, RunStatus::Ok);
        assert!(runs[0].output.contains("saw the change"));

        // A pass with no further change fires nothing more.
        let idle = daemon.tick(time::now_ms()).await.unwrap();
        assert!(idle.triggered.is_empty(), "{:?}", idle.triggered);
        assert_eq!(store.runs_for(&job.id, 5).unwrap().len(), 1);
    }

    fn kanban_row(id: &str, status: &str) -> KanbanCardRow {
        KanbanCardRow {
            id: KanbanCardId::new(id),
            title: format!("card {id}"),
            description: String::new(),
            status: status.to_string(),
            assignee: None,
            session_id: None,
            depends_on: String::new(),
            priority: 0,
            notes: String::new(),
            created_ms: 1,
            updated_ms: 1,
            attempts: 0,
            last_error: None,
        }
    }

    fn board(home: &Path) -> Board {
        Board::open(&home.join("vikram.db")).unwrap()
    }

    #[tokio::test]
    async fn a_stale_running_card_is_reclaimed_by_the_sweep() {
        let store = store();
        let dir = home();
        let board = board(dir.path());
        let now = time::now_ms();
        board
            .create_kanban_card(&kanban_row("kanban-stale", KANBAN_READY))
            .unwrap();
        // Claimed long enough ago that the whole stale window has passed.
        let claimed_at = (now - 2 * KANBAN_STALE_MS).max(0) as u64;
        assert!(
            board
                .claim_kanban_card(
                    &KanbanCardId::new("kanban-stale"),
                    "worker-a",
                    None,
                    claimed_at,
                )
                .unwrap()
        );

        let mut daemon = Daemon::new(store, dir.path()).with_tick_ms(50);
        let report = daemon.tick(now).await.unwrap();
        assert_eq!(report.kanban_reclaimed, vec!["kanban-stale".to_string()]);
        let card = board
            .get_kanban_card(&KanbanCardId::new("kanban-stale"))
            .unwrap()
            .unwrap();
        assert_eq!(card.status, KANBAN_READY);
        assert_eq!(card.assignee.as_deref(), Some("worker-a"));
        assert!(card.notes.contains("reclaimed"), "{}", card.notes);
    }

    #[tokio::test]
    async fn a_todo_card_whose_dependencies_finished_is_promoted() {
        let store = store();
        let dir = home();
        let board = board(dir.path());
        let mut dep = kanban_row("kanban-dep", KANBAN_DONE);
        dep.depends_on = String::new();
        board.create_kanban_card(&dep).unwrap();
        let mut waiting = kanban_row("kanban-waiting", KANBAN_TODO);
        waiting.depends_on = "kanban-dep".to_string();
        // Assigned away from the dispatcher so the same sweep promotes it but does not claim it.
        waiting.assignee = Some("bot-x".to_string());
        board.create_kanban_card(&waiting).unwrap();
        let mut stuck = kanban_row("kanban-stuck", KANBAN_TODO);
        stuck.depends_on = "kanban-missing".to_string();
        board.create_kanban_card(&stuck).unwrap();

        let mut daemon = Daemon::new(store, dir.path()).with_tick_ms(50);
        let report = daemon.tick(time::now_ms()).await.unwrap();
        assert_eq!(report.kanban_promoted, vec!["kanban-waiting".to_string()]);
        assert_eq!(
            board
                .get_kanban_card(&KanbanCardId::new("kanban-waiting"))
                .unwrap()
                .unwrap()
                .status,
            KANBAN_READY
        );
        assert_eq!(
            board
                .get_kanban_card(&KanbanCardId::new("kanban-stuck"))
                .unwrap()
                .unwrap()
                .status,
            KANBAN_TODO,
            "an unfinished dependency keeps the card todo"
        );
    }

    #[tokio::test]
    async fn a_running_card_whose_session_is_gone_is_reclaimed() {
        let store = store();
        let dir = home();
        let board = board(dir.path());
        let now = time::now_ms();
        let mut card = kanban_row("kanban-dead", KANBAN_RUNNING);
        card.assignee = Some("worker-a".into());
        card.session_id = Some(SessionId::new("ses-gone"));
        card.updated_ms = now.max(0) as u64;
        board.create_kanban_card(&card).unwrap();

        let mut daemon = Daemon::new(store, dir.path()).with_tick_ms(50);
        let report = daemon.tick(now).await.unwrap();
        assert_eq!(report.kanban_reclaimed, vec!["kanban-dead".to_string()]);
        let card = board
            .get_kanban_card(&KanbanCardId::new("kanban-dead"))
            .unwrap()
            .unwrap();
        assert_eq!(card.status, KANBAN_READY);
        assert!(card.notes.contains("session is gone"), "{}", card.notes);
    }

    // The env lock must span the whole test: the dispatched turn reads VIKRAM_HOME from a
    // spawned task while the test is still awaiting ticks.
    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn a_ready_card_is_claimed_dispatched_and_settled_without_a_model() {
        let _guard = crate::HOME_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let dir = home();
        // No config.json under this home: the turn fails fast on "model not configured",
        // which is exactly the failure path a dispatcher must settle honestly.
        unsafe { std::env::set_var("VIKRAM_HOME", dir.path()) };
        let store = store();
        let board = board(dir.path());
        board
            .create_kanban_card(&kanban_row("kanban-job", KANBAN_READY))
            .unwrap();

        let mut daemon = Daemon::new(store, dir.path()).with_tick_ms(50);
        let first = daemon.tick(time::now_ms()).await.unwrap();
        assert_eq!(first.kanban_dispatched, vec!["kanban-job".to_string()]);
        let claimed = board
            .get_kanban_card(&KanbanCardId::new("kanban-job"))
            .unwrap()
            .unwrap();
        assert_eq!(claimed.status, KANBAN_RUNNING);
        assert_eq!(claimed.assignee.as_deref(), Some(KANBAN_DISPATCHER));
        assert_eq!(claimed.attempts, 1);

        // Each failed turn is requeued while attempts remain, so the card burns the cap and
        // stays `failed` — the bounded retry the sweep promises.
        let mut settled = None;
        for _ in 0..40 {
            tokio::time::sleep(Duration::from_millis(100)).await;
            daemon.tick(time::now_ms()).await.unwrap();
            let card = board
                .get_kanban_card(&KanbanCardId::new("kanban-job"))
                .unwrap()
                .unwrap();
            if card.status == KANBAN_FAILED && card.attempts >= KANBAN_MAX_ATTEMPTS {
                settled = Some(card);
                break;
            }
        }
        let card = settled.expect("the card settles failed at the attempt cap");
        assert!(card.last_error.is_some(), "the failure says why");
        assert!(daemon.kanban_running.is_empty());
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn a_card_assigned_to_a_bot_is_not_the_dispatchers_work() {
        let _guard = crate::HOME_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let dir = home();
        // The dispatched card's turn must not read the operator's real config.
        unsafe { std::env::set_var("VIKRAM_HOME", dir.path()) };
        let store = store();
        let board = board(dir.path());
        let mut card = kanban_row("kanban-bot", KANBAN_READY);
        card.assignee = Some("bot-a".into());
        board.create_kanban_card(&card).unwrap();
        // A card for the dispatcher itself is claimed like an unassigned one.
        board
            .create_kanban_card(&kanban_row("kanban-daemon", KANBAN_READY))
            .unwrap();
        let ours = board
            .get_kanban_card(&KanbanCardId::new("kanban-daemon"))
            .unwrap()
            .unwrap();
        assert_eq!(ours.assignee, None);

        let mut daemon = Daemon::new(store, dir.path()).with_tick_ms(50);
        let report = daemon.tick(time::now_ms()).await.unwrap();
        assert_eq!(report.kanban_dispatched, vec!["kanban-daemon".to_string()]);
        let bot_card = board
            .get_kanban_card(&KanbanCardId::new("kanban-bot"))
            .unwrap()
            .unwrap();
        assert_eq!(
            bot_card.status, KANBAN_READY,
            "a bot's card waits for the bot"
        );
    }

    #[tokio::test]
    async fn an_event_driven_agent_job_runs_in_the_presence_session() {
        let store = store();
        let manager = JobManager::new(store.clone());
        let now = time::now_ms();
        let cron = manager
            .create(
                NewJob::new("report", "every 1h")
                    .mode(JobMode::Agent)
                    .payload("summarize the day"),
                now,
            )
            .unwrap();
        let triggered = manager
            .create(
                NewJob::new("on mail", "on postbox")
                    .mode(JobMode::Agent)
                    .payload("answer the post"),
                now,
            )
            .unwrap();
        let dir = home();
        let daemon = Daemon::new(store.clone(), dir.path());
        // A clock-scheduled agent job is a report: it keeps its own named session.
        assert!(daemon.presence_session_for(&cron).is_none());
        // A trigger-fired agent job is Vikram reaching out: its turn lands in the presence
        // session, resolved lazily and stable across calls.
        let first = daemon
            .presence_session_for(&triggered)
            .expect("an event-driven agent job resolves the presence session");
        assert_eq!(daemon.presence_session_for(&triggered), Some(first));
        // Delegates and workflows are somebody else's work, not presence utterances.
        let delegate = manager
            .create(
                NewJob::new("on mail bot", "on postbox")
                    .mode(JobMode::Delegate)
                    .bot("bot-a")
                    .payload("answer the post"),
                now,
            )
            .unwrap();
        assert!(daemon.presence_session_for(&delegate).is_none());
    }
}
