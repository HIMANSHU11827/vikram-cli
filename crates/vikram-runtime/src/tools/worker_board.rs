//! `worker.list`, `worker.status`, `worker.stop` — the board an orchestrator reads and the brake
//! it pulls.
//!
//! A spawned worker is a detached turn: it spends tokens, writes files and answers into an artifact,
//! and until it answers its parent has one signal, the record's heartbeat. These three tools turn
//! that record into something a model can act on — who is live, how long they have been at it, what
//! each has produced, and the one move available when a worker will not finish. `worker.stop` is a
//! thin command over [`RuntimeHandle::cancel_worker`]: the cancellation itself is the runtime's, so
//! the lever here cannot drift from the operator's own cancel.

use std::collections::HashMap;
use std::sync::Arc;

use serde_json::{Value, json};
use vikram_contracts::{
    ActionKind, Block, PermissionRequest, RecordKind, SessionId, SideEffect, Trust, VikramError,
};

use crate::orchestrator::{WorkerId, WorkerRecord, WorkerStatus};
use crate::runtime::{RuntimeHandle, RuntimeInner};
use crate::tools::*;

/// The spellings a `status` filter accepts, in the order the board reports them.
const STATUSES: [&str; 5] = ["running", "partial", "done", "degraded", "cancelled"];

/// One filter spelling as the status it names. A misspelt filter is refused with the valid ones:
/// answering "nothing matches" would read as "no worker is stuck", which is a different claim.
fn parse_status(raw: &str) -> Result<WorkerStatus, VikramError> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "running" => Ok(WorkerStatus::Running),
        "partial" => Ok(WorkerStatus::Partial),
        "done" => Ok(WorkerStatus::Done),
        "degraded" => Ok(WorkerStatus::Degraded),
        "cancelled" | "canceled" => Ok(WorkerStatus::Cancelled),
        other => Err(VikramError::ToolInput(format!(
            "argument `status` must be one of {}, not `{other}`",
            STATUSES.join(", ")
        ))),
    }
}

/// An optional string argument, held to the same shape as a required one: a `reason` that arrived
/// as a number is a malformed call, not a reason to stop the worker with no reason recorded.
fn opt_text(args: &Value, key: &str) -> Result<Option<String>, VikramError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.trim().to_owned())),
        Some(_) => Err(VikramError::ToolInput(format!(
            "argument `{key}` must be a string"
        ))),
    }
}

/// Whether `caller` may see or act on `record`: the session that spawned the worker, the
/// worker's own session, or no session at all (an operator-driven call). Worker ids are
/// sequential, so "knows the id" is not authorization — without this check any session could
/// read, drain, resume or stop another team's workers.
pub(crate) fn caller_may_touch(caller: Option<&SessionId>, record: &WorkerRecord) -> bool {
    match caller {
        None => true,
        Some(session) => *session == record.parent || *session == record.session,
    }
}

/// The workers this call can see: the ones the calling session spawned, plus the caller itself when
/// it is a worker (so a worker can look at its own record). No session means no parent to filter
/// by — an operator-driven call sees the whole registry.
fn on_board(runtime: &RuntimeInner, caller: Option<&SessionId>) -> Vec<WorkerRecord> {
    let all = runtime.workers.list();
    let Some(caller) = caller else {
        return all;
    };
    all.into_iter()
        .filter(|record| record.parent == *caller || record.session == *caller)
        .collect()
}

/// The ids a wrong id is answered with, so the model corrects itself instead of guessing again.
fn known_ids(records: &[WorkerRecord]) -> String {
    if records.is_empty() {
        return "no worker is running under this session".to_owned();
    }
    format!(
        "workers here: {}",
        records
            .iter()
            .map(|record| format!("`{}`", record.id))
            .collect::<Vec<_>>()
            .join(", ")
    )
}

/// A span in the coarse words a status line needs: `40s`, `12m`, `3h`.
fn span(ms: u64) -> String {
    let seconds = ms / 1_000;
    match seconds {
        0..=1 => "0s".to_owned(),
        2..=59 => format!("{seconds}s"),
        60..=3_599 => format!("{}m", seconds / 60),
        _ => format!("{}h", seconds / 3_600),
    }
}

/// How long the worker has been at it. The session is created with the worker, so its creation is
/// the spawn; a worker whose session is gone (settled, or a row a crash left behind) has no live
/// clock to read and says nothing rather than inventing one.
fn elapsed(runtime: &RuntimeInner, session: &SessionId) -> Option<String> {
    let live = runtime.session(session)?;
    Some(span(crate::types::now_ms().saturating_sub(live.created_ms)))
}

