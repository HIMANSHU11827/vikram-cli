//! Headless chat: one message in, the streamed turn out.
//!
//! Deliberately the same runtime and the same turn loop as the terminal interface, so the headless
//! path cannot silently diverge from the interactive one.

use crate::presence::{self, Presence, SessionChoice};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use vikram_contracts::{ImageSource, Message, PermissionMode, SessionId, TokenMeter};
use vikram_link::local::{Client, SessionBrief};
use vikram_link::wire::{EventKind, WireEvent, WireLevel};
use vikram_runtime::Runtime;
use vikram_runtime::RuntimeHandle;
use vikram_runtime::config::Config;
use vikram_runtime::types::{
    ApprovalPrompt, CompletionEvidence, NoticeLevel, RuntimeEvent, TurnOutcome,
};

/// How a turn ended: the runtime's own [`TurnOutcome`], plus the one case it cannot report — a
/// stream that ended before the turn published an outcome at all. A truncated answer, a refusal
/// and an exhausted worker budget are kept distinct, because a script that cannot tell them from
/// a finished answer will happily consume half a reply.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Reported(TurnOutcome),
    Incomplete,
}

impl Outcome {
    /// The spelling `--json` publishes and a script matches on. The runtime owns the vocabulary;
    /// only `incomplete` is added here.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Reported(outcome) => outcome.as_str(),
            Self::Incomplete => "incomplete",
        }
    }

    /// 0 success, 1 failure, 130 user-cancel — 128 + SIGINT, which is what the shell already
    /// teaches every wrapper script to expect. Anything short of a whole answer is not success.
    pub fn exit_code(self) -> u8 {
        match self {
            Self::Reported(TurnOutcome::Completed) => 0,
            Self::Reported(TurnOutcome::Cancelled) => 130,
            Self::Reported(_) | Self::Incomplete => 1,
        }
    }
}

pub async fn run(
    config: Config,
    message: String,
    fresh: bool,
    session: Option<SessionId>,
    verify_command: Option<String>,
) -> Result<Outcome, String> {
    run_with_images(config, message, fresh, Vec::new(), session, verify_command).await
}

/// The same headless turn, with images read from the local filesystem and attached to it.
pub async fn run_with_images(
    config: Config,
    message: String,
    fresh: bool,
    images: Vec<PathBuf>,
    session: Option<SessionId>,
    verify_command: Option<String>,
) -> Result<Outcome, String> {
    // Read the attachments before the runtime is built: a path that cannot be read is the
    // operator's mistake, and it should cost no session and no turn.
    let sources = images
        .iter()
        .map(|path| load_image(path))
        .collect::<Result<Vec<_>, _>>()?;
    run_prepared(
        config,
        message,
        fresh,
        session,
        sources,
        Sink::Plain,
        &mut String::new(),
        verify_command,
    )
    .await
}

/// One headless turn whose visible reply is returned instead of only printed. Voice needs the
/// text to speak it; a caller with no voice behaves exactly like [`run`].
pub async fn run_capture(
    config: Config,
    message: String,
    fresh: bool,
    session: Option<SessionId>,
) -> Result<String, String> {
    let mut reply = String::new();
    let outcome = run_prepared(
        config,
        message,
        fresh,
        session,
        Vec::new(),
        Sink::Plain,
        &mut reply,
        None,
    )
    .await?;
    if outcome.exit_code() == 1 {
        Err("turn did not complete".into())
    } else {
        Ok(reply)
    }
}

/// The same turn, one JSON object per line on stdout instead of prose.
///
/// Nothing here can fail silently: a run that could not even start still publishes an `error`
/// line and returns [`Outcome::Failed`], so a consumer never has to tell "no output" from
/// "not parsed".
pub async fn run_json(
    config: Config,
    message: String,
    fresh: bool,
    images: Vec<PathBuf>,
    session: Option<SessionId>,
    verify_command: Option<String>,
) -> Outcome {
    let sources = match images
        .iter()
        .map(|path| load_image(path))
        .collect::<Result<Vec<_>, _>>()
    {
        Ok(sources) => sources,
        Err(err) => {
            write_json(&mut std::io::stdout(), &json_error(None, &err, true));
            return Outcome::Reported(TurnOutcome::Failed);
        }
    };
    match run_prepared(
        config,
        message,
        fresh,
        session,
        sources,
        Sink::Json,
        &mut String::new(),
        verify_command,
    )
    .await
    {
        Ok(outcome) => outcome,
        Err(err) => {
            write_json(&mut std::io::stdout(), &json_error(None, &err, true));
            Outcome::Reported(TurnOutcome::Failed)
        }
    }
}

/// Which rendering of the same turn a caller asked for. The turn loop is shared, so a new
/// surface cannot quietly diverge from the one the terminal gets.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Sink {
    Plain,
    Json,
}

/// The headless turn both entry points run, so their behaviour cannot diverge.
#[allow(clippy::too_many_arguments)]
async fn run_prepared(
    config: Config,
    message: String,
    fresh: bool,
    session: Option<SessionId>,
    sources: Vec<ImageSource>,
    sink: Sink,
    capture: &mut String,
    verify_command: Option<String>,
) -> Result<Outcome, String> {
    let started = Instant::now();
    // A live hub on this machine owns the runtime this turn belongs to, so the turn goes there
    // instead of booting a second one.
    if let Some(client) = crate::hub::attach() {
        let title_text = message.clone();
        let full = if sources.is_empty() {
            Message::user(message)
        } else {
            Message::user_with_images(message, sources)
        };
        return run_attached(
            client,
            title_text,
            full,
            fresh,
            session,
            sink,
            capture,
            started,
            verify_command,
        )
        .await;
    }
    let runtime = Runtime::start(config)
        .await
        .map_err(|err| format!("could not start runtime: {err}"))?;
    let handle = runtime.handle();
    // One-shots never resolve presence: `presence` stays `None` here on purpose, so a headless
    // turn lands in the most-recent-or-fresh session exactly as before (docs/always-on.md §4.1).
    let session = open_session(&handle, &message, fresh, session, None)?;
    apply_verify_command(&handle, &session, &verify_command)?;
    let mut events = handle.events();
    // Read once, before the turn, and only when a surface needs it: the model does not change
    // inside one turn, and a snapshot clones the transcript.
    let model = (sink == Sink::Json)
        .then(|| handle.snapshot().metrics.model.clone())
        .flatten();
    let mut surface: Box<dyn TurnSurface> = match sink {
        Sink::Plain => Box::new(PlainSurface::stdio()),
        Sink::Json => Box::new(JsonSurface::stdout(session.as_str(), model)),
    };

    if sources.is_empty() {
        handle
            .submit(&session, message)
            .map_err(|err| err.to_string())?;
    } else {
        handle
            .submit_message(&session, Message::user_with_images(message, sources))
            .map_err(|err| err.to_string())?;
    }
    let outcome =
        stream_turn_with(&handle, &session, &mut events, surface.as_mut(), capture).await?;
    // The runtime recorded what this turn's edits and checks amounted to before it published the
    // terminal event. A headless caller gets that verdict, not only the prose.
    let evidence = vikram_runtime::turn::last_completion_evidence(&session);

    let usage = handle
        .snapshot()
        .sessions
        .iter()
        .find(|snapshot| snapshot.id == session)
        .map(|snapshot| snapshot.tokens.clone());
    if sink == Sink::Json {
        let line = json_result(
            session.as_str(),
            outcome,
            capture,
            usage.as_ref(),
            started.elapsed().as_millis() as u64,
            evidence,
        );
        write_json(&mut std::io::stdout(), &line);
    } else {
        eprintln!(
            "{}",
            turn_receipt(outcome, started.elapsed(), Some(evidence), usage.as_ref())
        );
    }

    settle_learning(&handle).await;
    Ok(outcome)
}

/// The hub's session rule, mirroring [`open_session`]'s usual path: an explicit id is the
/// caller's choice (the hub validates it at submit, and opens a durable row it has not loaded),
/// otherwise the most recently updated session the hub lists.
fn hub_choice(sessions: &[SessionBrief], explicit: Option<SessionId>) -> Result<SessionId, String> {
    if let Some(id) = explicit {
        return Ok(id);
    }
    sessions
        .iter()
        .max_by_key(|brief| brief.updated_ms)
        .map(|brief| brief.id.clone())
        .ok_or_else(|| "no session available; pass --fresh to start one".to_owned())
}

/// One blocking hub request on a worker thread: the client is synchronous, and a turn here must
/// not park the async runtime it is being streamed from.
pub(crate) async fn hub_call<T, F>(client: Client, call: F) -> Result<T, String>
where
    T: Send + 'static,
    F: FnOnce(Client) -> Result<T, String> + Send + 'static,
{
    tokio::task::spawn_blocking(move || call(client))
        .await
        .map_err(|err| format!("the hub request did not finish: {err}"))?
}

