//! Execution: what a scheduled job actually does when its slot comes up.
//!
//! Two shapes of work share one outcome type. An agent run starts the same runtime the terminal
//! interface starts and drives the same turn loop the headless `chat` command drives, in a session
//! of its own, so a scheduled prompt can never land inside a conversation somebody is having. A
//! script run never touches the model at all, because a job that only has to check a port should
//! not cost a token.

use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use vikram_contracts::{
    ApprovalId, Block, BotId, Message, PermissionMode, Role, SessionId, TurnId,
};
use vikram_link::local::Client as HubClient;
use vikram_link::wire::{EventKind, WireEvent};
use vikram_runtime::config::Config;
use vikram_runtime::types::{RuntimeEvent, RuntimeStatus, StateSnapshot, TurnOutcome, TurnState};
use vikram_runtime::{BotControl, Runtime, RuntimeHandle};

use crate::presence::{DISK_REASON, Liveness, Presence};
use crate::store::ScheduleStore;
use crate::time::{Millis, now_ms};

/// How much of a run's own words are kept. A job that prints a gigabyte must not fill the database.
const OUTPUT_CAP: usize = 64 * 1024;

/// The disk share at which maintenance dozes the daemon, and the share it must come back below to
/// wake it. The evolution loop measures the same band; the hysteresis lives here with the actuator.
const DISK_DOZE_SHARE: f32 = 0.95;
const DISK_WAKE_SHARE: f32 = 0.90;

/// A decision the runner wants the daemon's ledger to carry. The runner opens its own runtime and
/// has no store, so the supervisor writes these when it settles the run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunAudit {
    pub kind: String,
    pub detail: String,
}

/// What one execution produced, whether it was an agent turn or a script.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RunOutcome {
    pub ok: bool,
    /// What the work said, clipped to `OUTPUT_CAP`.
    pub output: String,
    /// The session the turn ran in, so the operator can go and read it.
    pub session: Option<String>,
    pub error: Option<String>,
    /// Decisions for the daemon's audit trail (`job.timed_out`, `job.question_unattended`, …).
    pub audit: Vec<RunAudit>,
    /// True when a deadline cut the run off but the turn could not be confirmed stopped. The run is
    /// reported as `unknown`, not failed, because its side effects may still be landing.
    pub unconfirmed: bool,
}

impl RunOutcome {
    pub fn finished(output: impl Into<String>, session: Option<String>) -> Self {
        Self {
            ok: true,
            output: clip(output.into()),
            session,
            error: None,
            audit: Vec::new(),
            unconfirmed: false,
        }
    }

    pub fn failed(error: impl Into<String>) -> Self {
        Self {
            ok: false,
            output: String::new(),
            session: None,
            error: Some(error.into()),
            audit: Vec::new(),
            unconfirmed: false,
        }
    }

    /// Add a decision record for the daemon to write once the run settles.
    fn record(&mut self, kind: &str, detail: impl Into<String>) {
        self.audit.push(RunAudit {
            kind: kind.to_string(),
            detail: detail.into(),
        });
    }

    /// The one line a run history needs.
    pub fn summary(&self) -> String {
        if self.ok {
            let first = self.output.lines().next().unwrap_or("").trim();
            if first.is_empty() {
                "finished".to_string()
            } else {
                clip_line(first)
            }
        } else {
            self.error
                .as_deref()
                .map(clip_line)
                .unwrap_or_else(|| "failed".to_string())
        }
    }
}

/// What to ask the agent to do.
#[derive(Debug, Clone)]
pub struct AgentRequest {
    pub prompt: String,
    /// The session title. Derived from the prompt when absent, so a job named "nightly report"
    /// reads as that in the session list rather than "Session 4".
    pub title: Option<String>,
    pub model: Option<String>,
    /// Refuse, rather than wait for, anything that wants approval. A scheduled job has nobody to
    /// approve it, and silently granting it would be the runtime authorising itself.
    pub unattended: bool,
    /// Run the turn in this existing session instead of opening a fresh one. Phase C routes
    /// event-driven agent jobs here — the presence session — so a trigger's turn lands in the
    /// one conversation the operator reads, while clock-scheduled jobs keep their own named
    /// sessions. The session must already exist in the store; `submit` fails honestly if the
    /// runtime did not load it.
    pub session: Option<SessionId>,
    /// The shell check the session's turns must pass before a `Completed` answer is delivered.
    /// Runs through the same sandboxed path `shell.run` uses; a failure is handed back to the
    /// model with the output, bounded so a check that can never pass cannot trap the turn.
    pub verify_command: Option<String>,
}

impl AgentRequest {
    pub fn new(prompt: impl Into<String>) -> Self {
        Self {
            prompt: prompt.into(),
            title: None,
            model: None,
            unattended: true,
            session: None,
            verify_command: None,
        }
    }

    /// Run the turn inside `session` rather than a job-owned one (the presence session for
    /// event-driven work).
    pub fn in_session(mut self, session: SessionId) -> Self {
        self.session = Some(session);
        self
    }

    pub fn title(mut self, title: impl Into<String>) -> Self {
        self.title = Some(title.into());
        self
    }

    pub fn model(mut self, model: impl Into<String>) -> Self {
        self.model = Some(model.into());
        self
    }

    /// Declare (or clear, with `None`) the shell check the job's session must pass before a
    /// `Completed` answer is delivered.
    pub fn verify_command(mut self, command: Option<String>) -> Self {
        self.verify_command = command;
        self
    }
}

/// The explicit answer a scheduled turn gets when it asks the operator something. A scheduled run
/// has nobody at the keyboard; waiting the session's default 300 s only holds the worker slot until
/// the prompt expires, so the question is answered at once and the model is told why.
fn unattended_question_answer() -> &'static str {
    "unattended: no operator is available to answer questions. Continue using your best judgement \
     and report any decision you had to make."
}

/// The session and handle of the turn currently in flight. The timed future and the deadline path
/// both need them, and the deadline path runs after the future has been dropped.
#[derive(Clone)]
struct ActiveTurn {
    handle: RuntimeHandle,
    session: SessionId,
}

type ActiveSlot = Arc<Mutex<Option<ActiveTurn>>>;
type RuntimeSlot = Arc<Mutex<Option<RuntimeHandle>>>;

/// Stops the runtime the turn started if `run_agent` is dropped before its explicit shutdown. The
/// runtime's own `Drop` also sets the stop flag, but this backstop runs the full shutdown path
/// (cancel sessions, publish the event) as soon as the run ends by any means.
struct RuntimeShutdownGuard {
    slot: RuntimeSlot,
    armed: bool,
}

impl Drop for RuntimeShutdownGuard {
    fn drop(&mut self) {
        if self.armed {
            shutdown_runtime(&self.slot);
        }
    }
}

fn shutdown_runtime(slot: &RuntimeSlot) {
    let handle = slot
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .take();
    if let Some(handle) = handle {
        handle.shutdown();
    }
}

/// How long a cancelled turn is given to report itself idle before the run is recorded `unknown`.
const CANCEL_GRACE: Duration = Duration::from_secs(2);

/// Cancels the in-flight turn if `run_agent` is dropped before it returns. Dropping the outer future
/// is a cancellation too: nothing else would stop a turn that the caller has stopped waiting for.
struct ActiveTurnGuard {
    slot: ActiveSlot,
    armed: bool,
}

impl Drop for ActiveTurnGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let active = self
            .slot
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        if let Some(active) = active {
            let _ = active.handle.cancel(&active.session);
        }
    }
}

/// Run one agent turn in a fresh session and wait for it to settle.
///
/// The turn runs under a deadline: a model that never answers must not hold a worker forever, and
/// a cancelled turn is reported as a timeout rather than as a success with no output. The deadline
/// also cancels the turn itself — the runtime owns it in a separate task, so dropping the waiting
/// future alone would leave it editing files after the job was marked timed out.
pub async fn run_agent(config: Config, request: AgentRequest, timeout: Duration) -> RunOutcome {
    if let Some(outcome) = run_agent_via_hub(&request, timeout).await {
        return outcome;
    }
    let title = request
        .title
        .clone()
        .unwrap_or_else(|| title_from(&request.prompt));
    let slot = ActiveSlot::default();
    let runtime_slot = RuntimeSlot::default();
    let mut guard = ActiveTurnGuard {
        slot: Arc::clone(&slot),
        armed: true,
    };
    let mut runtime_guard = RuntimeShutdownGuard {
        slot: Arc::clone(&runtime_slot),
        armed: true,
    };
    let started = Instant::now();
    let work = turn(
        config,
        request,
        title,
        Arc::clone(&slot),
        Arc::clone(&runtime_slot),
    );

    let outcome = match tokio::time::timeout(timeout, work).await {
        Ok(outcome) => {
            guard.armed = false;
            outcome
        }
        Err(_) => {
            guard.armed = false;
            timed_out(&slot, timeout, started.elapsed()).await
        }
    };
    // The turn is finished or the deadline path has cancelled and confirmed it idle; only then
    // stop the runtime its task started.
    runtime_guard.armed = false;
    shutdown_runtime(&runtime_slot);
    outcome
}

/// Close out a run whose deadline fired: cancel the turn, give it a short grace to report idle, and
/// record what was confirmed. If the turn cannot be confirmed stopped, the outcome is flagged
/// `unconfirmed` so the supervisor records `unknown` instead of failing a turn that may still write.
async fn timed_out(slot: &ActiveSlot, timeout: Duration, elapsed: Duration) -> RunOutcome {
    let active = slot
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone();
    let deadline = format!("timed out after {}", humanize_duration(timeout));
    let Some(active) = active else {
        let mut outcome = RunOutcome::failed(deadline);
        outcome.record(
            "job.timed_out",
            format!(
                "no turn had started after {}; nothing to cancel",
                humanize_duration(elapsed)
            ),
        );
        return outcome;
    };

    let cancelled = active
        .handle
        .cancel(&active.session)
        .map_err(|e| e.to_string());
    let settled = wait_for_idle(&active, CANCEL_GRACE).await;
    timeout_outcome(
        timeout,
        elapsed,
        Some(active.session.to_string()),
        cancelled,
        settled,
    )
}

/// The verdict for a deadline that fired. Split from [`timed_out`] so the classification — stopped
/// versus unconfirmed — is testable without a live runtime.
fn timeout_outcome(
    timeout: Duration,
    elapsed: Duration,
    session: Option<String>,
    cancelled: Result<(), String>,
    settled: bool,
) -> RunOutcome {
    let deadline = format!("timed out after {}", humanize_duration(timeout));
    let Some(session) = session else {
        let mut outcome = RunOutcome::failed(deadline);
        outcome.record(
            "job.timed_out",
            format!(
                "no turn had started after {}; nothing to cancel",
                humanize_duration(elapsed)
            ),
        );
        return outcome;
    };

    let mut outcome = RunOutcome::failed(deadline);
    outcome.session = Some(session.clone());
    if !settled {
        outcome.unconfirmed = true;
        outcome.error = Some(format!(
            "timed out after {}; the turn did not confirm it stopped (session {session})",
            humanize_duration(timeout)
        ));
    }
    let cancel_note = match &cancelled {
        Ok(()) => "cancel sent".to_string(),
        Err(err) => format!("cancel failed: {err}"),
    };
    outcome.record(
        "job.timed_out",
        format!(
            "session {session} timed out after {}; {cancel_note}; {}",
            humanize_duration(elapsed),
            if settled {
                "turn stopped".to_string()
            } else {
                format!(
                    "turn still running after {}; run recorded unknown",
                    humanize_duration(CANCEL_GRACE)
                )
            }
        ),
    );
    outcome
}

/// Wait until the session reports `Idle`, or the grace expires. `Idle` is the point after which no
/// tool can still be writing, which is the distinction the deadline path needs.
async fn wait_for_idle(active: &ActiveTurn, grace: Duration) -> bool {
    let deadline = Instant::now() + grace;
    loop {
        if session_idle(&active.handle, &active.session) {
            return true;
        }
        let now = Instant::now();
        if now >= deadline {
            return false;
        }
        tokio::time::sleep((deadline - now).min(Duration::from_millis(50))).await;
    }
}

fn session_idle(handle: &RuntimeHandle, session: &SessionId) -> bool {
    match handle
        .snapshot()
        .sessions
        .iter()
        .find(|snapshot| snapshot.id == *session)
    {
        Some(snapshot) => snapshot.turn == TurnState::Idle,
        // A session that no longer exists cannot be running a turn.
        None => true,
    }
}

fn humanize_duration(duration: Duration) -> String {
    crate::time::humanize_ms(duration.as_millis() as i64)
}

