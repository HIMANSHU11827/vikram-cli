//! Pure-Rust Gateway v2 SSE client and HTTP action poster for Companion v2.

use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::Sender;
use std::thread;
use std::time::Duration;

#[derive(Clone, Debug, PartialEq)]
pub enum GatewayMsg {
    Ready,
    Disconnected(String),
    Permissions(Result<PermissionState, String>),
    Event {
        session_id: String,
        ts_ms: u64,
        kind: String,
        payload: Value,
    },
}

/// One selectable permission posture from `GET /v2/permissions`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PermissionOption {
    pub value: String,
    pub label: String,
}

/// Current permission posture plus the ordered list of choices.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PermissionState {
    pub permission: String,
    pub label: String,
    pub options: Vec<PermissionOption>,
}

pub struct SseClient {
    stop: Arc<AtomicBool>,
}

impl SseClient {
    pub fn spawn(url: String, token: Option<String>, tx: Sender<GatewayMsg>) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&stop);
        let _ = thread::Builder::new()
            .name("companion-v2-sse".into())
            .spawn(move || run_sse(&url, token.as_deref(), &tx, &flag));
        Self { stop }
    }
}

impl Drop for SseClient {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

pub fn parse_http_target(url: &str) -> Result<(String, u16, String), String> {
    let rest = url
        .strip_prefix("http://")
        .ok_or_else(|| format!("expected http:// URL, got {url:?}"))?;
    let (host_port, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let (host, port) = match host_port.rsplit_once(':') {
        Some((h, p)) => (h.to_owned(), p.parse::<u16>().map_err(|e| e.to_string())?),
        None => (host_port.to_owned(), 80),
    };
    Ok((host, port, path.to_owned()))
}

fn run_sse(url: &str, token: Option<&str>, tx: &Sender<GatewayMsg>, stop: &AtomicBool) {
    while !stop.load(Ordering::Relaxed) {
        match connect_and_stream(url, token, tx, stop) {
            Ok(()) => {}
            Err(err) => {
                let _ = tx.send(GatewayMsg::Disconnected(err));
            }
        }
        for _ in 0..10 {
            if stop.load(Ordering::Relaxed) {
                return;
            }
            thread::sleep(Duration::from_millis(100));
        }
    }
}

fn connect_and_stream(
    url: &str,
    token: Option<&str>,
    tx: &Sender<GatewayMsg>,
    stop: &AtomicBool,
) -> Result<(), String> {
    let (host, port, path) = parse_http_target(url)?;
    let addr = (host.as_str(), port)
        .to_socket_addrs()
        .map_err(|e| e.to_string())?
        .next()
        .ok_or_else(|| "no resolved address".to_owned())?;
    let mut stream =
        TcpStream::connect_timeout(&addr, Duration::from_secs(2)).map_err(|e| e.to_string())?;
    let _ = stream.set_read_timeout(Some(Duration::from_millis(300)));

    let mut req = format!(
        "GET {path} HTTP/1.1\r\nHost: {host}:{port}\r\nAccept: text/event-stream\r\nCache-Control: no-cache\r\nConnection: keep-alive\r\n"
    );
    if let Some(tok) = token.filter(|t| !t.trim().is_empty()) {
        req.push_str(&format!("Authorization: Bearer {}\r\n", tok.trim()));
    }
    req.push_str("\r\n");
    stream
        .write_all(req.as_bytes())
        .map_err(|e| e.to_string())?;

    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    let mut status_ok = false;
    loop {
        line.clear();
        let n = reader.read_line(&mut line).map_err(|e| e.to_string())?;
        if n == 0 {
            return Err("EOF before HTTP headers".to_owned());
        }
        if !status_ok {
            status_ok = line.contains(" 200 ");
            if !status_ok {
                return Err(format!("HTTP error: {}", line.trim()));
            }
        }
        if line == "\r\n" || line == "\n" {
            break;
        }
    }
    let _ = tx.send(GatewayMsg::Ready);

    let mut data_buf = String::new();
    while !stop.load(Ordering::Relaxed) {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => return Err("SSE EOF".to_owned()),
            Ok(_) => {
                let t = line.trim_end_matches(&['\r', '\n'][..]);
                if t.is_empty() {
                    if !data_buf.is_empty() {
                        if let Some(msg) = decode_sse_json(&data_buf)
                            && tx.send(msg).is_err()
                        {
                            return Ok(());
                        }
                        data_buf.clear();
                    }
                } else if let Some(rest) = t.strip_prefix("data:") {
                    if !data_buf.is_empty() {
                        data_buf.push('\n');
                    }
                    data_buf.push_str(rest.trim_start());
                }
            }
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock
                        | std::io::ErrorKind::TimedOut
                        | std::io::ErrorKind::Interrupted
                ) => {}
            Err(e) => return Err(e.to_string()),
        }
    }
    Ok(())
}