/// Open the session an attached turn runs in, with [`open_session`]'s precedence: an explicit
/// id, then the presence session, then fresh-or-most-recent. The hub validates an id at submit
/// and opens a durable row it has not loaded, so neither needs a list round-trip first.
async fn open_hub_session(
    client: &Client,
    title: Option<&str>,
    explicit: Option<SessionId>,
    presence: Option<SessionId>,
    fresh: bool,
) -> Result<SessionId, String> {
    match presence::choose(explicit, presence) {
        SessionChoice::Explicit(id) | SessionChoice::Presence(id) => Ok(id),
        SessionChoice::Usual if fresh => {
            let title = title.map(str::to_owned);
            hub_call(client.clone(), move |client| {
                client.create_session(title.as_deref())
            })
            .await
        }
        SessionChoice::Usual => {
            let sessions = hub_call(client.clone(), |client| client.sessions()).await?;
            hub_choice(&sessions, None)
        }
    }
}

/// The hub's event stream bridged onto an async channel. Subscribe before submitting: deltas
/// published before the stream opens are gone, and the bridge thread owns the read side because
/// the client stream is blocking.
pub(crate) fn hub_event_bridge(
    client: &Client,
) -> Result<tokio::sync::mpsc::Receiver<WireEvent>, String> {
    let (sender, receiver) = tokio::sync::mpsc::channel::<WireEvent>(256);
    let wire_events = client.events()?;
    tokio::task::spawn_blocking(move || {
        while let Ok(event) = wire_events.recv() {
            if sender.blocking_send(event).is_err() {
                break;
            }
        }
    });
    Ok(receiver)
}

/// Declare the session's acceptance check on the hosting runtime, with [`apply_verify_command`]'s
/// semantics: `None` leaves the session's declaration alone, an empty value clears it.
async fn apply_verify_hub(
    client: &Client,
    session: &SessionId,
    command: &Option<String>,
) -> Result<(), String> {
    let Some(command) = command else {
        return Ok(());
    };
    let command = (!command.trim().is_empty()).then(|| command.clone());
    let session = session.clone();
    hub_call(client.clone(), move |client| {
        client.set_verify_command(&session, command.as_deref())
    })
    .await
}

/// One-shot against a hub-owned runtime: pick or open the session there, submit there, and
/// stream the wire events back into the same [`TurnSurface`] the in-process path renders to.
/// Approvals are refused (the surface default) through the hub, so a hazard never waits on a
/// human this surface does not have; the verify evidence is the host's to know, so an attached
/// turn reports the empty counts rather than inventing a verdict.
#[allow(clippy::too_many_arguments)]
async fn run_attached(
    client: Client,
    title_text: String,
    message: Message,
    fresh: bool,
    session: Option<SessionId>,
    sink: Sink,
    capture: &mut String,
    started: Instant,
    verify_command: Option<String>,
) -> Result<Outcome, String> {
    let session = open_hub_session(
        &client,
        Some(&session_title(&title_text)),
        session,
        None,
        fresh,
    )
    .await?;
    apply_verify_hub(&client, &session, &verify_command).await?;
    let mut events = hub_event_bridge(&client)?;
    let mut surface: Box<dyn TurnSurface> = match sink {
        Sink::Plain => Box::new(PlainSurface::stdio()),
        Sink::Json => Box::new(JsonSurface::stdout(session.as_str(), None)),
    };
    let target = session.clone();
    hub_call(client.clone(), move |client| {
        client.submit_message(&target, &message)
    })
    .await?;
    let outcome = stream_turn_hub(client, &session, &mut events, surface.as_mut(), capture).await?;
    let evidence = CompletionEvidence::default();
    if sink == Sink::Json {
        let line = json_result(
            session.as_str(),
            outcome,
            capture,
            None,
            started.elapsed().as_millis() as u64,
            evidence,
        );
        write_json(&mut std::io::stdout(), &line);
    } else {
        eprintln!(
            "{}",
            turn_receipt(outcome, started.elapsed(), Some(evidence), None)
        );
    }
    Ok(outcome)
}

/// Silence longer than this while a turn runs is worth a line on a human surface, so a slow
/// first token does not read as a hang. A timeout is not an error: the wait simply resumes.
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(10);

/// Stream one hub turn into a surface, with the same terminal discipline as [`stream_turn_with`]:
/// a reset clears the capture, a refusal answers the approval, and an error beside a completed
/// outcome still reads as failure.
pub(crate) async fn stream_turn_hub(
    client: Client,
    session: &SessionId,
    events: &mut tokio::sync::mpsc::Receiver<WireEvent>,
    surface: &mut dyn TurnSurface,
    capture: &mut String,
) -> Result<Outcome, String> {
    let mut saw_error = false;
    let mut printed = false;
    let mut terminal = None;
    surface.started(session, "hub");
    let mut last_activity = Instant::now();
    loop {
        let wire = match tokio::time::timeout(HEARTBEAT_INTERVAL, events.recv()).await {
            Ok(Some(wire)) => wire,
            Ok(None) => break,
            Err(_) => {
                surface.heartbeat(last_activity.elapsed());
                continue;
            }
        };
        last_activity = Instant::now();
        match wire.event {
            EventKind::StreamDelta {
                session: sid, text, ..
            } if sid == *session => {
                surface.delta(&text);
                capture.push_str(&text);
                printed = true;
            }
            EventKind::StreamThinkingDelta {
                session: sid, text, ..
            } if sid == *session => {
                surface.thinking_delta(&text);
            }
            EventKind::StreamReset { session: sid, .. } if sid == *session => {
                surface.reset();
                capture.clear();
            }
            EventKind::ToolStarted {
                session: sid,
                call,
                name,
                summary,
                resource,
                cwd,
                ..
            } if sid == *session => {
                surface.tool_started(call.as_str(), &name, &summary, &resource, &cwd);
            }
            EventKind::ToolFinished {
                session: sid,
                call,
                name,
                ok,
                summary,
                duration_ms,
                ..
            } if sid == *session => {
                surface.tool_finished(call.as_str(), &name, ok, &summary, duration_ms);
            }
            EventKind::ApprovalRequested(row) if row.session == *session => {
                let prompt = ApprovalPrompt {
                    approval: row.approval.clone(),
                    session: row.session.clone(),
                    verb: row.verb,
                    resource: row.resource,
                    reason: row.reason,
                    amendment: row.amendment,
                    preview: None,
                };
                let (allow, persist) = surface.approval_answer(&prompt);
                let approval = prompt.approval.clone();
                if let Err(err) = hub_call(client.clone(), move |client| {
                    client.answer_approval(&approval, allow, persist)
                })
                .await
                {
                    eprintln!("{}", approval_answer_failure_line(&err));
                }
            }
            EventKind::Error { text } => {
                surface.error(&text);
                saw_error = true;
            }
            EventKind::Notice { level, text } => {
                let level = match level {
                    WireLevel::Info => NoticeLevel::Info,
                    WireLevel::Warn => NoticeLevel::Warn,
                    WireLevel::Error => NoticeLevel::Error,
                };
                surface.notice(level, &text);
            }
            EventKind::PlanUpdated { session: sid, plan } if sid == *session => {
                if let Some(step) = plan.current() {
                    surface.plan(plan.done(), plan.steps.len(), step);
                }
            }
            EventKind::TurnFinished {
                session: sid,
                outcome,
                ..
            } if sid == *session => {
                terminal = Some(outcome);
                break;
            }
            EventKind::Lagged { missed } => {
                surface.notice(
                    NoticeLevel::Warn,
                    &format!("fell behind the event stream: {missed} event(s) skipped"),
                );
            }
            _ => {}
        }
    }
    surface.finished(printed);
    Ok(match terminal {
        Some(TurnOutcome::Completed) if saw_error => Outcome::Reported(TurnOutcome::Failed),
        Some(outcome) => Outcome::Reported(outcome),
        None if saw_error => Outcome::Reported(TurnOutcome::Failed),
        None => Outcome::Incomplete,
    })
}

/// The most one attachment may weigh. The encoded image is carried in the message, so it is paid
/// for on every later request of the conversation: an unbounded file is a bill nobody agreed to.
const MAX_IMAGE_BYTES: u64 = 10 * 1024 * 1024;

/// A file the operator named, as the message block the provider receives. Every failure names the
/// file, because "could not read" is useless when several were attached at once.
fn load_image(path: &Path) -> Result<ImageSource, String> {
    let size = std::fs::metadata(path)
        .map_err(|err| format!("image {}: {err}", path.display()))?
        .len();
    if size > MAX_IMAGE_BYTES {
        return Err(format!(
            "image {}: {size} bytes is over the {MAX_IMAGE_BYTES} byte limit",
            path.display()
        ));
    }
    let bytes = std::fs::read(path).map_err(|err| format!("image {}: {err}", path.display()))?;
    Ok(ImageSource::data(media_type(&bytes), base64(&bytes)))
}

/// The media type of an image, from its magic bytes. Bytes nothing recognises are labelled
/// `application/octet-stream` rather than guessed from the extension: the label is what the
/// provider is told the payload is.
fn media_type(bytes: &[u8]) -> &'static str {
    const PNG: &[u8] = &[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
    if bytes.starts_with(PNG) {
        return "image/png";
    }
    if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        return "image/jpeg";
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return "image/gif";
    }
    if bytes.len() >= 12 && bytes.starts_with(b"RIFF") && &bytes[8..12] == b"WEBP" {
        return "image/webp";
    }
    "application/octet-stream"
}

