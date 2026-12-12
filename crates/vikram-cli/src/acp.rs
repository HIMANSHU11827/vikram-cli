//! `vikram acp serve` — the Agent Client Protocol on stdio, for IDE hosts.
//!
//! The protocol lives in `vikram-acp`; this module is the host: it answers `initialize`,
//! `session/new` and `session/prompt`, runs each prompt as a real Vikram turn on a real session,
//! and streams the answer back as `session/update` notifications.
//!
//! What this cannot do:
//!
//! - agent→client `fs/*` and `terminal/*` requests are never sent — Vikram's own
//!   tools do not ask the host for them. `session/request_permission` IS sent: an
//!   approval reaches the host as a real permission prompt, and a host that does
//!   not answer (or answers no) is a denial, never a silent allow.
//! - `cwd` from `session/new` is not applied; the runtime confines every session to the workspace
//!   root in its configuration.
//!
//! `session/cancel` IS honoured: the server runs with a notification tap, so a cancel sent
//! while a prompt is blocked reaches `RuntimeHandle::cancel` on the reader thread and the turn
//! ends with `stopReason: "cancelled"`.

use crate::chat::{self, Outcome, TurnSurface};
use std::io::Write;
use std::sync::{Arc, Mutex};
use vikram_acp::ContentBlock;
use vikram_acp::{
    AcpServer, CancelParams, ClientLink, InitializeParams, NewSessionParams, PermissionOption,
    PromptParams, RequestPermissionParams, RequestPermissionResult,
};
use vikram_contracts::{ImageSource, Message, SessionId};
use vikram_link::local::Client as HubClient;
use vikram_link::wire::WireEvent;
use vikram_runtime::Runtime;
use vikram_runtime::RuntimeHandle;
use vikram_runtime::config::Config;
use vikram_runtime::types::{
    ApprovalPrompt, NoticeLevel, RuntimeEvent, RuntimeStatus, TurnOutcome,
};

/// The ACP protocol revision this agent implements. A host that asks for a newer one is answered
/// with this and must decide whether it can proceed.
const PROTOCOL_VERSION: u32 = 1;

pub fn serve(config: Config) -> Result<(), String> {
    let async_rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|err| format!("could not start the async runtime: {err}"))?;
    let mut host = Host::new(config);
    eprintln!(
        "vikram: acp serve on stdio (protocol {PROTOCOL_VERSION}, agent vikram {})",
        env!("CARGO_PKG_VERSION")
    );
    let cancel_slot = Arc::clone(&host.cancel_slot);
    AcpServer::new("vikram")
        .run_with_notify(
            |method, params, link| host.dispatch(&async_rt, method, params, link),
            move |method, params| {
                if method != "session/cancel" {
                    return;
                }
                let Some(session_id) = params
                    .as_ref()
                    .and_then(|value| serde_json::from_value::<CancelParams>(value.clone()).ok())
                    .map(|params| params.session_id)
                else {
                    return;
                };
                let target = cancel_slot
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone();
                if let Some(target) = target {
                    // Unknown or idle sessions are harmless: `begin_turn` resets the
                    // token, so a cancel that lands between turns cancels nothing.
                    let _ = target.cancel(&SessionId::new(session_id));
                }
            },
        )
        .map_err(|err| format!("acp serve: {err}"))
}

/// Whoever a `session/cancel` must reach, mirrored for the notification thread. The hub arm
/// cancels over the link with the same reach as a submit, so an editor's cancel stops the
/// hosting surface's turn exactly as its own would.
#[derive(Clone)]
enum CancelTarget {
    Runtime(RuntimeHandle),
    Hub(HubClient),
}

impl CancelTarget {
    fn cancel(&self, session: &SessionId) -> Result<(), String> {
        match self {
            Self::Runtime(handle) => handle.cancel(session).map_err(|err| err.to_string()),
            Self::Hub(client) => client.cancel(session),
        }
    }
}

/// The runtime and its event stream, kept for the life of the process so consecutive prompts are
/// turns on one session rather than a new runtime per keystroke. The hub arm holds no runtime:
/// the hosting surface's is the one the editor's sessions live in.
enum AgentBackend {
    Runtime {
        /// Held so the runtime outlives every turn it serves; the handle is what turns use.
        _runtime: Runtime,
        /// Held so this fallback runtime stays published as the hub for the serve's
        /// lifetime, when no other surface already hosts one.
        _hub: Option<crate::hub::HubGuard>,
        handle: RuntimeHandle,
        events: tokio::sync::broadcast::Receiver<RuntimeEvent>,
    },
    Hub {
        client: HubClient,
        events: tokio::sync::mpsc::Receiver<WireEvent>,
    },
}