async fn turn(
    config: Config,
    request: AgentRequest,
    title: String,
    slot: ActiveSlot,
    runtime_slot: RuntimeSlot,
) -> RunOutcome {
    let runtime = match Runtime::start(config).await {
        Ok(runtime) => runtime,
        Err(err) => return RunOutcome::failed(format!("could not start the runtime: {err}")),
    };
    let handle = runtime.handle();
    // Publish the handle before any fallible setup, so every exit path can stop the runtime.
    *runtime_slot
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(handle.clone());
    let snapshot = handle.snapshot();
    if let RuntimeStatus::Error(reason) = &snapshot.status {
        return RunOutcome::failed(format!(
            "{reason}; run `vikram config set model <id>` and export the key"
        ));
    }

    // A request that names a session (the presence session for event-driven work) continues
    // that conversation; everything else opens a fresh one so scheduled work never lands
    // inside a conversation somebody is having.
    let session = match request.session.clone() {
        Some(session) => session,
        None => match handle.create_session(Some(title)) {
            Ok(session) => session,
            Err(err) => return RunOutcome::failed(format!("could not open a session: {err}")),
        },
    };
    // Publish the handle before anything can start a turn, so a deadline that fires during setup
    // still has something to cancel.
    *slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(ActiveTurn {
        handle: handle.clone(),
        session: session.clone(),
    });
    if let Some(model) = &request.model
        && let Err(err) = handle.set_model(&session, model.clone())
    {
        return RunOutcome::failed(format!("could not use model {model}: {err}"));
    }
    if request.unattended
        && handle.mode() == PermissionMode::Ask
        && handle
            .set_mode(&session, PermissionMode::Unattended)
            .is_err()
    {
        return RunOutcome::failed("could not switch the session to unattended");
    }
    // Declared before the first submit so the turn's Completed answer is checked. Each run
    // opens its own session (or reuses the presence one), so the declaration is applied per
    // run rather than assumed to persist.
    if let Some(command) = &request.verify_command
        && let Err(err) = handle.set_verify_command(&session, Some(command.clone()))
    {
        return RunOutcome::failed(format!("could not declare the verify command: {err}"));
    }

    let mut events = handle.events();
    if let Err(err) = handle.submit(&session, request.prompt) {
        return RunOutcome::failed(format!("could not submit the job: {err}"));
    }

    let mut output = String::new();
    let mut audits: Vec<RunAudit> = Vec::new();
    let mut denied = 0_usize;
    let mut failure: Option<String> = None;
    loop {
        match events.recv().await {
            Ok(RuntimeEvent::StreamDelta {
                session: sid, text, ..
            }) if sid == session => output.push_str(&text),
            Ok(RuntimeEvent::StreamReset { session: sid, .. }) if sid == session => {
                // The model was sent back for a different answer; the withdrawn text is not part
                // of the reply the job reports.
                output.clear();
            }
            Ok(RuntimeEvent::ApprovalRequested(prompt)) if prompt.session == session => {
                denied += 1;
                failure.get_or_insert_with(|| {
                    format!(
                        "{} {} was refused: nobody to ask",
                        prompt.verb, prompt.resource
                    )
                });
                let _ = handle.answer_approval(&prompt.approval, false, false);
            }
            Ok(RuntimeEvent::UserQuestion {
                session: sid,
                question,
                request_id,
                ..
            }) if sid == session => {
                let answer = unattended_question_answer();
                let detail = match handle.answer_question(&request_id, answer.to_string()) {
                    Ok(()) => format!(
                        "session {session} question `{request_id}` answered automatically: \
                         \"{answer}\" (asked: {})",
                        clip_line(&question)
                    ),
                    Err(err) => format!(
                        "session {session} question `{request_id}` could not be answered \
                         ({err}); the turn may wait (asked: {})",
                        clip_line(&question)
                    ),
                };
                audits.push(RunAudit {
                    kind: "job.question_unattended".to_string(),
                    detail,
                });
            }
            Ok(RuntimeEvent::Error { text }) => {
                failure.get_or_insert(text);
            }
            Ok(RuntimeEvent::TurnFinished {
                session: sid,
                outcome,
                ..
            }) if sid == session => {
                // The verdict, not the activity: a finished, a stopped and a cut-off turn all
                // leave the session idle, so only the outcome can say which happened.
                if !matches!(outcome, TurnOutcome::Completed | TurnOutcome::Cancelled) {
                    failure.get_or_insert_with(|| format!("the turn ended {}", outcome.as_str()));
                }
                break;
            }
            Ok(RuntimeEvent::Shutdown) => {
                failure.get_or_insert_with(|| "the runtime shut down mid-turn".to_string());
                break;
            }
            Ok(_) => {}
            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                // Fell behind the bus — skipped events are deltas, not terminal state.
                continue;
            }
            Err(err) => {
                failure.get_or_insert_with(|| format!("event stream closed: {err}"));
                break;
            }
        }
    }

    // The learning pass is a side effect of finishing a turn; letting it finish keeps a burst of
    // scheduled jobs from piling up reviews behind them. It is never worth failing a job over.
    if handle.learning_busy() {
        let _ = handle.wait_for_learning(Duration::from_secs(20)).await;
    }

    agent_outcome(output, failure, denied, audits, Some(session.to_string()))
}

/// What one settled agent turn amounts to, shared by the transient runtime loop and the
/// hub-routed loop so the two cannot drift on what counts as the answer or the failure.
fn agent_outcome(
    output: String,
    failure: Option<String>,
    denied: usize,
    audits: Vec<RunAudit>,
    session: Option<String>,
) -> RunOutcome {
    if let Some(error) = failure {
        let mut outcome = RunOutcome::failed(error);
        outcome.output = clip(output);
        outcome.session = session;
        outcome.audit = audits;
        if denied > 0 {
            outcome.error = Some(format!(
                "{} ({} request(s) refused)",
                outcome.error.unwrap_or_default(),
                denied
            ));
        }
        outcome
    } else {
        let mut outcome = RunOutcome::finished(output, session);
        outcome.audit = audits;
        outcome
    }
}

/// Whether `VIKRAM_HUB`'s value turns hub hosting and attaching off, spelled once here so the
/// daemon honours the same kill switch the CLI surfaces do.
fn hub_disabled_value(value: Option<&str>) -> bool {
    matches!(
        value.map(str::trim).map(str::to_ascii_lowercase).as_deref(),
        Some("0" | "false" | "off" | "no")
    )
}

fn hub_disabled() -> bool {
    hub_disabled_value(std::env::var("VIKRAM_HUB").ok().as_deref())
}

/// Whether a turn may run on the hub's runtime instead of a transient one. Only the presence
/// session qualifies: it is the one conversation attached surfaces already watch, so a turn
/// submitted there is the turn they animate and speak. A model pin no longer disqualifies: it
/// rides the one submit (`submit_with_model`) instead of switching the hub runtime's standing
/// model. An attended turn still disqualifies because the hub path answers questions for
/// nobody present.
fn hub_route_eligible(request: &AgentRequest) -> bool {
    request.session.is_some() && request.unattended
}

/// One thing a hub turn must do on the hosting runtime because nobody is at its keyboard.
enum HubEffect {
    DenyApproval(ApprovalId),
    AnswerQuestion {
        request_id: String,
        question: String,
    },
}

/// The wire mirror of the transient turn loop's bookkeeping: deltas into the answer, a reset
/// discarding them, refusals counted, questions handed back as effects for the caller to answer.
/// The hub runtime is shared, so the loop first captures its own turn id from the `UserMessage`
/// its submit committed: an operator turn already running in the presence session finishes on
/// the same stream, and its deltas, finish and approvals are not this job's to report or refuse.
struct HubTurnCollector {
    session: SessionId,
    turn: Option<TurnId>,
    output: String,
    denied: usize,
    failure: Option<String>,
    audits: Vec<RunAudit>,
    done: bool,
}

impl HubTurnCollector {
    fn new(session: SessionId) -> Self {
        Self {
            session,
            turn: None,
            output: String::new(),
            denied: 0,
            failure: None,
            audits: Vec::new(),
            done: false,
        }
    }

    fn ours(&self, turn: &TurnId) -> bool {
        self.turn.as_ref() == Some(turn)
    }

    fn on_event(&mut self, event: &WireEvent) -> Option<HubEffect> {
        match &event.event {
            EventKind::UserMessage { session, turn, .. }
                if *session == self.session && self.turn.is_none() =>
            {
                self.turn = Some(turn.clone());
                None
            }
            EventKind::StreamDelta {
                session,
                turn,
                text,
            } if *session == self.session && self.ours(turn) => {
                self.output.push_str(text);
                None
            }
            EventKind::StreamReset { session, turn }
                if *session == self.session && self.ours(turn) =>
            {
                self.output.clear();
                None
            }
            EventKind::ApprovalRequested(row)
                if row.session == self.session && self.turn.is_some() =>
            {
                self.denied += 1;
                self.failure.get_or_insert_with(|| {
                    format!("{} {} was refused: nobody to ask", row.verb, row.resource)
                });
                Some(HubEffect::DenyApproval(row.approval.clone()))
            }
            EventKind::UserQuestion {
                session,
                question,
                request_id,
                ..
            } if *session == self.session && self.turn.is_some() => {
                Some(HubEffect::AnswerQuestion {
                    request_id: request_id.clone(),
                    question: question.clone(),
                })
            }
            EventKind::Error { text } if self.turn.is_some() => {
                self.failure.get_or_insert_with(|| text.clone());
                None
            }
            EventKind::TurnFinished {
                session,
                turn,
                outcome,
                ..
            } if *session == self.session && self.ours(turn) => {
                if !matches!(outcome, TurnOutcome::Completed | TurnOutcome::Cancelled) {
                    self.failure
                        .get_or_insert_with(|| format!("the turn ended {}", outcome.as_str()));
                }
                self.done = true;
                None
            }
            EventKind::Shutdown => {
                self.failure
                    .get_or_insert_with(|| "the runtime shut down mid-turn".to_string());
                self.done = true;
                None
            }
            _ => None,
        }
    }

    fn record_question(&mut self, request_id: &str, question: &str, result: &Result<(), String>) {
        let detail = match result {
            Ok(()) => format!(
                "session {} question `{request_id}` answered automatically: \"{}\" (asked: {})",
                self.session,
                unattended_question_answer(),
                clip_line(question)
            ),
            Err(err) => format!(
                "session {} question `{request_id}` could not be answered ({err}); the turn \
                 may wait (asked: {})",
                self.session,
                clip_line(question)
            ),
        };
        self.audits.push(RunAudit {
            kind: "job.question_unattended".to_string(),
            detail,
        });
    }

    fn finish(self) -> RunOutcome {
        agent_outcome(
            self.output,
            self.failure,
            self.denied,
            self.audits,
            Some(self.session.to_string()),
        )
    }
}

/// The hub operations one presence turn needs, behind a trait so the turn loop is testable
/// against a scripted fake instead of a live hub.
trait HubTransport {
    fn events(&self) -> Result<std::sync::mpsc::Receiver<WireEvent>, String>;
    fn open_session(&self, session: &SessionId) -> Result<SessionId, String>;
    fn set_verify_command(&self, session: &SessionId, command: Option<&str>) -> Result<(), String>;
    fn submit(&self, session: &SessionId, text: &str, model: Option<&str>) -> Result<(), String>;
    fn cancel(&self, session: &SessionId) -> Result<(), String>;
    fn answer_approval(&self, approval: &ApprovalId, allow: bool) -> Result<(), String>;
    fn answer_question(&self, request_id: &str, answer: &str) -> Result<(), String>;
    fn session_idle(&self, session: &SessionId) -> bool;
    /// The hosting runtime's own refusal to run (`no model configured`, …), when it has one.
    fn status_error(&self) -> Option<String> {
        None
    }
}

struct LiveHubTransport(HubClient);

impl HubTransport for LiveHubTransport {
    fn events(&self) -> Result<std::sync::mpsc::Receiver<WireEvent>, String> {
        self.0.events()
    }

    fn open_session(&self, session: &SessionId) -> Result<SessionId, String> {
        self.0.open_session(session)
    }

    fn set_verify_command(&self, session: &SessionId, command: Option<&str>) -> Result<(), String> {
        self.0.set_verify_command(session, command)
    }

    fn submit(&self, session: &SessionId, text: &str, model: Option<&str>) -> Result<(), String> {
        self.0.submit_with_model(session, text, model)
    }

    fn cancel(&self, session: &SessionId) -> Result<(), String> {
        self.0.cancel(session)
    }

    fn answer_approval(&self, approval: &ApprovalId, allow: bool) -> Result<(), String> {
        self.0.answer_approval(approval, allow, false)
    }

    fn answer_question(&self, request_id: &str, answer: &str) -> Result<(), String> {
        self.0.answer_question(request_id, answer)
    }

    fn session_idle(&self, session: &SessionId) -> bool {
        match self.0.snapshot() {
            Ok(snapshot) => idle_in_snapshot(&snapshot, session),
            Err(_) => false,
        }
    }

    fn status_error(&self) -> Option<String> {
        match self.0.status() {
            Ok(RuntimeStatus::Error(reason)) => Some(reason),
            _ => None,
        }
    }
}

fn idle_in_snapshot(snapshot: &StateSnapshot, session: &SessionId) -> bool {
    snapshot
        .sessions
        .iter()
        .find(|candidate| candidate.id == *session)
        .map(|candidate| candidate.turn == TurnState::Idle)
        // A session that no longer exists cannot be running a turn.
        .unwrap_or(true)
}

fn clear_hub_verify<T: HubTransport>(
    transport: &T,
    session: &SessionId,
    verify_command: Option<&str>,
) {
    if verify_command.is_some() {
        let _ = transport.set_verify_command(session, None);
    }
}

fn wait_hub_idle<T: HubTransport>(transport: &T, session: &SessionId, grace: Duration) -> bool {
    let deadline = Instant::now() + grace;
    loop {
        if transport.session_idle(session) {
            return true;
        }
        let now = Instant::now();
        if now >= deadline {
            return false;
        }
        std::thread::sleep((deadline - now).min(Duration::from_millis(50)));
    }
}