/// Standard padded base64 (RFC 4648) of raw bytes. Written here rather than pulled in: the CLI has
/// no encoding dependency and this is the whole of what an inline image needs.
fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b1 = u32::from(chunk[0]);
        let b2 = chunk.get(1).copied().map_or(0, u32::from);
        let b3 = chunk.get(2).copied().map_or(0, u32::from);
        let triple = (b1 << 16) | (b2 << 8) | b3;
        let digit = |shift: u32| ALPHABET[(triple >> shift) as usize & 0x3f] as char;
        out.push(digit(18));
        out.push(digit(12));
        out.push(if chunk.len() > 1 { digit(6) } else { '=' });
        out.push(if chunk.len() > 2 { digit(0) } else { '=' });
    }
    out
}

/// Multi-turn chat on one session: read a line, stream the turn, read the next.
///
/// This is the interactive counterpart to [`run`]; it uses the same runtime and the same turn loop,
/// so the two paths cannot diverge. Blank lines are ignored and never become turns.
pub async fn run_interactive(
    mut config: Config,
    first: Option<String>,
    fresh: bool,
    session: Option<SessionId>,
    verify_command: Option<String>,
) -> Result<(), String> {
    use tokio::io::{AsyncBufReadExt, BufReader};

    // A human is watching this surface and can see the unverified-edit warning, so it may accept
    // an answer the headless path refuses. Strict completion stays on for every non-interactive
    // entry point, which is where no one is present to judge the change.
    config.context.strict_completion = false;

    // Resolved before the config moves into the runtime: presence routing is an interactive
    // surface behaviour, so `--fresh` and an explicit `--session` never consult it
    // (docs/always-on.md §4.1 — one-shots stay one-shots either way).
    let presence = if config.presence.enabled && !fresh && session.is_none() {
        let model = (!config.model.trim().is_empty()).then(|| config.model.clone());
        Presence::open(config.workspace_root(), model)
    } else {
        None
    };
    // Attached, this prompt drives the hub's runtime: same session rules, same streaming, and
    // no second runtime beside the hosting surface's.
    if let Some(client) = crate::hub::attach() {
        return run_interactive_attached(
            client,
            first,
            fresh,
            session,
            presence.as_ref(),
            verify_command,
        )
        .await;
    }
    let runtime = Runtime::start(config)
        .await
        .map_err(|err| format!("could not start runtime: {err}"))?;
    let handle = runtime.handle();
    let title = first.as_deref().unwrap_or("Interactive");
    let mut session = open_session(&handle, title, fresh, session, presence.as_ref())?;
    apply_verify_command(&handle, &session, &verify_command)?;
    let mut events = handle.events();
    let mut surface = PlainSurface::stdio();

    eprintln!("[vikram] interactive session {session}; /help for commands, /exit to leave");

    if let Some(message) = first {
        let turn_started = Instant::now();
        handle
            .submit(&session, message)
            .map_err(|err| err.to_string())?;
        let outcome = stream_turn_with(
            &handle,
            &session,
            &mut events,
            &mut surface,
            &mut String::new(),
        )
        .await?;
        eprintln!(
            "{}",
            turn_receipt(
                outcome,
                turn_started.elapsed(),
                Some(vikram_runtime::turn::last_completion_evidence(&session)),
                None,
            )
        );
    }

    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    loop {
        print!("vikram> ");
        let _ = std::io::stdout().flush();
        let Some(line) = lines
            .next_line()
            .await
            .map_err(|err| format!("stdin: {err}"))?
        else {
            println!();
            break;
        };
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        match parse_slash(line) {
            Some(Slash::Exit) => break,
            Some(Slash::Help) => {
                eprintln!(
                    "/new            start a fresh session\n\
                     /session <id>   continue an existing session\n\
                     /permissions <name>  change the approval posture\n\
                     /feedback <text>  annotate the last turn's recorded experience\n\
                     /exit           leave (same as Ctrl+D)"
                );
            }
            Some(Slash::New) => {
                session = handle.create_session(None).map_err(|err| err.to_string())?;
                // The flag named a check for this chat, not only its first session: `/new`
                // opens a session of the same conversation, so it inherits the declaration.
                apply_verify_command(&handle, &session, &verify_command)?;
                eprintln!("[vikram] new session {session}");
            }
            Some(Slash::Switch(id)) => {
                let id = SessionId::new(id);
                if handle.snapshot().sessions.iter().any(|s| s.id == id) {
                    session = id;
                    eprintln!("[vikram] continuing {session}");
                } else {
                    eprintln!("[vikram] no such session: {id}");
                }
            }
            Some(Slash::Mode(name)) => match PermissionMode::parse(&name) {
                Some(mode) => {
                    handle
                        .set_mode(&session, mode)
                        .map_err(|err| err.to_string())?;
                    eprintln!("[vikram] permission method is now {}", mode.label());
                }
                None => eprintln!("[vikram] unknown permission method `{name}`"),
            },
            Some(Slash::Feedback(text)) => match handle.record_feedback(&session, &text) {
                Ok(note) => eprintln!("[vikram] {note}"),
                Err(err) => eprintln!("[vikram] {err}"),
            },
            Some(Slash::Unknown(name)) => eprintln!("[vikram] unknown command `/{name}`"),
            None => {
                let turn_started = Instant::now();
                handle
                    .submit(&session, line.to_owned())
                    .map_err(|err| err.to_string())?;
                let outcome = stream_turn_with(
                    &handle,
                    &session,
                    &mut events,
                    &mut surface,
                    &mut String::new(),
                )
                .await?;
                eprintln!(
                    "{}",
                    turn_receipt(
                        outcome,
                        turn_started.elapsed(),
                        Some(vikram_runtime::turn::last_completion_evidence(&session)),
                        None,
                    )
                );
            }
        }
    }

    settle_learning(&handle).await;
    Ok(())
}

/// The interactive prompt against a hub-owned runtime: session picks, `/new`, `/permissions`,
/// `/feedback`, the verify command and every turn go through the hub. One event bridge serves
/// every turn of the prompt: subscribing per turn would drop whatever was published between.
async fn run_interactive_attached(
    client: Client,
    first: Option<String>,
    fresh: bool,
    session: Option<SessionId>,
    presence: Option<&Presence>,
    verify_command: Option<String>,
) -> Result<(), String> {
    use tokio::io::{AsyncBufReadExt, BufReader};

    let resolved = presence.and_then(|presence| presence.session());
    let mut session = open_hub_session(
        &client,
        Some(first.as_deref().unwrap_or("Interactive")),
        session,
        resolved,
        fresh,
    )
    .await?;
    apply_verify_hub(&client, &session, &verify_command).await?;
    let mut events = hub_event_bridge(&client)?;
    let mut surface = PlainSurface::stdio();

    eprintln!(
        "[vikram] interactive session {session} on the hub runtime; /help for commands, /exit to leave"
    );

    if let Some(message) = first {
        let turn_started = Instant::now();
        let target = session.clone();
        hub_call(client.clone(), move |client| {
            client.submit(&target, &message)
        })
        .await?;
        let outcome = stream_turn_hub(
            client.clone(),
            &session,
            &mut events,
            &mut surface,
            &mut String::new(),
        )
        .await?;
        eprintln!(
            "{}",
            turn_receipt(outcome, turn_started.elapsed(), None, None)
        );
    }

    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    loop {
        print!("vikram> ");
        let _ = std::io::stdout().flush();
        let Some(line) = lines
            .next_line()
            .await
            .map_err(|err| format!("stdin: {err}"))?
        else {
            println!();
            break;
        };
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        match parse_slash(line) {
            Some(Slash::Exit) => break,
            Some(Slash::Help) => {
                eprintln!(
                    "/new            start a fresh session\n\
                     /session <id>   continue an existing session\n\
                     /permissions <name>  change the approval posture\n\
                     /feedback <text>  annotate the last turn's recorded experience\n\
                     /exit           leave (same as Ctrl+D)"
                );
            }
            Some(Slash::New) => {
                session = hub_call(client.clone(), |client| client.create_session(None)).await?;
                // The flag named a check for this chat, not only its first session: `/new`
                // opens a session of the same conversation, so it inherits the declaration.
                apply_verify_hub(&client, &session, &verify_command).await?;
                eprintln!("[vikram] new session {session}");
            }
            Some(Slash::Switch(id)) => {
                let id = SessionId::new(id);
                let known = hub_call(client.clone(), |client| client.sessions()).await?;
                if known.iter().any(|brief| brief.id == id) {
                    session = id;
                    eprintln!("[vikram] continuing {session}");
                } else {
                    eprintln!("[vikram] no such session: {id}");
                }
            }
            Some(Slash::Mode(name)) => match PermissionMode::parse(&name) {
                Some(mode) => {
                    let target = session.clone();
                    let spelling = mode.as_str().to_owned();
                    match hub_call(client.clone(), move |client| {
                        client.set_mode(&target, &spelling)
                    })
                    .await
                    {
                        Ok(()) => {
                            eprintln!("[vikram] permission method is now {}", mode.label());
                        }
                        Err(err) => eprintln!("[vikram] {err}"),
                    }
                }
                None => eprintln!("[vikram] unknown permission method `{name}`"),
            },
            Some(Slash::Feedback(text)) => {
                let target = session.clone();
                match hub_call(client.clone(), move |client| {
                    client.record_feedback(&target, &text)
                })
                .await
                {
                    Ok(note) => eprintln!("[vikram] {note}"),
                    Err(err) => eprintln!("[vikram] {err}"),
                }
            }
            Some(Slash::Unknown(name)) => eprintln!("[vikram] unknown command `/{name}`"),
            None => {
                let turn_started = Instant::now();
                let target = session.clone();
                let text = line.to_owned();
                hub_call(client.clone(), move |client| client.submit(&target, &text)).await?;
                let outcome = stream_turn_hub(
                    client.clone(),
                    &session,
                    &mut events,
                    &mut surface,
                    &mut String::new(),
                )
                .await?;
                eprintln!(
                    "{}",
                    turn_receipt(outcome, turn_started.elapsed(), None, None)
                );
            }
        }
    }
    Ok(())
}

