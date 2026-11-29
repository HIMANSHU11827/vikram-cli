//! `vikram acp serve` — the Agent Client Protocol on stdio, for IDE hosts.
//!
//! The protocol lives in `vikram-acp`; this module is the host: it answers `initialize`,
//! `session/new` and `session/prompt`, runs each prompt as a real Vikram turn on a real session,
//! and streams the answer back as `session/update` notifications.
//!
//! What this cannot do, because the crate's server loop is a sequential reader and the agent has
//! no channel to the client:
//!
//! - `session/cancel` is dropped before any handler sees it (the loop discards notifications), and
//!   no line is read while a prompt is running, so a turn cannot be interrupted from the editor.
//! - agent→client requests (`session/request_permission`, `fs/*`, `terminal/*`) cannot be sent,
//!   so approvals are answered by the runtime's own posture: an `ask` posture is downgraded to
//!   `unattended`, which runs workspace commands and refuses prompts and network writes.
//! - `cwd` from `session/new` is not applied; the runtime confines every session to the workspace
//!   root in its configuration.

use crate::chat::{self, Outcome, TurnSurface};
use std::io::Write;
use vikram_acp::{AcpServer, InitializeParams, NewSessionParams, PromptParams};
use vikram_contracts::SessionId;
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
    AcpServer::new("vikram")
        .run(|method, params| host.dispatch(&async_rt, method, params))
        .map_err(|err| format!("acp serve: {err}"))
}

/// The runtime and its event stream, kept for the life of the process so consecutive prompts are
/// turns on one session rather than a new runtime per keystroke.
struct Agent {
    /// Held so the runtime outlives every turn it serves; the handle below is what the turns use.
    _runtime: Runtime,
    handle: RuntimeHandle,
    events: tokio::sync::broadcast::Receiver<RuntimeEvent>,
}

struct Host {
    config: Config,
    agent: Option<Agent>,
}

impl Host {
    fn new(config: Config) -> Self {
        Self {
            config,
            agent: None,
        }
    }

    fn dispatch(
        &mut self,
        async_rt: &tokio::runtime::Runtime,
        method: &str,
        params: Option<serde_json::Value>,
    ) -> (Option<serde_json::Value>, Option<vikram_acp::JsonRpcError>) {
        match method {
            "initialize" => (Some(initialize(params)), None),
            "session/new" => match self.new_session(async_rt, params) {
                Ok(result) => (Some(result), None),
                Err(err) => (None, Some(server_error(err))),
            },
            "session/prompt" => match self.prompt(async_rt, params) {
                Ok(result) => (Some(result), None),
                Err(err) => (None, Some(err)),
            },
            // A host may send `session/cancel` as a notification, which the server loop drops
            // before it reaches here. Answering it when it arrives with an id is still better than
            // an unknown-method error.
            "session/cancel" => (
                None,
                Some(vikram_acp::JsonRpcError {
                    code: -32601,
                    message: "session/cancel cannot be honoured: this agent reads one request at \
                              a time, so a running turn cannot be interrupted"
                        .into(),
                    data: None,
                }),
            ),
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
            self.agent = Some(Agent {
                _runtime: runtime,
                handle,
                events,
            });
        }
        Ok(self.agent.as_mut().expect("started above"))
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
        let session = agent
            .handle
            .create_session(Some(session_title(&params.cwd)))
            .map_err(|err| err.to_string())?;
        Ok(serde_json::json!({"sessionId": session.as_str()}))
    }

    fn prompt(
        &mut self,
        async_rt: &tokio::runtime::Runtime,
        params: Option<serde_json::Value>,
    ) -> Result<serde_json::Value, vikram_acp::JsonRpcError> {
        let Some(value) = params else {
            return Err(invalid_params("session/prompt needs params"));
        };
        let params: PromptParams = serde_json::from_value(value)
            .map_err(|err| invalid_params(&format!("invalid session/prompt params: {err}")))?;
        let text = params
            .prompt
            .iter()
            .filter_map(|block| block.text.as_deref())
            .collect::<Vec<_>>()
            .join("\n");
        if text.trim().is_empty() {
            return Err(invalid_params("session/prompt carried no text"));
        }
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
            .handle
            .snapshot()
            .sessions
            .iter()
            .any(|known| known.id == session)
        {
            return Err(invalid_params(&format!(
                "unknown session `{session}`; call session/new first"
            )));
        }
        let mut surface = AcpSurface::new(session.as_str());
        let outcome = async_rt
            .block_on(chat::drive_turn(
                &agent.handle,
                &session,
                text,
                &mut agent.events,
                &mut surface,
            ))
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
            Outcome::Incomplete => Err(internal_error(
                "the turn ended before it reached a terminal state",
            )),
        }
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
            "promptCapabilities": {"image": false, "audio": false, "embeddedContext": false},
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

/// The turn's answer as the host sees it: `session/update` notifications, one per event.
struct AcpSurface {
    out: Box<dyn Write>,
    session: String,
}

impl AcpSurface {
    fn new(session: &str) -> Self {
        Self {
            out: Box::new(std::io::stdout()),
            session: session.to_owned(),
        }
    }

    #[cfg(test)]
    fn with_writer(session: &str, out: Box<dyn Write>) -> Self {
        Self {
            out,
            session: session.to_owned(),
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

    fn approval_refused(&mut self, prompt: &ApprovalPrompt) {
        // Nothing is reading an approval, and ACP's permission round-trip needs a bidirectional
        // channel this server does not have. The refusal is reported where an operator can see it.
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

    #[test]
    fn initialize_announces_the_protocol_and_the_agent() {
        let (result, error) = host().dispatch(&rt(), "initialize", None);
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
        );
        assert_eq!(result.unwrap()["protocolVersion"], PROTOCOL_VERSION);
    }

    #[test]
    fn initialize_does_not_start_a_runtime() {
        let mut host = host();
        host.dispatch(&rt(), "initialize", None);
        assert!(
            host.agent.is_none(),
            "booting a runtime on connect would spend a provider request before the first prompt"
        );
    }

    #[test]
    fn an_unknown_method_is_method_not_found() {
        let (result, error) = host().dispatch(&rt(), "session/fork", None);
        assert!(result.is_none());
        assert_eq!(error.unwrap().code, -32601);
    }

    #[test]
    fn cancel_is_reported_as_unsupported_rather_than_silently_accepted() {
        let (result, error) = host().dispatch(&rt(), "session/cancel", None);
        let error = error.expect("cancel cannot be honoured");
        assert_eq!(error.code, -32601);
        assert!(
            error.message.contains("cannot be interrupted"),
            "{}",
            error.message
        );
        assert!(
            result.is_none(),
            "a JSON-RPC response carries a result or an error, never both"
        );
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
        let (_result, error) = host.dispatch(&rt(), "session/prompt", None);
        assert_eq!(error.unwrap().code, -32602);
    }

    #[test]
    fn a_prompt_without_text_is_invalid() {
        let mut host = host();
        let (_result, error) = host.dispatch(
            &rt(),
            "session/prompt",
            Some(serde_json::json!({"sessionId": "ses-1", "prompt": []})),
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
}