impl AgentBackend {
    fn create_session(&self, title: &str) -> Result<SessionId, String> {
        match self {
            Self::Runtime { handle, .. } => handle
                .create_session(Some(title.to_owned()))
                .map_err(|err| err.to_string()),
            Self::Hub { client, .. } => client.create_session(Some(title)),
        }
    }

    fn knows_session(&self, session: &SessionId) -> Result<bool, String> {
        match self {
            Self::Runtime { handle, .. } => Ok(handle
                .snapshot()
                .sessions
                .iter()
                .any(|known| known.id == *session)),
            Self::Hub { client, .. } => client
                .sessions()
                .map(|list| list.iter().any(|brief| brief.id == *session)),
        }
    }

    fn cancel_target(&self) -> CancelTarget {
        match self {
            Self::Runtime { handle, .. } => CancelTarget::Runtime(handle.clone()),
            Self::Hub { client, .. } => CancelTarget::Hub(client.clone()),
        }
    }
}

struct Agent {
    backend: AgentBackend,
}

struct Host {
    config: Config,
    agent: Option<Agent>,
    /// The live cancel target, mirrored for the notification thread: a
    /// `session/cancel` arrives while `session/prompt` still holds the dispatch
    /// thread, so it cannot go through `dispatch` — it reads this slot instead.
    cancel_slot: Arc<Mutex<Option<CancelTarget>>>,
}

impl Host {
    fn new(config: Config) -> Self {
        Self {
            config,
            agent: None,
            cancel_slot: Arc::new(Mutex::new(None)),
        }
    }

    fn dispatch(
        &mut self,
        async_rt: &tokio::runtime::Runtime,
        method: &str,
        params: Option<serde_json::Value>,
        link: &ClientLink,
    ) -> (Option<serde_json::Value>, Option<vikram_acp::JsonRpcError>) {
        match method {
            "initialize" => (Some(initialize(params)), None),
            "session/new" => match self.new_session(async_rt, params) {
                Ok(result) => (Some(result), None),
                Err(err) => (None, Some(server_error(err))),
            },
            "session/prompt" => match self.prompt(async_rt, params, link) {
                Ok(result) => (Some(result), None),
                Err(err) => (None, Some(err)),
            },
            // `session/cancel` also arrives as a notification, which the
            // notification tap handles without queuing behind a running prompt.
            // Answering the request form keeps a client that sends an id honest.
            "session/cancel" => self.cancel(params),
            "authenticate" => (Some(serde_json::json!(null)), None),
            other => (
                None,
                Some(vikram_acp::JsonRpcError {
                    code: -32601,
                    message: format!("Method not found: {other}"),
                    data: None,
                }),
            ),
        }
    }

    fn agent(&mut self, async_rt: &tokio::runtime::Runtime) -> Result<&mut Agent, String> {
        if self.agent.is_none() {
            // Attached when a hub is live on this machine: the editor's sessions then live
            // in the hosting surface's runtime, and permission requests still reach the
            // editor, answered back through the hub. The hub arm cannot check the model
            // posture the way a fresh boot can; a misconfigured host answers as a failed
            // turn, which `session/prompt` already reports honestly.
            let backend = match crate::hub::attach() {
                Some(client) => {
                    eprintln!(
                        "[vikram] acp: attached to the hub runtime; this run boots none of its own"
                    );
                    // Inside `block_on`: the bridge spawns a blocking task, and this
                    // dispatch thread has no reactor entered.
                    let events = async_rt
                        .block_on(async { crate::chat::hub_event_bridge(&client) })
                        .map_err(|err| format!("could not open the hub event stream: {err}"))?;
                    AgentBackend::Hub { client, events }
                }
                None => {
                    let runtime = async_rt
                        .block_on(Runtime::start(self.config.clone()))
                        .map_err(|err| format!("could not start runtime: {err}"))?;
                    let handle = runtime.handle();
                    if let RuntimeStatus::Error(reason) = &handle.snapshot().status {
                        return Err(format!(
                            "{reason}; run `vikram config set model <id>` and export the key"
                        ));
                    }
                    let events = handle.events();
                    let hub_guard =
                        crate::hub::host(handle.clone(), async_rt.handle().clone(), "acp");
                    AgentBackend::Runtime {
                        _runtime: runtime,
                        _hub: Some(hub_guard),
                        handle,
                        events,
                    }
                }
            };
            *self.cancel_slot.lock().unwrap_or_else(|e| e.into_inner()) =
                Some(backend.cancel_target());
            self.agent = Some(Agent { backend });
        }
        Ok(self.agent.as_mut().expect("started above"))
    }