/// Declare the session's acceptance check when the caller named one. The flag is the only way a
/// headless turn sets it, so `None` leaves whatever the session already carries alone — a
/// continued session keeps its declaration — while an empty value clears it.
fn apply_verify_command(
    handle: &RuntimeHandle,
    session: &SessionId,
    command: &Option<String>,
) -> Result<(), String> {
    let Some(command) = command else {
        return Ok(());
    };
    let command = (!command.trim().is_empty()).then(|| command.clone());
    handle
        .set_verify_command(session, command)
        .map_err(|err| err.to_string())
}

/// The one place the headless paths choose a session, so `--fresh` means the same thing in both.
/// `presence` is the resolver an interactive surface built — `None` for one-shots and whenever
/// `presence.enabled` is false, which is what keeps one-shots one-shots (docs/always-on.md §4.1).
fn open_session(
    handle: &RuntimeHandle,
    message: &str,
    fresh: bool,
    explicit: Option<SessionId>,
    presence: Option<&Presence>,
) -> Result<SessionId, String> {
    let snapshot = handle.snapshot();
    if let vikram_runtime::types::RuntimeStatus::Error(reason) = &snapshot.status {
        return Err(format!(
            "{reason}; run `vikram config set model <id>` and export the key"
        ));
    }
    // Resolved after the status check: a runtime that cannot start should not leave a freshly
    // created presence row behind as the only trace of the attempt.
    let resolved = presence.and_then(|presence| presence.session());
    let usual = || {
        if fresh {
            handle
                .create_session(Some(session_title(message)))
                .map_err(|err| err.to_string())
        } else {
            snapshot
                .sessions
                .iter()
                .max_by_key(|s| s.updated_ms)
                .map(|s| s.id.clone())
                .ok_or_else(|| "no session available; pass --fresh to start one".to_owned())
        }
    };
    match presence::choose(explicit, resolved) {
        // An operator-named session is the choice itself: a missing one is an error, not a
        // silent step into some other conversation.
        SessionChoice::Explicit(id) => handle.open_session(&id).map_err(|err| err.to_string()),
        // The presence binding can outlive its runtime entry (or fail to open): either way the
        // prompt falls back to the usual rule rather than refusing to start.
        SessionChoice::Presence(id) => match handle.open_session(&id) {
            Ok(id) => Ok(id),
            Err(_) => usual(),
        },
        SessionChoice::Usual => usual(),
    }
}

/// One surface's view of a turn. Every rendering the CLI has — prose on a terminal, NDJSON for a
/// script, ACP notifications for an editor — is this trait, so the loop that watches the runtime
/// exists once and cannot drift between them.
pub trait TurnSurface {
    /// The turn is starting, in the posture that will actually be used.
    fn started(&mut self, session: &SessionId, mode: &str);
    /// A pipe has no human at it; say what the headless posture means before the first event.
    fn headless_notice(&mut self, text: &str);
    fn delta(&mut self, text: &str);
    /// A fragment of the model's thinking, streamed before the answer. A surface with no
    /// thinking view drops it rather than inventing a channel for it.
    fn thinking_delta(&mut self, _text: &str) {}
    /// Still no event from the runtime for `elapsed`. Human surfaces say so; machine surfaces
    /// stay silent, so their output is only the turn itself.
    fn heartbeat(&mut self, _elapsed: Duration) {}
    /// The streamed answer was withdrawn (a stop gate, a size retry, a failed verify). A live
    /// view drops it; a surface that cannot erase what it wrote says so instead.
    fn reset(&mut self) {}
    fn tool_started(&mut self, call: &str, name: &str, summary: &str, resource: &str, cwd: &str);
    fn tool_finished(&mut self, call: &str, name: &str, ok: bool, summary: &str, duration_ms: u64);
    fn notice(&mut self, level: NoticeLevel, text: &str);
    fn plan(&mut self, done: usize, total: usize, step: &str);
    /// Whether this surface can put an approval question in front of a person.
    /// A surface that can keeps the prompting posture instead of taking the
    /// headless downgrade; everyone else answers through [`Self::approval_answer`]'s
    /// default, which is always no.
    fn can_answer_approvals(&self) -> bool {
        false
    }
    fn approval_refused(&mut self, prompt: &ApprovalPrompt);
    /// Ask the surface whether this approval may run, returning
    /// `(allow, persist)` for [`RuntimeHandle::answer_approval`]. The default
    /// refuses: a surface with no one to ask must never silently allow.
    fn approval_answer(&mut self, prompt: &ApprovalPrompt) -> (bool, bool) {
        self.approval_refused(prompt);
        (false, false)
    }
    fn error(&mut self, text: &str);
    /// The turn is over; `printed` says whether any text was written.
    fn finished(&mut self, printed: bool);
}

/// The terminal rendering. Byte-for-byte what `vikram chat` has always written: text on stdout,
/// every diagnostic on stderr.
struct PlainSurface {
    out: Box<dyn Write>,
    err: Box<dyn Write>,
    /// A thinking fragment is mid-line on stderr, so its continuation takes no new prefix.
    thinking_open: bool,
}

impl PlainSurface {
    fn stdio() -> Self {
        Self {
            out: Box::new(std::io::stdout()),
            err: Box::new(std::io::stderr()),
            thinking_open: false,
        }
    }

    #[cfg(test)]
    fn new(out: Box<dyn Write>, err: Box<dyn Write>) -> Self {
        Self {
            out,
            err,
            thinking_open: false,
        }
    }
}

impl TurnSurface for PlainSurface {
    fn started(&mut self, _session: &SessionId, _mode: &str) {
        self.thinking_open = false;
        let _ = writeln!(self.err, "[vikram] thinking…");
    }

    fn headless_notice(&mut self, text: &str) {
        self.thinking_open = false;
        let _ = writeln!(self.err, "[vikram] {text}");
    }

    fn delta(&mut self, text: &str) {
        let _ = write!(self.out, "{text}");
        let _ = self.out.flush();
    }

    fn thinking_delta(&mut self, text: &str) {
        for part in text.split_inclusive('\n') {
            if !self.thinking_open {
                let _ = write!(self.err, "· ");
            }
            let _ = write!(self.err, "{part}");
            self.thinking_open = !part.ends_with('\n');
        }
        let _ = self.err.flush();
    }

    fn heartbeat(&mut self, elapsed: Duration) {
        self.thinking_open = false;
        let _ = writeln!(
            self.err,
            "[vikram] still waiting… ({})",
            format_duration(elapsed)
        );
    }

    fn reset(&mut self) {
        self.thinking_open = false;
        let _ = writeln!(
            self.err,
            "[vikram] the answer was withdrawn and is being rewritten"
        );
    }

    fn tool_started(
        &mut self,
        _call: &str,
        name: &str,
        summary: &str,
        _resource: &str,
        _cwd: &str,
    ) {
        self.thinking_open = false;
        let _ = writeln!(self.err, "\n[tool] {name} · {summary}");
    }

    fn tool_finished(
        &mut self,
        _call: &str,
        name: &str,
        ok: bool,
        summary: &str,
        duration_ms: u64,
    ) {
        self.thinking_open = false;
        let _ = writeln!(
            self.err,
            "[tool {}] {name} · {summary} ({})",
            if ok { "ok" } else { "failed" },
            format_duration(Duration::from_millis(duration_ms))
        );
    }

    fn notice(&mut self, _level: NoticeLevel, text: &str) {
        self.thinking_open = false;
        let _ = writeln!(self.err, "[notice] {text}");
    }

    fn plan(&mut self, done: usize, total: usize, step: &str) {
        self.thinking_open = false;
        let _ = writeln!(self.err, "plan: {done}/{total} {step}");
    }

    fn approval_refused(&mut self, prompt: &ApprovalPrompt) {
        self.thinking_open = false;
        for line in refusal_lines(prompt) {
            let _ = writeln!(self.err, "{line}");
        }
    }

    fn error(&mut self, text: &str) {
        self.thinking_open = false;
        let _ = writeln!(self.err, "\nvikram: {text}");
    }

    fn finished(&mut self, printed: bool) {
        if printed {
            let _ = writeln!(self.out);
        }
    }
}

/// The machine rendering: one JSON object per line on stdout, and nothing else on stdout. The
/// vocabulary is fixed so a consumer can match on `type` alone.
struct JsonSurface {
    out: Box<dyn Write>,
    session: String,
    model: Option<String>,
}

impl JsonSurface {
    fn stdout(session: &str, model: Option<String>) -> Self {
        Self {
            out: Box::new(std::io::stdout()),
            session: session.to_owned(),
            model,
        }
    }
}

impl TurnSurface for JsonSurface {
    fn started(&mut self, session: &SessionId, mode: &str) {
        self.session = session.as_str().to_owned();
        let line = json_started(&self.session, mode, self.model.as_deref());
        write_json(&mut self.out, &line);
    }

