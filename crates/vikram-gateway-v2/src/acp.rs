//! ACP (Agent Client Protocol) JSON-RPC 2.0 handler and async stdio/duplex loop.

use crate::Result;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{Mutex, broadcast, mpsc};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};
use uuid::Uuid;
use vikram_kernel::{
    ApprovalDecision, DeliveryMode, Event, EventBus, EventMsg, KernelStore, Op, Submission,
    TokenUsage, TurnOutcome, now_ms,
};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcpSession {
    pub session_id: String,
    pub cwd: Option<PathBuf>,
    pub epoch: u64,
    pub created_ms: u64,
}

#[derive(Debug, Deserialize)]
struct JsonRpcRequest {
    jsonrpc: Option<String>,
    #[serde(default)]
    id: Option<Value>,
    method: String,
    #[serde(default)]
    params: Value,
}

/// Async JSON-RPC 2.0 handler for ACP (`initialize`, `session/new`,
/// `session/prompt`, `session/cancel`).
#[derive(Clone)]
pub struct AcpHandler {
    submit_tx: mpsc::Sender<Submission>,
    sessions: Arc<Mutex<HashMap<String, AcpSession>>>,
    active_prompts: Arc<Mutex<HashMap<String, String>>>,
    event_bus: Option<EventBus>,
    goal_store: Option<KernelStore>,
}

impl AcpHandler {
    pub fn new(submit_tx: mpsc::Sender<Submission>) -> Self {
        Self {
            submit_tx,
            sessions: Arc::new(Mutex::new(HashMap::new())),
            active_prompts: Arc::new(Mutex::new(HashMap::new())),
            event_bus: None,
            goal_store: None,
        }
    }

    pub fn with_event_bus(mut self, bus: EventBus) -> Self {
        self.event_bus = Some(bus);
        self
    }

    /// Wires a kernel store so `vikram/session/goal/status` reports persisted session goals.
    pub fn with_goal_store(mut self, store: KernelStore) -> Self {
        self.goal_store = Some(store);
        self
    }

    pub async fn session(&self, session_id: &str) -> Option<AcpSession> {
        let guard = self.sessions.lock().await;
        guard.get(session_id).cloned()
    }

    /// Processes a single newline-delimited JSON-RPC 2.0 request line and
    /// returns the serialized JSON-RPC 2.0 response (or empty string for notifications).
    pub async fn handle_line(&self, line: &str) -> String {
        let req: JsonRpcRequest = match serde_json::from_str(line) {
            Ok(req) => req,
            Err(err) => {
                return serialize_error(Value::Null, -32700, &format!("parse error: {err}"));
            }
        };

        let is_notification = req.id.is_none();
        let id = req.id.clone().unwrap_or(Value::Null);

        if req.jsonrpc.as_deref() != Some("2.0") {
            return serialize_error(id, -32600, "invalid request: jsonrpc must be \"2.0\"");
        }

        let response = match req.method.as_str() {
            "initialize" => Ok(json!({
                "protocolVersion": 1,
                "agentInfo": {
                    "name": "vikram",
                    "version": env!("CARGO_PKG_VERSION"),
                },
                "agentCapabilities": {
                    "loadSession": false,
                }
            })),
            "session/new" => self.handle_session_new(&req.params).await,
            "session/prompt" => {
                self.handle_session_prompt(&req.params, CancellationToken::new())
                    .await
            }
            "session/cancel" => self.handle_session_cancel(&req.params).await,
            "session/answer" => self.handle_session_answer(&req.params).await,
            "session/approve" => self.handle_session_approve(&req.params).await,
            "vikram/session/safety/status"
            | "vikram/session/goal/status"
            | "vikram/session/queue/status" => {
                self.handle_extension_status(req.method.as_str(), &req.params)
                    .await
            }
            other => Err((-32601, format!("method not found: {other}"))),
        };

        if is_notification {
            return String::new();
        }

        match response {
            Ok(result) => serialize_result(id, result),
            Err((code, message)) => serialize_error(id, code, &message),
        }
    }

    async fn handle_prompt_request(
        &self,
        req: &JsonRpcRequest,
        cancel: CancellationToken,
    ) -> Option<String> {
        let is_notification = req.id.is_none();
        let id = req.id.clone().unwrap_or(Value::Null);
        let response = self.handle_session_prompt(&req.params, cancel).await;
        if is_notification {
            return None;
        }
        Some(match response {
            Ok(result) => serialize_result(id, result),
            Err((code, message)) => serialize_error(id, code, &message),
        })
    }