/// Run one presence turn on the hub's runtime and wait for it on the hub's event stream, which
/// is the stream attached companions animate and speak. The hub's mode is never touched and its
/// standing model is never switched — a pin rides this one submit only — so approvals are
/// refused and questions answered here, exactly as the transient loop refuses them. The verify
/// declaration is per-session, so it is set for the turn and cleared on the way out.
fn hub_turn_blocking<T: HubTransport>(
    transport: &T,
    session: &SessionId,
    prompt: &str,
    model: Option<&str>,
    verify_command: Option<&str>,
    timeout: Duration,
) -> RunOutcome {
    let started = Instant::now();
    let deadline = started + timeout;
    let known_session = || Some(session.to_string());
    let refused = |error: String| {
        let mut outcome = RunOutcome::failed(error);
        outcome.session = known_session();
        outcome
    };

    if let Some(reason) = transport.status_error() {
        return refused(format!(
            "{reason}; run `vikram config set model <id>` and export the key"
        ));
    }
    if let Err(err) = transport.open_session(session) {
        return refused(format!(
            "could not open the presence session on the hub: {err}"
        ));
    }
    if let Some(command) = verify_command
        && let Err(err) = transport.set_verify_command(session, Some(command))
    {
        return refused(format!("could not declare the verify command: {err}"));
    }
    let events = match transport.events() {
        Ok(events) => events,
        Err(err) => {
            clear_hub_verify(transport, session, verify_command);
            return refused(format!(
                "could not subscribe to the hub event stream: {err}"
            ));
        }
    };
    if let Err(err) = transport.submit(session, prompt, model) {
        clear_hub_verify(transport, session, verify_command);
        return refused(format!("could not submit the job: {err}"));
    }

    let mut collector = HubTurnCollector::new(session.clone());
    collector.audits.push(RunAudit {
        kind: "job.hub_turn".to_string(),
        detail: match model {
            Some(model) => format!(
                "presence session {session} ran on the hub runtime with model `{model}` for \
                 this turn only, so attached surfaces saw the turn live"
            ),
            None => format!(
                "presence session {session} ran on the hub runtime, so attached surfaces saw \
                 the turn live"
            ),
        },
    });
    loop {
        if collector.done {
            break;
        }
        let now = Instant::now();
        if now >= deadline {
            // Cancelling the session cancels whatever turn is running in it, which may be the
            // operator's while this job is still queued behind it. Only a turn this loop
            // captured is this job's to cancel; a queued turn's stop is unconfirmed, so the
            // run is recorded unknown rather than failed.
            let (cancelled, settled) = if collector.turn.is_some() {
                let cancelled = transport.cancel(session);
                let settled = wait_hub_idle(transport, session, CANCEL_GRACE);
                (cancelled, settled)
            } else {
                (Ok(()), false)
            };
            clear_hub_verify(transport, session, verify_command);
            return timeout_outcome(
                timeout,
                started.elapsed(),
                known_session(),
                cancelled,
                settled,
            );
        }
        match events.recv_timeout((deadline - now).min(Duration::from_millis(100))) {
            Ok(wire) => match collector.on_event(&wire) {
                Some(HubEffect::DenyApproval(approval)) => {
                    let _ = transport.answer_approval(&approval, false);
                }
                Some(HubEffect::AnswerQuestion {
                    request_id,
                    question,
                }) => {
                    let result =
                        transport.answer_question(&request_id, unattended_question_answer());
                    collector.record_question(&request_id, &question, &result);
                }
                None => {}
            },
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                collector.failure.get_or_insert_with(|| {
                    "event stream closed: the hub event stream ended".to_string()
                });
                break;
            }
        }
    }
    clear_hub_verify(transport, session, verify_command);
    collector.finish()
}

/// The hub-routed attempt at a presence turn: `Some` when the turn was settled by (or refused
/// by) a reachable hub, `None` when no hub turn was started and the transient runtime should
/// run the job exactly as it always has. The client is blocking, so the whole attempt lives on
/// a blocking thread; a panic there is a settled failure, never a reason to run the turn twice.
async fn run_agent_via_hub(request: &AgentRequest, timeout: Duration) -> Option<RunOutcome> {
    if !hub_route_eligible(request) || hub_disabled() {
        return None;
    }
    let session = request.session.clone()?;
    let prompt = request.prompt.clone();
    let model = request.model.clone();
    let verify_command = request.verify_command.clone();
    let joined = tokio::task::spawn_blocking(move || {
        let client = HubClient::discover()?;
        Some(hub_turn_blocking(
            &LiveHubTransport(client),
            &session,
            &prompt,
            model.as_deref(),
            verify_command.as_deref(),
            timeout,
        ))
    })
    .await;
    match joined {
        Ok(outcome) => outcome,
        Err(_) => Some(RunOutcome::failed(
            "the turn sent to the hub did not complete; it may still be running there",
        )),
    }
}

/// A job that runs as a named agent.
///
/// A scheduled delegation is not an anonymous turn: the work happens in a session that agent owns,
/// carrying its name, its parent link and its depth, so two bots working the same instruction never
/// look like one session and the operator can go and read what that bot actually did.
#[derive(Debug, Clone)]
pub struct DelegateRequest {
    pub agent: String,
    pub prompt: String,
    pub title: Option<String>,
    pub model: Option<String>,
    pub unattended: bool,
}

impl DelegateRequest {
    pub fn new(agent: impl Into<String>, prompt: impl Into<String>) -> Self {
        Self {
            agent: agent.into(),
            prompt: prompt.into(),
            title: None,
            model: None,
            unattended: true,
        }
    }

    pub fn title(mut self, title: impl Into<String>) -> Self {
        self.title = Some(title.into());
        self
    }

    pub fn model(mut self, model: impl Into<String>) -> Self {
        self.model = Some(model.into());
        self
    }
}

/// Asked, between events, whether one member of a running hive should be stopped. The daemon
/// answers from the scheduler database, so the request survives the process boundary that
/// separates `vikram jobs cancel` from the runtime doing the work.
pub type StopProbe = Arc<dyn Fn(&str) -> bool + Send + Sync>;

/// A job that runs as a team: one delegated turn per member, all at once.
pub struct HiveRosterRequest {
    pub hive: String,
    pub prompt: String,
    pub title: Option<String>,
    pub model: Option<String>,
    pub unattended: bool,
    pub order: HiveRosterOrder,
    pub stop: Option<StopProbe>,
}

/// Whether a team's members work at the same time or one after another.
///
/// Parallel is the default because the members do not depend on each other; sequential exists for a
/// team whose members share something outside vikram — a rate limit, a single test database, a
/// deploy lock — where two turns at once would interfere.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum HiveRosterOrder {
    #[default]
    Parallel,
    Sequential,
}

impl HiveRosterOrder {
    pub fn as_str(self) -> &'static str {
        match self {
            HiveRosterOrder::Parallel => "parallel",
            HiveRosterOrder::Sequential => "sequential",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "parallel" | "together" | "at-once" | "all" => Some(HiveRosterOrder::Parallel),
            "sequential" | "serial" | "one" | "in-order" => Some(HiveRosterOrder::Sequential),
            _ => None,
        }
    }
}

impl std::fmt::Display for HiveRosterOrder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl HiveRosterRequest {
    pub fn new(hive: impl Into<String>, prompt: impl Into<String>) -> Self {
        Self {
            hive: hive.into(),
            prompt: prompt.into(),
            title: None,
            model: None,
            unattended: true,
            order: HiveRosterOrder::Parallel,
            stop: None,
        }
    }

    /// Ask this probe, while the team runs, which members the operator has stopped.
    pub fn stopping_when(mut self, probe: Option<StopProbe>) -> Self {
        self.stop = probe;
        self
    }

    pub fn in_order(mut self, order: HiveRosterOrder) -> Self {
        self.order = order;
        self
    }

    pub fn title(mut self, title: impl Into<String>) -> Self {
        self.title = Some(title.into());
        self
    }

    pub fn model(mut self, model: impl Into<String>) -> Self {
        self.model = Some(model.into());
        self
    }
}

/// How many members one scheduled team run will start. A schedule is unattended: eight parallel
/// model turns is already a lot of somebody's credit to spend without being asked.
const MAX_HIVE_ROSTER_MEMBERS: usize = 8;

/// Run the job as the bot it was assigned to.
pub async fn run_delegate(
    config: Config,
    request: DelegateRequest,
    timeout: Duration,
) -> RunOutcome {
    let name = request.agent.clone();
    let title = request
        .title
        .clone()
        .unwrap_or_else(|| title_from(&request.prompt));
    let work = async move {
        let agent = BotId::new(&request.agent);
        let fanout = delegated(
            config,
            vec![agent],
            request.prompt,
            title,
            request.model,
            request.unattended,
            HiveRosterOrder::Parallel,
            None,
        )
        .await;
        fanout
            .results
            .into_iter()
            .next()
            .map(|(_, outcome)| outcome)
            .unwrap_or_else(|| RunOutcome::failed(format!("{name} was given no work")))
    };

    match tokio::time::timeout(timeout, work).await {
        Ok(outcome) => outcome,
        Err(_) => RunOutcome::failed(format!(
            "timed out after {}",
            crate::time::humanize_ms(timeout.as_millis() as i64)
        )),
    }
}

/// Run the job as every member of a team, in parallel, and report each one separately.
pub async fn run_hive_roster(
    config: Config,
    request: HiveRosterRequest,
    timeout: Duration,
) -> RunOutcome {
    let members = match hive_roster_members(&request.hive) {
        Ok(members) => members,
        Err(err) => return RunOutcome::failed(err),
    };
    let title = request
        .title
        .clone()
        .unwrap_or_else(|| title_from(&request.prompt));
    let work = async move {
        let fanout = delegated(
            config,
            members,
            request.prompt,
            title,
            request.model,
            request.unattended,
            request.order,
            request.stop,
        )
        .await;
        hive_roster_report(fanout)
    };

    match tokio::time::timeout(timeout, work).await {
        Ok(outcome) => outcome,
        Err(_) => RunOutcome::failed(format!(
            "timed out after {}",
            crate::time::humanize_ms(timeout.as_millis() as i64)
        )),
    }
}

/// The members of a saved team, or a reason a scheduled run cannot use it.
fn hive_roster_members(name: &str) -> Result<Vec<BotId>, String> {
    members_of(
        &vikram_runtime::hive_roster::HiveRosterManager::load(),
        name,
    )
}

fn members_of(
    rosters: &vikram_runtime::hive_roster::HiveRosterManager,
    name: &str,
) -> Result<Vec<BotId>, String> {
    let Some(roster) = rosters.get(name) else {
        return Err(format!("no hive called `{name}`"));
    };
    if roster.members.is_empty() {
        return Err(format!("hive `{name}` has no members"));
    }
    if roster.members.len() > MAX_HIVE_ROSTER_MEMBERS {
        return Err(format!(
            "hive `{name}` has {} members; a scheduled hive run stops at {MAX_HIVE_ROSTER_MEMBERS}",
            roster.members.len()
        ));
    }
    Ok(roster.members)
}

struct Fanout {
    parent: Option<String>,
    results: Vec<(BotId, RunOutcome)>,
}

/// Start one delegated turn per agent inside a single runtime and wait for all of them.
///
/// One runtime rather than one per bot, because they share a provider, a store and a permission
/// posture — a second runtime would be a second set of credentials to keep in step. Each agent
/// still gets its own session, which is what makes the identities separable.
#[allow(clippy::too_many_arguments)]
async fn delegated(
    config: Config,
    agents: Vec<BotId>,
    prompt: String,
    title: String,
    model: Option<String>,
    unattended: bool,
    order: HiveRosterOrder,
    stop: Option<StopProbe>,
) -> Fanout {
    let mut fanout = Fanout {
        parent: None,
        results: Vec::new(),
    };

    let runtime = match Runtime::start(config).await {
        Ok(runtime) => runtime,
        Err(err) => {
            let why = format!("could not start the runtime: {err}");
            for agent in agents {
                fanout
                    .results
                    .push((agent, RunOutcome::failed(why.clone())));
            }
            return fanout;
        }
    };
    let handle = runtime.handle();
    if let RuntimeStatus::Error(reason) = &handle.snapshot().status {
        let why = format!("{reason}; run `vikram config set model <id>` and export the key");
        for agent in agents {
            fanout
                .results
                .push((agent, RunOutcome::failed(why.clone())));
        }
        return fanout;
    }

    let parent = match handle.create_session(Some(title)) {
        Ok(session) => session,
        Err(err) => {
            let why = format!("could not open a session: {err}");
            for agent in agents {
                fanout
                    .results
                    .push((agent, RunOutcome::failed(why.clone())));
            }
            return fanout;
        }
    };
    fanout.parent = Some(parent.to_string());
    if let Some(model) = &model
        && let Err(err) = handle.set_model(&parent, model.clone())
    {
        let why = format!("could not use model {model}: {err}");
        for agent in agents {
            fanout
                .results
                .push((agent, RunOutcome::failed(why.clone())));
        }
        return fanout;
    }
    if unattended
        && handle.mode() == PermissionMode::Ask
        && handle
            .set_mode(&parent, PermissionMode::Unattended)
            .is_err()
    {
        let why = "could not switch the session to unattended".to_string();
        for agent in agents {
            fanout
                .results
                .push((agent, RunOutcome::failed(why.clone())));
        }
        return fanout;
    }

    let mut events = handle.events();
    let mut denied = 0_usize;
    match order {
        HiveRosterOrder::Parallel => {
            let started = spawn_into(&handle, &agents, &prompt, &parent, &mut fanout.results);
            let children = children_of(&handle, &started, &mut fanout.results);
            let (finished, failure, stopped, questions) =
                wait_for(&mut events, &handle, &children, &mut denied, stop.as_ref()).await;
            pause_learning(&handle).await;
            for (sid, agent) in children {
                let state = finished
                    .iter()
                    .find(|(session, _)| *session == sid)
                    .map(|(_, state)| *state);
                let outcome = if stopped.contains(&agent) {
                    RunOutcome::failed(format!("{} was stopped by the operator", agent.as_str()))
                } else {
                    outcome_of(&handle, sid.clone(), state, &failure, denied)
                };
                let outcome = attach_question_audits(outcome, &sid, &questions);
                fanout.results.push((agent, outcome));
            }
        }
        HiveRosterOrder::Sequential => {
            // One member at a time: the next turn does not start until the previous one has
            // finished, so a team sharing a rate limit or a single test database cannot collide.
            // Each member still gets its own session; sequential means ordered, not shared.
            for agent in &agents {
                // A member stopped before its turn began never starts, so the queue behind it moves
                // on instead of waiting for work nobody wants any more.
                if stop.as_ref().is_some_and(|probe| probe(agent.as_str())) {
                    fanout.results.push((
                        agent.clone(),
                        RunOutcome::failed(format!(
                            "{} was stopped by the operator",
                            agent.as_str()
                        )),
                    ));
                    continue;
                }
                let started = spawn_into(
                    &handle,
                    std::slice::from_ref(agent),
                    &prompt,
                    &parent,
                    &mut fanout.results,
                );
                let children = children_of(&handle, &started, &mut fanout.results);
                if children.is_empty() {
                    continue;
                }
                let (finished, failure, stopped, questions) =
                    wait_for(&mut events, &handle, &children, &mut denied, stop.as_ref()).await;
                for (sid, child) in children {
                    let state = finished
                        .iter()
                        .find(|(session, _)| *session == sid)
                        .map(|(_, state)| *state);
                    let outcome = if stopped.contains(&child) {
                        RunOutcome::failed(format!(
                            "{} was stopped by the operator",
                            child.as_str()
                        ))
                    } else {
                        outcome_of(&handle, sid.clone(), state, &failure, denied)
                    };
                    let outcome = attach_question_audits(outcome, &sid, &questions);
                    fanout.results.push((child, outcome));
                }
            }
            pause_learning(&handle).await;
        }
    }

    fanout
}