pub fn decode_sse_json(raw: &str) -> Option<GatewayMsg> {
    let root: Value = serde_json::from_str(raw.trim()).ok()?;
    let session_id = root
        .get("session_id")
        .and_then(Value::as_str)
        .unwrap_or("gateway")
        .to_owned();
    let ts_ms = root.get("ts_ms").and_then(Value::as_u64).unwrap_or(0);
    let msg = root.get("msg")?;
    let kind = msg.get("kind")?.as_str()?.to_owned();
    Some(GatewayMsg::Event {
        session_id,
        ts_ms,
        kind,
        payload: msg.clone(),
    })
}

fn http_request(
    base_url: &str,
    method: &str,
    path: &str,
    token: Option<&str>,
    body: Option<&Value>,
) -> Result<String, String> {
    let (host, port, _) = parse_http_target(base_url)?;
    let addr = (host.as_str(), port)
        .to_socket_addrs()
        .map_err(|e| e.to_string())?
        .next()
        .ok_or_else(|| "no resolved address".to_owned())?;
    let mut stream =
        TcpStream::connect_timeout(&addr, Duration::from_secs(2)).map_err(|e| e.to_string())?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    let bytes = match body {
        Some(body) => Some(serde_json::to_vec(body).map_err(|e| e.to_string())?),
        None => None,
    };
    let mut req =
        format!("{method} {path} HTTP/1.1\r\nHost: {host}:{port}\r\nAccept: application/json\r\n");
    if let Some(bytes) = &bytes {
        req.push_str(&format!(
            "Content-Type: application/json\r\nContent-Length: {}\r\n",
            bytes.len()
        ));
    }
    req.push_str("Connection: close\r\n");
    if let Some(tok) = token.filter(|t| !t.trim().is_empty()) {
        req.push_str(&format!("Authorization: Bearer {}\r\n", tok.trim()));
    }
    req.push_str("\r\n");
    stream
        .write_all(req.as_bytes())
        .map_err(|e| e.to_string())?;
    if let Some(bytes) = &bytes {
        stream.write_all(bytes).map_err(|e| e.to_string())?;
    }

    let mut response = Vec::new();
    let mut chunk = [0u8; 2048];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                response.extend_from_slice(&chunk[..n]);
                if response.len() > 64 * 1024 {
                    break;
                }
            }
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::WouldBlock
                        | std::io::ErrorKind::TimedOut
                        | std::io::ErrorKind::Interrupted
                ) =>
            {
                if !response.is_empty() {
                    break;
                }
            }
            Err(err) => return Err(format!("network error: {err}")),
        }
    }
    let raw = String::from_utf8_lossy(&response);
    let (status_line, rest) = raw.split_once("\r\n").unwrap_or((raw.as_ref(), ""));
    let status = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or_else(|| {
            if status_line.trim().is_empty() {
                "no HTTP response from gateway".to_owned()
            } else {
                format!("malformed HTTP response: {}", status_line.trim())
            }
        })?;
    let response_body = rest
        .split_once("\r\n\r\n")
        .map(|(_, b)| b)
        .unwrap_or(rest)
        .trim();
    if !(200..300).contains(&status) {
        let snippet: String = response_body.chars().take(240).collect();
        return Err(format!("HTTP {status}: {snippet}"));
    }
    Ok(response_body.to_owned())
}