    async fn handle_session_new(
        &self,
        params: &Value,
    ) -> std::result::Result<Value, (i64, String)> {
        // ACP lets clients request per-session MCP servers; this server cannot
        // launch them, so fail loudly instead of silently running without the
        // tools the client asked for.
        match params.get("mcpServers") {
            None | Some(Value::Null) => {}
            Some(Value::Array(servers)) if servers.is_empty() => {}
            Some(Value::Array(_)) => {
                return Err((
                    -32602,
                    "mcpServers are not supported by this ACP server; configure MCP servers in Vikram instead"
                        .to_owned(),
                ));
            }
            Some(_) => {
                return Err((
                    -32602,
                    "invalid `mcpServers`: expected an array of MCP server descriptors".to_owned(),
                ));
            }
        }
        let cwd = params
            .get("cwd")
            .and_then(|v| v.as_str())
            .map(PathBuf::from);
        let session_id = format!("acp-{}", Uuid::new_v4());
        let session = AcpSession {
            session_id: session_id.clone(),
            cwd,
            epoch: 0,
            created_ms: now_ms(),
        };

        let mut guard = self.sessions.lock().await;
        guard.insert(session_id.clone(), session);
        Ok(json!({ "sessionId": session_id }))
    }

    async fn handle_session_prompt(
        &self,
        params: &Value,
        cancel: CancellationToken,
    ) -> std::result::Result<Value, (i64, String)> {
        let session_id = extract_session_id(params)
            .ok_or_else(|| (-32602, "missing string field `sessionId`".to_owned()))?;
        let text = extract_prompt_text(params).ok_or_else(|| {
            (
                -32602,
                "missing prompt text in `prompt` or `text`".to_owned(),
            )
        })?;

        let epoch = {
            let guard = self.sessions.lock().await;
            let Some(sess) = guard.get(&session_id) else {
                return Err((-32004, format!("unknown ACP session `{session_id}`")));
            };
            sess.epoch
        };

        let Some(bus) = self.event_bus.clone() else {
            return Err((-32000, "session/prompt requires an event bus".to_owned()));
        };

        let submission_id = format!("sub-{}", Uuid::new_v4());
        {
            let mut active = self.active_prompts.lock().await;
            if active.contains_key(&session_id) {
                return Err((
                    -32000,
                    format!("session already has an active ACP prompt: {session_id}"),
                ));
            }
            active.insert(session_id.clone(), submission_id.clone());
        }

        let result = self
            .wait_for_prompt_turn(bus, session_id.clone(), text, epoch, submission_id, cancel)
            .await;
        self.active_prompts.lock().await.remove(&session_id);
        result
    }

    async fn wait_for_prompt_turn(
        &self,
        bus: EventBus,
        session_id: String,
        text: String,
        epoch: u64,
        submission_id: String,
        cancel: CancellationToken,
    ) -> std::result::Result<Value, (i64, String)> {
        let mut rx = bus.subscribe();
        let sub = Submission {
            id: submission_id,
            session_id: session_id.clone(),
            epoch,
            lease: None,
            op: Op::UserPrompt {
                text,
                delivery: DeliveryMode::Queue,
            },
        };

        tokio::select! {
            _ = cancel.cancelled() => {
                return Err((-32000, "ACP prompt cancelled before submission".to_owned()));
            }
            sent = self.submit_tx.send(sub) => {
                sent.map_err(|_| (-32000, "kernel submission channel closed".to_owned()))?;
            }
        }

        loop {
            let event = tokio::select! {
                _ = cancel.cancelled() => {
                    return Err((-32000, "ACP prompt cancelled".to_owned()));
                }
                recv = rx.recv() => match recv {
                    Ok(event) => event,
                    Err(broadcast::error::RecvError::Lagged(skipped)) => {
                        warn!(skipped, "ACP prompt event subscriber lagged behind EventBus");
                        continue;
                    }
                    Err(broadcast::error::RecvError::Closed) => {
                        return Err((-32000, "event bus closed before turn finished".to_owned()));
                    }
                },
            };
            if event.session_id != session_id || event.epoch < epoch {
                continue;
            }
            if let EventMsg::TurnFinished { outcome, usage } = event.msg {
                return prompt_result_from_outcome(outcome, usage);
            }
        }
    }

