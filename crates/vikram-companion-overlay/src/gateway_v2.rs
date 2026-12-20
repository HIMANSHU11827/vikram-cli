//! V3 Gateway v2 SSE bridge: connects the overlay directly to `vikram serve` / `vikram web`
//! (`/v2/events`) over a synchronous HTTP/1.1 `GET` stream on `std::net::TcpStream`.
//!
//! # Wire format
//!
//! `vikram-gateway-v2` serves Server-Sent Events (`Content-Type: text/event-stream`) where each
//! frame is `data: <json>\n\n` and `<json>` is a serialized `vikram_kernel::protocol::Event`:
//! ```json
//! {
//!   "seq": 7,
//!   "session_id": "ses-1",
//!   "epoch": 3,
//!   "ts_ms": 1700000000000,
//!   "msg": { "kind": "turn_started" }
//! }
//! ```
//! This module also accepts envelopes carrying `event_type` / `type` + `payload` for forward
//! compatibility, maps every decoded event into [`WireEvent`] (and therefore into [`CompanionState`],
//! the speech bubble, and the plan card via [`crate::bridge`] and [`crate::stream`]), and
//! reconnects with the same [`Sessions`] / [`Backoff`] schedule used by [`crate::bridge`].

use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use calloop::channel::Sender;
use serde_json::Value;
use vikram_companion::CompanionState;
use vikram_contracts::{ApprovalId, SessionId, ToolCallId, TurnId};
use vikram_link::wire::{ApprovalRow, EventKind, WireEvent, WireLevel};
use vikram_runtime::types::{PlanStepView, PlanView, TurnOutcome, TurnState};

use crate::bridge::{self, BACKOFF_CAP_MS, BridgeState, LinkEvent, Sessions, now_ms, redact_url};

/// Default V3 Gateway v2 SSE endpoint (`vikram serve` / `vikram web`).
pub const DEFAULT_GATEWAY_V2_URL: &str = "http://127.0.0.1:4096/v2/events";

/// How long one TCP connect may take before it counts as a failed attempt.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);

/// How long the HTTP response headers may take.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);

/// How long one socket read waits before checking whether the thread was told to stop.
const READ_TICK: Duration = Duration::from_millis(250);

/// Maximum HTTP response header block we will buffer before rejecting a malformed server.
const MAX_HEADER_BYTES: usize = 16 * 1024;

/// Parsed `http://host[:port][/path[?query]]` target.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HttpTarget {
    pub host: String,
    pub port: u16,
    pub host_header: String,
    pub path_and_query: String,
}

/// Parse an `http://` URL into host, port, `Host` header, and request target.
///
/// Only plain `http://` is supported by the synchronous `TcpStream` client.
pub fn parse_http_url(url: &str) -> Result<HttpTarget, String> {
    let trimmed = url.trim();
    let rest = trimmed
        .strip_prefix("http://")
        .ok_or_else(|| format!("expected an http:// URL, got {}", redact_url(trimmed)))?;
    // Drop any `#fragment` — never sent over HTTP.
    let before_fragment = rest.split('#').next().unwrap_or(rest);
    let (authority, path_and_query) = match before_fragment.find(['/', '?']) {
        Some(idx) => {
            let (auth, tail) = before_fragment.split_at(idx);
            let pq = if tail.starts_with('?') {
                format!("/{tail}")
            } else {
                tail.to_owned()
            };
            (auth, pq)
        }
        None => (before_fragment, "/".to_owned()),
    };
    // Strip any `user:pass@` prefix; auth uses Bearer header.
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    if host_port.is_empty() {
        return Err(format!("missing host in URL {}", redact_url(trimmed)));
    }
    let (host, port) = if let Some(after_open) = host_port.strip_prefix('[') {
        let Some((ipv6, remainder)) = after_open.split_once(']') else {
            return Err(format!(
                "unterminated IPv6 host in URL {}",
                redact_url(trimmed)
            ));
        };
        if ipv6.is_empty() {
            return Err(format!("empty IPv6 host in URL {}", redact_url(trimmed)));
        }
        let port = if remainder.is_empty() {
            80
        } else if let Some(port_str) = remainder.strip_prefix(':') {
            port_str
                .parse::<u16>()
                .map_err(|_| format!("invalid port in URL {}", redact_url(trimmed)))?
        } else {
            return Err(format!("invalid authority in URL {}", redact_url(trimmed)));
        };
        (ipv6.to_owned(), port)
    } else if let Some((h, port_str)) = host_port.rsplit_once(':') {
        if h.is_empty() {
            return Err(format!("missing host in URL {}", redact_url(trimmed)));
        }
        let port = port_str
            .parse::<u16>()
            .map_err(|_| format!("invalid port in URL {}", redact_url(trimmed)))?;
        (h.to_owned(), port)
    } else {
        (host_port.to_owned(), 80)
    };

    Ok(HttpTarget {
        host,
        port,
        host_header: host_port.to_owned(),
        path_and_query,
    })
}