fn post_json(base_url: &str, path: &str, token: Option<&str>, body: Value) -> Result<(), String> {
    http_request(base_url, "POST", path, token, Some(&body)).map(|_| ())
}

pub fn permission_set_body(permission: &str) -> Value {
    json!({ "permission": permission })
}

/// Parses the `GET/POST /v2/permissions` payload into the overlay's permission state.
pub fn parse_permissions_payload(v: &Value) -> Result<PermissionState, String> {
    let permission = v
        .get("permission")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "permissions payload missing `permission`".to_owned())?
        .to_owned();
    let label = v
        .get("label")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| permission.clone());
    let options = v
        .get("options")
        .and_then(Value::as_array)
        .ok_or_else(|| "permissions payload missing `options`".to_owned())?
        .iter()
        .filter_map(|o| {
            let value = o
                .get("value")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())?;
            let label = o
                .get("label")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(value);
            Some(PermissionOption {
                value: value.to_owned(),
                label: label.to_owned(),
            })
        })
        .collect::<Vec<_>>();
    if options.is_empty() {
        return Err("permissions payload has no options".to_owned());
    }
    Ok(PermissionState {
        permission,
        label,
        options,
    })
}

pub fn fetch_permissions(base_url: &str, token: Option<&str>) -> Result<PermissionState, String> {
    let raw = http_request(base_url, "GET", "/v2/permissions", token, None)?;
    let value: Value =
        serde_json::from_str(&raw).map_err(|e| format!("invalid permissions JSON: {e}"))?;
    parse_permissions_payload(&value)
}

pub fn set_permission(
    base_url: &str,
    token: Option<&str>,
    permission: &str,
) -> Result<PermissionState, String> {
    let body = permission_set_body(permission);
    let raw = http_request(base_url, "POST", "/v2/permissions", token, Some(&body))?;
    let value: Value =
        serde_json::from_str(&raw).map_err(|e| format!("invalid permissions JSON: {e}"))?;
    parse_permissions_payload(&value)
}

static SUBMISSION_SEQ: AtomicU64 = AtomicU64::new(0);

/// Generates a unique submission id without extra dependencies.
pub fn next_submission_id() -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let seq = SUBMISSION_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("sub-{now:x}-{seq:x}")
}

fn submission_envelope(session_id: &str, op: Value) -> Value {
    json!({
        "id": next_submission_id(),
        "session_id": session_id,
        "epoch": 0,
        "op": op,
    })
}

pub fn submit_prompt_body(session_id: &str, prompt: &str) -> Value {
    submission_envelope(
        session_id,
        json!({ "op": "user_prompt", "text": prompt, "delivery": "queue" }),
    )
}

pub fn submit_interrupt_body(session_id: &str) -> Value {
    submission_envelope(session_id, json!({ "op": "interrupt" }))
}

pub fn approval_body(session_id: &str, request_id: &str, allow: bool) -> Value {
    let decision = if allow {
        json!({ "decision": "allow_once" })
    } else {
        json!({ "decision": "deny", "reason": null })
    };
    submission_envelope(
        session_id,
        json!({ "op": "approve", "request_id": request_id, "decision": decision }),
    )
}

pub fn answer_ask_body(session_id: &str, request_id: &str, answer: &str) -> Value {
    submission_envelope(
        session_id,
        json!({ "op": "answer_ask_user", "request_id": request_id, "answer": answer }),
    )
}

pub fn submit_prompt(
    base_url: &str,
    token: Option<&str>,
    session_id: &str,
    prompt: &str,
) -> Result<(), String> {
    post_json(
        base_url,
        "/v2/submit",
        token,
        submit_prompt_body(session_id, prompt),
    )
}

pub fn submit_interrupt(
    base_url: &str,
    token: Option<&str>,
    session_id: &str,
) -> Result<(), String> {
    post_json(
        base_url,
        "/v2/submit",
        token,
        submit_interrupt_body(session_id),
    )
}