    async fn handle_session_cancel(
        &self,
        params: &Value,
    ) -> std::result::Result<Value, (i64, String)> {
        let session_id = extract_session_id(params)
            .ok_or_else(|| (-32602, "missing string field `sessionId`".to_owned()))?;

        let epoch = {
            let mut guard = self.sessions.lock().await;
            let Some(sess) = guard.get_mut(&session_id) else {
                return Err((-32004, format!("unknown ACP session `{session_id}`")));
            };
            sess.epoch = sess.epoch.saturating_add(1);
            sess.epoch
        };

        let sub = Submission {
            id: format!("sub-{}", Uuid::new_v4()),
            session_id: session_id.clone(),
            epoch,
            lease: None,
            op: Op::Interrupt,
        };

        self.submit_tx
            .send(sub)
            .await
            .map_err(|_| (-32000, "kernel submission channel closed".to_owned()))?;

        Ok(json!({
            "canceled": true,
            "sessionId": session_id,
            "epoch": epoch,
        }))
    }

    async fn handle_extension_status(
        &self,
        method: &str,
        params: &Value,
    ) -> std::result::Result<Value, (i64, String)> {
        let session_id = extract_session_id(params)
            .ok_or_else(|| (-32602, "missing string field `sessionId`".to_owned()))?;
        if method == "vikram/session/goal/status"
            && let Some(store) = &self.goal_store
        {
            let goal = vikram_loop::goal::load_session_goal(store, &session_id)
                .await
                .map_err(|err| (-32000, format!("goal store error: {err}")))?;
            let Some(goal) = goal else {
                return Err((
                    -32601,
                    format!("{method} is unavailable: no goal state is available for the session"),
                ));
            };
            return Ok(json!({
                "sessionId": session_id,
                "goalId": goal.goal_id(),
                "completionCondition": goal.completion_condition(),
                "status": goal.status(),
                "epoch": goal.epoch(),
                "verification": goal.verification(),
            }));
        }
        Err((
            -32601,
            format!(
                "{method} is unavailable: no safety/goal/queue provider is wired for this ACP handler"
            ),
        ))
    }

    async fn handle_session_answer(
        &self,
        params: &Value,
    ) -> std::result::Result<Value, (i64, String)> {
        let session_id = extract_session_id(params)
            .ok_or_else(|| (-32602, "missing string field `sessionId`".to_owned()))?;
        let request_id = params
            .get("requestId")
            .or_else(|| params.get("request_id"))
            .and_then(|v| v.as_str())
            .map(str::to_owned)
            .ok_or_else(|| (-32602, "missing string field `requestId`".to_owned()))?;
        let answer = params
            .get("answer")
            .and_then(|v| v.as_str())
            .map(str::to_owned)
            .ok_or_else(|| (-32602, "missing string field `answer`".to_owned()))?;

        let epoch = {
            let guard = self.sessions.lock().await;
            guard
                .get(&session_id)
                .ok_or_else(|| (-32004, format!("unknown session: {session_id}")))?
                .epoch
        };

        let sub = Submission {
            id: Uuid::new_v4().to_string(),
            session_id: session_id.clone(),
            epoch,
            lease: None,
            op: Op::AnswerAskUser {
                request_id: request_id.clone(),
                answer,
            },
        };
        self.submit_tx
            .send(sub)
            .await
            .map_err(|_| (-32000, "kernel submission channel closed".to_owned()))?;

        Ok(json!({ "accepted": true, "sessionId": session_id, "requestId": request_id }))
    }

    async fn handle_session_approve(
        &self,
        params: &Value,
    ) -> std::result::Result<Value, (i64, String)> {
        let session_id = extract_session_id(params)
            .ok_or_else(|| (-32602, "missing string field `sessionId`".to_owned()))?;
        let request_id = params
            .get("requestId")
            .or_else(|| params.get("request_id"))
            .and_then(|v| v.as_str())
            .map(str::to_owned)
            .ok_or_else(|| (-32602, "missing string field `requestId`".to_owned()))?;
        let decision: ApprovalDecision = serde_json::from_value(
            params
                .get("decision")
                .cloned()
                .ok_or_else(|| (-32602, "missing field `decision`".to_owned()))?,
        )
        .map_err(|e| (-32602, format!("invalid approval decision: {e}")))?;

        let epoch = {
            let guard = self.sessions.lock().await;
            guard
                .get(&session_id)
                .ok_or_else(|| (-32004, format!("unknown session: {session_id}")))?
                .epoch
        };

        let sub = Submission {
            id: Uuid::new_v4().to_string(),
            session_id: session_id.clone(),
            epoch,
            lease: None,
            op: Op::Approve {
                request_id: request_id.clone(),
                decision,
            },
        };
        self.submit_tx
            .send(sub)
            .await
            .map_err(|_| (-32000, "kernel submission channel closed".to_owned()))?;

        Ok(json!({ "accepted": true, "sessionId": session_id, "requestId": request_id }))
    }