/// Start every named agent on the same request, recording the ones that would not start.
fn spawn_into(
    handle: &RuntimeHandle,
    agents: &[BotId],
    prompt: &str,
    parent: &SessionId,
    results: &mut Vec<(BotId, RunOutcome)>,
) -> Vec<BotId> {
    let mut started = Vec::new();
    for agent in agents {
        match handle.spawn_agent(agent.clone(), prompt.to_string(), parent.clone()) {
            Ok(()) => started.push(agent.clone()),
            Err(err) => results.push((
                agent.clone(),
                RunOutcome::failed(format!("could not start {agent}: {err}")),
            )),
        }
    }
    started
}

/// The child sessions the runtime opened for the agents that started. A runtime that accepted the
/// delegation but opened no session leaves the agent without an answer, so it is recorded here
/// rather than silently dropped from the report.
fn children_of(
    handle: &RuntimeHandle,
    started: &[BotId],
    results: &mut Vec<(BotId, RunOutcome)>,
) -> Vec<(SessionId, BotId)> {
    let mut children: Vec<(SessionId, BotId)> = Vec::new();
    for snapshot in handle.bot_snapshots() {
        if let (Some(session), true) = (
            snapshot.session.clone(),
            started.contains(&snapshot.profile.id),
        ) {
            children.push((session, snapshot.profile.id.clone()));
        }
    }
    let missing: Vec<BotId> = started
        .iter()
        .filter(|agent| !children.iter().any(|(_, child)| child == *agent))
        .cloned()
        .collect();
    for agent in missing {
        results.push((
            agent.clone(),
            RunOutcome::failed(format!("the runtime opened no session for {agent}")),
        ));
    }
    children
}

/// Wait until every child session has finished its turn. A turn the runtime refuses approval for
/// could otherwise wait forever, so a refusal is answered immediately and counted.
async fn wait_for(
    events: &mut tokio::sync::broadcast::Receiver<RuntimeEvent>,
    handle: &RuntimeHandle,
    children: &[(SessionId, BotId)],
    denied: &mut usize,
    stop: Option<&StopProbe>,
) -> (
    Vec<(SessionId, TurnOutcome)>,
    Option<String>,
    Vec<BotId>,
    Vec<(SessionId, String)>,
) {
    let mut finished: Vec<(SessionId, TurnOutcome)> = Vec::new();
    let mut failure: Option<String> = None;
    let mut stopped: Vec<BotId> = Vec::new();
    let mut questions: Vec<(SessionId, String)> = Vec::new();
    while finished.len() < children.len() {
        // Wait for an event, but not forever: a stop request arrives through the database, not
        // through the event stream, so the loop has to surface every so often to look.
        let next = match tokio::time::timeout(Duration::from_millis(400), events.recv()).await {
            Ok(event) => event,
            Err(_) => {
                if let Some(probe) = stop {
                    for (_, agent) in children {
                        if stopped.contains(agent) || !probe(agent.as_str()) {
                            continue;
                        }
                        // The runtime owns the turn; asking it to stop is the only way to end one
                        // member without ending the team.
                        let _ = handle.control_bot(agent, BotControl::Stop);
                        stopped.push(agent.clone());
                    }
                }
                continue;
            }
        };
        match next {
            Ok(RuntimeEvent::ApprovalRequested(prompt)) => {
                if children.iter().any(|(child, _)| *child == prompt.session) {
                    *denied += 1;
                    let _ = handle.answer_approval(&prompt.approval, false, false);
                }
            }
            Ok(RuntimeEvent::UserQuestion {
                session: sid,
                question,
                request_id,
                ..
            }) if children.iter().any(|(child, _)| *child == sid) => {
                let answer = unattended_question_answer();
                let _ = handle.answer_question(&request_id, answer.to_string());
                questions.push((
                    sid.clone(),
                    format!(
                        "session {sid} question `{request_id}` answered automatically: \
                         \"{answer}\" (asked: {})",
                        clip_line(&question)
                    ),
                ));
            }
            Ok(RuntimeEvent::Error { text }) => {
                failure.get_or_insert(text);
            }
            Ok(RuntimeEvent::TurnFinished {
                session: sid,
                outcome,
                ..
            }) if children.iter().any(|(child, _)| *child == sid) => {
                finished.push((sid, outcome));
            }
            Ok(RuntimeEvent::Shutdown) => {
                failure.get_or_insert_with(|| "the runtime shut down mid-turn".to_string());
                break;
            }
            Ok(_) => {}
            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                continue;
            }
            Err(err) => {
                failure.get_or_insert_with(|| format!("event stream closed: {err}"));
                break;
            }
        }
    }
    (finished, failure, stopped, questions)
}

/// Let the runtime finish whatever it learned from the turn before the process is dropped.
async fn pause_learning(handle: &RuntimeHandle) {
    if handle.learning_busy() {
        let _ = handle.wait_for_learning(Duration::from_secs(20)).await;
    }
}

/// Attach the unattended-question records that belong to one member's session.
fn attach_question_audits(
    mut outcome: RunOutcome,
    session: &SessionId,
    questions: &[(SessionId, String)],
) -> RunOutcome {
    for (asked_in, detail) in questions {
        if asked_in == session {
            outcome.record("job.question_unattended", detail.clone());
        }
    }
    outcome
}

/// What one member's turn amounts to, read back from the snapshot because the handle exposes no
/// session accessor: the answer is the last thing that member said.
fn outcome_of(
    handle: &RuntimeHandle,
    sid: SessionId,
    state: Option<TurnOutcome>,
    failure: &Option<String>,
    denied: usize,
) -> RunOutcome {
    let answer = handle
        .snapshot()
        .sessions
        .iter()
        .find(|session| session.id == sid)
        .and_then(|session| answer_text(&session.messages));
    let mut outcome = match state {
        // A turn that produced an answer is finished, whether it ended by finishing or by the
        // operator stopping it. Anything short of whole — truncated, refused, out of budget,
        // failed, indeterminate — is a failed job, and the spelling says which.
        Some(TurnOutcome::Completed | TurnOutcome::Cancelled) => match answer {
            Some(text) if !text.trim().is_empty() => {
                RunOutcome::finished(text, Some(sid.to_string()))
            }
            _ => RunOutcome::failed("the agent finished without saying anything"),
        },
        Some(other) => RunOutcome::failed(format!("the turn ended {}", other.as_str())),
        None => RunOutcome::failed(
            failure
                .clone()
                .unwrap_or_else(|| "the turn never finished".to_string()),
        ),
    };
    if denied > 0 && !outcome.ok {
        outcome.error = Some(format!(
            "{} ({} request(s) refused)",
            outcome.error.unwrap_or_default(),
            denied
        ));
    }
    outcome
}

/// Join a fan-out into one report a notification can carry.
fn hive_roster_report(fanout: Fanout) -> RunOutcome {
    let parent = fanout.parent.clone();
    let total = fanout.results.len();
    let mut lines = Vec::new();
    let mut broken = Vec::new();
    for (agent, outcome) in &fanout.results {
        if outcome.ok {
            lines.push(format!("{}: {}", agent, outcome.output.trim()));
        } else {
            let why = outcome.error.clone().unwrap_or_else(|| outcome.summary());
            broken.push(agent.to_string());
            lines.push(format!("{}: failed — {why}", agent));
        }
    }
    let text = lines.join("\n");
    if broken.is_empty() {
        return RunOutcome::finished(text, parent);
    }
    let mut outcome = RunOutcome::failed(format!(
        "{} of {total} members failed: {}",
        broken.len(),
        broken.join(", ")
    ));
    outcome.output = clip(text);
    outcome.session = parent;
    outcome
}