/// A count a status line can carry: `840`, `1.5k`, `2.3M`.
fn compact(tokens: u64) -> String {
    match tokens {
        0..=999 => tokens.to_string(),
        1_000..=999_999 => format!("{:.1}k", tokens as f64 / 1_000.0),
        _ => format!("{:.1}M", tokens as f64 / 1_000_000.0),
    }
}

/// What the worker has spent, when the runtime is still holding its session. Reported usage wins
/// over the estimate, the same rule every other budget in the runtime follows.
fn spend(runtime: &RuntimeInner, session: &SessionId) -> Option<String> {
    let live = runtime.session(session)?;
    let meter = live.token_snapshot();
    let total = meter.reported_in.unwrap_or(meter.estimated_in)
        + meter.reported_out.unwrap_or(meter.estimated_out);
    (total > 0).then(|| compact(total))
}

/// The last tool the worker actually ran, read from its own transcript. The result block names
/// only a call id, so the calls are indexed first; a worker that has not called anything yet has
/// no last tool, and says so by saying nothing.
fn last_tool(runtime: &RuntimeInner, session: &SessionId) -> Option<String> {
    let live = runtime.session(session)?;
    let messages = live.messages();
    let mut names: HashMap<_, String> = HashMap::new();
    for message in &messages {
        for block in &message.blocks {
            if let Block::ToolCall { call } = block {
                names.insert(call.id.clone(), call.name.clone());
            }
        }
    }
    messages
        .iter()
        .rev()
        .flat_map(|message| message.blocks.iter().rev())
        .find_map(|block| match block {
            Block::ToolResult { call, .. } => names.get(call).cloned(),
            _ => None,
        })
}

/// The worker's wall-clock deadline against the clock now: how much of it is left, or how long
/// ago it passed. `None` for a worker spawned without one — most records, and every legacy row.
fn deadline_note(record: &WorkerRecord) -> Option<String> {
    let deadline_ms = record.deadline_ms?;
    let now = crate::types::now_ms();
    Some(if deadline_ms > now {
        format!("deadline in {}", span(deadline_ms - now))
    } else {
        format!("deadline exceeded {} ago", span(now - deadline_ms))
    })
}

/// A brief field as one line: whitespace collapsed, empty spelled out.
fn joined(values: &[String]) -> String {
    if values.is_empty() {
        return "(none)".to_owned();
    }
    values.join(", ")
}

/// One worker as one line: identity, state, what it was asked for, how long it has been at it, what
/// it has spent, and whether there is something to collect.
fn line(runtime: &RuntimeInner, record: &WorkerRecord) -> String {
    let objective = record
        .brief
        .objective
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let label = crate::titling::clip(&objective, 60);
    let mut line = format!("{}  {}  {label}", record.id, record.status.as_str());
    if let Some(elapsed) = elapsed(runtime, &record.session) {
        line.push_str(&format!("  started {elapsed} ago"));
    }
    line.push_str(&format!(
        "  last activity {}",
        RuntimeInner::ago(record.heartbeat_ms)
    ));
    if let Some(deadline) = deadline_note(record) {
        line.push_str(&format!("  {deadline}"));
    }
    if let Some(tokens) = spend(runtime, &record.session) {
        line.push_str(&format!("  tokens {tokens}"));
    }
    match &record.artifact {
        Some(artifact) => line.push_str(&format!(
            "  result ready: {artifact} — read with worker.collect {{\"id\": \"{}\"}}",
            record.id
        )),
        None => line.push_str("  no result yet"),
    }
    line
}

/// `worker.list` — the board. A worker is a detached turn, so "what did I start and what is it
/// doing" is not answerable from the transcript; this reads the registry and reports one line per
/// worker, with the heartbeat as the only progress signal a running worker has.
pub(crate) struct WorkerList;