/// One complete Server-Sent Events frame (`data:` lines joined by `\n`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SseFrame {
    pub event: Option<String>,
    pub data: String,
}

/// Incremental SSE line/frame parser (`data: {...}\n\n`).
#[derive(Clone, Debug, Default)]
pub struct SseParser {
    line_buf: Vec<u8>,
    event: Option<String>,
    data_lines: Vec<String>,
}

impl SseParser {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed raw bytes from the HTTP body and return any complete SSE frames.
    pub fn push_bytes(&mut self, bytes: &[u8]) -> Vec<SseFrame> {
        let mut frames = Vec::new();
        for &b in bytes {
            if b == b'\n' {
                if self.line_buf.last() == Some(&b'\r') {
                    self.line_buf.pop();
                }
                let line = String::from_utf8_lossy(&self.line_buf).into_owned();
                self.line_buf.clear();
                self.process_line(&line, &mut frames);
            } else {
                self.line_buf.push(b);
            }
        }
        frames
    }

    fn process_line(&mut self, line: &str, out: &mut Vec<SseFrame>) {
        if line.is_empty() {
            if !self.data_lines.is_empty() {
                out.push(SseFrame {
                    event: self.event.take(),
                    data: self.data_lines.join("\n"),
                });
                self.data_lines.clear();
            } else {
                self.event = None;
            }
            return;
        }
        if line.starts_with(':') {
            return;
        }
        let (field, value) = match line.split_once(':') {
            Some((f, v)) => (f, v.strip_prefix(' ').unwrap_or(v)),
            None => (line, ""),
        };
        match field {
            "data" => self.data_lines.push(value.to_owned()),
            "event" => self.event = Some(value.to_owned()),
            _ => {}
        }
    }
}

/// Incremental HTTP/1.1 `Transfer-Encoding: chunked` body decoder.
#[derive(Clone, Debug, Default)]
struct ChunkedDecoder {
    buf: Vec<u8>,
    remaining: Option<usize>,
    expect_crlf: bool,
    done: bool,
}

impl ChunkedDecoder {
    fn push(&mut self, bytes: &[u8]) -> Result<Vec<u8>, String> {
        if self.done {
            return Ok(Vec::new());
        }
        self.buf.extend_from_slice(bytes);
        let mut out = Vec::new();
        loop {
            if self.expect_crlf {
                if self.buf.len() < 2 {
                    break;
                }
                if &self.buf[..2] == b"\r\n" {
                    self.buf.drain(..2);
                } else if self.buf[0] == b'\n' {
                    self.buf.drain(..1);
                } else {
                    return Err("malformed chunk terminator".to_owned());
                }
                self.expect_crlf = false;
            }
            if let Some(rem) = self.remaining {
                if self.buf.is_empty() {
                    break;
                }
                let take = rem.min(self.buf.len());
                out.extend_from_slice(&self.buf[..take]);
                self.buf.drain(..take);
                let left = rem - take;
                if left == 0 {
                    self.remaining = None;
                    self.expect_crlf = true;
                } else {
                    self.remaining = Some(left);
                    break;
                }
            } else {
                let Some(pos) = self.buf.windows(2).position(|w| w == b"\r\n") else {
                    break;
                };
                let size_line = String::from_utf8_lossy(&self.buf[..pos]);
                let hex = size_line.split(';').next().unwrap_or("").trim();
                let size = usize::from_str_radix(hex, 16)
                    .map_err(|_| format!("invalid chunk size {hex:?}"))?;
                self.buf.drain(..pos + 2);
                if size == 0 {
                    self.done = true;
                    break;
                }
                self.remaining = Some(size);
            }
        }
        Ok(out)
    }
}