pub fn resolve_approval(
    base_url: &str,
    token: Option<&str>,
    session_id: &str,
    request_id: &str,
    allow: bool,
) -> Result<(), String> {
    post_json(
        base_url,
        "/v2/approvals/resolve",
        token,
        approval_body(session_id, request_id, allow),
    )
}

pub fn answer_ask_user(
    base_url: &str,
    token: Option<&str>,
    session_id: &str,
    request_id: &str,
    answer: &str,
) -> Result<(), String> {
    post_json(
        base_url,
        "/v2/approvals/resolve",
        token,
        answer_ask_body(session_id, request_id, answer),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn submit_prompt_uses_full_submission_envelope() {
        let body = submit_prompt_body("ses-1", "hello");
        assert!(body["id"].as_str().is_some_and(|s| s.starts_with("sub-")));
        assert_eq!(body["session_id"], "ses-1");
        assert_eq!(body["epoch"], 0);
        assert_eq!(body["op"]["op"], "user_prompt");
        assert_eq!(body["op"]["text"], "hello");
        assert_eq!(body["op"]["delivery"], "queue");
        assert!(body.get("prompt").is_none());
    }

    #[test]
    fn submission_ids_are_unique() {
        let a = next_submission_id();
        let b = next_submission_id();
        assert_ne!(a, b);
    }

    #[test]
    fn approval_and_ask_bodies_match_gateway_contract() {
        let allow = approval_body("ses-1", "req-1", true);
        assert_eq!(allow["op"]["op"], "approve");
        assert_eq!(allow["op"]["request_id"], "req-1");
        assert_eq!(allow["op"]["decision"]["decision"], "allow_once");

        let deny = approval_body("ses-1", "req-1", false);
        assert_eq!(deny["op"]["decision"]["decision"], "deny");
        assert!(deny["op"]["decision"].get("reason").is_some());

        let answer = answer_ask_body("ses-1", "ask-1", "Daft Punk");
        assert_eq!(answer["op"]["op"], "answer_ask_user");
        assert_eq!(answer["op"]["request_id"], "ask-1");
        assert_eq!(answer["op"]["answer"], "Daft Punk");
        assert_eq!(answer["session_id"], "ses-1");
        assert_eq!(answer["epoch"], 0);
    }

    #[test]
    fn interrupt_uses_submit_not_removed_route() {
        let body = submit_interrupt_body("ses-1");
        assert_eq!(body["op"]["op"], "interrupt");
    }

    #[test]
    fn parses_gateway_permissions_payload() {
        let payload = json!({
            "ok": true,
            "permission": "accept edit",
            "label": "Accept edit",
            "options": [
                {"value": "ask", "label": "Ask"},
                {"value": "accept edit", "label": "Accept edit"},
                {"value": "plan", "label": "Plan"},
            ],
        });
        let state = parse_permissions_payload(&payload).expect("valid payload");
        assert_eq!(state.permission, "accept edit");
        assert_eq!(state.label, "Accept edit");
        assert_eq!(state.options.len(), 3);
        assert_eq!(state.options[1].value, "accept edit");
        assert_eq!(state.options[1].label, "Accept edit");
    }

    #[test]
    fn permissions_payload_requires_permission_and_options() {
        assert!(parse_permissions_payload(&json!({"permission": "ask"})).is_err());
        assert!(parse_permissions_payload(&json!({"permission": "ask", "options": []})).is_err());
        let fallback = parse_permissions_payload(&json!({
            "permission": "ask",
            "options": [{"value": "ask"}],
        }))
        .expect("label falls back to value");
        assert_eq!(fallback.label, "ask");
        assert_eq!(fallback.options[0].label, "ask");
    }

    #[test]
    fn permission_set_body_targets_gateway_contract() {
        let body = permission_set_body("accept edit");
        assert_eq!(body["permission"], "accept edit");
        assert!(body.get("mode").is_none());
    }
}