/// What an agent said last. Its transcript is not handed over, only the answer.
fn answer_text(messages: &[Message]) -> Option<String> {
    messages.iter().rev().find_map(|message| {
        if message.role != Role::Assistant {
            return None;
        }
        let text = message
            .blocks
            .iter()
            .filter_map(|block| match block {
                Block::Text { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        (!text.trim().is_empty()).then_some(text)
    })
}

/// A command line handed to the host shell: `cmd /C` on Windows, `$SHELL -c` elsewhere.
fn shell_command(command: &str) -> tokio::process::Command {
    #[cfg(windows)]
    {
        let comspec = std::env::var("COMSPEC")
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "cmd".to_owned());
        let mut cmd = tokio::process::Command::new(comspec);
        cmd.args(["/C", command]);
        cmd
    }
    #[cfg(not(windows))]
    {
        let shell = std::env::var("SHELL")
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "sh".to_owned());
        let mut cmd = tokio::process::Command::new(shell);
        cmd.args(["-c", command]);
        cmd
    }
}

/// Run one shell command. No model, no session, no tokens.
///
/// A shell string rather than a parsed argv, because the operator writes the command the way they
/// would type it, and a scheduled command that cannot use a pipe or a redirect is not worth
/// scheduling. The shell is `$SHELL`/`sh` on unix and `%COMSPEC%`/`cmd` on Windows.
/// One unattended pass of the evolution loop, with no model and no session: drain the reflection
/// queue, run one MAPE-K cycle, and report what each step did.
///
/// This is the only scheduled work that improves Vikram itself rather than doing something for the
/// operator. It opens the same store the runtime opens, so a cycle run here is the cycle the operator
/// would have run by hand — it just no longer needs somebody to be at the keyboard for it to happen.
pub async fn run_maintenance(home: PathBuf, timeout: Duration) -> RunOutcome {
    let work = tokio::task::spawn_blocking(move || maintenance(&home));
    match tokio::time::timeout(timeout, work).await {
        Ok(Ok(outcome)) => outcome,
        Ok(Err(err)) => RunOutcome::failed(format!("maintenance task failed: {err}")),
        Err(_) => RunOutcome::failed(format!(
            "timed out after {}",
            crate::time::humanize_ms(timeout.as_millis() as i64)
        )),
    }
}

fn maintenance(home: &Path) -> RunOutcome {
    let skills = home.join("skills");
    if let Err(err) = std::fs::create_dir_all(&skills) {
        return RunOutcome::failed(format!("could not create {}: {err}", skills.display()));
    }
    let db = home.join("evolution.db");
    let mut engine = match vikram_evolution::EvolutionEngine::open(db.clone(), skills) {
        Ok(engine) => engine,
        Err(err) => {
            return RunOutcome::failed(format!(
                "could not open the evolution store at {}: {err}",
                db.display()
            ));
        }
    };

    let mut lines: Vec<String> = Vec::new();
    let mut ok = true;

    match engine.reflection.recover_jobs() {
        Ok(recovered) if recovered > 0 => lines.push(format!(
            "reflection: recovered {recovered} interrupted job(s)"
        )),
        Ok(_) => {}
        Err(err) => {
            ok = false;
            lines.push(format!("reflection: could not recover jobs — {err}"));
        }
    }
    match engine.reflection.process_pending() {
        Ok(done) => lines.push(format!("reflection: {done} job(s) processed")),
        Err(err) => {
            ok = false;
            lines.push(format!("reflection: failed — {err}"));
        }
    }
    match engine.mapek.run_cycle() {
        Ok(result) => lines.push(format!(
            "cycle {}: {} planned, {} remediated, {} for review ({})",
            result.cycle_number,
            result.planned_actions,
            result.remediated_actions,
            result.recorded_for_review,
            if result.execution_success {
                "fully remediated"
            } else {
                result
                    .failure_reason
                    .as_deref()
                    .unwrap_or("not fully remediated")
            }
        )),
        Err(err) => {
            ok = false;
            lines.push(format!("cycle: failed — {err}"));
        }
    }

    // The cycle reports no resource reading of its own, so the disk evidence is taken from the
    // monitoring pass. Only a known share may move presence: an unreadable probe is not a full disk
    // and is not an empty one either.
    let disk = match engine.mapek.monitor() {
        Ok(data) if data.resource_metrics.disk_usage_known => {
            Some(data.resource_metrics.disk_usage)
        }
        Ok(_) => None,
        Err(err) => {
            lines.push(format!("disk: could not be read — {err}"));
            None
        }
    };
    if disk.is_some() {
        match ScheduleStore::open(&home.join("vikram.db")) {
            Ok(store) => lines.extend(react_to_disk(&store, disk, now_ms())),
            Err(err) => lines.push(format!("presence: could not be recorded — {err}")),
        }
    }

    // Night-shift forgetting: what stopped being used sinks out of the prompt, and the ledger
    // keeps every transition undoable. Runs here so an idle machine still tidies itself.
    match engine.curator.sweep(vikram_evolution::now_ms(), None) {
        Ok(sweep) => lines.push(format!(
            "curator: {} staled, {} archived, {} reactivated",
            sweep.staled, sweep.archived, sweep.reactivated
        )),
        Err(err) => {
            ok = false;
            lines.push(format!("curator: failed — {err}"));
        }
    }

    let text = lines.join("\n");
    if ok {
        RunOutcome::finished(text, None)
    } else {
        RunOutcome {
            ok: false,
            output: clip(text),
            session: None,
            error: Some("one or more maintenance steps failed".to_string()),
            ..RunOutcome::default()
        }
    }
}

/// Let a known disk reading move presence, and say what it did.
///
/// A full disk dozes once: the daemon keeps working, but ordinary reports wait and urgent ones
/// still land. A recovered disk wakes only the doze this actuator set, because the reason is
/// recorded separately and an operator's doze carries no disk reason. Every store failure is a line
/// in the report, never a panic or a silent discard.
fn react_to_disk(store: &ScheduleStore, disk: Option<f32>, now: Millis) -> Vec<String> {
    let Some(share) = disk else {
        return Vec::new();
    };
    let presence = match Presence::load(store) {
        Ok(presence) => presence,
        Err(err) => return vec![format!("presence: could not be recorded — {err}")],
    };
    let full = percent(share);

    if share >= DISK_DOZE_SHARE {
        if presence.state != Liveness::Awake {
            return Vec::new();
        }
        let line = format!(
            "disk {full}% full: dozing until it comes back below {}%",
            percent(DISK_WAKE_SHARE)
        );
        if let Err(err) = presence.moved(Liveness::Dozing, now).apply(store, now) {
            return vec![format!("presence: could not be recorded — {err}")];
        }
        if let Err(err) = Presence::record_reason(store, DISK_REASON) {
            return vec![format!("presence: could not be recorded — {err}")];
        }
        return vec![line];
    }

    if share < DISK_WAKE_SHARE && presence.state == Liveness::Dozing {
        match Presence::reason(store) {
            Ok(reason) if reason.as_deref() == Some(DISK_REASON) => {}
            Ok(_) => return Vec::new(),
            Err(err) => return vec![format!("presence: could not be recorded — {err}")],
        }
        if let Err(err) = presence.moved(Liveness::Awake, now).apply(store, now) {
            return vec![format!("presence: could not be recorded — {err}")];
        }
        if let Err(err) = Presence::clear_reason(store) {
            return vec![format!("presence: could not be recorded — {err}")];
        }
        return vec![format!("disk {full}% full: awake again")];
    }

    Vec::new()
}

fn percent(share: f32) -> i64 {
    (share * 100.0).round() as i64
}

/// The explicit environment and output file a script job carries.
///
/// Only these variables are handed to the child beyond [`ENV_ALLOWLIST`]; the daemon's own
/// environment is not inherited. `output_file`, when set, receives every byte the child writes
/// while the run record keeps its capped copy.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScriptOptions {
    /// `KEY=VALUE` pairs the job declares, in the order the operator typed them.
    pub env: Vec<(String, String)>,
    /// Where stdout and stderr are appended in full, when the job asks for a file.
    pub output_file: Option<String>,
}

/// A script job's payload is either the bare command or this marker plus a single-line JSON
/// envelope. The marker keeps old payloads untouched and makes the shape identifiable on read.
pub const SCRIPT_PAYLOAD_PREFIX: &str = "vikram-script-v1\n";

/// The variables a script is allowed to inherit from the daemon before its declared env is
/// applied: just enough to find commands and a home. Everything else must be named with `--env`.
const ENV_ALLOWLIST: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "TMPDIR",
    "PWD",
    "TERM",
    "TZ",
    #[cfg(windows)]
    "SystemRoot",
    #[cfg(windows)]
    "SystemDrive",
    #[cfg(windows)]
    "COMSPEC",
    #[cfg(windows)]
    "PATHEXT",
    #[cfg(windows)]
    "TEMP",
    #[cfg(windows)]
    "TMP",
    #[cfg(windows)]
    "USERPROFILE",
    #[cfg(windows)]
    "HOMEDRIVE",
    #[cfg(windows)]
    "HOMEPATH",
    #[cfg(windows)]
    "APPDATA",
    #[cfg(windows)]
    "LOCALAPPDATA",
    #[cfg(windows)]
    "WINDIR",
];

#[derive(serde::Serialize, serde::Deserialize)]
struct ScriptEnvelope {
    command: String,
    #[serde(default)]
    env: std::collections::BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    output_file: Option<String>,
}

/// Encode a script command plus its options into the payload stored on the job.
///
/// A job with no options keeps the plain command, so nothing changes for existing scripts. The
/// job row has no dedicated column for script options, and reusing `payload` as a small,
/// self-describing JSON envelope needs no schema migration.
pub fn encode_script_payload(command: &str, options: &ScriptOptions) -> String {
    if options.env.is_empty() && options.output_file.is_none() {
        return command.to_string();
    }
    let envelope = ScriptEnvelope {
        command: command.to_string(),
        env: options.env.iter().cloned().collect(),
        output_file: options.output_file.clone(),
    };
    match serde_json::to_string(&envelope) {
        Ok(json) => format!("{SCRIPT_PAYLOAD_PREFIX}{json}"),
        // Serialisation of two owned strings cannot fail in practice; if it somehow does, the
        // command is still better than dropping the job's work.
        Err(_) => command.to_string(),
    }
}

/// Read a payload written by [`encode_script_payload`].
///
/// `Ok(None)` means a plain command that predates the envelope. `Err` means the marker was
/// present but the envelope is unreadable; that is refused rather than run as a command.
pub fn decode_script_payload(payload: &str) -> Result<Option<(String, ScriptOptions)>, String> {
    let Some(json) = payload.strip_prefix(SCRIPT_PAYLOAD_PREFIX) else {
        return Ok(None);
    };
    let envelope: ScriptEnvelope = serde_json::from_str(json)
        .map_err(|err| format!("the script payload is not valid JSON: {err}"))?;
    Ok(Some((
        envelope.command,
        ScriptOptions {
            env: envelope.env.into_iter().collect(),
            output_file: envelope.output_file,
        },
    )))
}

/// The command a payload runs, for `cron show`, without the envelope around it.
pub fn script_command(payload: &str) -> String {
    match decode_script_payload(payload) {
        Ok(Some((command, _))) => command,
        _ => payload.to_string(),
    }
}

/// Whether `key` is an environment variable name a shell can hand to a child.
pub fn env_key_ok(key: &str) -> bool {
    let mut chars = key.chars();
    matches!(chars.next(), Some(first) if first.is_ascii_alphabetic() || first == '_')
        && chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}

/// Read one repeatable `--env KEY=VALUE` entry.
pub fn parse_env_assignment(text: &str) -> Result<(String, String), String> {
    let (key, value) = text.split_once('=').ok_or_else(|| {
        format!("`{text}` is not KEY=VALUE: an environment entry needs a name, `=`, and a value")
    })?;
    let key = key.trim();
    if key.is_empty() {
        return Err(format!(
            "`{text}` has no environment variable name before `=`"
        ));
    }
    if !env_key_ok(key) {
        return Err(format!(
            "`{key}` is not an environment variable name: use letters, digits and `_`, and do not start with a digit"
        ));
    }
    Ok((key.to_string(), value.to_string()))
}

/// Lexically clean a path: resolve `.` and `..` without touching the filesystem.
fn normalize_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// A path with symlinks resolved where it exists, and its nearest existing parent resolved where
/// it does not. This is what the allowlist check compares, so a symlink cannot smuggle a write
/// outside the workspace.
fn canonicalish(path: &Path) -> PathBuf {
    if let Ok(resolved) = std::fs::canonicalize(path) {
        return resolved;
    }
    if let Some(parent) = path.parent()
        && let Ok(resolved) = std::fs::canonicalize(parent)
    {
        return resolved.join(path.file_name().unwrap_or_default());
    }
    normalize_path(path)
}

/// Resolve a path the job wrote against the job's working directory, or the daemon's own.
fn resolve_output_path(path: &Path, cwd: Option<&Path>) -> PathBuf {
    if path.is_absolute() {
        return normalize_path(path);
    }
    let base = cwd
        .map(Path::to_path_buf)
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| PathBuf::from("."));
    normalize_path(&base.join(path))
}

/// The rule for `--output-file`: the file must sit inside the job's working directory, the
/// daemon's current directory, or `$VIKRAM_HOME`. A job cannot use the flag to write anywhere
/// else on the machine.
fn output_path_allowed(path: &Path, cwd: Option<&Path>) -> bool {
    let resolved = canonicalish(path);
    let mut roots: Vec<PathBuf> = Vec::new();
    if let Some(cwd) = cwd {
        roots.push(canonicalish(&resolve_output_path(cwd, None)));
    }
    if let Ok(dir) = std::env::current_dir() {
        roots.push(canonicalish(&dir));
    }
    roots.push(canonicalish(&vikram_runtime::config::vikram_home()));
    roots
        .iter()
        .any(|root| !root.as_os_str().is_empty() && resolved.starts_with(root))
}

/// Check an output path against the rule and return the resolved absolute path.
pub fn check_output_path(path: &str, cwd: Option<&Path>) -> Result<PathBuf, String> {
    let path = path.trim();
    if path.is_empty() {
        return Err("--output-file needs a path".to_string());
    }
    let resolved = resolve_output_path(Path::new(path), cwd);
    if !output_path_allowed(&resolved, cwd) {
        return Err(format!(
            "output file `{path}` is outside the workspace, the job's working directory and $VIKRAM_HOME; write somewhere you own"
        ));
    }
    Ok(resolved)
}

/// Open the file an output-file job asks for, creating its parent directory. Every failure names
/// the path, because an unattended job's error is all the operator will see.
fn open_output_file(path: &Path) -> Result<std::fs::File, String> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
        && let Err(err) = std::fs::create_dir_all(parent)
    {
        return Err(format!(
            "could not create the output directory {}: {err}",
            parent.display()
        ));
    }
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|err| format!("could not open output file {}: {err}", path.display()))
}

/// The shell command with an explicit environment: the allowlisted basics first, then the job's
/// own `KEY=VALUE` pairs (which may override them).
fn shell_command_with_env(command: &str, env: &[(String, String)]) -> tokio::process::Command {
    let mut cmd = shell_command(command);
    cmd.env_clear();
    for key in ENV_ALLOWLIST {
        if let Some(value) = std::env::var_os(key) {
            cmd.env(key, value);
        }
    }
    for (key, value) in env {
        cmd.env(key, value);
    }
    cmd
}

/// Run scripts with the options stored in their payload (or none at all).
pub async fn run_script(command: &str, cwd: Option<&Path>, timeout: Duration) -> RunOutcome {
    match decode_script_payload(command) {
        Ok(Some((command, options))) => run_script_with(&command, cwd, timeout, &options).await,
        Ok(None) => run_script_with(command, cwd, timeout, &ScriptOptions::default()).await,
        Err(err) => RunOutcome::failed(format!("could not read the script payload: {err}")),
    }
}

/// Run one script with an explicit environment and optional full-output file.
pub async fn run_script_with(
    command: &str,
    cwd: Option<&Path>,
    timeout: Duration,
    options: &ScriptOptions,
) -> RunOutcome {
    let output_path = match &options.output_file {
        Some(path) => match check_output_path(path, cwd) {
            Ok(path) => Some(path),
            Err(err) => return RunOutcome::failed(err),
        },
        None => None,
    };
    let sink = match output_path {
        Some(path) => match open_output_file(&path) {
            Ok(file) => Some(Arc::new(std::sync::Mutex::new(file))),
            Err(err) => return RunOutcome::failed(err),
        },
        None => None,
    };

    let mut child = shell_command_with_env(command, &options.env);
    child.kill_on_drop(true);
    child
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    if let Some(cwd) = cwd {
        child.current_dir(cwd);
    }
    let mut child = match child.spawn() {
        Ok(child) => child,
        Err(err) => return RunOutcome::failed(format!("could not run the script: {err}")),
    };

    // `output()` buffers everything the job prints before OUTPUT_CAP ever applies, so a runaway
    // job could grow the daemon without bound. Reading the pipes directly keeps at most the cap
    // per stream, drains the rest, and tees every byte to the output file when one was asked for.
    let mut stdout = child.stdout.take().expect("stdout was piped");
    let mut stderr = child.stderr.take().expect("stderr was piped");
    let finished = tokio::time::timeout(timeout, async {
        let (status, out, err) = tokio::join!(
            child.wait(),
            read_capped_tee(&mut stdout, OUTPUT_CAP, sink.clone()),
            read_capped_tee(&mut stderr, OUTPUT_CAP, sink.clone()),
        );
        (status, out, err)
    })
    .await;

    let (status, (stdout, stdout_error), (stderr, stderr_error)) = match finished {
        Ok(inner) => inner,
        Err(_) => {
            return RunOutcome::failed(format!(
                "timed out after {}",
                crate::time::humanize_ms(timeout.as_millis() as i64)
            ));
        }
    };
    let status = match status {
        Ok(status) => status,
        Err(err) => return RunOutcome::failed(format!("could not run the script: {err}")),
    };

    let mut text = String::from_utf8_lossy(&stdout).into_owned();
    let stderr = String::from_utf8_lossy(&stderr);
    if !stderr.trim().is_empty() {
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(&stderr);
    }

    // A file that could not take the stream is a failed run even if the command exited zero:
    // the operator asked for a complete record and did not get one.
    if let Some(err) = stdout_error.or(stderr_error) {
        let mut outcome = RunOutcome::failed(err);
        outcome.output = clip(text);
        return outcome;
    }

    match status.success() {
        true => RunOutcome::finished(text, None),
        false => {
            let mut outcome = RunOutcome::failed(match status.code() {
                Some(code) => format!("exit status {code}"),
                None => "killed by a signal".to_string(),
            });
            outcome.output = clip(text);
            outcome
        }
    }
}