/// Decode one Gateway v2 SSE `data` JSON payload into a [`WireEvent`].
///
/// Returns `Ok(None)` for keep-alive / empty payloads that carry no event.
pub fn decode_sse_event(data: &str) -> Result<Option<WireEvent>, String> {
    let trimmed = data.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let root: Value = serde_json::from_str(trimmed).map_err(|e| e.to_string())?;
    let ts_ms = root
        .get("ts_ms")
        .and_then(Value::as_u64)
        .unwrap_or_else(now_ms);
    let session_id = root
        .get("session_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("gateway-v2")
        .to_owned();
    let epoch = root.get("epoch").and_then(Value::as_u64).unwrap_or(0);
    let turn_id = root
        .get("turn_id")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| format!("epoch-{epoch}"));

    // Primary V3 format: `{ seq, session_id, epoch, ts_ms, msg: { kind: "...", ... } }`.
    // Fallback format: `{ event_type | type: "...", payload: { ... } }`.
    let (kind, payload) = if let Some(msg) = root.get("msg") {
        let kind = msg
            .get("kind")
            .and_then(Value::as_str)
            .ok_or_else(|| "missing msg.kind in gateway v2 event".to_owned())?;
        (kind, msg)
    } else if let Some(kind) = root
        .get("event_type")
        .or_else(|| root.get("type"))
        .and_then(Value::as_str)
    {
        let payload = root.get("payload").unwrap_or(&root);
        (kind, payload)
    } else {
        return Err("missing msg.kind or event_type in gateway v2 event".to_owned());
    };

    let event = map_event_kind(kind, payload, &session_id, &turn_id)?;
    Ok(Some(WireEvent { event, ts_ms }))
}

fn str_field<'a>(obj: &'a Value, keys: &[&str]) -> &'a str {
    for key in keys {
        if let Some(s) = obj.get(*key).and_then(Value::as_str) {
            return s;
        }
    }
    ""
}

fn map_turn_outcome(value: Option<&Value>) -> TurnOutcome {
    let Some(val) = value else {
        return TurnOutcome::Completed;
    };
    let name = if let Some(s) = val.as_str() {
        s
    } else if let Some(s) = val.get("outcome").and_then(Value::as_str) {
        s
    } else {
        return TurnOutcome::Failed;
    };
    match name.to_ascii_lowercase().as_str() {
        "completed" => TurnOutcome::Completed,
        "truncated" => TurnOutcome::Truncated,
        "cancelled" | "canceled" => TurnOutcome::Cancelled,
        "refused" => TurnOutcome::Refused,
        "budget_exhausted" | "budgetexhausted" => TurnOutcome::BudgetExhausted,
        "prompt_timeout" | "prompttimeout" => TurnOutcome::PromptTimeout,
        "indeterminate" => TurnOutcome::Indeterminate,
        _ => TurnOutcome::Failed,
    }
}

fn parse_plan_view(payload: &Value) -> Option<PlanView> {
    let plan_obj = payload.get("plan").unwrap_or(payload);
    let steps_arr = plan_obj.get("steps")?.as_array()?;
    let steps = steps_arr
        .iter()
        .filter_map(|step| {
            let title = step.get("title").and_then(Value::as_str)?.to_owned();
            let status = step
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("pending")
                .to_owned();
            Some(PlanStepView { title, status })
        })
        .collect::<Vec<_>>();
    Some(PlanView { steps })
}