    /// Cancel the turn running on `session_id`. Only meaningful once a session
    /// exists; the session-level token resets at the next `begin_turn`, so a
    /// cancel that lands between turns cancels nothing.
    fn cancel(
        &mut self,
        params: Option<serde_json::Value>,
    ) -> (Option<serde_json::Value>, Option<vikram_acp::JsonRpcError>) {
        let Some(agent) = self.agent.as_ref() else {
            return (
                None,
                Some(invalid_params(
                    "no session exists yet; call session/new first",
                )),
            );
        };
        let params: CancelParams = match params {
            Some(value) => match serde_json::from_value(value) {
                Ok(params) => params,
                Err(err) => {
                    return (
                        None,
                        Some(invalid_params(&format!(
                            "invalid session/cancel params: {err}"
                        ))),
                    );
                }
            },
            None => return (None, Some(invalid_params("session/cancel needs params"))),
        };
        let session = SessionId::new(params.session_id);
        match agent.backend.cancel_target().cancel(&session) {
            Ok(()) => (Some(serde_json::json!(null)), None),
            Err(err) => (None, Some(invalid_params(&err))),
        }
    }

    fn new_session(
        &mut self,
        async_rt: &tokio::runtime::Runtime,
        params: Option<serde_json::Value>,
    ) -> Result<serde_json::Value, String> {
        let params: NewSessionParams = match params {
            Some(value) => serde_json::from_value(value)
                .map_err(|err| format!("invalid session/new params: {err}"))?,
            None => return Err("session/new needs a cwd".into()),
        };
        if !params.cwd.trim().is_empty() && !std::path::Path::new(&params.cwd).exists() {
            return Err(format!("session/new cwd does not exist: {}", params.cwd));
        }
        let agent = self.agent(async_rt)?;
        let session = agent.backend.create_session(&session_title(&params.cwd))?;
        Ok(serde_json::json!({"sessionId": session.as_str()}))
    }

    fn prompt(
        &mut self,
        async_rt: &tokio::runtime::Runtime,
        params: Option<serde_json::Value>,
        link: &ClientLink,
    ) -> Result<serde_json::Value, vikram_acp::JsonRpcError> {
        let Some(value) = params else {
            return Err(invalid_params("session/prompt needs params"));
        };
        let params: PromptParams = serde_json::from_value(value)
            .map_err(|err| invalid_params(&format!("invalid session/prompt params: {err}")))?;
        let message = prompt_message(&params.prompt).map_err(|err| invalid_params(&err))?;
        let session = SessionId::new(params.session_id.clone());
        // A prompt can only be about a session this process created: there is no `session/load`,
        // and a turn submitted to a session the runtime does not hold never publishes an event, so
        // the prompt would wait forever for a turn that cannot happen.
        let Some(agent) = self.agent.as_mut() else {
            return Err(invalid_params(
                "no session exists yet; call session/new before session/prompt",
            ));
        };
        if !agent
            .backend
            .knows_session(&session)
            .map_err(|err| internal_error(&err))?
        {
            return Err(invalid_params(&format!(
                "unknown session `{session}`; call session/new first"
            )));
        }
        let mut surface = AcpSurface::with_link(session.as_str(), link.clone());
        let outcome = match &mut agent.backend {
            AgentBackend::Runtime { handle, events, .. } => async_rt.block_on(
                chat::drive_turn_message(handle, &session, message, events, &mut surface),
            ),
            AgentBackend::Hub { client, events } => {
                client
                    .submit_message(&session, &message)
                    .map_err(|err| internal_error(&err))?;
                let mut capture = String::new();
                async_rt.block_on(chat::stream_turn_hub(
                    client.clone(),
                    &session,
                    events,
                    &mut surface,
                    &mut capture,
                ))
            }
        }
        .map_err(|err| internal_error(&err))?;
        match outcome {
            Outcome::Reported(TurnOutcome::Completed) => {
                Ok(serde_json::json!({"stopReason": "end_turn"}))
            }
            Outcome::Reported(TurnOutcome::Cancelled) => {
                Ok(serde_json::json!({"stopReason": "cancelled"}))
            }
            Outcome::Reported(TurnOutcome::Truncated) => {
                Ok(serde_json::json!({"stopReason": "max_tokens"}))
            }
            Outcome::Reported(TurnOutcome::BudgetExhausted) => {
                Ok(serde_json::json!({"stopReason": "max_turn_requests"}))
            }
            Outcome::Reported(TurnOutcome::Refused | TurnOutcome::PromptTimeout) => {
                Ok(serde_json::json!({"stopReason": "refusal"}))
            }
            Outcome::Reported(TurnOutcome::Failed) => {
                Err(internal_error("the turn failed; see the agent's stderr"))
            }
            // ACP has no stop reason for "it ran but nobody can read what it did", and inventing
            // one would tell the host the turn ended cleanly. An error is the honest answer.
            Outcome::Reported(TurnOutcome::Indeterminate) => Err(internal_error(
                "the turn's effect could not be established; see the agent's stderr",
            )),
            Outcome::Incomplete => Err(internal_error(
                "the turn ended before it reached a terminal state",
            )),
        }
    }
}