impl Tool for WorkerList {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "worker.list".into(),
            description:
                "List the workers this session spawned: id, status, brief, elapsed time, last \
                 activity from the heartbeat, its wall-clock deadline when it has one, token \
                 spend, and whether a result is waiting. A running worker whose last activity \
                 keeps ageing is stuck; stop it with worker.stop."
                    .into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "status": {"type": "string", "description": "only workers in this state: running|partial|done|degraded|cancelled"}
                },
                "additionalProperties": false
            }),
        }
    }

    fn permission(&self, _args: &Value) -> Result<PermissionRequest, VikramError> {
        Ok(PermissionRequest::new(
            ActionKind::Read,
            "worker.list",
            "workers",
            SideEffect::None,
            Trust::Model,
        ))
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let filter = match opt_text(args, "status")? {
            Some(raw) if !raw.is_empty() => Some(parse_status(&raw)?),
            _ => None,
        };
        let Some(runtime) = ctx.runtime.as_ref() else {
            return Ok(ToolOutput {
                content: "worker.list needs a live runtime".into(),
                ok: false,
            });
        };
        let board = on_board(runtime, ctx.session.as_ref());
        if board.is_empty() {
            let content = match ctx.session.as_ref() {
                Some(_) => "no workers are running under this session; spawn one with spawn_worker",
                None => "no workers are on record",
            };
            return Ok(ToolOutput {
                content: content.to_owned(),
                ok: true,
            });
        }
        let total = board.len();
        let shown: Vec<&WorkerRecord> = match &filter {
            Some(status) => board
                .iter()
                .filter(|record| record.status == *status)
                .collect(),
            None => board.iter().collect(),
        };
        let (header, lines) = match filter.as_ref() {
            None => (format!("{total} worker(s)"), shown),
            Some(status) if shown.is_empty() => (
                format!(
                    "no worker is `{}`; {total} worker(s) on record",
                    status.as_str()
                ),
                shown,
            ),
            Some(status) => (
                format!(
                    "{} of {total} worker(s) are {}",
                    shown.len(),
                    status.as_str()
                ),
                shown,
            ),
        };
        let mut out = vec![header];
        out.extend(lines.iter().map(|record| line(runtime, record)));
        Ok(ToolOutput {
            content: carried(out.join("\n"), ctx),
            ok: true,
        })
    }
}

/// `worker.status` — one worker in full, including what it has produced so far. `worker.list`
/// answers "who is running"; this answers "what is this one doing, and is anything of it usable".
pub(crate) struct WorkerInspect;

impl Tool for WorkerInspect {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "worker.status".into(),
            description:
                "Report one worker in full: brief, status, session, elapsed time, last activity, \
                 its wall-clock deadline when it has one, token spend, the last tool it ran, \
                 notes waiting, and its artifact when it has one. A wrong id is answered with \
                 the ids that exist."
                    .into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "worker": {"type": "string", "description": "the worker id, as worker.list or spawn_worker printed it"}
                },
                "required": ["worker"],
                "additionalProperties": false
            }),
        }
    }

    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
        let worker = args
            .get("worker")
            .and_then(Value::as_str)
            .unwrap_or("worker")
            .to_owned();
        Ok(PermissionRequest::new(
            ActionKind::Read,
            "worker.status",
            worker,
            SideEffect::None,
            Trust::Model,
        ))
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let worker = WorkerId::new(arg_str(args, "worker")?);
        let Some(runtime) = ctx.runtime.as_ref() else {
            return Ok(ToolOutput {
                content: "worker.status needs a live runtime".into(),
                ok: false,
            });
        };
        let Some(record) = runtime.workers.by_id(&worker) else {
            return Ok(ToolOutput {
                content: format!(
                    "no worker named `{worker}`; {}",
                    known_ids(&on_board(runtime, ctx.session.as_ref()))
                ),
                ok: false,
            });
        };
        if !caller_may_touch(ctx.session.as_ref(), &record) {
            return Ok(ToolOutput {
                content: format!("worker `{worker}` is not on this session's board"),
                ok: false,
            });
        }
        let mut out = vec![
            format!("worker {}", record.id),
            format!(
                "status: {}  attempts: {}",
                record.status.as_str(),
                record.attempts
            ),
            format!("brief: {}", record.brief.objective.trim()),
            format!("output: {}", record.brief.output_format.trim()),
            format!(
                "session: {}  parent: {}  depth: {}",
                record.session, record.parent, record.depth
            ),
            format!("tools: {}", joined(&record.brief.tool_allowlist)),
            format!("files: {}", joined(&record.brief.file_scope)),
        ];
        if let Some(elapsed) = elapsed(runtime, &record.session) {
            out.push(format!("started {elapsed} ago"));
        }
        out.push(format!(
            "last activity {}",
            RuntimeInner::ago(record.heartbeat_ms)
        ));
        if let (Some(note), Some(deadline_ms)) = (deadline_note(&record), record.deadline_ms) {
            out.push(format!("{note} (deadline_ms: {deadline_ms})"));
        }
        if let Some(tokens) = spend(runtime, &record.session) {
            out.push(format!("tokens {tokens}"));
        }
        if let Some(tool) = last_tool(runtime, &record.session) {
            out.push(format!("last tool: {tool}"));
        }
        out.push(match record.notes.len() {
            0 => "notes waiting: none".to_owned(),
            waiting => format!("notes waiting: {waiting}"),
        });
        out.push(match &record.artifact {
            Some(artifact) => format!(
                "artifact {artifact} — read it with worker.collect {{\"id\": \"{}\"}}",
                record.id
            ),
            None => match record.status {
                WorkerStatus::Running => format!(
                    "result: none yet; if it is stuck, stop it with worker.stop {{\"worker\": \"{}\"}}",
                    record.id
                ),
                WorkerStatus::Partial => format!(
                    "result: none yet; it stopped at its budget and continues with worker.resume {{\"worker\": \"{}\"}}",
                    record.id
                ),
                other => format!("result: none (status {})", other.as_str()),
            },
        });
        Ok(ToolOutput {
            content: carried(out.join("\n"), ctx),
            ok: true,
        })
    }
}