fn map_event_kind(
    kind: &str,
    payload: &Value,
    session_id: &str,
    turn_id: &str,
) -> Result<EventKind, String> {
    let session = SessionId::new(session_id);
    let turn = TurnId::new(turn_id);
    let normalized = kind.to_ascii_lowercase();
    let mapped = match normalized.as_str() {
        "turn_started" | "turnstarted" | "step_started" | "stepstarted" => {
            EventKind::StreamStarted { session, turn }
        }
        "text_delta" | "textdelta" | "stream_delta" | "streamdelta" => EventKind::StreamDelta {
            session,
            turn,
            text: str_field(payload, &["text", "delta"]).to_owned(),
        },
        "thinking_delta" | "thinkingdelta" | "stream_thinking_delta" => {
            EventKind::StreamThinkingDelta {
                session,
                turn,
                text: str_field(payload, &["text", "delta"]).to_owned(),
            }
        }
        "tool_call_started" | "toolcallstarted" | "tool_started" => {
            let tool = str_field(payload, &["tool", "name"]).to_owned();
            let call_id = str_field(payload, &["call_id", "call"]);
            let summary = str_field(payload, &["summary"]).to_owned();
            let resource = str_field(payload, &["input_preview", "resource"]).to_owned();
            EventKind::ToolStarted {
                session,
                call: ToolCallId::new(if call_id.is_empty() { "call" } else { call_id }),
                name: tool,
                summary,
                resource,
                arguments: String::new(),
                cwd: String::new(),
            }
        }
        "tool_call_completed" | "toolcallcompleted" | "tool_finished" => {
            let tool = str_field(payload, &["tool", "name"]).to_owned();
            let call_id = str_field(payload, &["call_id", "call"]);
            let ok = payload.get("ok").and_then(Value::as_bool).unwrap_or(true);
            let duration_ms = payload
                .get("duration_ms")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let summary = str_field(payload, &["output_preview", "summary"]).to_owned();
            EventKind::ToolFinished {
                session,
                call: ToolCallId::new(if call_id.is_empty() { "call" } else { call_id }),
                name: tool,
                ok,
                summary,
                content: String::new(),
                resource: String::new(),
                arguments: String::new(),
                cwd: String::new(),
                duration_ms,
            }
        }
        "tool_call_aborted" | "toolcallaborted" => {
            let tool = str_field(payload, &["tool", "name"]).to_owned();
            let call_id = str_field(payload, &["call_id", "call"]);
            let reason = str_field(payload, &["reason"]).to_owned();
            EventKind::ToolFinished {
                session,
                call: ToolCallId::new(if call_id.is_empty() { "call" } else { call_id }),
                name: tool,
                ok: false,
                summary: reason,
                content: String::new(),
                resource: String::new(),
                arguments: String::new(),
                cwd: String::new(),
                duration_ms: 0,
            }
        }
        "approval_requested" | "approvalrequested" => {
            let request_id = str_field(payload, &["request_id", "approval"]);
            let tool = str_field(payload, &["tool", "verb"]).to_owned();
            let preview = str_field(payload, &["preview", "reason"]).to_owned();
            EventKind::ApprovalRequested(ApprovalRow {
                approval: ApprovalId::new(if request_id.is_empty() {
                    "apv"
                } else {
                    request_id
                }),
                session,
                verb: tool,
                resource: preview.clone(),
                reason: preview,
                amendment: None,
                preview: None,
            })
        }
        "approval_resolved" | "approvalresolved" => {
            let request_id = str_field(payload, &["request_id", "approval_id", "approval"]);
            let allowed = payload
                .get("allowed")
                .and_then(Value::as_bool)
                .unwrap_or_else(|| {
                    payload
                        .get("decision")
                        .and_then(Value::as_str)
                        .is_some_and(|d| d.starts_with("Allow") || d.eq_ignore_ascii_case("allow"))
                });
            EventKind::ApprovalResolved {
                approval: ApprovalId::new(if request_id.is_empty() {
                    "apv"
                } else {
                    request_id
                }),
                allowed,
            }
        }
        "ask_user_requested" | "askuserrequested" | "user_question" => {
            let request_id = str_field(payload, &["request_id"]).to_owned();
            let question = str_field(payload, &["question"]).to_owned();
            let choices = payload
                .get("choices")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            EventKind::UserQuestion {
                session,
                question,
                choices,
                request_id,
            }
        }
        "awakeable_suspended" | "awakeablesuspended" => {
            let awakeable_id = str_field(payload, &["awakeable_id"]).to_owned();
            let label = str_field(payload, &["label"]).to_owned();
            EventKind::UserQuestion {
                session,
                question: label,
                choices: Vec::new(),
                request_id: awakeable_id,
            }
        }
        "awakeable_resolved" | "awakeableresolved" => EventKind::UserAnswerResolved {
            request_id: str_field(payload, &["awakeable_id", "request_id"]).to_owned(),
            answer: String::new(),
        },
        "stop_vetoed" | "stopvetoed" | "stream_reset" => EventKind::StreamReset { session, turn },
        "turn_finished" | "turnfinished" => EventKind::TurnFinished {
            session,
            turn,
            state: TurnState::Idle,
            outcome: map_turn_outcome(payload.get("outcome")),
        },
        "plan_updated" | "planupdated" => match parse_plan_view(payload) {
            Some(plan) => EventKind::PlanUpdated { session, plan },
            None => EventKind::Notice {
                level: WireLevel::Info,
                text: "plan updated".to_owned(),
            },
        },
        "error" => EventKind::Error {
            text: str_field(payload, &["message", "text", "error"]).to_owned(),
        },
        other => EventKind::Notice {
            level: WireLevel::Info,
            text: other.to_owned(),
        },
    };
    Ok(mapped)
}

/// Convenience pure helper: decode one Gateway v2 SSE `data` payload and project it into
/// [`CompanionState`] on top of `prev`.
pub fn state_for_sse_data(
    data: &str,
    prev: &BridgeState,
) -> Result<Option<CompanionState>, String> {
    let Some(wire) = decode_sse_event(data)? else {
        return Ok(None);
    };
    Ok(Some(bridge::state_for(&wire, prev)))
}