/// Drain a pipe to EOF but keep at most `cap` bytes: the test seam for the reader.
#[cfg(test)]
async fn read_capped<R>(reader: &mut R, cap: usize) -> Vec<u8>
where
    R: tokio::io::AsyncRead + Unpin,
{
    read_capped_tee(reader, cap, None).await.0
}

/// The same drain, with an optional file that receives every byte read, including the overflow the
/// record drops. A write failure is returned instead of swallowed, so a failed file is a failed run.
async fn read_capped_tee<R>(
    reader: &mut R,
    cap: usize,
    sink: Option<Arc<std::sync::Mutex<std::fs::File>>>,
) -> (Vec<u8>, Option<String>)
where
    R: tokio::io::AsyncRead + Unpin,
{
    use std::io::Write;
    use tokio::io::AsyncReadExt;
    let mut kept = Vec::new();
    let mut failure = None;
    let mut buf = [0u8; 16 * 1024];
    loop {
        match reader.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if let Some(sink) = &sink
                    && failure.is_none()
                {
                    let mut file = sink.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                    if let Err(err) = file.write_all(&buf[..n]) {
                        failure = Some(format!("could not write the output file: {err}"));
                    }
                }
                let room = cap.saturating_sub(kept.len());
                kept.extend_from_slice(&buf[..n.min(room)]);
            }
        }
    }
    (kept, failure)
}

/// A session title taken from the work itself, clipped on a word boundary.
pub fn title_from(prompt: &str) -> String {
    const LIMIT: usize = 60;
    let text = prompt.split_whitespace().collect::<Vec<_>>().join(" ");
    if text.is_empty() {
        return "Scheduled job".to_string();
    }
    if text.chars().count() <= LIMIT {
        return text;
    }
    let mut clipped = String::new();
    for word in text.split(' ') {
        if clipped.chars().count() + word.chars().count() + 1 > LIMIT - 1 {
            break;
        }
        if !clipped.is_empty() {
            clipped.push(' ');
        }
        clipped.push_str(word);
    }
    if clipped.chars().count() < LIMIT / 2 {
        clipped = text.chars().take(LIMIT - 1).collect();
    }
    clipped.push('…');
    clipped
}

fn clip(text: String) -> String {
    if text.len() <= OUTPUT_CAP {
        return text;
    }
    let mut end = OUTPUT_CAP;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    let mut clipped = text[..end].to_string();
    clipped.push_str("\n… output clipped");
    clipped
}