    /// Runs a newline-delimited JSON-RPC 2.0 loop over any async reader/writer pair
    /// (stdio or `tokio::io::duplex`) until EOF or cancellation.
    ///
    /// If an `EventBus` was configured via `with_event_bus`, streams matching session
    /// events as JSON-RPC 2.0 `session/update` notifications concurrently.
    pub async fn serve_stdio<R, W>(
        &self,
        reader: R,
        writer: W,
        cancel: CancellationToken,
    ) -> Result<()>
    where
        R: AsyncRead + Unpin,
        W: AsyncWrite + Unpin,
    {
        self.serve_stdio_with_bus(reader, writer, cancel, self.event_bus.clone())
            .await
    }

    /// Runs the ACP stdio loop with an explicit optional `EventBus` for streaming
    /// `session/update` notifications.
    pub async fn serve_stdio_with_bus<R, W>(
        &self,
        reader: R,
        mut writer: W,
        cancel: CancellationToken,
        bus: Option<EventBus>,
    ) -> Result<()>
    where
        R: AsyncRead + Unpin,
        W: AsyncWrite + Unpin,
    {
        let mut lines = BufReader::new(reader).lines();
        let mut rx = bus.as_ref().map(EventBus::subscribe);
        let (out_tx, mut out_rx) = mpsc::unbounded_channel::<String>();
        let task_cancel = cancel.child_token();
        let mut prompt_tasks = JoinSet::new();

        enum LoopEvent {
            Line(std::io::Result<Option<String>>),
            Bus(std::result::Result<Event, broadcast::error::RecvError>),
            Out(Option<String>),
        }

        let serve_result: Result<()> = async {
            loop {
                let bus_event = async {
                    match rx.as_mut() {
                        Some(bus_rx) => LoopEvent::Bus(bus_rx.recv().await),
                        None => std::future::pending::<LoopEvent>().await,
                    }
                };
                let next = tokio::select! {
                    _ = cancel.cancelled() => {
                        debug!("ACP stdio loop cancelled");
                        break;
                    }
                    res = lines.next_line() => LoopEvent::Line(res),
                    out = out_rx.recv() => LoopEvent::Out(out),
                    evt = bus_event => evt,
                };

                match next {
                    LoopEvent::Line(res) => {
                        let Some(line) = res? else {
                            break;
                        };
                        if line.trim().is_empty() {
                            continue;
                        }

                        let prompt_req =
                            serde_json::from_str::<JsonRpcRequest>(&line)
                                .ok()
                                .filter(|req| {
                                    req.jsonrpc.as_deref() == Some("2.0")
                                        && req.method == "session/prompt"
                                });
                        if let Some(req) = prompt_req {
                            let handler = if self.event_bus.is_some() {
                                self.clone()
                            } else if let Some(bus) = bus.clone() {
                                self.clone().with_event_bus(bus)
                            } else {
                                self.clone()
                            };
                            let out_tx = out_tx.clone();
                            let task_cancel = task_cancel.clone();
                            let _ = prompt_tasks.spawn(async move {
                                let task_cancel_for_handler = task_cancel.clone();
                                if let Some(reply) = handler
                                    .handle_prompt_request(&req, task_cancel_for_handler)
                                    .await
                                    && !task_cancel.is_cancelled()
                                {
                                    let _ = out_tx.send(reply);
                                }
                            });
                            continue;
                        }

                        let reply = self.handle_line(&line).await;
                        if reply.is_empty() {
                            continue;
                        }
                        write_json_line(&mut writer, &reply).await?;
                    }
                    LoopEvent::Bus(Ok(event)) => {
                        let known_session = {
                            let guard = self.sessions.lock().await;
                            guard.contains_key(&event.session_id)
                        };
                        if !known_session {
                            continue;
                        }
                        let Some(notification) = event_to_acp_notification(&event) else {
                            continue;
                        };
                        let serialized = serde_json::to_string(&notification)?;
                        write_json_line(&mut writer, &serialized).await?;
                    }
                    LoopEvent::Bus(Err(broadcast::error::RecvError::Lagged(skipped))) => {
                        warn!(skipped, "ACP event subscriber lagged behind EventBus");
                    }
                    LoopEvent::Bus(Err(broadcast::error::RecvError::Closed)) => {
                        rx = None;
                    }
                    LoopEvent::Out(Some(line)) => {
                        write_json_line(&mut writer, &line).await?;
                    }
                    LoopEvent::Out(None) => {}
                }
            }
            Ok(())
        }
        .await;

        task_cancel.cancel();
        while prompt_tasks.join_next().await.is_some() {}
        serve_result
    }
}