fn post_json(
    gateway_url: &str,
    token: Option<&str>,
    path: &str,
    payload: &serde_json::Value,
) -> Result<(), String> {
    let target = parse_http_url(gateway_url)?;
    let addrs: Vec<SocketAddr> = (target.host.as_str(), target.port)
        .to_socket_addrs()
        .map_err(|e| format!("cannot resolve {}:{}: {e}", target.host, target.port))?
        .collect();
    if addrs.is_empty() {
        return Err(format!("no addresses for {}:{}", target.host, target.port));
    }
    let mut last_err = None;
    let mut stream = None;
    for addr in addrs {
        match TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT) {
            Ok(s) => {
                stream = Some(s);
                break;
            }
            Err(e) => last_err = Some(e),
        }
    }
    let mut stream = stream.ok_or_else(|| {
        last_err
            .map(|e| e.to_string())
            .unwrap_or_else(|| "connect failed".to_owned())
    })?;
    let _ = stream.set_read_timeout(Some(HANDSHAKE_TIMEOUT));
    let _ = stream.set_write_timeout(Some(HANDSHAKE_TIMEOUT));

    let body = payload.to_string();
    let mut req = format!(
        "POST {path} HTTP/1.1\r\nHost: {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
        target.host_header,
        body.len()
    );
    if let Some(tok) = token.map(str::trim).filter(|t| !t.is_empty()) {
        req.push_str(&format!("Authorization: Bearer {tok}\r\n"));
    }
    req.push_str("\r\n");
    req.push_str(&body);

    stream
        .write_all(req.as_bytes())
        .map_err(|e| format!("write {path} request failed: {e}"))?;

    let mut buf = [0u8; 512];
    let n = stream
        .read(&mut buf)
        .map_err(|e| format!("read {path} response failed: {e}"))?;
    if n == 0 {
        return Err("gateway closed connection without HTTP status".to_owned());
    }
    let head = String::from_utf8_lossy(&buf[..n]);
    let status_line = head.lines().next().unwrap_or("");
    let status_code = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);
    if !(200..300).contains(&status_code) {
        return Err(format!("{path} HTTP error: {status_line}"));
    }
    Ok(())
}

/// Send `POST /v2/approvals/resolve` (`AllowOnce` or `Deny`) to the Gateway v2 host over
/// `std::net::TcpStream`.
pub fn resolve_approval(
    gateway_url: &str,
    token: Option<&str>,
    session_id: &str,
    request_id: &str,
    allow: bool,
) -> Result<(), String> {
    let body = serde_json::json!({
        "id": format!("approval-{}", now_ms()),
        "session_id": session_id,
        "epoch": 0,
        "op": {
            "type": "Approve",
            "approval_id": request_id,
            "decision": if allow { "AllowOnce" } else { "Deny" }
        }
    });
    post_json(gateway_url, token, "/v2/approvals/resolve", &body)
}

/// Submit a user prompt from the companion overlay to `POST /v2/submit`.
pub fn submit_prompt(
    gateway_url: &str,
    token: Option<&str>,
    session_id: &str,
    text: &str,
) -> Result<(), String> {
    let body = serde_json::json!({
        "id": format!("companion-{}", now_ms()),
        "session_id": session_id,
        "epoch": 0,
        "op": {
            "type": "UserPrompt",
            "text": text,
            "delivery": "steer"
        }
    });
    post_json(gateway_url, token, "/v2/submit", &body)
}

/// Interrupt the active turn from the companion overlay via `POST /v2/submit`.
pub fn submit_interrupt(
    gateway_url: &str,
    token: Option<&str>,
    session_id: &str,
) -> Result<(), String> {
    let body = serde_json::json!({
        "id": format!("companion-stop-{}", now_ms()),
        "session_id": session_id,
        "epoch": 0,
        "op": {
            "type": "Interrupt"
        }
    });
    post_json(gateway_url, token, "/v2/submit", &body)
}

/// The Gateway v2 SSE reader thread.
pub struct GatewayV2 {
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl GatewayV2 {
    /// Start following `url` (`/v2/events`) with an optional Bearer `token`.
    pub fn spawn(url: String, token: Option<String>, out: Sender<LinkEvent>) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let worker = {
            let stop = Arc::clone(&stop);
            thread::Builder::new()
                .name("vikram-gateway-v2".to_string())
                .spawn(move || follow(&url, token.as_deref(), &out, &stop))
                .ok()
        };
        Self { stop, worker }
    }