/// The turn one `session/prompt` becomes: its text blocks joined, its image blocks carried
/// as attachments. An image-only prompt gets the same caption fallback the gateway uses —
/// a turn must not ask the model to interpret an image it was never pointed at. A prompt
/// with neither text nor a usable image (data and media type both present) is refused
/// before a session is touched.
fn prompt_message(blocks: &[ContentBlock]) -> Result<Message, String> {
    let mut text = String::new();
    let mut images = Vec::new();
    for block in blocks {
        if block.kind == "image" {
            if let (Some(data), Some(mime_type)) = (&block.data, &block.mime_type)
                && !data.is_empty()
                && !mime_type.is_empty()
            {
                images.push(ImageSource::data(mime_type.clone(), data.clone()));
            }
            continue;
        }
        if let Some(part) = &block.text {
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(part);
        }
    }
    if text.trim().is_empty() && images.is_empty() {
        return Err("session/prompt carried no text".to_owned());
    }
    if images.is_empty() {
        Ok(Message::user(text))
    } else {
        let caption = if text.trim().is_empty() {
            "[image attachment]".to_owned()
        } else {
            text
        };
        Ok(Message::user_with_images(caption, images))
    }
}

fn initialize(params: Option<serde_json::Value>) -> serde_json::Value {
    // A host that sends no params, or a newer protocol version than this agent speaks, is served
    // at the version this agent implements; refusing would make the surface look broken.
    let asked = params
        .and_then(|value| serde_json::from_value::<InitializeParams>(value).ok())
        .map(|params| params.protocol_version)
        .unwrap_or(PROTOCOL_VERSION);
    let version = asked.min(PROTOCOL_VERSION);
    serde_json::json!({
        "protocolVersion": version,
        "agentCapabilities": {
            "loadSession": false,
            "promptCapabilities": {"image": true, "audio": false, "embeddedContext": false},
        },
        "agentInfo": {
            "name": "vikram",
            "title": "VIKRAM",
            "version": env!("CARGO_PKG_VERSION"),
        },
    })
}

fn session_title(cwd: &str) -> String {
    std::path::Path::new(cwd)
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .map(|name| name.to_owned())
        .unwrap_or_else(|| "ACP".to_owned())
}

fn invalid_params(message: &str) -> vikram_acp::JsonRpcError {
    vikram_acp::JsonRpcError {
        code: -32602,
        message: message.into(),
        data: None,
    }
}

fn internal_error(message: &str) -> vikram_acp::JsonRpcError {
    server_error(message.to_owned())
}

fn server_error(message: String) -> vikram_acp::JsonRpcError {
    vikram_acp::JsonRpcError {
        code: -32000,
        message,
        data: None,
    }
}

/// How long an approval waits for the host's `session/request_permission`
/// answer. Past it the gate is a denial, matching the runtime's own
/// "nobody answered" rule.
const PERMISSION_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

/// The turn's answer as the host sees it: `session/update` notifications, one per event.
struct AcpSurface {
    out: Box<dyn Write>,
    session: String,
    /// The channel back to the host. `None` only in tests that never reach an
    /// approval; without it the surface cannot ask, so it must refuse.
    link: Option<ClientLink>,
}

impl AcpSurface {
    fn with_link(session: &str, link: ClientLink) -> Self {
        Self {
            out: Box::new(std::io::stdout()),
            session: session.to_owned(),
            link: Some(link),
        }
    }

    #[cfg(test)]
    fn with_writer(session: &str, out: Box<dyn Write>) -> Self {
        Self {
            out,
            session: session.to_owned(),
            link: None,
        }
    }

    fn update(&mut self, update: serde_json::Value) {
        let line = serde_json::json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {"sessionId": self.session, "update": update},
        });
        let _ = writeln!(self.out, "{line}");
        let _ = self.out.flush();
    }
}

impl TurnSurface for AcpSurface {
    fn started(&mut self, session: &SessionId, _mode: &str) {
        self.session = session.as_str().to_owned();
    }

    fn headless_notice(&mut self, text: &str) {
        // ACP has no notice channel; the operator reads this on the process's stderr.
        eprintln!("[vikram] {text}");
    }

    fn delta(&mut self, text: &str) {
        self.update(serde_json::json!({
            "sessionUpdate": "agent_message_chunk",
            "content": {"type": "text", "text": text},
        }));
    }