fn clip_line(text: &str) -> String {
    const WIDTH: usize = 160;
    let flat = text.trim();
    if flat.chars().count() <= WIDTH {
        return flat.to_string();
    }
    let mut clipped: String = flat.chars().take(WIDTH - 1).collect();
    clipped.push('…');
    clipped
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seconds(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    #[tokio::test]
    async fn a_script_that_succeeds_keeps_what_it_printed() {
        let outcome = run_script("echo checking; echo nothing to report", None, seconds(10)).await;
        assert!(outcome.ok, "{outcome:?}");
        assert!(outcome.output.contains("checking"));
        assert!(outcome.output.contains("nothing to report"));
        assert!(outcome.session.is_none(), "a script opens no session");
    }

    #[test]
    fn environment_entries_are_key_value_and_the_key_has_a_shell_shape() {
        assert_eq!(
            parse_env_assignment("API_URL=https://example.test").unwrap(),
            ("API_URL".into(), "https://example.test".into())
        );
        assert_eq!(
            parse_env_assignment("EMPTY=").unwrap(),
            ("EMPTY".into(), String::new())
        );
        // The value may contain `=`; only the first one separates the pair.
        assert_eq!(
            parse_env_assignment("TOKEN=a=b").unwrap(),
            ("TOKEN".into(), "a=b".into())
        );

        for bad in ["NOVALUE", "=x", "1LEADING=x", "BAD-NAME=x", "A B=x"] {
            let err = parse_env_assignment(bad).unwrap_err();
            assert!(err.contains(bad.split('=').next().unwrap_or(bad)), "{err}");
        }
        assert!(env_key_ok("_UNDER"));
        assert!(env_key_ok("A1"));
        assert!(!env_key_ok("1A"));
        assert!(!env_key_ok("A-B"));
    }

    #[tokio::test]
    async fn a_script_gets_only_the_declared_environment_and_the_allowlist() {
        let marker = format!("VIKRAM_TEST_DAEMON_SECRET_{}", std::process::id());
        unsafe { std::env::set_var(&marker, "leaked") };
        let command = format!(
            "printf '%s' \"${{VIKRAM_JOB_TOKEN:-missing}}\"; printf '|%s' \"${{{marker}:-absent}}\""
        );
        let options = ScriptOptions {
            env: vec![("VIKRAM_JOB_TOKEN".into(), "visible".into())],
            output_file: None,
        };
        let outcome = run_script_with(&command, None, seconds(10), &options).await;
        unsafe { std::env::remove_var(&marker) };
        assert!(outcome.ok, "{outcome:?}");
        assert!(outcome.output.contains("visible"), "{outcome:?}");
        assert!(
            outcome.output.contains("absent"),
            "the daemon's own environment must not leak into the child: {outcome:?}"
        );
        assert!(!outcome.output.contains("leaked"), "{outcome:?}");
    }

    #[tokio::test]
    async fn an_output_file_keeps_every_byte_while_the_record_stays_capped() {
        std::fs::create_dir_all("target").unwrap();
        let dir = tempfile::TempDir::new_in("target").unwrap();
        let path = dir.path().join("job.log");
        let options = ScriptOptions {
            env: Vec::new(),
            output_file: Some(path.to_string_lossy().into_owned()),
        };
        let outcome = run_script_with(
            "head -c 200000 /dev/zero | tr '\\0' 'x'; printf 'done' >&2",
            None,
            seconds(10),
            &options,
        )
        .await;
        assert!(outcome.ok, "{outcome:?}");
        assert!(
            outcome.output.len() <= OUTPUT_CAP + 64,
            "the stored result stays capped: {} bytes",
            outcome.output.len()
        );
        assert!(outcome.output.contains("output clipped"));

        let written = std::fs::read(&path).unwrap();
        assert_eq!(
            written.len(),
            200_000 + 4,
            "stdout and stderr both streamed to the file"
        );
        assert_eq!(&written[..200_000], vec![b'x'; 200_000]);
        assert!(written.ends_with(b"done"));
    }

    #[tokio::test]
    async fn an_output_file_outside_the_allowed_roots_is_refused() {
        let options = ScriptOptions {
            env: Vec::new(),
            output_file: Some("/etc/vikram-should-not-write.log".into()),
        };
        let outcome = run_script_with("echo should-not-run", None, seconds(10), &options).await;
        assert!(!outcome.ok);
        let error = outcome.error.unwrap_or_default();
        assert!(error.contains("outside"), "{error}");
        assert!(error.contains("VIKRAM_HOME"), "the rule is named: {error}");
    }

    #[tokio::test]
    async fn an_output_file_that_cannot_be_opened_says_which_file_and_why() {
        std::fs::create_dir_all("target").unwrap();
        let dir = tempfile::TempDir::new_in("target").unwrap();
        // A directory cannot be opened for appending, and it is inside the allowed root.
        let options = ScriptOptions {
            env: Vec::new(),
            output_file: Some(dir.path().to_string_lossy().into_owned()),
        };
        let outcome = run_script_with("echo should-not-run", None, seconds(10), &options).await;
        assert!(!outcome.ok);
        let error = outcome.error.unwrap_or_default();
        assert!(error.contains("could not open output file"), "{error}");
        assert!(
            error.contains(&dir.path().display().to_string()),
            "the error names the path: {error}"
        );
    }

    #[tokio::test]
    async fn a_script_that_fails_says_why() {
        let outcome = run_script("echo broken >&2; exit 3", None, seconds(10)).await;
        assert!(!outcome.ok);
        assert_eq!(outcome.error.as_deref(), Some("exit status 3"));
        assert!(
            outcome.output.contains("broken"),
            "stderr is part of the record"
        );
    }

    #[tokio::test]
    async fn a_script_that_prints_more_than_the_cap_is_clipped_not_buffered() {
        let outcome = run_script(
            "head -c 200000 /dev/zero | tr '\\0' 'x'; echo done >&2",
            None,
            seconds(10),
        )
        .await;
        assert!(outcome.ok, "{outcome:?}");
        assert!(
            outcome.output.len() <= OUTPUT_CAP + 64,
            "the stored result stays capped: {} bytes",
            outcome.output.len()
        );
        assert!(
            outcome.output.contains("output clipped"),
            "the clip marker says the output was cut"
        );
    }

    #[tokio::test]
    async fn the_pipe_reader_keeps_the_cap_and_drains_the_rest() {
        let data = vec![b'y'; OUTPUT_CAP * 4];
        let mut slice: &[u8] = &data;
        let kept = read_capped(&mut slice, OUTPUT_CAP).await;
        assert_eq!(kept.len(), OUTPUT_CAP);
        assert!(
            slice.is_empty(),
            "the overflow was drained, not left behind"
        );
    }

    #[tokio::test]
    async fn a_script_that_never_returns_times_out() {
        let outcome = run_script("sleep 5", None, Duration::from_millis(150)).await;
        assert!(!outcome.ok);
        assert!(
            outcome.error.as_deref().unwrap_or("").contains("timed out"),
            "{outcome:?}"
        );
    }

    #[test]
    fn a_title_is_taken_from_the_work_and_stays_one_line() {
        assert_eq!(title_from("check the server"), "check the server");
        let long = "check   the server every ten minutes and also tell me about the disk";
        let title = title_from(long);
        assert!(title.chars().count() <= 60, "{title:?}");
        assert!(!title.contains("  "), "{title:?}");
        assert!(title.ends_with('…'), "{title:?}");
        assert_eq!(title_from("   "), "Scheduled job");
    }

    #[test]
    fn an_outcome_summarises_itself_in_one_line() {
        let mut outcome = RunOutcome::finished("all clear\nsecond line", None);
        assert_eq!(outcome.summary(), "all clear");
        outcome.output.clear();
        assert_eq!(outcome.summary(), "finished");
        assert_eq!(
            RunOutcome::failed("exit status 1").summary(),
            "exit status 1"
        );
    }

    #[test]
    fn a_confirmed_timeout_is_a_failure_with_the_session_and_an_audit() {
        let outcome = timeout_outcome(
            Duration::from_secs(30),
            Duration::from_secs(30),
            Some("ses-timeout".into()),
            Ok(()),
            true,
        );
        assert!(!outcome.ok);
        assert!(!outcome.unconfirmed, "the turn confirmed it stopped");
        assert_eq!(outcome.session.as_deref(), Some("ses-timeout"));
        assert!(
            outcome.error.as_deref().unwrap_or("").contains("timed out"),
            "{outcome:?}"
        );
        let audit = outcome
            .audit
            .iter()
            .find(|note| note.kind == "job.timed_out")
            .expect("the deadline is audited");
        assert!(audit.detail.contains("ses-timeout"), "{}", audit.detail);
        assert!(audit.detail.contains("turn stopped"), "{}", audit.detail);
    }

    #[test]
    fn a_timeout_the_turn_never_confirmed_is_unknown_not_failed() {
        let outcome = timeout_outcome(
            Duration::from_secs(30),
            Duration::from_secs(31),
            Some("ses-orphan".into()),
            Ok(()),
            false,
        );
        assert!(
            outcome.unconfirmed,
            "an unconfirmed stop must not be recorded as a plain failure"
        );
        assert!(
            outcome
                .error
                .as_deref()
                .unwrap_or("")
                .contains("did not confirm"),
            "{outcome:?}"
        );
        let audit = outcome
            .audit
            .iter()
            .find(|note| note.kind == "job.timed_out")
            .expect("the deadline is audited");
        assert!(audit.detail.contains("unknown"), "{}", audit.detail);
    }

    #[test]
    fn a_deadline_before_the_turn_started_says_there_was_nothing_to_cancel() {
        let outcome = timeout_outcome(
            Duration::from_secs(5),
            Duration::from_millis(5_010),
            None,
            Ok(()),
            true,
        );
        assert!(!outcome.ok);
        assert_eq!(outcome.session, None);
        let audit = outcome
            .audit
            .iter()
            .find(|note| note.kind == "job.timed_out")
            .expect("the deadline is still audited");
        assert!(
            audit.detail.contains("nothing to cancel"),
            "{}",
            audit.detail
        );
    }

    #[test]
    fn an_unattended_question_is_answered_without_an_operator() {
        let answer = unattended_question_answer();
        assert!(answer.contains("unattended"), "{answer}");
        assert!(answer.contains("no operator is available"), "{answer}");
    }

    #[test]
    fn question_audits_attach_only_to_the_session_that_asked() {
        let asked = SessionId::new("ses-asked");
        let other = SessionId::new("ses-other");
        let questions = vec![(
            asked.clone(),
            format!("session {asked} question `q-1` answered automatically"),
        )];
        let ours = attach_question_audits(
            RunOutcome::finished("done", Some(asked.to_string())),
            &asked,
            &questions,
        );
        assert_eq!(ours.audit.len(), 1);
        assert_eq!(ours.audit[0].kind, "job.question_unattended");
        let theirs = attach_question_audits(
            RunOutcome::finished("done", Some(other.to_string())),
            &other,
            &questions,
        );
        assert!(theirs.audit.is_empty(), "{theirs:?}");
    }

    #[test]
    fn huge_output_is_clipped_and_still_valid_utf8() {
        let mut text = "é".repeat(OUTPUT_CAP);
        text.push_str("tail");
        let clipped = clip(text);
        assert!(clipped.ends_with("… output clipped"));
        assert!(clipped.len() < OUTPUT_CAP + 64);
    }

    fn said(text: &str) -> Message {
        Message {
            role: Role::Assistant,
            blocks: vec![Block::Text {
                text: text.to_string(),
                trust: vikram_contracts::Trust::External,
            }],
        }
    }

    #[test]
    fn an_answer_is_the_last_thing_the_agent_said_and_only_that() {
        let messages = vec![
            Message::user("do the thing"),
            said("first draft"),
            Message::user("no, better"),
            said("the finished answer"),
        ];
        assert_eq!(
            answer_text(&messages).as_deref(),
            Some("the finished answer"),
            "a delegated job reports the answer, not the conversation that produced it"
        );
        assert_eq!(answer_text(&[Message::user("nothing yet")]), None);
        assert_eq!(answer_text(&[]), None);
    }

    #[test]
    fn a_team_is_refused_for_the_reasons_an_unattended_run_cannot_use_it() {
        let dir = tempfile::tempdir().unwrap();
        let rosters = vikram_runtime::hive_roster::HiveRosterManager::with_path(
            dir.path().join("hive-roster.json"),
        );
        assert!(
            members_of(&rosters, "ghost")
                .unwrap_err()
                .contains("no hive")
        );

        rosters.create("empty").unwrap();
        assert!(
            members_of(&rosters, "empty")
                .unwrap_err()
                .contains("no members")
        );

        rosters.create("crew").unwrap();
        rosters.add_member("crew", BotId::new("arun")).unwrap();
        rosters.add_member("crew", BotId::new("mira")).unwrap();
        assert_eq!(members_of(&rosters, "crew").unwrap().len(), 2);

        rosters.create("crowd").unwrap();
        for index in 0..=MAX_HIVE_ROSTER_MEMBERS {
            rosters
                .add_member("crowd", BotId::new(format!("bot{index}")))
                .unwrap();
        }
        assert!(
            members_of(&rosters, "crowd")
                .unwrap_err()
                .contains("stops at"),
            "a schedule must not start eleven model turns because somebody typed a big hive"
        );
    }

    #[test]
    fn an_order_is_read_the_way_an_operator_would_write_it() {
        assert_eq!(
            HiveRosterOrder::parse("parallel"),
            Some(HiveRosterOrder::Parallel)
        );
        assert_eq!(
            HiveRosterOrder::parse("SEQUENTIAL"),
            Some(HiveRosterOrder::Sequential)
        );
        assert_eq!(
            HiveRosterOrder::parse("one"),
            Some(HiveRosterOrder::Sequential)
        );
        assert_eq!(HiveRosterOrder::parse(""), None);
        assert_eq!(HiveRosterOrder::parse("sideways"), None);
        assert_eq!(HiveRosterOrder::Sequential.to_string(), "sequential");
        assert_eq!(HiveRosterOrder::default(), HiveRosterOrder::Parallel);
    }

    #[test]
    fn a_hive_roster_report_names_who_answered_and_who_did_not() {
        let finished = Fanout {
            parent: Some("ses_1".to_string()),
            results: vec![
                (
                    BotId::new("arun"),
                    RunOutcome::finished("port 80 is up", Some("ses_a".to_string())),
                ),
                (
                    BotId::new("mira"),
                    RunOutcome::failed("timed out after 10m"),
                ),
            ],
        };
        let outcome = hive_roster_report(finished);
        assert!(!outcome.ok);
        assert_eq!(outcome.session.as_deref(), Some("ses_1"));
        assert!(outcome.output.contains("arun: port 80 is up"));
        assert!(outcome.output.contains("mira: failed — timed out"));
        assert!(outcome.error.unwrap().contains("mira"));

        let clean = hive_roster_report(Fanout {
            parent: Some("ses_1".to_string()),
            results: vec![(
                BotId::new("arun"),
                RunOutcome::finished("all clear", Some("ses_a".to_string())),
            )],
        });
        assert!(clean.ok);
        assert_eq!(clean.output, "arun: all clear");
    }

    #[tokio::test]
    async fn a_maintenance_run_creates_the_store_and_reports_its_cycle() {
        let dir = tempfile::tempdir().unwrap();
        let outcome = run_maintenance(dir.path().to_path_buf(), seconds(60)).await;
        assert!(outcome.ok, "{outcome:?}");
        assert!(
            dir.path().join("evolution.db").exists(),
            "the store is created"
        );
        assert!(outcome.output.contains("reflection:"), "{}", outcome.output);
        assert!(outcome.output.contains("cycle 1"), "{}", outcome.output);
        assert!(outcome.session.is_none(), "maintenance opens no session");
    }

    #[tokio::test]
    async fn a_second_maintenance_run_advances_the_durable_cycle_count() {
        let dir = tempfile::tempdir().unwrap();
        let first = run_maintenance(dir.path().to_path_buf(), seconds(60)).await;
        assert!(first.ok, "{first:?}");
        let second = run_maintenance(dir.path().to_path_buf(), seconds(60)).await;
        assert!(second.ok, "{second:?}");
        assert!(
            second.output.contains("cycle 2"),
            "the cycle count is durable: {}",
            second.output
        );
    }

    fn presence_store() -> ScheduleStore {
        ScheduleStore::open_in_memory().unwrap()
    }

    #[test]
    fn a_full_disk_puts_the_daemon_to_doze_once() {
        let store = presence_store();
        let at = 1_700_000_000_000;

        let lines = react_to_disk(&store, Some(0.96), at);
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].contains("96%"), "{}", lines[0]);
        assert!(lines[0].contains("dozing"), "{}", lines[0]);
        assert_eq!(Presence::load(&store).unwrap().state, Liveness::Dozing);
        assert_eq!(
            Presence::reason(&store).unwrap().as_deref(),
            Some(DISK_REASON),
            "the reason is what lets a later run undo this doze and nobody else's"
        );

        assert!(
            react_to_disk(&store, Some(0.97), at + 1).is_empty(),
            "a second full run has nothing left to change"
        );
        let trail = store.audit_trail(10).unwrap();
        assert_eq!(
            trail
                .iter()
                .filter(|row| row.kind == "presence.set")
                .count(),
            1,
            "the transition happens once: {trail:?}"
        );

        let recovered = react_to_disk(&store, Some(0.42), at + 2);
        assert_eq!(recovered.len(), 1, "{recovered:?}");
        assert!(recovered[0].contains("awake"), "{}", recovered[0]);
        assert_eq!(Presence::load(&store).unwrap().state, Liveness::Awake);
        assert_eq!(Presence::reason(&store).unwrap(), None);
    }

    #[test]
    fn a_hand_set_doze_is_not_reverted_by_a_recovered_disk() {
        let store = presence_store();
        let at = 1_700_000_000_000;
        Presence::default()
            .moved(Liveness::Dozing, at)
            .apply(&store, at)
            .unwrap();

        assert!(
            react_to_disk(&store, Some(0.40), at + 1).is_empty(),
            "a doze without the disk reason was the operator's"
        );
        let presence = Presence::load(&store).unwrap();
        assert_eq!(presence.state, Liveness::Dozing);
        assert_eq!(presence.since, at, "the operator's transition stands");
    }

    #[test]
    fn an_unreadable_disk_changes_nothing() {
        let store = presence_store();
        let at = 1_700_000_000_000;

        assert!(react_to_disk(&store, None, at).is_empty());
        assert_eq!(Presence::load(&store).unwrap().state, Liveness::Awake);
        assert_eq!(Presence::reason(&store).unwrap(), None);
        assert!(
            store.audit_trail(10).unwrap().is_empty(),
            "an unreadable probe is neither a full disk nor an empty one"
        );

        let dozed = presence_store();
        react_to_disk(&dozed, Some(0.96), at);
        assert!(react_to_disk(&dozed, None, at + 1).is_empty());
        assert_eq!(
            Presence::load(&dozed).unwrap().state,
            Liveness::Dozing,
            "unknown evidence cannot take a standing state back"
        );
    }

    use std::sync::mpsc::Receiver as StdReceiver;
    use vikram_contracts::{ApprovalId, TurnId};
    use vikram_link::wire::{ApprovalRow, EventKind, WireEvent};
    use vikram_runtime::types::{SessionSnapshot, StateSnapshot};

    fn presence_session() -> SessionId {
        SessionId::new("ses-presence")
    }

    fn wire(kind: EventKind) -> WireEvent {
        WireEvent {
            event: kind,
            ts_ms: 1,
        }
    }

    fn delta(session: &SessionId, text: &str) -> WireEvent {
        delta_in(session, "turn_1", text)
    }

    fn delta_in(session: &SessionId, turn: &str, text: &str) -> WireEvent {
        wire(EventKind::StreamDelta {
            session: session.clone(),
            turn: TurnId::new(turn),
            text: text.to_string(),
        })
    }

    fn user_message(session: &SessionId, turn: &str) -> WireEvent {
        wire(EventKind::UserMessage {
            session: session.clone(),
            turn: TurnId::new(turn),
            text: "the job's prompt".to_string(),
        })
    }

    fn finished(session: &SessionId, outcome: TurnOutcome) -> WireEvent {
        finished_in(session, "turn_1", outcome)
    }

    fn finished_in(session: &SessionId, turn: &str, outcome: TurnOutcome) -> WireEvent {
        wire(EventKind::TurnFinished {
            session: session.clone(),
            turn: TurnId::new(turn),
            state: TurnState::Idle,
            outcome,
        })
    }

    #[derive(Default)]
    struct FakeHub {
        calls: Arc<Mutex<Vec<String>>>,
        script: Vec<WireEvent>,
        hold_open: bool,
        idle: bool,
        open_error: Option<String>,
        submit_error: Option<String>,
        answer_error: Option<String>,
        status_error: Option<String>,
    }

    impl FakeHub {
        fn new(script: Vec<WireEvent>) -> Self {
            Self {
                script,
                idle: true,
                ..Self::default()
            }
        }

        fn calls(&self) -> Vec<String> {
            self.calls
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone()
        }

        fn note(&self, line: String) {
            self.calls
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(line);
        }
    }

    impl HubTransport for FakeHub {
        fn events(&self) -> Result<StdReceiver<WireEvent>, String> {
            self.note("events".to_string());
            let (sender, receiver) = std::sync::mpsc::sync_channel(1024);
            for event in &self.script {
                let _ = sender.send(event.clone());
            }
            if self.hold_open {
                std::mem::forget(sender);
            }
            Ok(receiver)
        }

        fn open_session(&self, session: &SessionId) -> Result<SessionId, String> {
            self.note(format!("open:{session}"));
            match &self.open_error {
                Some(err) => Err(err.clone()),
                None => Ok(session.clone()),
            }
        }

        fn set_verify_command(
            &self,
            session: &SessionId,
            command: Option<&str>,
        ) -> Result<(), String> {
            self.note(format!("verify:{session}:{command:?}"));
            Ok(())
        }

        fn submit(
            &self,
            session: &SessionId,
            text: &str,
            model: Option<&str>,
        ) -> Result<(), String> {
            self.note(format!("submit:{session}:{text}:{model:?}"));
            match &self.submit_error {
                Some(err) => Err(err.clone()),
                None => Ok(()),
            }
        }

        fn cancel(&self, session: &SessionId) -> Result<(), String> {
            self.note(format!("cancel:{session}"));
            Ok(())
        }

        fn answer_approval(&self, approval: &ApprovalId, allow: bool) -> Result<(), String> {
            self.note(format!("deny:{approval}:{allow}"));
            Ok(())
        }

        fn answer_question(&self, request_id: &str, answer: &str) -> Result<(), String> {
            self.note(format!("answer:{request_id}:{answer}"));
            match &self.answer_error {
                Some(err) => Err(err.clone()),
                None => Ok(()),
            }
        }

        fn session_idle(&self, session: &SessionId) -> bool {
            self.note(format!("idle:{session}"));
            self.idle
        }

        fn status_error(&self) -> Option<String> {
            self.status_error.clone()
        }
    }

    #[test]
    fn only_unattended_presence_turns_run_through_the_hub() {
        let session = presence_session();
        let presence = AgentRequest::new("check the door").in_session(session.clone());
        assert!(hub_route_eligible(&presence));

        let clock_job = AgentRequest::new("nightly report");
        assert!(
            !hub_route_eligible(&clock_job),
            "a clock job's own session is never rerouted onto the operator's runtime"
        );

        let mut attended = presence.clone();
        attended.unattended = false;
        assert!(
            !hub_route_eligible(&attended),
            "an attended turn may wait for a human; the hub path answers for nobody"
        );

        let pinned = presence.model("some-other-model");
        assert!(
            hub_route_eligible(&pinned),
            "a model pin rides the one hub turn; the hub's standing model is never switched"
        );
    }

    #[test]
    fn the_hub_kill_switch_is_the_spelled_off_values() {
        for value in ["0", "false", "off", "no", " OFF "] {
            assert!(hub_disabled_value(Some(value)), "`{value}` disables");
        }
        for value in [None, Some(""), Some("1"), Some("yes")] {
            assert!(!hub_disabled_value(value), "{value:?} keeps the hub");
        }
    }

    #[test]
    fn a_hub_turn_streams_the_answer_and_names_the_presence_session() {
        let session = presence_session();
        let other = SessionId::new("ses-other");
        let hub = FakeHub::new(vec![
            user_message(&session, "turn_1"),
            delta(&session, "draft that was withdrawn"),
            wire(EventKind::StreamReset {
                session: session.clone(),
                turn: TurnId::new("turn_1"),
            }),
            delta(&other, "not this conversation"),
            finished(&other, TurnOutcome::Completed),
            delta(&session, "the door is shut"),
            wire(EventKind::Lagged { missed: 2 }),
            finished(&session, TurnOutcome::Completed),
        ]);
        let outcome = hub_turn_blocking(&hub, &session, "check the door", None, None, seconds(10));
        assert!(outcome.ok, "{outcome:?}");
        assert_eq!(outcome.output, "the door is shut");
        assert_eq!(outcome.session.as_deref(), Some("ses-presence"));
        let calls = hub.calls();
        let open_at = calls.iter().position(|c| c == "open:ses-presence").unwrap();
        let events_at = calls.iter().position(|c| c == "events").unwrap();
        let submit_at = calls
            .iter()
            .position(|c| c == "submit:ses-presence:check the door:None")
            .unwrap();
        assert!(
            open_at < events_at && events_at < submit_at,
            "subscribe before submit, or the first events are missed: {calls:?}"
        );
        assert!(
            outcome.audit.iter().any(|note| note.kind == "job.hub_turn"),
            "the ledger says the turn ran on the hub: {:?}",
            outcome.audit
        );
    }

    #[test]
    fn a_pinned_hub_turn_carries_its_model_for_that_turn_only() {
        let session = presence_session();
        let hub = FakeHub::new(vec![
            user_message(&session, "turn_1"),
            delta(&session, "pinned answer"),
            finished(&session, TurnOutcome::Completed),
        ]);
        let outcome = hub_turn_blocking(
            &hub,
            &session,
            "check the door",
            Some("pinned-model"),
            None,
            seconds(10),
        );
        assert!(outcome.ok, "{outcome:?}");
        let calls = hub.calls();
        assert!(
            calls
                .iter()
                .any(|c| c == "submit:ses-presence:check the door:Some(\"pinned-model\")"),
            "the pin rides the submit, never a standing model switch: {calls:?}"
        );
        assert!(
            outcome
                .audit
                .iter()
                .any(|note| note.kind == "job.hub_turn" && note.detail.contains("pinned-model")),
            "the ledger names the model the turn ran on: {:?}",
            outcome.audit
        );
    }

    #[test]
    fn a_hub_turn_denies_approvals_and_answers_questions_unattended() {
        let session = presence_session();
        let hub = FakeHub::new(vec![
            user_message(&session, "turn_1"),
            wire(EventKind::ApprovalRequested(ApprovalRow {
                approval: ApprovalId::new("apv_1"),
                session: session.clone(),
                verb: "fs.write".to_string(),
                resource: "/tmp/report.txt".to_string(),
                reason: "the agent wants to write".to_string(),
                amendment: None,
                preview: None,
            })),
            wire(EventKind::UserQuestion {
                session: session.clone(),
                question: "which port?".to_string(),
                choices: vec!["a".to_string()],
                request_id: "q-1".to_string(),
            }),
            delta(&session, "partial answer"),
            finished(&session, TurnOutcome::Completed),
        ]);
        let outcome = hub_turn_blocking(&hub, &session, "do the thing", None, None, seconds(10));
        assert!(
            !outcome.ok,
            "a refused approval fails the run, exactly as on the transient bus: {outcome:?}"
        );
        let error = outcome.error.unwrap_or_default();
        assert!(
            error.contains("fs.write /tmp/report.txt was refused"),
            "{error}"
        );
        assert!(error.contains("nobody to ask"), "{error}");
        assert!(error.contains("1 request(s) refused"), "{error}");
        let calls = hub.calls();
        assert!(
            calls.iter().any(|c| c == "deny:apv_1:false"),
            "the approval was refused at once: {calls:?}"
        );
        assert!(
            calls
                .iter()
                .any(|c| c.starts_with("answer:q-1:unattended:")),
            "the question got the unattended answer: {calls:?}"
        );
        assert!(
            outcome
                .audit
                .iter()
                .any(|note| note.kind == "job.question_unattended"
                    && note.detail.contains("which port?")),
            "the automatic answer is audited: {:?}",
            outcome.audit
        );
    }

    #[test]
    fn a_hub_turn_sets_the_verify_command_and_clears_it_after() {
        let session = presence_session();
        let hub = FakeHub::new(vec![
            user_message(&session, "turn_1"),
            delta(&session, "done"),
            finished(&session, TurnOutcome::Completed),
        ]);
        let outcome = hub_turn_blocking(
            &hub,
            &session,
            "fix it",
            None,
            Some("make check"),
            seconds(10),
        );
        assert!(outcome.ok, "{outcome:?}");
        let calls = hub.calls();
        assert!(
            calls
                .iter()
                .any(|c| c == "verify:ses-presence:Some(\"make check\")"),
            "declared before submit: {calls:?}"
        );
        assert_eq!(
            calls.last().map(String::as_str),
            Some("verify:ses-presence:None"),
            "the operator's session keeps no check the job declared: {calls:?}"
        );
    }

    #[test]
    fn a_hub_turn_that_cannot_submit_fails_honestly_and_clears_the_check() {
        let session = presence_session();
        let mut hub = FakeHub::new(vec![]);
        hub.submit_error = Some("no session".to_string());
        let outcome = hub_turn_blocking(
            &hub,
            &session,
            "fix it",
            None,
            Some("make check"),
            seconds(10),
        );
        assert!(!outcome.ok);
        assert_eq!(
            outcome.error.as_deref(),
            Some("could not submit the job: no session")
        );
        assert_eq!(outcome.session.as_deref(), Some("ses-presence"));
        let calls = hub.calls();
        assert!(
            calls.iter().any(|c| c == "verify:ses-presence:None"),
            "the declared check is cleared on the way out: {calls:?}"
        );
    }

    #[test]
    fn a_hub_turn_whose_session_will_not_open_never_submits() {
        let session = presence_session();
        let mut hub = FakeHub::new(vec![]);
        hub.open_error = Some("unknown session".to_string());
        let outcome = hub_turn_blocking(&hub, &session, "fix it", None, None, seconds(10));
        assert!(!outcome.ok);
        assert!(
            outcome
                .error
                .as_deref()
                .unwrap_or("")
                .contains("could not open the presence session on the hub"),
            "{outcome:?}"
        );
        assert!(
            !hub.calls().iter().any(|c| c.starts_with("submit:")),
            "nothing was submitted"
        );
    }

    #[test]
    fn a_hub_turn_on_a_broken_runtime_is_refused_before_submit() {
        let session = presence_session();
        let mut hub = FakeHub::new(vec![]);
        hub.status_error = Some("no model configured".to_string());
        let outcome = hub_turn_blocking(&hub, &session, "fix it", None, None, seconds(10));
        assert!(!outcome.ok);
        assert!(
            outcome
                .error
                .as_deref()
                .unwrap_or("")
                .contains("no model configured"),
            "{outcome:?}"
        );
        assert!(
            !hub.calls().iter().any(|c| c.starts_with("submit:")),
            "a broken hub runtime never starts the turn"
        );
    }

    #[test]
    fn a_hub_turn_past_its_deadline_is_cancelled_and_confirmed_idle() {
        let session = presence_session();
        let mut hub = FakeHub::new(vec![
            user_message(&session, "turn_1"),
            delta(&session, "still thinking"),
        ]);
        hub.hold_open = true;
        let outcome = hub_turn_blocking(
            &hub,
            &session,
            "take forever",
            None,
            None,
            Duration::from_millis(150),
        );
        assert!(!outcome.ok, "{outcome:?}");
        assert!(
            !outcome.unconfirmed,
            "the fake confirmed it stopped: {outcome:?}"
        );
        assert!(
            outcome.error.as_deref().unwrap_or("").contains("timed out"),
            "{outcome:?}"
        );
        let calls = hub.calls();
        assert!(
            calls.iter().any(|c| c == "cancel:ses-presence"),
            "the deadline cancelled the turn on the hub: {calls:?}"
        );
        assert!(
            outcome
                .audit
                .iter()
                .any(|note| note.kind == "job.timed_out"),
            "the deadline is audited as on the transient path: {:?}",
            outcome.audit
        );
    }

    #[test]
    fn a_hub_turn_whose_stream_ends_mid_turn_fails_honestly() {
        let session = presence_session();
        let hub = FakeHub::new(vec![
            user_message(&session, "turn_1"),
            delta(&session, "half an answer"),
        ]);
        let outcome = hub_turn_blocking(&hub, &session, "fix it", None, None, seconds(10));
        assert!(!outcome.ok);
        assert_eq!(outcome.output, "half an answer");
        assert!(
            outcome
                .error
                .as_deref()
                .unwrap_or("")
                .contains("event stream closed"),
            "{outcome:?}"
        );
    }

    #[test]
    fn an_operator_turn_finishing_first_is_not_the_hub_jobs_turn() {
        let session = presence_session();
        let hub = FakeHub::new(vec![
            delta_in(&session, "turn_0", "the operator's words"),
            finished_in(&session, "turn_0", TurnOutcome::Completed),
            wire(EventKind::ApprovalRequested(ApprovalRow {
                approval: ApprovalId::new("apv_op"),
                session: session.clone(),
                verb: "fs.write".to_string(),
                resource: "/tmp/operator.txt".to_string(),
                reason: "the operator asked for this".to_string(),
                amendment: None,
                preview: None,
            })),
            user_message(&session, "turn_1"),
            delta(&session, "our answer"),
            finished(&session, TurnOutcome::Completed),
        ]);
        let outcome = hub_turn_blocking(&hub, &session, "check the door", None, None, seconds(10));
        assert!(outcome.ok, "{outcome:?}");
        assert_eq!(outcome.output, "our answer");
        assert!(
            !hub.calls().iter().any(|c| c.starts_with("deny:")),
            "the operator's approval was never the job's to refuse: {:?}",
            hub.calls()
        );
    }

    #[test]
    fn a_hub_turn_still_queued_at_its_deadline_cancels_nothing_and_is_unknown() {
        let session = presence_session();
        let mut hub = FakeHub::new(vec![delta_in(&session, "turn_0", "operator still going")]);
        hub.hold_open = true;
        let outcome = hub_turn_blocking(
            &hub,
            &session,
            "queued behind the operator",
            None,
            None,
            Duration::from_millis(120),
        );
        assert!(!outcome.ok, "{outcome:?}");
        assert!(
            outcome.unconfirmed,
            "a turn that never started here may still run on the hub: {outcome:?}"
        );
        assert!(
            !hub.calls().iter().any(|c| c.starts_with("cancel:")),
            "the session's running turn is the operator's, not the job's to cancel: {:?}",
            hub.calls()
        );
    }

    fn session_snapshot(id: &str, turn: TurnState) -> SessionSnapshot {
        SessionSnapshot {
            id: SessionId::new(id),
            title: "presence".to_string(),
            cwd: "/tmp".into(),
            model: None,
            messages: vec![],
            turn,
            outcome: None,
            tokens: Default::default(),
            created_ms: 1,
            updated_ms: 1,
            bot: None,
            queued: 0,
            queue: vec![],
            steer_text: None,
            queue_text: None,
            project_id: None,
            status: "active".to_string(),
            title_source: "generic".to_string(),
            title_status: "ready".to_string(),
            turn_times: vec![],
        }
    }

    #[test]
    fn idle_is_read_from_the_hub_snapshot_and_a_missing_session_is_idle() {
        let session = presence_session();
        let snapshot = StateSnapshot {
            status: RuntimeStatus::Active,
            metrics: Default::default(),
            sessions: vec![
                session_snapshot("ses-presence", TurnState::Streaming),
                session_snapshot("ses-other", TurnState::Idle),
            ],
            bots: vec![],
            rosters: vec![],
            tasks: vec![],
            workers: vec![],
            approvals: vec![],
            skills: vec![],
            workspace_root: "/tmp".into(),
            mode: PermissionMode::Ask,
        };
        assert!(
            !idle_in_snapshot(&snapshot, &session),
            "a streaming session is not idle"
        );
        assert!(
            idle_in_snapshot(&snapshot, &SessionId::new("ses-other")),
            "an idle session is idle"
        );
        assert!(
            idle_in_snapshot(&snapshot, &SessionId::new("ses-gone")),
            "a session that no longer exists cannot be running a turn"
        );
    }
}