    /// Ask the thread to finish at its next tick.
    pub fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

impl Drop for GatewayV2 {
    fn drop(&mut self) {
        self.stop();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn follow(url: &str, token: Option<&str>, out: &Sender<LinkEvent>, stop: &AtomicBool) {
    let mut sessions = Sessions::default();
    let mut said = false;
    loop {
        let delay = sessions
            .next_delay()
            .unwrap_or(Duration::from_millis(BACKOFF_CAP_MS));
        if wait(stop, delay) {
            return;
        }
        let mut conn = match open_sse(url, token) {
            Ok(conn) => conn,
            Err(error) => {
                if !said {
                    said = true;
                    if out.send(LinkEvent::Unreachable(error.clone())).is_err() {
                        return;
                    }
                }
                if sessions.gave_up() && out.send(LinkEvent::Gave(error)).is_err() {
                    return;
                }
                continue;
            }
        };
        said = false;
        if out.send(LinkEvent::Ready).is_err() {
            return;
        }
        let opened = Instant::now();
        let reason = match read_sse_stream(&mut conn, out, stop) {
            Some(reason) => reason,
            None => return,
        };
        if stop.load(Ordering::Relaxed) {
            return;
        }
        if sessions.lost(opened.elapsed()) && out.send(LinkEvent::Lost(reason.clone())).is_err() {
            return;
        }
        if sessions.gave_up() && out.send(LinkEvent::Gave(reason)).is_err() {
            return;
        }
    }
}

fn wait(stop: &AtomicBool, delay: Duration) -> bool {
    let started = Instant::now();
    while started.elapsed() < delay {
        if stop.load(Ordering::Relaxed) {
            return true;
        }
        let left = delay.saturating_sub(started.elapsed());
        thread::sleep(left.min(Duration::from_millis(50)));
    }
    stop.load(Ordering::Relaxed)
}

struct SseConnection {
    stream: TcpStream,
    chunked: Option<ChunkedDecoder>,
    initial_body: Vec<u8>,
}

fn open_sse(url: &str, token: Option<&str>) -> Result<SseConnection, String> {
    let target = parse_http_url(url)?;
    let addrs: Vec<SocketAddr> = (target.host.as_str(), target.port)
        .to_socket_addrs()
        .map_err(|e| format!("cannot resolve {}:{}: {e}", target.host, target.port))?
        .collect();
    if addrs.is_empty() {
        return Err(format!("no addresses for {}:{}", target.host, target.port));
    }

    let mut last_err = None;
    let mut stream = None;
    for addr in addrs {
        match TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT) {
            Ok(s) => {
                stream = Some(s);
                break;
            }
            Err(e) => last_err = Some(e),
        }
    }
    let mut stream = stream.ok_or_else(|| {
        last_err
            .map(|e| e.to_string())
            .unwrap_or_else(|| "connect failed".to_owned())
    })?;

    let _ = stream.set_read_timeout(Some(HANDSHAKE_TIMEOUT));
    let _ = stream.set_write_timeout(Some(HANDSHAKE_TIMEOUT));

    let mut req = format!(
        "GET {} HTTP/1.1\r\nHost: {}\r\nAccept: text/event-stream\r\nCache-Control: no-cache\r\nConnection: keep-alive\r\n",
        target.path_and_query, target.host_header
    );
    if let Some(tok) = token.map(str::trim).filter(|t| !t.is_empty()) {
        req.push_str(&format!("Authorization: Bearer {tok}\r\n"));
    }
    req.push_str("\r\n");

    stream
        .write_all(req.as_bytes())
        .map_err(|e| format!("write HTTP request failed: {e}"))?;

    let mut header_buf = Vec::new();
    let mut tmp = [0u8; 2048];
    let header_end = loop {
        if let Some(pos) = find_header_end(&header_buf) {
            break pos;
        }
        if header_buf.len() >= MAX_HEADER_BYTES {
            return Err("HTTP response headers exceeded 16 KiB".to_owned());
        }
        let n = stream
            .read(&mut tmp)
            .map_err(|e| format!("read HTTP response failed: {e}"))?;
        if n == 0 {
            return Err("server closed connection before HTTP headers".to_owned());
        }
        header_buf.extend_from_slice(&tmp[..n]);
    };

    let (head_bytes, rest) = header_buf.split_at(header_end);
    let head = String::from_utf8_lossy(head_bytes);
    let mut lines = head.lines();
    let status_line = lines.next().unwrap_or("");
    let status_code = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);
    if status_code != 200 {
        return Err(format!("unexpected HTTP status: {status_line}"));
    }