    fn tool_started(&mut self, call: &str, name: &str, summary: &str, resource: &str, cwd: &str) {
        self.update(serde_json::json!({
            "sessionUpdate": "tool_call",
            "toolCallId": call,
            "title": format!("{name} · {summary}"),
            "kind": "other",
            "status": "pending",
            "rawInput": {"resource": resource, "cwd": cwd},
        }));
    }

    fn tool_finished(&mut self, call: &str, name: &str, ok: bool, summary: &str, duration_ms: u64) {
        self.update(serde_json::json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": call,
            "status": if ok { "completed" } else { "failed" },
            "content": [{
                "type": "content",
                "content": {"type": "text", "text": format!("{name} · {summary}")},
            }],
            "rawOutput": {"duration_ms": duration_ms},
        }));
    }

    fn notice(&mut self, _level: NoticeLevel, _text: &str) {}

    fn plan(&mut self, _done: usize, _total: usize, _step: &str) {}

    fn can_answer_approvals(&self) -> bool {
        self.link.is_some()
    }

    fn approval_answer(&mut self, prompt: &ApprovalPrompt) -> (bool, bool) {
        let Some(link) = self.link.clone() else {
            self.approval_refused(prompt);
            return (false, false);
        };
        let params = RequestPermissionParams {
            session_id: self.session.clone(),
            tool_call: serde_json::json!({
                "toolCallId": prompt.approval.as_str(),
                "title": format!("{} {}", prompt.verb, prompt.resource),
                "kind": "other",
                "status": "pending",
                "content": [{
                    "type": "content",
                    "content": {"type": "text", "text": prompt.reason},
                }],
            }),
            options: vec![
                PermissionOption {
                    option_id: "allow_once".into(),
                    name: "Allow once".into(),
                    kind: Some("allow_once".into()),
                },
                PermissionOption {
                    option_id: "allow_always".into(),
                    name: "Always allow".into(),
                    kind: Some("allow_always".into()),
                },
                PermissionOption {
                    option_id: "reject".into(),
                    name: "Reject".into(),
                    kind: Some("reject_once".into()),
                },
            ],
        };
        let answer = link.request(
            "session/request_permission",
            serde_json::to_value(&params).ok(),
            PERMISSION_TIMEOUT,
        );
        match answer {
            Ok(value) => permission_outcome(&value, prompt),
            Err(err) => {
                eprintln!("[vikram] permission request to host failed ({err}); denying");
                (false, false)
            }
        }
    }

    fn approval_refused(&mut self, prompt: &ApprovalPrompt) {
        eprintln!(
            "[vikram] denied: nobody to ask — {} {} ({})",
            prompt.verb, prompt.resource, prompt.reason
        );
    }

    fn error(&mut self, text: &str) {
        eprintln!("[vikram] {text}");
    }

    fn finished(&mut self, _printed: bool) {}
}

/// Turn a `session/request_permission` result into `(allow, persist)` for
/// `answer_approval`. Only the options this surface offered map to an allow;
/// `cancelled`, an unknown optionId, a malformed result and a host error all
/// land on the same deny, because the permission floor is deny-first.
fn permission_outcome(value: &serde_json::Value, prompt: &ApprovalPrompt) -> (bool, bool) {
    let Ok(result) = serde_json::from_value::<RequestPermissionResult>(value.clone()) else {
        eprintln!("[vikram] malformed permission response; denying");
        return (false, false);
    };
    match (
        result.outcome.outcome.as_str(),
        result.outcome.option_id.as_deref(),
    ) {
        ("selected", Some("allow_once")) => (true, false),
        // `persist` only means something when the policy proposed a scope;
        // without one `answer_approval` would warn about a rule that cannot
        // be saved, so the honest mapping is "allow this once".
        ("selected", Some("allow_always")) => (true, prompt.amendment.is_some()),
        ("selected", Some(other)) => {
            eprintln!("[vikram] host selected unoffered option `{other}`; denying");
            (false, false)
        }
        ("cancelled", _) => {
            eprintln!("[vikram] permission prompt cancelled by host; denying");
            (false, false)
        }
        (other, _) => {
            eprintln!("[vikram] unexpected permission outcome `{other}`; denying");
            (false, false)
        }
    }
}