async fn write_json_line<W: AsyncWrite + Unpin>(writer: &mut W, line: &str) -> Result<()> {
    writer.write_all(line.as_bytes()).await?;
    writer.write_all(b"\n").await?;
    writer.flush().await?;
    Ok(())
}

fn prompt_result_from_outcome(
    outcome: TurnOutcome,
    usage: TokenUsage,
) -> std::result::Result<Value, (i64, String)> {
    let stop_reason = match outcome {
        TurnOutcome::Completed => "end_turn",
        TurnOutcome::Cancelled => "cancelled",
        TurnOutcome::Refused => "refusal",
        TurnOutcome::BudgetExhausted { reason } => {
            let lower = reason.to_ascii_lowercase();
            if lower.contains("truncat")
                || lower.contains("token")
                || lower.contains("context overflow")
            {
                "max_tokens"
            } else {
                "max_turn_requests"
            }
        }
        TurnOutcome::Failed { error } => {
            return Err((-32000, format!("prompt failed: {error}")));
        }
    };
    let mut result = json!({ "stopReason": stop_reason });
    if usage.total_tokens() > 0 {
        result["usage"] = usage_to_acp_json(usage);
    }
    Ok(result)
}

fn usage_to_acp_json(usage: TokenUsage) -> Value {
    let mut map = serde_json::Map::new();
    map.insert("inputTokens".to_owned(), json!(usage.input_tokens));
    map.insert("outputTokens".to_owned(), json!(usage.output_tokens));
    map.insert("totalTokens".to_owned(), json!(usage.total_tokens()));
    if usage.reasoning_tokens > 0 {
        map.insert("thoughtTokens".to_owned(), json!(usage.reasoning_tokens));
    }
    if usage.cache_read_tokens > 0 {
        map.insert(
            "cachedReadTokens".to_owned(),
            json!(usage.cache_read_tokens),
        );
    }
    if usage.cache_write_tokens > 0 {
        map.insert(
            "cachedWriteTokens".to_owned(),
            json!(usage.cache_write_tokens),
        );
    }
    Value::Object(map)
}

fn event_to_acp_notification(event: &Event) -> Option<Value> {
    let update = match &event.msg {
        EventMsg::TextDelta { text } => json!({
            "sessionUpdate": "agent_message_chunk",
            "content": { "type": "text", "text": text },
            "text": text,
        }),
        EventMsg::ToolCallStarted {
            call_id,
            tool,
            effect_class,
            summary,
            ..
        } => json!({
            "sessionUpdate": "tool_call",
            "toolCallId": call_id,
            "title": summary.as_deref().unwrap_or(tool),
            "tool": tool,
            "effectClass": effect_class,
            "status": "in_progress",
        }),
        EventMsg::ToolCallCompleted {
            call_id,
            tool,
            ok,
            duration_ms,
            artifact_uri,
            ..
        } => json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": call_id,
            "tool": tool,
            "status": if *ok { "completed" } else { "failed" },
            "ok": ok,
            "durationMs": duration_ms,
            "artifactUri": artifact_uri,
        }),
        EventMsg::TurnFinished { outcome, usage } => json!({
            "sessionUpdate": "turn_finished",
            "outcome": outcome,
            "usage": usage,
        }),
        EventMsg::EntityActivity(ev) => json!({
            "sessionUpdate": "entity_activity",
            "entityId": ev.entity_id,
            "displayName": ev.display_name,
            "entityType": ev.entity_type,
            "activity": ev.activity,
            "task": ev.task,
            "timestampMs": ev.timestamp_ms,
        }),
        EventMsg::TaskUpdated {
            task_id,
            title,
            state,
            error,
        } => json!({
            "sessionUpdate": "task_updated",
            "taskId": task_id,
            "title": title,
            "state": state,
            "error": error,
        }),
        EventMsg::ReminderDue {
            commitment_id,
            text,
            due_at,
        } => json!({
            "sessionUpdate": "reminder_due",
            "commitmentId": commitment_id,
            "text": text,
            "dueAt": due_at,
        }),
        EventMsg::ApprovalRequested {
            request_id,
            tool,
            preview,
        } => json!({
            "sessionUpdate": "approval_requested",
            "requestId": request_id,
            "tool": tool,
            "preview": preview,
        }),
        EventMsg::AskUserRequested {
            request_id,
            question,
            choices,
        } => json!({
            "sessionUpdate": "ask_user_requested",
            "requestId": request_id,
            "question": question,
            "choices": choices,
        }),
        EventMsg::RegistryChanged { .. }
        | EventMsg::LiveViewportUpdated { .. }
        | EventMsg::LiveViewportClosed => return None,
        _ => return None,
    };

    Some(json!({
        "jsonrpc": "2.0",
        "method": "session/update",
        "params": {
            "sessionId": event.session_id,
            "epoch": event.epoch,
            "seq": event.seq,
            "update": update,
        }
    }))
}