    fn headless_notice(&mut self, text: &str) {
        let line = json_notice(&self.session, NoticeLevel::Info, text);
        write_json(&mut self.out, &line);
    }

    fn delta(&mut self, text: &str) {
        let line = json_delta(&self.session, text);
        write_json(&mut self.out, &line);
    }

    fn tool_started(&mut self, call: &str, name: &str, summary: &str, resource: &str, cwd: &str) {
        let line = json_tool_started(&self.session, call, name, summary, resource, cwd);
        write_json(&mut self.out, &line);
    }

    fn tool_finished(&mut self, call: &str, name: &str, ok: bool, summary: &str, duration_ms: u64) {
        let line = json_tool_finished(&self.session, call, name, ok, summary, duration_ms);
        write_json(&mut self.out, &line);
    }

    fn notice(&mut self, level: NoticeLevel, text: &str) {
        let line = json_notice(&self.session, level, text);
        write_json(&mut self.out, &line);
    }

    fn plan(&mut self, done: usize, total: usize, step: &str) {
        let line = json_plan(&self.session, done, total, step);
        write_json(&mut self.out, &line);
    }

    fn approval_refused(&mut self, prompt: &ApprovalPrompt) {
        let line = json_approval(&self.session, prompt);
        write_json(&mut self.out, &line);
    }

    fn error(&mut self, text: &str) {
        let line = json_error(Some(&self.session), text, false);
        write_json(&mut self.out, &line);
    }

    fn finished(&mut self, _printed: bool) {}
}

/// Stream one turn into a surface. The visible reply is also collected into `capture`: voice needs
/// the text to speak, and reading it back off the terminal would pay for a second, lossy parse of
/// what was already in hand.
async fn stream_turn_with(
    handle: &RuntimeHandle,
    session: &SessionId,
    events: &mut tokio::sync::broadcast::Receiver<RuntimeEvent>,
    surface: &mut dyn TurnSurface,
    capture: &mut String,
) -> Result<Outcome, String> {
    let mut saw_error = false;
    let mut printed = false;
    let mut terminal = None;
    // A pipe has no human at it. Every method that can still put a question in front of a person —
    // `ask`, `accept edit` (the default) and `auto` — would block a headless run forever on the first
    // hazard, so a headless run takes the refusing method unless the operator chose one that
    // cannot ask (`bypass`, `allow list`, `plan`, `unattended`) — or the surface can answer the
    // question itself, as an ACP host does through `session/request_permission`. Commands whose
    // effect stays inside the workspace still run; only prompts, denylisted commands and network
    // writes are refused. The interactive prompt has the same constraint: its answers are not
    // wired to approvals.
    if !surface.can_answer_approvals()
        && matches!(
            handle.mode(),
            PermissionMode::Ask
                | PermissionMode::AcceptEdits
                | PermissionMode::Auto
                | PermissionMode::AutoSafe
        )
    {
        handle
            .set_mode_ephemeral(session, PermissionMode::Unattended)
            .map_err(|err| err.to_string())?;
        surface.headless_notice(
            "headless: running unattended; workspace commands run, prompts and network writes are \
             refused",
        );
    }
    // Announced after the posture is settled, so the mode a consumer reads is the one that ran.
    surface.started(session, handle.mode().as_str());
    let mut last_activity = Instant::now();

    loop {
        let received = match tokio::time::timeout(HEARTBEAT_INTERVAL, events.recv()).await {
            Ok(received) => received,
            Err(_) => {
                surface.heartbeat(last_activity.elapsed());
                continue;
            }
        };
        if received.is_ok() {
            last_activity = Instant::now();
        }
        match received {
            Ok(RuntimeEvent::StreamDelta {
                session: sid, text, ..
            }) if sid == *session => {
                surface.delta(&text);
                capture.push_str(&text);
                printed = true;
            }
            Ok(RuntimeEvent::StreamThinkingDelta {
                session: sid, text, ..
            }) if sid == *session => {
                surface.thinking_delta(&text);
            }
            Ok(RuntimeEvent::StreamReset { session: sid, .. }) if sid == *session => {
                surface.reset();
                capture.clear();
            }
            Ok(RuntimeEvent::ToolStarted {
                session: sid,
                call,
                name,
                summary,
                resource,
                cwd,
                ..
            }) if sid == *session => {
                surface.tool_started(call.as_str(), &name, &summary, &resource, &cwd);
            }
            Ok(RuntimeEvent::ToolFinished {
                session: sid,
                call,
                name,
                ok,
                summary,
                duration_ms,
                ..
            }) if sid == *session => {
                surface.tool_finished(call.as_str(), &name, ok, &summary, duration_ms);
            }
            Ok(RuntimeEvent::ApprovalRequested(prompt)) if prompt.session == *session => {
                // The surface decides: headless surfaces refuse through the
                // default `approval_answer`, while a host that can ask (ACP)
                // answers for real. A late or absent answer is still a no,
                // never a silent yes.
                let (allow, persist) = surface.approval_answer(&prompt);
                if let Err(err) = handle.answer_approval(&prompt.approval, allow, persist) {
                    eprintln!("{}", approval_answer_failure_line(&err));
                }
            }
            Ok(RuntimeEvent::Error { text }) => {
                surface.error(&text);
                saw_error = true;
            }
            Ok(RuntimeEvent::Notice { level, text }) => surface.notice(level, &text),
            // The plan has no pane in a pipe, so it gets one line per write: what the agent says it
            // is doing, where a log read afterwards can follow the shape of the work.
            Ok(RuntimeEvent::PlanUpdated { session: sid, plan }) if sid == *session => {
                if let Some(step) = plan.current() {
                    surface.plan(plan.done(), plan.steps.len(), step);
                }
            }
            Ok(RuntimeEvent::TurnFinished {
                session: sid,
                outcome,
                ..
            }) if sid == *session => {
                terminal = Some(outcome);
                break;
            }
            Ok(RuntimeEvent::Shutdown) => break,
            Ok(_) => {}
            Err(err) => match recv_failure(&err) {
                RecvFailure::Skipped(missed) => {
                    // Said out loud, not swallowed: the footer of a log read afterwards should
                    // explain a gap in the transcript rather than leave it looking like the model
                    // went quiet.
                    surface.notice(
                        NoticeLevel::Warn,
                        &format!("fell behind the event stream: {missed} event(s) skipped"),
                    );
                    continue;
                }
                RecvFailure::Closed => return Err(format!("event stream: {err}")),
            },
        }
    }
    surface.finished(printed);

    // The runtime publishes the outcome with the terminal event; all this adds is the case where
    // no terminal event ever arrived, and the one thing the outcome cannot know: an error the turn
    // reported and then finished through. Either way the answer is not one to hand to a script as
    // success.
    Ok(match terminal {
        Some(TurnOutcome::Completed) if saw_error => Outcome::Reported(TurnOutcome::Failed),
        Some(outcome) => Outcome::Reported(outcome),
        None if saw_error => Outcome::Reported(TurnOutcome::Failed),
        None => Outcome::Incomplete,
    })
}

/// What a failed receive means for the run. The bus is a bounded fan-out, so a reader that is
/// slower than the turn — a pipe into a file, a host that stopped draining — is told it fell behind
/// and keeps reading; the alternative, which this path used to take, is aborting a turn that is
/// still running and discarding everything after the gap.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RecvFailure {
    /// This reader missed events the runtime already published. Carry on from the next one.
    Skipped(u64),
    /// The channel is gone: nothing more will arrive, so waiting is a hang.
    Closed,
}

fn recv_failure(err: &tokio::sync::broadcast::error::RecvError) -> RecvFailure {
    match err {
        tokio::sync::broadcast::error::RecvError::Lagged(missed) => RecvFailure::Skipped(*missed),
        tokio::sync::broadcast::error::RecvError::Closed => RecvFailure::Closed,
    }
}

/// One turn on a runtime the caller already started, for a surface that keeps its own session
/// (the ACP host). The message is submitted here rather than by the caller: a turn that is watched
/// but never submitted waits forever, and that is not a mistake the signature should allow.
/// Nothing is captured: that surface streams instead of collecting. The whole message is
/// submitted, image blocks included, exactly as a headless caller hands one over.
pub async fn drive_turn_message(
    handle: &RuntimeHandle,
    session: &SessionId,
    message: Message,
    events: &mut tokio::sync::broadcast::Receiver<RuntimeEvent>,
    surface: &mut dyn TurnSurface,
) -> Result<Outcome, String> {
    handle
        .submit_message(session, message)
        .map_err(|err| err.to_string())?;
    let mut capture = String::new();
    stream_turn_with(handle, session, events, surface, &mut capture).await
}

fn write_json(out: &mut dyn Write, value: &serde_json::Value) {
    let _ = writeln!(out, "{value}");
    let _ = out.flush();
}

/// `started` — the session a consumer correlates every later line to, and the posture in force.
fn json_started(session: &str, mode: &str, model: Option<&str>) -> serde_json::Value {
    serde_json::json!({
        "type": "started",
        "session": session,
        "mode": mode,
        "model": model,
    })
}

fn json_delta(session: &str, text: &str) -> serde_json::Value {
    serde_json::json!({"type": "delta", "session": session, "text": text})
}