/// `worker.stop` — the lever a stuck worker otherwise does not have. The cancellation is the
/// runtime's own (`cancel_worker`), so the tool cannot soften it: a stop that did not happen is
/// reported as not having happened, never as success.
pub(crate) struct WorkerStop;

impl Tool for WorkerStop {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "worker.stop".into(),
            description:
                "Stop a running worker: its turn is cancelled and its record settles as cancelled. \
                 Irreversible — a stopped worker is not resumed; whatever it already wrote stays \
                 readable with worker.collect. An id that is unknown or no longer running is \
                 reported, not silently accepted."
                    .into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "worker": {"type": "string", "description": "the id of the running worker to stop"},
                    "reason": {"type": "string", "description": "why it is being stopped; recorded in the parent's journal"}
                },
                "required": ["worker"],
                "additionalProperties": false
            }),
        }
    }

    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
        let worker = args
            .get("worker")
            .and_then(Value::as_str)
            .unwrap_or("worker")
            .to_owned();
        Ok(PermissionRequest::new(
            ActionKind::Delegate,
            "worker.stop",
            worker,
            SideEffect::LocalMutation,
            Trust::Model,
        ))
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let worker = WorkerId::new(arg_str(args, "worker")?);
        let reason = opt_text(args, "reason")?.filter(|text| !text.is_empty());
        let Some(runtime) = ctx.runtime.as_ref() else {
            return Ok(ToolOutput {
                content: "worker.stop needs a live runtime".into(),
                ok: false,
            });
        };
        let Some(record) = runtime.workers.by_id(&worker) else {
            return Ok(ToolOutput {
                content: format!(
                    "no worker named `{worker}`; nothing was stopped; {}",
                    known_ids(&on_board(runtime, ctx.session.as_ref()))
                ),
                ok: false,
            });
        };
        if !caller_may_touch(ctx.session.as_ref(), &record) {
            return Ok(ToolOutput {
                content: format!(
                    "worker `{worker}` is not on this session's board; nothing was stopped"
                ),
                ok: false,
            });
        }
        if record.status != WorkerStatus::Running {
            let content = match (&record.status, &record.artifact) {
                (WorkerStatus::Done, Some(artifact)) => format!(
                    "worker `{worker}` already finished (status done); its result is artifact \
                     {artifact} — read it with worker.collect {{\"id\": \"{worker}\"}}"
                ),
                (WorkerStatus::Done, None) => format!(
                    "worker `{worker}` already finished (status done) with no artifact registered"
                ),
                (WorkerStatus::Cancelled, _) => {
                    format!("worker `{worker}` is already cancelled; nothing is running to stop")
                }
                (WorkerStatus::Partial, _) => format!(
                    "worker `{worker}` is partial, not running: it stopped at its budget and its \
                     state is kept. Nothing was stopped — continue it with worker.resume \
                     {{\"worker\": \"{worker}\"}}, or leave it"
                ),
                (other, _) => format!(
                    "worker `{worker}` is {}; nothing is running to stop",
                    other.as_str()
                ),
            };
            return Ok(ToolOutput { content, ok: false });
        }
        let handle = RuntimeHandle {
            inner: Arc::clone(runtime),
        };
        match handle.cancel_worker(&worker) {
            Ok(()) => {
                if let Some(reason) = reason.as_deref() {
                    runtime.journal(
                        &record.parent,
                        RecordKind::Status,
                        json!({"worker": worker.as_str(), "stopped": reason}),
                    );
                }
                let recorded = match reason {
                    Some(reason) => format!("; reason recorded: {reason}"),
                    None => String::new(),
                };
                Ok(ToolOutput {
                    content: format!(
                        "worker `{worker}` stopped: its turn was cancelled and no result is \
                         coming{recorded}. A stop is final — there is no resume; whatever it \
                         already wrote stays readable with worker.collect {{\"id\": \"{worker}\"}}"
                    ),
                    ok: true,
                })
            }
            Err(err) => Ok(ToolOutput {
                content: format!("worker `{worker}` was not stopped: {err}"),
                ok: false,
            }),
        }
    }
}