fn extract_session_id(params: &Value) -> Option<String> {
    params
        .get("sessionId")
        .or_else(|| params.get("session_id"))
        .and_then(|v| v.as_str())
        .map(str::to_owned)
}

fn extract_prompt_text(params: &Value) -> Option<String> {
    if let Some(prompt) = params.get("prompt") {
        if let Some(s) = prompt.as_str() {
            return Some(s.to_owned());
        }
        if let Some(arr) = prompt.as_array() {
            let joined: Vec<&str> = arr
                .iter()
                .filter_map(|item| item.get("text").and_then(|t| t.as_str()))
                .collect();
            if !joined.is_empty() {
                return Some(joined.join("\n"));
            }
        }
    }
    params
        .get("text")
        .and_then(|v| v.as_str())
        .map(str::to_owned)
}

fn serialize_result(id: Value, result: Value) -> String {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result,
    })
    .to_string()
}

fn serialize_error(id: Value, code: i64, message: &str) -> String {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message,
        }
    })
    .to_string()
}

#[cfg(test)]
mod task_updated_notification_tests {
    use super::*;
    use vikram_kernel::EventMsg;

    #[test]
    fn task_updated_maps_to_task_updated_session_update() {
        let event = Event {
            msg: EventMsg::TaskUpdated {
                task_id: "t-1".into(),
                title: "Refactor inbox".into(),
                state: "running".into(),
                error: None,
            },
            session_id: "ses-a".into(),
            epoch: 1,
            seq: 3,
            ts_ms: 0,
        };
        let n = event_to_acp_notification(&event).expect("notification");
        let update = &n["params"]["update"];
        assert_eq!(update["sessionUpdate"], "task_updated");
        assert_eq!(update["taskId"], "t-1");
        assert_eq!(update["title"], "Refactor inbox");
        assert_eq!(update["state"], "running");
        assert!(update["error"].is_null());
    }

    #[tokio::test]
    async fn session_new_rejects_unsupported_mcp_servers_but_accepts_empty() {
        let (tx, _rx) = mpsc::channel(8);
        let handler = AcpHandler::new(tx);

        let rejected = handler
            .handle_line(
                r#"{"jsonrpc":"2.0","id":1,"method":"session/new","params":{"cwd":"/tmp","mcpServers":[{"name":"fs","command":"node"}]}}"#,
            )
            .await;
        let rejected: Value = serde_json::from_str(&rejected).expect("json");
        assert_eq!(rejected["error"]["code"], -32602);
        assert!(
            rejected["error"]["message"]
                .as_str()
                .unwrap_or_default()
                .contains("mcpServers are not supported")
        );

        let invalid = handler
            .handle_line(
                r#"{"jsonrpc":"2.0","id":2,"method":"session/new","params":{"cwd":"/tmp","mcpServers":"fs"}}"#,
            )
            .await;
        let invalid: Value = serde_json::from_str(&invalid).expect("json");
        assert_eq!(invalid["error"]["code"], -32602);

        let accepted = handler
            .handle_line(
                r#"{"jsonrpc":"2.0","id":3,"method":"session/new","params":{"cwd":"/tmp","mcpServers":[]}}"#,
            )
            .await;
        let accepted: Value = serde_json::from_str(&accepted).expect("json");
        assert!(accepted["result"]["sessionId"].as_str().is_some());
    }
}