    let is_chunked = lines.any(|line| {
        line.split_once(':').is_some_and(|(k, v)| {
            k.trim().eq_ignore_ascii_case("transfer-encoding")
                && v.to_ascii_lowercase().contains("chunked")
        })
    });

    let _ = stream.set_read_timeout(Some(READ_TICK));
    Ok(SseConnection {
        stream,
        chunked: is_chunked.then(ChunkedDecoder::default),
        initial_body: rest.to_vec(),
    })
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
        return Some(pos + 4);
    }
    buf.windows(2).position(|w| w == b"\n\n").map(|p| p + 2)
}

fn read_sse_stream(
    conn: &mut SseConnection,
    out: &Sender<LinkEvent>,
    stop: &AtomicBool,
) -> Option<String> {
    let mut parser = SseParser::new();
    if !conn.initial_body.is_empty() {
        let initial = std::mem::take(&mut conn.initial_body);
        if let Err(reason) = process_body_bytes(&initial, conn.chunked.as_mut(), &mut parser, out) {
            return reason;
        }
    }

    let mut buf = [0u8; 4096];
    loop {
        if stop.load(Ordering::Relaxed) {
            return None;
        }
        match conn.stream.read(&mut buf) {
            Ok(0) => return Some("EOF".to_owned()),
            Ok(n) => {
                if let Err(reason) =
                    process_body_bytes(&buf[..n], conn.chunked.as_mut(), &mut parser, out)
                {
                    return reason;
                }
            }
            Err(err)
                if matches!(
                    err.kind(),
                    ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
                ) =>
            {
                continue;
            }
            Err(err) => return Some(err.to_string()),
        }
    }
}