fn json_tool_started(
    session: &str,
    call: &str,
    name: &str,
    summary: &str,
    resource: &str,
    cwd: &str,
) -> serde_json::Value {
    serde_json::json!({
        "type": "tool",
        "session": session,
        "phase": "started",
        "call": call,
        "name": name,
        "summary": summary,
        "resource": resource,
        "cwd": cwd,
    })
}

fn json_tool_finished(
    session: &str,
    call: &str,
    name: &str,
    ok: bool,
    summary: &str,
    duration_ms: u64,
) -> serde_json::Value {
    serde_json::json!({
        "type": "tool",
        "session": session,
        "phase": "finished",
        "call": call,
        "name": name,
        "ok": ok,
        "summary": summary,
        "duration_ms": duration_ms,
    })
}

fn json_notice(session: &str, level: NoticeLevel, text: &str) -> serde_json::Value {
    let level = match level {
        NoticeLevel::Info => "info",
        NoticeLevel::Warn => "warn",
        NoticeLevel::Error => "error",
    };
    serde_json::json!({"type": "notice", "session": session, "level": level, "text": text})
}

fn json_plan(session: &str, done: usize, total: usize, step: &str) -> serde_json::Value {
    serde_json::json!({
        "type": "plan",
        "session": session,
        "done": done,
        "total": total,
        "step": step,
    })
}

fn json_approval(session: &str, prompt: &ApprovalPrompt) -> serde_json::Value {
    serde_json::json!({
        "type": "approval",
        "session": session,
        "verb": prompt.verb,
        "resource": prompt.resource,
        "reason": prompt.reason,
        "decision": "denied",
    })
}

fn json_error(session: Option<&str>, message: &str, fatal: bool) -> serde_json::Value {
    serde_json::json!({
        "type": "error",
        "session": session,
        "message": message,
        "fatal": fatal,
    })
}

/// `result` — the terminal line. `text` is the whole visible reply, so a consumer that only wants
/// the answer can ignore every `delta` and read this one.
fn json_result(
    session: &str,
    outcome: Outcome,
    text: &str,
    usage: Option<&TokenMeter>,
    elapsed_ms: u64,
    evidence: CompletionEvidence,
) -> serde_json::Value {
    let usage = usage.map(|meter| {
        serde_json::json!({
            "input_tokens": meter.reported_in.unwrap_or(meter.estimated_in),
            "output_tokens": meter.reported_out.unwrap_or(meter.estimated_out),
            "reported": meter.reported_in.is_some() || meter.reported_out.is_some(),
            "calls": meter.calls,
        })
    });
    serde_json::json!({
        "type": "result",
        "session": session,
        "outcome": outcome.as_str(),
        "text": text,
        "verified": evidence.verified,
        "edits": evidence.edits,
        "verify_attempts": evidence.verify_attempts,
        "usage": usage,
        "elapsed_ms": elapsed_ms,
    })
}

/// One decimal of seconds, the spelling the tool rows use: `1.2s`, `0.0s`.
fn format_duration(duration: Duration) -> String {
    format!("{:.1}s", duration.as_secs_f64())
}

/// The one-line plain receipt a finished turn leaves on stderr. Evidence and usage are fields
/// only when the caller actually has them: a hub turn does not know the host's counts, and a
/// receipt that printed zeros for them would be inventing a verdict.
fn turn_receipt(
    outcome: Outcome,
    elapsed: Duration,
    evidence: Option<CompletionEvidence>,
    usage: Option<&TokenMeter>,
) -> String {
    let mut line = format!("[vikram] outcome={}", outcome.as_str());
    if let Some(evidence) = evidence {
        line.push_str(&format!(
            " verified={} edits={} verify_attempts={}",
            evidence.verified, evidence.edits, evidence.verify_attempts
        ));
    }
    line.push_str(&format!(" elapsed_ms={}", elapsed.as_millis()));
    if let Some(meter) = usage {
        line.push_str(&format!(
            " input_tokens={} output_tokens={}",
            meter.reported_in.unwrap_or(meter.estimated_in),
            meter.reported_out.unwrap_or(meter.estimated_out)
        ));
    }
    line
}

/// Said out loud when an approval answer could not be delivered: the prompt is still pending
/// somewhere, so the turn waits on it until its own timeout rather than on an answer.
fn approval_answer_failure_line(err: &dyn std::fmt::Display) -> String {
    format!(
        "[vikram] ERROR: approval answer failed ({err}); the turn may stall until the prompt times out"
    )
}

/// The turn is over, but the learning it started may still be running: it spent the tokens the
/// operator configured, so give it a bounded moment to land rather than dropping it on exit.
async fn settle_learning(handle: &RuntimeHandle) {
    if handle.learning_busy() {
        eprintln!("[vikram] finishing what this turn taught…");
        if !handle
            .wait_for_learning(std::time::Duration::from_secs(20))
            .await
        {
            eprintln!("[vikram] learning review did not settle in time");
        }
    }
}

/// A line the interactive prompt treats as an instruction to the CLI rather than to the model.
#[derive(Debug, PartialEq, Eq)]
enum Slash {
    Exit,
    Help,
    New,
    Switch(String),
    Mode(String),
    Feedback(String),
    Unknown(String),
}

fn parse_slash(line: &str) -> Option<Slash> {
    let rest = line.strip_prefix('/')?;
    let mut parts = rest.split_whitespace();
    let name = parts.next().unwrap_or("").to_lowercase();
    let argument = parts.next().unwrap_or("").to_owned();
    Some(match name.as_str() {
        "exit" | "quit" | "q" => Slash::Exit,
        "help" | "?" => Slash::Help,
        "new" => Slash::New,
        "session" if !argument.is_empty() => Slash::Switch(argument),
        "permission" | "permissions" | "mode" if !argument.is_empty() => Slash::Mode(argument),
        // The whole remainder is the feedback text, not one word: `/feedback too verbose here`.
        "feedback" => {
            let text = rest[rest.find(char::is_whitespace).unwrap_or(rest.len())..]
                .trim()
                .to_owned();
            Slash::Feedback(text)
        }
        _ => Slash::Unknown(name),
    })
}

/// Title for a headless session, so the tab bar shows the request instead of a fixed word.
fn session_title(message: &str) -> String {
    const LIMIT: usize = 60;
    let collapsed = message.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        return "Session".into();
    }
    if collapsed.chars().count() <= LIMIT {
        return collapsed;
    }
    let clipped: String = collapsed.chars().take(LIMIT).collect();
    match clipped.rfind(' ') {
        Some(space) if space > LIMIT / 2 => format!("{}…", &clipped[..space]),
        _ => format!("{}…", clipped),
    }
}