#[cfg(test)]
#[allow(
    clippy::await_holding_lock,
    reason = "isolated_home guards process-global env vars; releasing it at an await would let a concurrent test repoint VIKRAM_HOME mid-run"
)]
mod tests {
    use super::*;
    use crate::orchestrator::WorkerBrief;
    use crate::runtime::Runtime;
    use vikram_policy::CapabilityScope;

    fn isolated_home(dir: &std::path::Path) -> std::sync::MutexGuard<'static, ()> {
        let guard = crate::config::lock_security_env();
        unsafe { std::env::set_var("VIKRAM_HOME", dir.join("home")) };
        guard
    }

    async fn runtime(dir: &std::path::Path) -> crate::runtime::RuntimeHandle {
        let config = crate::config::Config {
            model: "test-model".into(),
            workspace_root: Some(dir.to_path_buf()),
            ..crate::config::Config::default()
        };
        Runtime::start(config)
            .await
            .expect("a runtime with no provider still boots")
            .handle()
    }

    fn worker(id: &str, session: &str, parent: &str, status: WorkerStatus) -> WorkerRecord {
        WorkerRecord {
            id: WorkerId::new(id),
            brief: WorkerBrief {
                objective: "read the spill report".into(),
                output_format: "a plain paragraph".into(),
                tool_allowlist: vec!["fs.read".into()],
                file_scope: vec![],
                boundary: "never edit a file".into(),
                model: None,
                effort: None,
                acceptance_criteria: None,
                verify_command: None,
                deadline_secs: 0,
                preset: None,
            },
            scope: CapabilityScope::default(),
            session: SessionId::new(session),
            parent: SessionId::new(parent),
            depth: 1,
            status,
            attempts: 1,
            max_turns: None,
            artifact: None,
            notes: Vec::new(),
            // Two minutes old, so every line has an age to report rather than "just now".
            heartbeat_ms: crate::types::now_ms().saturating_sub(120_000),
            verify_retried: false,
            deadline_ms: None,
        }
    }

    fn ctx(handle: &crate::runtime::RuntimeHandle, session: Option<&str>) -> ToolContext {
        ToolContext {
            runtime: Some(std::sync::Arc::clone(&handle.inner)),
            session: session.map(SessionId::new),
            ..ToolContext::default()
        }
    }

    #[tokio::test]
    async fn the_list_names_every_worker_the_calling_session_spawned() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let handle = runtime(dir.path()).await;
        handle.inner.workers.insert(worker(
            "wrk-live",
            "ses-live",
            "ses-parent",
            WorkerStatus::Running,
        ));
        let mut done = worker("wrk-done", "ses-done", "ses-parent", WorkerStatus::Done);
        done.artifact = Some("art-1".into());
        handle.inner.workers.insert(done);
        // A worker someone else's session spawned is not this session's business.
        handle.inner.workers.insert(worker(
            "wrk-other",
            "ses-other",
            "ses-someone-else",
            WorkerStatus::Running,
        ));

        let listed = WorkerList
            .run(&json!({}), &ctx(&handle, Some("ses-parent")))
            .unwrap();
        assert!(listed.ok, "{}", listed.content);
        assert!(listed.content.contains("2 worker(s)"), "{}", listed.content);
        assert!(
            listed.content.contains("wrk-live") && listed.content.contains("wrk-done"),
            "{}",
            listed.content
        );
        assert!(
            !listed.content.contains("wrk-other"),
            "another session's worker is not on this board: {}",
            listed.content
        );
        assert!(
            listed.content.contains("read the spill report"),
            "the brief's short label is on the line: {}",
            listed.content
        );
        assert!(
            listed.content.contains("last activity 2m ago"),
            "the heartbeat is the only progress signal: {}",
            listed.content
        );
        assert!(
            listed.content.contains("result ready: art-1")
                && listed.content.contains("no result yet"),
            "the board says which worker has something to collect: {}",
            listed.content
        );
    }

    #[tokio::test]
    async fn the_list_says_so_plainly_when_there_is_nothing_to_show() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let handle = runtime(dir.path()).await;

        let idle = WorkerList
            .run(&json!({}), &ctx(&handle, Some("ses-parent")))
            .unwrap();
        assert!(idle.ok, "{}", idle.content);
        assert_eq!(
            idle.content,
            "no workers are running under this session; spawn one with spawn_worker"
        );

        let anonymous = WorkerList.run(&json!({}), &ctx(&handle, None)).unwrap();
        assert!(anonymous.ok, "{}", anonymous.content);
        assert_eq!(anonymous.content, "no workers are on record");
    }

    #[tokio::test]
    async fn the_list_honours_a_status_filter() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let handle = runtime(dir.path()).await;
        handle.inner.workers.insert(worker(
            "wrk-live",
            "ses-live",
            "ses-parent",
            WorkerStatus::Running,
        ));
        let mut done = worker("wrk-done", "ses-done", "ses-parent", WorkerStatus::Done);
        done.artifact = Some("art-1".into());
        handle.inner.workers.insert(done);

        let only_done = WorkerList
            .run(
                &json!({"status": "done"}),
                &ctx(&handle, Some("ses-parent")),
            )
            .unwrap();
        assert!(only_done.ok, "{}", only_done.content);
        assert!(
            only_done.content.contains("1 of 2 worker(s) are done"),
            "{}",
            only_done.content
        );
        assert!(
            only_done.content.contains("wrk-done"),
            "{}",
            only_done.content
        );
        assert!(
            !only_done.content.contains("wrk-live"),
            "{}",
            only_done.content
        );

        let none = WorkerList
            .run(
                &json!({"status": "degraded"}),
                &ctx(&handle, Some("ses-parent")),
            )
            .unwrap();
        assert!(none.ok, "{}", none.content);
        assert_eq!(
            none.content,
            "no worker is `degraded`; 2 worker(s) on record"
        );
    }

    #[tokio::test]
    async fn an_unknown_status_filter_is_a_refused_argument() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let handle = runtime(dir.path()).await;

        let err = WorkerList
            .run(
                &json!({"status": "stuck"}),
                &ctx(&handle, Some("ses-parent")),
            )
            .unwrap_err();
        let message = err.to_string();
        assert!(matches!(err, VikramError::ToolInput(_)), "{err:?}");
        assert!(
            message.contains("`stuck`") && message.contains("running"),
            "a bad filter names the values that are valid: {message}"
        );
    }

    #[tokio::test]
    async fn the_status_reports_one_worker_and_where_its_result_is() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let handle = runtime(dir.path()).await;
        let mut done = worker("wrk-done", "ses-done", "ses-parent", WorkerStatus::Done);
        done.artifact = Some("art-1".into());
        handle.inner.workers.insert(done);

        let shown = WorkerInspect
            .run(
                &json!({"worker": "wrk-done"}),
                &ctx(&handle, Some("ses-parent")),
            )
            .unwrap();
        assert!(shown.ok, "{}", shown.content);
        for expected in [
            "worker wrk-done",
            "status: done",
            "brief: read the spill report",
            "artifact art-1",
            "worker.collect",
            "last activity 2m ago",
        ] {
            assert!(
                shown.content.contains(expected),
                "`{expected}` is missing from: {}",
                shown.content
            );
        }
    }

    #[tokio::test]
    async fn the_status_reports_what_a_live_worker_spent() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let handle = runtime(dir.path()).await;
        let live = handle.snapshot().sessions[0].id.clone();
        handle.inner.workers.insert(worker(
            "wrk-live",
            live.as_str(),
            "ses-parent",
            WorkerStatus::Running,
        ));
        handle
            .inner
            .session(&live)
            .expect("the live session")
            .record_usage(Some(1_200), Some(300));

        let shown = WorkerInspect
            .run(
                &json!({"worker": "wrk-live"}),
                &ctx(&handle, Some("ses-parent")),
            )
            .unwrap();
        assert!(shown.ok, "{}", shown.content);
        assert!(
            shown.content.contains("tokens 1.5k"),
            "what a worker spent is on its status: {}",
            shown.content
        );
    }

    #[tokio::test]
    async fn a_workers_deadline_is_shown_on_the_board_and_its_status() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let handle = runtime(dir.path()).await;
        // 150s, mid-bucket for span()'s floored minutes: exactly 180s would render
        // "3m" when the board reads in the same millisecond and "2m" a millisecond
        // later — a boundary flake, not a behavior difference.
        let deadline_ms = crate::types::now_ms() + 150_000;
        let mut live = worker("wrk-live", "ses-live", "ses-parent", WorkerStatus::Running);
        live.deadline_ms = Some(deadline_ms);
        handle.inner.workers.insert(live);
        handle.inner.workers.insert(worker(
            "wrk-plain",
            "ses-plain",
            "ses-parent",
            WorkerStatus::Done,
        ));

        let listed = WorkerList
            .run(&json!({}), &ctx(&handle, Some("ses-parent")))
            .unwrap();
        assert!(listed.ok, "{}", listed.content);
        assert!(
            listed.content.contains("deadline in 2m"),
            "what remains of the deadline is on the board line: {}",
            listed.content
        );

        let shown = WorkerInspect
            .run(
                &json!({"worker": "wrk-live"}),
                &ctx(&handle, Some("ses-parent")),
            )
            .unwrap();
        assert!(shown.ok, "{}", shown.content);
        assert!(
            shown.content.contains("deadline in 2m")
                && shown
                    .content
                    .contains(&format!("deadline_ms: {deadline_ms}")),
            "the status names the deadline and what is left of it: {}",
            shown.content
        );

        // A worker spawned without a deadline — every legacy record — says nothing about one.
        let plain = WorkerInspect
            .run(
                &json!({"worker": "wrk-plain"}),
                &ctx(&handle, Some("ses-parent")),
            )
            .unwrap();
        assert!(plain.ok, "{}", plain.content);
        assert!(
            !plain.content.contains("deadline"),
            "no deadline was set, so none is reported: {}",
            plain.content
        );
    }

    #[tokio::test]
    async fn the_status_reports_the_last_tool_a_live_worker_ran() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let handle = runtime(dir.path()).await;
        let live = handle.snapshot().sessions[0].id.clone();
        handle.inner.workers.insert(worker(
            "wrk-live",
            live.as_str(),
            "ses-parent",
            WorkerStatus::Running,
        ));
        let session = handle.inner.session(&live).expect("the live session");
        let call = vikram_contracts::ToolCall::new("fs.read", json!({"path": "spill.md"}));
        let id = call.id.clone();
        session.push_message(
            vikram_contracts::Message {
                role: vikram_contracts::Role::Tool,
                blocks: vec![
                    Block::ToolCall { call },
                    Block::ToolResult {
                        call: id,
                        content: "the spill report".into(),
                        trust: Trust::External,
                        ok: true,
                    },
                ],
            },
            crate::types::now_ms(),
        );

        let shown = WorkerInspect
            .run(
                &json!({"worker": "wrk-live"}),
                &ctx(&handle, Some("ses-parent")),
            )
            .unwrap();
        assert!(shown.ok, "{}", shown.content);
        assert!(
            shown.content.contains("last tool: fs.read"),
            "what it last ran is the cheapest evidence of progress: {}",
            shown.content
        );
    }

    #[tokio::test]
    async fn the_status_of_an_unknown_worker_lists_the_ids_that_exist() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let handle = runtime(dir.path()).await;
        handle.inner.workers.insert(worker(
            "wrk-live",
            "ses-live",
            "ses-parent",
            WorkerStatus::Running,
        ));

        let refused = WorkerInspect
            .run(
                &json!({"worker": "wrk-ghost"}),
                &ctx(&handle, Some("ses-parent")),
            )
            .unwrap();
        assert!(!refused.ok, "{}", refused.content);
        assert!(
            refused.content.contains("no worker named `wrk-ghost`")
                && refused.content.contains("workers here:")
                && refused.content.contains("`wrk-live`"),
            "a wrong id is answered with the ids that work: {}",
            refused.content
        );
    }

    #[tokio::test]
    async fn stopping_a_running_worker_cancels_it_and_names_its_partial_output() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let handle = runtime(dir.path()).await;
        handle.inner.workers.insert(worker(
            "wrk-live",
            "ses-live",
            "ses-parent",
            WorkerStatus::Running,
        ));

        let stopped = WorkerStop
            .run(
                &json!({"worker": "wrk-live", "reason": "looping on the same file"}),
                &ctx(&handle, Some("ses-parent")),
            )
            .unwrap();
        assert!(stopped.ok, "{}", stopped.content);
        assert!(
            stopped.content.contains("stopped")
                && stopped.content.contains("worker.collect")
                && stopped.content.contains("looping on the same file"),
            "{}",
            stopped.content
        );
        assert_eq!(
            handle
                .inner
                .workers
                .by_id(&WorkerId::new("wrk-live"))
                .unwrap()
                .status,
            WorkerStatus::Cancelled,
            "a stopped worker stops claiming it is running"
        );
    }

    #[tokio::test]
    async fn stopping_a_finished_worker_reports_that_it_already_finished() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let handle = runtime(dir.path()).await;
        let mut done = worker("wrk-done", "ses-done", "ses-parent", WorkerStatus::Done);
        done.artifact = Some("art-1".into());
        handle.inner.workers.insert(done);

        let refused = WorkerStop
            .run(
                &json!({"worker": "wrk-done"}),
                &ctx(&handle, Some("ses-parent")),
            )
            .unwrap();
        assert!(!refused.ok, "{}", refused.content);
        assert!(
            refused.content.contains("already finished") && refused.content.contains("art-1"),
            "nothing is cancelled, and the result is still readable: {}",
            refused.content
        );
        assert_eq!(
            handle
                .inner
                .workers
                .by_id(&WorkerId::new("wrk-done"))
                .unwrap()
                .status,
            WorkerStatus::Done,
            "a finished result is never rewritten as cancelled"
        );
    }

    #[tokio::test]
    async fn stopping_an_unknown_worker_lists_the_ids_instead_of_claiming_success() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let handle = runtime(dir.path()).await;
        handle.inner.workers.insert(worker(
            "wrk-live",
            "ses-live",
            "ses-parent",
            WorkerStatus::Running,
        ));

        let refused = WorkerStop
            .run(
                &json!({"worker": "wrk-ghost"}),
                &ctx(&handle, Some("ses-parent")),
            )
            .unwrap();
        assert!(!refused.ok, "a wrong id is never a silent success");
        assert!(
            refused.content.contains("no worker named `wrk-ghost`")
                && refused.content.contains("`wrk-live`"),
            "{}",
            refused.content
        );
        assert_eq!(
            handle
                .inner
                .workers
                .by_id(&WorkerId::new("wrk-live"))
                .unwrap()
                .status,
            WorkerStatus::Running,
            "stopping an unknown id touches nothing"
        );
    }

    #[tokio::test]
    async fn a_missing_worker_argument_is_a_refused_call() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let handle = runtime(dir.path()).await;

        for err in [
            WorkerInspect
                .run(&json!({}), &ctx(&handle, None))
                .unwrap_err(),
            WorkerStop.run(&json!({}), &ctx(&handle, None)).unwrap_err(),
        ] {
            assert!(matches!(err, VikramError::ToolInput(_)), "{err:?}");
            assert!(err.to_string().contains("worker"), "{err}");
        }
    }

    #[tokio::test]
    async fn another_sessions_worker_is_not_reachable_by_id() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let handle = runtime(dir.path()).await;
        handle.inner.workers.insert(worker(
            "wrk-live",
            "ses-live",
            "ses-parent",
            WorkerStatus::Running,
        ));
        let foreign = ctx(&handle, Some("ses-intruder"));

        for out in [
            WorkerInspect
                .run(&json!({"worker": "wrk-live"}), &foreign)
                .unwrap(),
            WorkerStop
                .run(&json!({"worker": "wrk-live"}), &foreign)
                .unwrap(),
        ] {
            assert!(!out.ok, "{}", out.content);
            assert!(
                out.content.contains("not on this session's board"),
                "{}",
                out.content
            );
        }
        assert_eq!(
            handle
                .inner
                .workers
                .by_id(&WorkerId::new("wrk-live"))
                .unwrap()
                .status,
            WorkerStatus::Running,
            "a foreign stop touched nothing"
        );

        // The parent and the worker itself are still on the board.
        for session in ["ses-parent", "ses-live"] {
            let out = WorkerInspect
                .run(&json!({"worker": "wrk-live"}), &ctx(&handle, Some(session)))
                .unwrap();
            assert!(out.ok, "{session}: {}", out.content);
        }
    }

    #[test]
    fn the_three_tools_are_registered_with_their_schemas() {
        let registry = ToolRegistry::with_builtins();

        let list = registry
            .get("worker.list")
            .expect("worker.list is registered");
        let spec = list.spec();
        assert_eq!(spec.name, "worker.list");
        assert!(
            spec.schema["required"].is_null(),
            "worker.list takes no required argument: {}",
            spec.schema
        );
        assert_eq!(spec.schema["properties"]["status"]["type"], "string");

        for name in ["worker.status", "worker.stop"] {
            let tool = registry
                .get(name)
                .unwrap_or_else(|| panic!("{name} is registered"));
            let spec = tool.spec();
            assert_eq!(spec.name, name);
            assert_eq!(spec.schema["required"][0], "worker", "{name}");
            assert_eq!(spec.schema["additionalProperties"], false, "{name}");
        }
        assert_eq!(
            registry.get("worker.stop").unwrap().spec().schema["properties"]["reason"]["type"],
            "string"
        );

        let permission = list.permission(&json!({})).unwrap();
        assert_eq!(permission.action, ActionKind::Read);
        assert_eq!(permission.side_effect, SideEffect::None);
        let permission = registry
            .get("worker.stop")
            .unwrap()
            .permission(&json!({"worker": "wrk-live"}))
            .unwrap();
        assert_eq!(permission.action, ActionKind::Delegate);
        assert_eq!(permission.side_effect, SideEffect::LocalMutation);
    }

    #[test]
    fn the_board_reads_and_the_brake_delegates() {
        assert_eq!(gate_of("worker.list").action, ActionKind::Read);
        assert_eq!(gate_of("worker.status").action, ActionKind::Read);
        assert_eq!(
            gate_of("worker.stop").action,
            ActionKind::Delegate,
            "a read-only posture must not be offered a stop"
        );
    }
}