fn process_body_bytes(
    bytes: &[u8],
    chunked: Option<&mut ChunkedDecoder>,
    parser: &mut SseParser,
    out: &Sender<LinkEvent>,
) -> Result<(), Option<String>> {
    let decoded;
    let body_slice = if let Some(decoder) = chunked {
        decoded = decoder
            .push(bytes)
            .map_err(|e| Some(format!("chunked decode error: {e}")))?;
        decoded.as_slice()
    } else {
        bytes
    };

    for frame in parser.push_bytes(body_slice) {
        match decode_sse_event(&frame.data) {
            Ok(Some(wire)) => {
                if out.send(LinkEvent::Event(Box::new(wire))).is_err() {
                    return Err(None);
                }
            }
            Ok(None) => {}
            Err(err) => {
                if out.send(LinkEvent::Unreadable(err)).is_err() {
                    return Err(None);
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use vikram_companion::{Emote, Mood, Readout};

    #[test]
    fn parses_http_urls_and_rejects_non_http() {
        let target = parse_http_url(DEFAULT_GATEWAY_V2_URL).unwrap();
        assert_eq!(target.host, "127.0.0.1");
        assert_eq!(target.port, 4096);
        assert_eq!(target.host_header, "127.0.0.1:4096");
        assert_eq!(target.path_and_query, "/v2/events");

        let ipv6 = parse_http_url("http://[::1]:8080/v2/events?session_id=s1#frag").unwrap();
        assert_eq!(ipv6.host, "::1");
        assert_eq!(ipv6.port, 8080);
        assert_eq!(ipv6.path_and_query, "/v2/events?session_id=s1");

        assert!(parse_http_url("ws://127.0.0.1:7717/events").is_err());
    }

    #[test]
    fn sse_parser_splits_frames_and_ignores_comments() {
        let mut parser = SseParser::new();
        let chunk1 = b": keep-alive\n\ndata: {\"ts_ms\":100,";
        let chunk2 =
            b"\"msg\":{\"kind\":\"turn_started\"}}\n\nevent: update\ndata: line1\ndata: line2\n\n";

        assert!(parser.push_bytes(chunk1).is_empty());
        let frames = parser.push_bytes(chunk2);
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0].event, None);
        assert_eq!(
            frames[0].data,
            "{\"ts_ms\":100,\"msg\":{\"kind\":\"turn_started\"}}"
        );
        assert_eq!(frames[1].event.as_deref(), Some("update"));
        assert_eq!(frames[1].data, "line1\nline2");
    }

    #[test]
    fn chunked_decoder_reassembles_split_chunks() {
        let mut decoder = ChunkedDecoder::default();
        let part1 = decoder.push(b"5\r\nhello").unwrap();
        let part2 = decoder.push(b"\r\n6\r\n world\r\n0\r\n\r\n").unwrap();
        let combined = [part1, part2].concat();
        assert_eq!(combined, b"hello world");
    }

    #[test]
    fn maps_gateway_v2_events_to_companion_state() {
        let idle = BridgeState::idle();

        // Thinking / TurnStarted
        let turn_started = r#"{"seq":1,"session_id":"ses-1","epoch":1,"ts_ms":1000,"msg":{"kind":"turn_started"}}"#;
        let state = state_for_sse_data(turn_started, &idle).unwrap().unwrap();
        assert!(state.thinking);
        assert_eq!(state.mood, Mood::Neutral);

        // ToolCallStarted -> thinking
        let tool_started = r#"{"seq":2,"session_id":"ses-1","epoch":1,"ts_ms":1100,"msg":{"kind":"tool_call_started","call_id":"c1","tool":"read_file","effect_class":"read","input_preview":"src/lib.rs"}}"#;
        let state = state_for_sse_data(tool_started, &idle).unwrap().unwrap();
        assert!(state.thinking);

        // ApprovalRequested -> Upset / Ask / Clock
        let approval = r#"{"seq":3,"session_id":"ses-1","epoch":1,"ts_ms":1200,"msg":{"kind":"approval_requested","request_id":"apv-1","tool":"bash","preview":"rm -rf"}}"#;
        let state = state_for_sse_data(approval, &idle).unwrap().unwrap();
        assert_eq!(state.mood, Mood::Upset);
        assert_eq!(state.emote, Emote::Ask);
        assert_eq!(state.readout, Readout::Clock);
        assert!(!state.thinking);

        // TurnFinished(Completed) -> celebrate (Hype / Heart)
        let finished = r#"{"seq":4,"session_id":"ses-1","epoch":1,"ts_ms":1300,"msg":{"kind":"turn_finished","outcome":{"outcome":"completed"},"usage":{"input_tokens":1,"output_tokens":2,"cache_read_tokens":0,"cache_write_tokens":0}}}"#;
        let state = state_for_sse_data(finished, &idle).unwrap().unwrap();
        assert_eq!(state.mood, Mood::Hype);
        assert_eq!(state.readout, Readout::Heart);
        assert!(!state.thinking);

        // Error -> Upset / Error / Alarm
        let err = r#"{"seq":5,"session_id":"ses-1","epoch":1,"ts_ms":1400,"msg":{"kind":"error","message":"boom"}}"#;
        let state = state_for_sse_data(err, &idle).unwrap().unwrap();
        assert_eq!(state.mood, Mood::Upset);
        assert_eq!(state.emote, Emote::Error);
        assert_eq!(state.readout, Readout::Alarm);
    }

    #[test]
    fn maps_text_delta_into_stream_bubble_and_plan_into_card() {
        let mut stream = crate::stream::Stream::new();
        let delta = r#"{"seq":1,"session_id":"ses-1","epoch":1,"ts_ms":1000,"msg":{"kind":"text_delta","text":"Hello from V3"}}"#;
        let wire = decode_sse_event(delta).unwrap().unwrap();
        stream.absorb(&wire);
        let view = stream.view(1000).expect("bubble should be open");
        assert_eq!(view.text, "Hello from V3");

        let plan = r#"{"seq":2,"session_id":"ses-1","epoch":1,"ts_ms":1050,"event_type":"plan_updated","payload":{"steps":[{"title":"Parse SSE","status":"done"},{"title":"Render card","status":"in_progress"}]}}"#;
        let plan_wire = decode_sse_event(plan).unwrap().unwrap();
        stream.absorb(&plan_wire);
        let card = stream.plan().expect("plan card should be present");
        assert_eq!(card.title, "PLAN 1/2");
        assert_eq!(card.steps, vec!["Parse SSE", "Render card"]);
        assert_eq!(card.done, vec![true, false]);
        assert_eq!(card.active_index, Some(1));
    }

    #[test]
    fn resolve_approval_posts_allow_once_or_deny_over_tcp() {
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
        let addr = listener.local_addr().unwrap();
        let handle = thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            let mut buf = [0u8; 2048];
            let n = conn.read(&mut buf).unwrap();
            let req = String::from_utf8_lossy(&buf[..n]).into_owned();
            let _ = conn.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}");
            req
        });

        let url = format!("http://{addr}/v2/events");
        resolve_approval(&url, Some("tok_123"), "ses-1", "apv-9", true).unwrap();
        let req = handle.join().unwrap();
        assert!(req.starts_with("POST /v2/approvals/resolve HTTP/1.1\r\n"));
        assert!(req.contains("Authorization: Bearer tok_123\r\n"));
        assert!(req.contains("\"approval_id\":\"apv-9\""));
        assert!(req.contains("\"decision\":\"AllowOnce\""));
    }
}