/// What a headless run prints when a call asks for permission. The refusal comes first and in the
/// words it always used; what the call would have done follows it, so a log read after the fact
/// says more than the name of a tool that was never allowed to run.
fn refusal_lines(prompt: &ApprovalPrompt) -> Vec<String> {
    let mut lines = vec![format!(
        "\n[denied: nobody to ask] {} {} — {}",
        prompt.verb, prompt.resource, prompt.reason
    )];
    if let Some(preview) = &prompt.preview {
        lines.extend(
            vikram_tui::widgets::preview_text(preview, vikram_tui::widgets::PREVIEW_LINES)
                .into_iter()
                .map(|line| format!("  {line}")),
        );
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::session_title;
    use super::{
        MAX_IMAGE_BYTES, Outcome, PlainSurface, RecvFailure, Slash, TurnSurface,
        approval_answer_failure_line, base64, format_duration, hub_choice, json_approval,
        json_delta, json_error, json_notice, json_plan, json_result, json_started,
        json_tool_finished, json_tool_started, load_image, media_type, parse_slash, recv_failure,
        refusal_lines, turn_receipt,
    };
    use std::time::Duration;
    use vikram_contracts::{ApprovalId, ImageSource, SessionId, TokenMeter};
    use vikram_link::local::SessionBrief;
    use vikram_runtime::types::{
        ApprovalPreview, ApprovalPrompt, CompletionEvidence, NoticeLevel, TurnOutcome,
    };

    fn brief(id: &str, updated_ms: u64) -> SessionBrief {
        SessionBrief {
            id: SessionId::new(id),
            title: id.to_owned(),
            model: None,
            kind: "root".to_owned(),
            entity: None,
            status: "active".to_owned(),
            messages: 0,
            queued: 0,
            updated_ms,
        }
    }

    #[test]
    fn a_hub_turn_continues_the_most_recent_session_and_an_explicit_id_wins() {
        let sessions = vec![brief("ses-old", 10), brief("ses-new", 20)];
        assert_eq!(
            hub_choice(&sessions, None).expect("a session exists"),
            SessionId::new("ses-new")
        );
        let named = SessionId::new("ses-elsewhere");
        assert_eq!(
            hub_choice(&sessions, Some(named.clone())).expect("explicit passes through"),
            named,
            "the hub validates the id at submit, including rows it has not loaded yet"
        );
        let err = hub_choice(&[], None).expect_err("no sessions to choose from");
        assert!(err.contains("--fresh"), "{err}");
    }

    fn approval(preview: Option<ApprovalPreview>) -> ApprovalPrompt {
        ApprovalPrompt {
            approval: ApprovalId::generate(),
            session: SessionId::generate(),
            verb: "shell.run".to_owned(),
            resource: "cargo test".to_owned(),
            reason: "runs a process".to_owned(),
            amendment: None,
            preview,
        }
    }

    #[test]
    fn a_refused_call_prints_what_it_would_have_done() {
        let lines = refusal_lines(&approval(Some(ApprovalPreview::Command {
            program: "cargo".to_owned(),
            args: vec!["test".to_owned()],
            cwd: "/work".to_owned(),
        })));
        assert_eq!(
            lines[0],
            "\n[denied: nobody to ask] shell.run cargo test — runs a process"
        );
        assert_eq!(lines[1], "  $ /work");
        assert_eq!(lines[2], "  cargo test");
    }

    #[test]
    fn a_refusal_without_a_preview_is_the_line_it_always_was() {
        assert_eq!(
            refusal_lines(&approval(None)),
            vec!["\n[denied: nobody to ask] shell.run cargo test — runs a process"]
        );
    }

    #[test]
    fn a_refused_diff_prints_both_sides() {
        let lines = refusal_lines(&approval(Some(ApprovalPreview::Diff {
            path: "src/main.rs".to_owned(),
            before: "let a = 1;\n".to_owned(),
            after: "let a = 2;\n".to_owned(),
        })));
        assert_eq!(lines[1], "  src/main.rs");
        assert_eq!(lines[2], "  -let a = 1;");
        assert_eq!(lines[3], "  +let a = 2;");
    }

    #[test]
    fn base64_is_standard_and_pads_the_tail() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64(b"foobar"), "Zm9vYmFy");
        assert_eq!(base64(&[0x00, 0xff, 0x10]), "AP8Q");
        assert_eq!(base64(&[0xfb, 0xff]), "+/8=");
        assert_eq!(
            base64(b"\x89PNG\r\n\x1a\n"),
            "iVBORw0KGgo=",
            "the bytes of a PNG signature encode to the published value"
        );
    }

    #[test]
    fn an_image_is_labelled_from_its_magic_bytes_not_its_name() {
        assert_eq!(media_type(b"\x89PNG\r\n\x1a\n rest"), "image/png");
        assert_eq!(media_type(&[0xff, 0xd8, 0xff, 0xe0, 0x00]), "image/jpeg");
        assert_eq!(media_type(b"GIF89a rest"), "image/gif");
        assert_eq!(media_type(b"GIF87a rest"), "image/gif");
        assert_eq!(media_type(b"RIFF\x24\x00\x00\x00WEBPVP8 "), "image/webp");
        assert_eq!(
            media_type(b"RIFF\x24\x00\x00\x00WAVEfmt "),
            "application/octet-stream",
            "a RIFF container that is not WebP is not an image"
        );
        assert_eq!(
            media_type(b"RIFF\x24\x00\x00\x00"),
            "application/octet-stream"
        );
        assert_eq!(media_type(b"plain text"), "application/octet-stream");
        assert_eq!(media_type(b""), "application/octet-stream");
    }

    #[test]
    fn a_readable_image_becomes_a_data_source_the_provider_can_decode() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("screenshot.png");
        std::fs::write(&path, b"\x89PNG\r\n\x1a\n").expect("the file is writable");
        assert_eq!(
            load_image(&path).expect("a readable file is accepted"),
            ImageSource::data("image/png", "iVBORw0KGgo=")
        );
    }

    #[test]
    fn an_unusable_image_is_an_error_that_names_the_file() {
        let dir = tempfile::tempdir().expect("temp dir");
        let missing = dir.path().join("not-there.jpg");
        let refusal = load_image(&missing).expect_err("a missing file cannot be attached");
        assert!(refusal.contains("not-there.jpg"), "{refusal}");
        assert!(refusal.contains("image"), "{refusal}");

        let huge = dir.path().join("huge.gif");
        std::fs::write(&huge, vec![0u8; MAX_IMAGE_BYTES as usize + 1])
            .expect("the file is writable");
        let refusal = load_image(&huge).expect_err("an oversized file is refused");
        assert!(refusal.contains("huge.gif"), "{refusal}");
        assert!(refusal.contains("limit"), "{refusal}");
    }

    #[test]
    fn the_prompt_commands_parse_and_plain_text_does_not() {
        assert_eq!(parse_slash("/exit"), Some(Slash::Exit));
        assert_eq!(parse_slash("/quit"), Some(Slash::Exit));
        assert_eq!(parse_slash("/q"), Some(Slash::Exit));
        assert_eq!(parse_slash("/help"), Some(Slash::Help));
        assert_eq!(parse_slash("/new"), Some(Slash::New));
        assert_eq!(
            parse_slash("/session ses-1"),
            Some(Slash::Switch("ses-1".into()))
        );
        assert_eq!(
            parse_slash("/permissions plan"),
            Some(Slash::Mode("plan".into()))
        );
        assert_eq!(
            parse_slash("/permission plan"),
            Some(Slash::Mode("plan".into()))
        );
        // `/mode` is the spelling the help used to advertise and `--mode` still uses; it has to
        // reach the same posture switch rather than answer "unknown command".
        assert_eq!(parse_slash("/mode plan"), Some(Slash::Mode("plan".into())));
        assert_eq!(parse_slash("/mode"), Some(Slash::Unknown("mode".into())));
        assert_eq!(parse_slash("/wat"), Some(Slash::Unknown("wat".into())));
        // `/feedback` keeps the whole remainder — the text is the point, not one word.
        assert_eq!(
            parse_slash("/feedback too terse, missed the edge case"),
            Some(Slash::Feedback("too terse, missed the edge case".into()))
        );
        assert_eq!(
            parse_slash("/feedback"),
            Some(Slash::Feedback(String::new()))
        );
        assert_eq!(parse_slash("explain this repo"), None);
        assert_eq!(parse_slash(""), None);
        assert_eq!(parse_slash("/"), Some(Slash::Unknown(String::new())));
    }

    #[test]
    fn a_headless_turn_is_titled_from_the_request_not_the_word_chat() {
        let title = session_title("Read the file Cargo.toml with the fs.read tool.");
        assert_eq!(title, "Read the file Cargo.toml with the fs.read tool.");
    }

    #[test]
    fn a_long_request_titles_to_one_bounded_line() {
        let title = session_title(
            "Search the whole workspace for every place we estimate tokens and then \
             explain     which of them are only budgeting and which are real billing",
        );
        assert!(title.chars().count() <= 60, "{title}");
        assert!(title.ends_with('…'), "a truncated title says so: {title}");
        assert!(!title.ends_with(' '), "no dangling space: {title}");
    }

    #[test]
    fn an_unusable_request_still_gets_a_session_name() {
        assert_eq!(session_title("   \n  "), "Session");
    }

    /// Backpressure is not failure. A pipe that falls behind the 4096-slot bus has missed events
    /// the runtime already published — the turn is still running, and ending the run here threw
    /// away an answer that was still being written. Only a closed channel means nothing more can
    /// arrive.
    #[test]
    fn a_lagged_event_stream_does_not_end_a_headless_run() {
        let lagged = tokio::sync::broadcast::error::RecvError::Lagged(9);
        assert_eq!(
            recv_failure(&lagged),
            RecvFailure::Skipped(9),
            "skipped events are a reader's problem, not the turn's"
        );
        assert_eq!(
            recv_failure(&tokio::sync::broadcast::error::RecvError::Closed),
            RecvFailure::Closed,
            "a closed bus is the one error the run cannot wait out"
        );
    }

    /// A writer both ends can look at, so a surface's bytes can be asserted without a terminal.
    #[derive(Clone, Default)]
    struct SharedBuf(std::rc::Rc<std::cell::RefCell<Vec<u8>>>);

    impl SharedBuf {
        fn text(&self) -> String {
            String::from_utf8(self.0.borrow().clone()).expect("the surface wrote UTF-8")
        }
    }

    impl std::io::Write for SharedBuf {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.borrow_mut().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn plain() -> (PlainSurface, SharedBuf, SharedBuf) {
        let out = SharedBuf::default();
        let err = SharedBuf::default();
        (
            PlainSurface::new(Box::new(out.clone()), Box::new(err.clone())),
            out,
            err,
        )
    }

    #[test]
    fn the_plain_surface_writes_exactly_what_chat_always_wrote() {
        let (mut surface, out, err) = plain();
        let session = SessionId::new("ses-1");
        surface.headless_notice("headless: running unattended");
        surface.started(&session, "unattended");
        surface.delta("hello");
        surface.delta(" world");
        surface.tool_started("call-1", "fs.read", "read a.rs", "a.rs", "/w");
        surface.tool_finished("call-1", "fs.read", true, "read a.rs", 1200);
        surface.notice(NoticeLevel::Warn, "careful");
        surface.plan(1, 2, "second step");
        surface.error("boom");
        surface.finished(true);

        assert_eq!(out.text(), "hello world\n");
        assert_eq!(
            err.text(),
            "[vikram] headless: running unattended\n\
             [vikram] thinking…\n\
             \n[tool] fs.read · read a.rs\n\
             [tool ok] fs.read · read a.rs (1.2s)\n\
             [notice] careful\n\
             plan: 1/2 second step\n\
             \nvikram: boom\n"
        );
    }

    #[test]
    fn the_plain_surface_adds_no_trailing_newline_when_nothing_was_said() {
        let (mut surface, out, _err) = plain();
        surface.finished(false);
        assert_eq!(out.text(), "");
    }

    #[test]
    fn started_and_a_silent_wait_say_so_on_stderr() {
        let (mut surface, out, err) = plain();
        let session = SessionId::new("ses-1");
        surface.started(&session, "unattended");
        surface.heartbeat(Duration::from_secs(10));
        surface.heartbeat(Duration::from_millis(1500));

        assert_eq!(out.text(), "");
        assert_eq!(
            err.text(),
            "[vikram] thinking…\n\
             [vikram] still waiting… (10.0s)\n\
             [vikram] still waiting… (1.5s)\n"
        );
    }

    #[test]
    fn thinking_deltas_are_prefixed_per_line_and_continuations_are_not() {
        let (mut surface, out, err) = plain();
        surface.thinking_delta("weighing");
        surface.thinking_delta(" the options\nand checking");
        surface.thinking_delta(" twice\n");
        surface.thinking_delta("");
        surface.tool_started("call-1", "fs.read", "read a.rs", "a.rs", "/w");
        surface.thinking_delta("after the tool");

        assert_eq!(out.text(), "", "thinking never reaches the answer stream");
        assert_eq!(
            err.text(),
            "· weighing the options\n\
             · and checking twice\n\
             \n[tool] fs.read · read a.rs\n\
             · after the tool"
        );
    }

    #[test]
    fn durations_read_as_seconds_with_one_decimal() {
        assert_eq!(format_duration(Duration::from_millis(1200)), "1.2s");
        assert_eq!(format_duration(Duration::ZERO), "0.0s");
    }

    #[test]
    fn the_plain_receipt_carries_elapsed_and_reported_tokens_when_known() {
        let meter = TokenMeter {
            estimated_in: 100,
            estimated_out: 20,
            reported_in: Some(90),
            reported_out: Some(18),
            calls: 2,
        };
        let line = turn_receipt(
            Outcome::Reported(TurnOutcome::Completed),
            Duration::from_millis(1234),
            Some(CompletionEvidence {
                verified: true,
                edits: 2,
                verify_attempts: 1,
            }),
            Some(&meter),
        );
        assert_eq!(
            line,
            "[vikram] outcome=completed verified=true edits=2 verify_attempts=1 \
             elapsed_ms=1234 input_tokens=90 output_tokens=18"
        );
    }

    #[test]
    fn the_plain_receipt_omits_what_it_does_not_know_and_estimates_the_rest() {
        let line = turn_receipt(Outcome::Incomplete, Duration::from_millis(5), None, None);
        assert_eq!(line, "[vikram] outcome=incomplete elapsed_ms=5");

        let meter = TokenMeter {
            estimated_in: 100,
            estimated_out: 20,
            reported_in: None,
            reported_out: None,
            calls: 1,
        };
        let line = turn_receipt(
            Outcome::Reported(TurnOutcome::Failed),
            Duration::ZERO,
            Some(CompletionEvidence::default()),
            Some(&meter),
        );
        assert_eq!(
            line,
            "[vikram] outcome=failed verified=false edits=0 verify_attempts=0 \
             elapsed_ms=0 input_tokens=100 output_tokens=20"
        );
    }

    #[test]
    fn a_failed_approval_answer_says_the_turn_may_stall() {
        assert_eq!(
            approval_answer_failure_line(&"approval is no longer pending"),
            "[vikram] ERROR: approval answer failed (approval is no longer pending); \
             the turn may stall until the prompt times out"
        );
    }

    #[test]
    fn an_outcome_carries_the_exit_code_a_script_matches_on() {
        let outcome = |outcome| Outcome::Reported(outcome);
        assert_eq!(outcome(TurnOutcome::Completed).as_str(), "completed");
        assert_eq!(outcome(TurnOutcome::Cancelled).as_str(), "cancelled");
        assert_eq!(outcome(TurnOutcome::Truncated).as_str(), "truncated");
        assert_eq!(outcome(TurnOutcome::Refused).as_str(), "refused");
        assert_eq!(
            outcome(TurnOutcome::BudgetExhausted).as_str(),
            "budget_exhausted"
        );
        assert_eq!(
            outcome(TurnOutcome::PromptTimeout).as_str(),
            "prompt_timeout"
        );
        assert_eq!(outcome(TurnOutcome::Failed).as_str(), "failed");
        assert_eq!(Outcome::Incomplete.as_str(), "incomplete");

        assert_eq!(outcome(TurnOutcome::Completed).exit_code(), 0);
        assert_eq!(
            outcome(TurnOutcome::Cancelled).exit_code(),
            130,
            "128 + SIGINT, the shell's own convention for an interrupted run"
        );
        for not_whole in [
            TurnOutcome::Truncated,
            TurnOutcome::Refused,
            TurnOutcome::BudgetExhausted,
            TurnOutcome::PromptTimeout,
            TurnOutcome::Failed,
        ] {
            assert_eq!(
                outcome(not_whole).exit_code(),
                1,
                "{not_whole:?} is not a success"
            );
        }
        assert_eq!(
            Outcome::Incomplete.exit_code(),
            1,
            "a truncated stream is not success"
        );
    }

    #[test]
    fn every_json_line_is_one_object_with_a_stable_type_and_the_session() {
        let session = SessionId::new("ses-9");
        let prompt = approval(None);
        let lines = vec![
            json_started(session.as_str(), "unattended", Some("gpt-5")),
            json_delta(session.as_str(), "a\nb"),
            json_tool_started(session.as_str(), "call-1", "fs.read", "read", "a.rs", "/w"),
            json_tool_finished(session.as_str(), "call-1", "fs.read", true, "read", 4),
            json_notice(session.as_str(), NoticeLevel::Warn, "careful"),
            json_plan(session.as_str(), 1, 2, "step"),
            json_approval(session.as_str(), &prompt),
            json_error(Some(session.as_str()), "boom", false),
            json_result(
                session.as_str(),
                Outcome::Reported(TurnOutcome::Completed),
                "done",
                None,
                12,
                CompletionEvidence {
                    verified: true,
                    edits: 2,
                    verify_attempts: 1,
                },
            ),
        ];
        let expected = [
            "started", "delta", "tool", "tool", "notice", "plan", "approval", "error", "result",
        ];
        assert_eq!(lines.len(), expected.len());

        for (line, kind) in lines.iter().zip(expected) {
            let text = serde_json::to_string(line).expect("a line serializes");
            assert!(
                !text.contains('\n'),
                "one object per line, so an embedded newline is a protocol break: {text}"
            );
            let parsed: serde_json::Value = serde_json::from_str(&text).expect("valid JSON");
            assert_eq!(parsed["type"], kind);
            assert_eq!(parsed["session"], "ses-9");
        }

        assert_eq!(
            lines[1]["text"], "a\nb",
            "the delta carries the text unescaped"
        );
        assert_eq!(lines[2]["phase"], "started");
        assert_eq!(lines[3]["phase"], "finished");
        assert_eq!(lines[6]["decision"], "denied");
        assert_eq!(lines[8]["outcome"], "completed");
        assert_eq!(lines[8]["text"], "done");
        assert_eq!(lines[8]["verified"], true);
        assert_eq!(lines[8]["edits"], 2);
        assert_eq!(lines[8]["verify_attempts"], 1);
    }

    #[test]
    fn a_json_line_before_a_session_exists_says_so_instead_of_omitting_it() {
        let line = json_error(None, "could not start runtime: no model", true);
        assert_eq!(line["session"], serde_json::Value::Null);
        assert_eq!(line["fatal"], true);
    }

    #[test]
    fn the_result_line_reports_reported_usage_when_the_provider_gave_it() {
        let meter = TokenMeter {
            estimated_in: 100,
            estimated_out: 20,
            reported_in: Some(90),
            reported_out: Some(18),
            calls: 2,
        };
        let line = json_result(
            "ses-1",
            Outcome::Reported(TurnOutcome::Completed),
            "hi",
            Some(&meter),
            5,
            CompletionEvidence::default(),
        );
        assert_eq!(line["usage"]["input_tokens"], 90);
        assert_eq!(line["usage"]["output_tokens"], 18);
        assert_eq!(line["usage"]["reported"], true);
        assert_eq!(line["usage"]["calls"], 2);
        assert_eq!(line["elapsed_ms"], 5);
    }

    #[test]
    fn the_result_line_labels_an_estimate_as_an_estimate() {
        let meter = TokenMeter {
            estimated_in: 100,
            estimated_out: 20,
            reported_in: None,
            reported_out: None,
            calls: 1,
        };
        let line = json_result(
            "ses-1",
            Outcome::Reported(TurnOutcome::Failed),
            "",
            Some(&meter),
            5,
            CompletionEvidence::default(),
        );
        assert_eq!(line["usage"]["input_tokens"], 100);
        assert_eq!(line["usage"]["output_tokens"], 20);
        assert_eq!(line["usage"]["reported"], false);
        assert_eq!(line["outcome"], "failed");
    }

    #[test]
    fn the_result_line_omits_usage_it_does_not_have_rather_than_inventing_zeros() {
        let line = json_result(
            "ses-1",
            Outcome::Incomplete,
            "",
            None,
            0,
            CompletionEvidence::default(),
        );
        assert_eq!(line["usage"], serde_json::Value::Null);
        assert_eq!(line["outcome"], "incomplete");
    }
}