/// `vikram acp connect <command...>` — Vikram as an ACP *client*. Spawns the agent
/// process, answers its initialize/session/prompt calls over stdio, streams
/// `agent_message_chunk` text to stdout, and reads prompts from stdin one per
/// line. `/cancel` sends `session/cancel`; `/quit` ends the session. This is the
/// client half of the protocol: `vikram acp serve` on the other end makes a
/// self-hosted smoke test (`vikram acp connect -- vikram acp serve`).
pub fn connect(command: &[String]) -> Result<(), String> {
    let (program, args) = command
        .split_first()
        .ok_or("usage: vikram acp connect <agent command> [args...]")?;
    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let mut client = vikram_acp::AcpClient::spawn(program, &arg_refs)
        .map_err(|err| format!("acp connect: could not spawn {program}: {err}"))?;
    client.set_notification_handler(|method, params| {
        if method == "session/update"
            && let Some(text) = update_text(params.as_ref())
        {
            print!("{text}");
            let _ = std::io::stdout().flush();
        }
    });
    client
        .initialize(serde_json::json!({
            "fs": {"readTextFile": false, "writeTextFile": false},
            "terminal": false,
        }))
        .map_err(|err| format!("acp connect: initialize failed: {err}"))?;
    let cwd = std::env::current_dir()
        .map_err(|err| format!("acp connect: no working directory: {err}"))?
        .to_string_lossy()
        .into_owned();
    let session_id = client
        .new_session(&cwd)
        .map_err(|err| format!("acp connect: session/new failed: {err}"))?;
    eprintln!("vikram: acp session {session_id} via {program} (cwd {cwd})");
    eprintln!("type a prompt per line; /cancel interrupts, /quit exits");

    // stdin is read on its own thread so `/cancel` typed mid-prompt flips the
    // flag while `prompt_cancellable` is still waiting; routing it through the
    // line channel would only reach the loop after the prompt already ended.
    let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (lines_tx, lines_rx) = std::sync::mpsc::channel::<String>();
    {
        let cancel = std::sync::Arc::clone(&cancel);
        std::thread::spawn(move || {
            use std::io::BufRead;
            for line in std::io::stdin().lock().lines() {
                match line {
                    Ok(line) if line.trim() == "/cancel" => {
                        cancel.store(true, std::sync::atomic::Ordering::Relaxed);
                    }
                    Ok(line) => {
                        if lines_tx.send(line).is_err() {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        });
    }

    while let Ok(line) = lines_rx.recv() {
        let text = line.trim();
        if text.is_empty() {
            continue;
        }
        if matches!(text, "/quit" | "/exit") {
            break;
        }
        cancel.store(false, std::sync::atomic::Ordering::Relaxed);
        match client.prompt_cancellable(&session_id, text, &cancel) {
            Ok(result) => {
                let reason = result["stopReason"].as_str().unwrap_or("unknown");
                println!("\n[stopReason: {reason}]");
            }
            Err(err) => eprintln!("acp connect: prompt failed: {err}"),
        }
    }
    Ok(())
}

/// Pull display text out of a `session/update` notification's params. Only
/// `agent_message_chunk` text blocks produce output; every other update kind
/// (tool calls, plans, usage) is metadata this REPL does not render.
fn update_text(params: Option<&serde_json::Value>) -> Option<String> {
    let update = params?.get("update")?;
    if update.get("sessionUpdate")?.as_str()? != "agent_message_chunk" {
        return None;
    }
    let content = update.get("content")?;
    if content.get("type")?.as_str()? != "text" {
        return None;
    }
    content.get("text")?.as_str().map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::rc::Rc;

    #[derive(Clone, Default)]
    struct SharedBuf(Rc<std::cell::RefCell<Vec<u8>>>);

    impl SharedBuf {
        fn lines(&self) -> Vec<serde_json::Value> {
            String::from_utf8(self.0.borrow().clone())
                .expect("the surface wrote UTF-8")
                .lines()
                .map(|line| serde_json::from_str(line).expect("every line is JSON"))
                .collect()
        }
    }

    impl Write for SharedBuf {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.borrow_mut().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn host() -> Host {
        Host::new(Config::default())
    }

    fn rt() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("a test runtime")
    }

    /// A link whose requests go nowhere: these tests never reach an approval,
    /// so the sink is only there to satisfy the signature.
    fn link() -> ClientLink {
        ClientLink::new(Box::new(std::io::sink()))
    }

    #[test]
    fn initialize_announces_the_protocol_and_the_agent() {
        let (result, error) = host().dispatch(&rt(), "initialize", None, &link());
        assert!(error.is_none());
        let result = result.expect("initialize answers");
        assert_eq!(result["protocolVersion"], PROTOCOL_VERSION);
        assert_eq!(result["agentInfo"]["name"], "vikram");
        assert_eq!(result["agentCapabilities"]["loadSession"], false);
    }

    #[test]
    fn a_host_newer_than_this_agent_is_served_at_our_version() {
        let (result, _) = host().dispatch(
            &rt(),
            "initialize",
            Some(serde_json::json!({"protocolVersion": 99, "clientCapabilities": {}})),
            &link(),
        );
        assert_eq!(result.unwrap()["protocolVersion"], PROTOCOL_VERSION);
    }

    #[test]
    fn initialize_does_not_start_a_runtime() {
        let mut host = host();
        host.dispatch(&rt(), "initialize", None, &link());
        assert!(
            host.agent.is_none(),
            "booting a runtime on connect would spend a provider request before the first prompt"
        );
    }

    #[test]
    fn an_unknown_method_is_method_not_found() {
        let (result, error) = host().dispatch(&rt(), "session/fork", None, &link());
        assert!(result.is_none());
        assert_eq!(error.unwrap().code, -32601);
    }

    #[test]
    fn cancel_before_any_session_is_refused_honestly() {
        let (result, error) = host().dispatch(&rt(), "session/cancel", None, &link());
        let error = error.expect("cancel with no session cannot be honoured");
        assert_eq!(error.code, -32602);
        assert!(error.message.contains("session/new"), "{}", error.message);
        assert!(
            result.is_none(),
            "a JSON-RPC response carries a result or an error, never both"
        );
    }

    #[test]
    fn cancel_with_malformed_params_is_invalid_params() {
        let (result, error) = host().dispatch(
            &rt(),
            "session/cancel",
            Some(serde_json::json!({})),
            &link(),
        );
        assert_eq!(error.unwrap().code, -32602);
        assert!(result.is_none());
    }

    #[test]
    fn a_prompt_before_any_session_is_refused_without_starting_a_runtime() {
        let mut host = host();
        let (_result, error) = host.dispatch(
            &rt(),
            "session/prompt",
            Some(serde_json::json!({
                "sessionId": "ses-invented",
                "prompt": [{"type": "text", "text": "hi"}],
            })),
            &link(),
        );
        assert_eq!(error.unwrap().code, -32602);
        assert!(
            host.agent.is_none(),
            "a prompt for a session that cannot exist must not boot a runtime and wait for a turn \
             that never comes"
        );
    }

    #[test]
    fn a_prompt_without_params_is_invalid() {
        let mut host = host();
        let (_result, error) = host.dispatch(&rt(), "session/prompt", None, &link());
        assert_eq!(error.unwrap().code, -32602);
    }

    #[test]
    fn a_prompt_without_text_is_invalid() {
        let mut host = host();
        let (_result, error) = host.dispatch(
            &rt(),
            "session/prompt",
            Some(serde_json::json!({"sessionId": "ses-1", "prompt": []})),
            &link(),
        );
        assert_eq!(error.unwrap().code, -32602);
    }

    #[test]
    fn a_new_session_names_itself_after_the_workspace() {
        assert_eq!(session_title("/home/me/project"), "project");
        assert_eq!(session_title("/"), "ACP");
        assert_eq!(session_title(""), "ACP");
    }

    #[test]
    fn the_surface_streams_text_as_agent_message_chunks() {
        let out = SharedBuf::default();
        let mut surface = AcpSurface::with_writer("ses-7", Box::new(out.clone()));
        surface.delta("hello");
        surface.delta(" world");

        let lines = out.lines();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0]["jsonrpc"], "2.0");
        assert_eq!(lines[0]["method"], "session/update");
        assert_eq!(lines[0]["params"]["sessionId"], "ses-7");
        assert_eq!(
            lines[0]["params"]["update"]["sessionUpdate"],
            "agent_message_chunk"
        );
        assert_eq!(lines[0]["params"]["update"]["content"]["type"], "text");
        assert_eq!(lines[1]["params"]["update"]["content"]["text"], " world");
    }

    #[test]
    fn update_text_extracts_only_message_chunks() {
        let chunk = serde_json::json!({
            "sessionId": "s",
            "update": {
                "sessionUpdate": "agent_message_chunk",
                "content": {"type": "text", "text": "hello "},
            },
        });
        assert_eq!(update_text(Some(&chunk)).as_deref(), Some("hello "));
        // Tool-call and plan updates carry no display text.
        for kind in ["tool_call", "plan", "agent_thought_chunk"] {
            let other = serde_json::json!({
                "update": {"sessionUpdate": kind, "content": {"type": "text", "text": "x"}},
            });
            assert_eq!(update_text(Some(&other)), None, "{kind}");
        }
        assert_eq!(update_text(None), None);
    }

    #[test]
    fn the_surface_reports_a_tool_call_in_the_shape_a_host_renders() {
        let out = SharedBuf::default();
        let mut surface = AcpSurface::with_writer("ses-7", Box::new(out.clone()));
        surface.tool_started("call-1", "fs.read", "read a.rs", "a.rs", "/w");
        surface.tool_finished("call-1", "fs.read", true, "read a.rs", 12);

        let lines = out.lines();
        assert_eq!(lines[0]["params"]["update"]["sessionUpdate"], "tool_call");
        assert_eq!(lines[0]["params"]["update"]["toolCallId"], "call-1");
        assert_eq!(lines[0]["params"]["update"]["status"], "pending");
        assert_eq!(
            lines[1]["params"]["update"]["sessionUpdate"],
            "tool_call_update"
        );
        assert_eq!(lines[1]["params"]["update"]["status"], "completed");
        assert_eq!(lines[1]["params"]["update"]["rawOutput"]["duration_ms"], 12);
    }

    #[test]
    fn a_failed_tool_call_is_reported_as_failed() {
        let out = SharedBuf::default();
        let mut surface = AcpSurface::with_writer("ses-7", Box::new(out.clone()));
        surface.tool_finished("call-1", "shell.run", false, "exit 1", 4);
        assert_eq!(out.lines()[0]["params"]["update"]["status"], "failed");
    }

    fn approval_prompt(amendment: Option<&str>) -> ApprovalPrompt {
        ApprovalPrompt {
            approval: vikram_contracts::ApprovalId::generate(),
            session: SessionId::new("ses-7"),
            verb: "shell.run".into(),
            resource: "cargo test".into(),
            reason: "runs a process".into(),
            amendment: amendment.map(str::to_owned),
            preview: None,
        }
    }

    #[test]
    fn permission_outcome_maps_only_offered_allows() {
        let prompt = approval_prompt(None);
        let selected = |option: &str| serde_json::json!({"outcome": {"outcome": "selected", "optionId": option}});
        assert_eq!(
            permission_outcome(&selected("allow_once"), &prompt),
            (true, false)
        );
        // Without a scope proposal there is nothing to persist: allow once.
        assert_eq!(
            permission_outcome(&selected("allow_always"), &prompt),
            (true, false)
        );
        let scoped = approval_prompt(Some("scope"));
        assert_eq!(
            permission_outcome(&selected("allow_always"), &scoped),
            (true, true)
        );
        for value in [
            serde_json::json!({"outcome": {"outcome": "selected", "optionId": "bogus"}}),
            serde_json::json!({"outcome": {"outcome": "cancelled"}}),
            serde_json::json!({"outcome": {"outcome": "selected"}}),
            serde_json::json!({"not": "a permission result"}),
        ] {
            assert_eq!(
                permission_outcome(&value, &prompt),
                (false, false),
                "{value}"
            );
        }
    }

    #[test]
    fn a_surface_without_a_link_cannot_answer_and_refuses() {
        let out = SharedBuf::default();
        let mut surface = AcpSurface::with_writer("ses-7", Box::new(out));
        assert!(!surface.can_answer_approvals());
        assert_eq!(
            surface.approval_answer(&approval_prompt(None)),
            (false, false)
        );
    }

    #[test]
    fn a_surface_with_a_link_can_answer_approvals() {
        let surface = AcpSurface::with_link("ses-7", link());
        assert!(surface.can_answer_approvals());
    }

    #[test]
    fn a_prompt_message_joins_text_and_carries_images() {
        use vikram_contracts::message::Block;

        let text_only = prompt_message(&[ContentBlock::text("one"), ContentBlock::text("two")])
            .expect("text prompt");
        assert_eq!(text_only.blocks.len(), 1, "{text_only:?}");
        assert!(matches!(&text_only.blocks[0], Block::Text { text, .. } if text == "one\ntwo"));

        let image_only =
            prompt_message(&[ContentBlock::image("aGk=", "image/png")]).expect("image prompt");
        assert!(image_only.blocks.len() >= 2, "{image_only:?}");
        assert!(
            matches!(&image_only.blocks[0], Block::Text { text, .. } if text == "[image attachment]")
        );
        assert!(
            matches!(&image_only.blocks[1], Block::Image { source, .. } if matches!(source, ImageSource::Data { media_type, data } if media_type == "image/png" && data == "aGk="))
        );

        let mixed = prompt_message(&[
            ContentBlock::text("describe"),
            ContentBlock::image("aGk=", "image/jpeg"),
        ])
        .expect("mixed prompt");
        assert!(matches!(&mixed.blocks[0], Block::Text { text, .. } if text == "describe"));
        assert!(matches!(&mixed.blocks[1], Block::Image { .. }));

        assert!(prompt_message(&[]).is_err(), "an empty prompt is refused");
        let unusable = prompt_message(&[ContentBlock {
            kind: "image".into(),
            text: None,
            data: None,
            mime_type: None,
        }]);
        assert!(
            unusable.is_err(),
            "an image block without data or media type carries nothing: {unusable:?}"
        );
    }
}
