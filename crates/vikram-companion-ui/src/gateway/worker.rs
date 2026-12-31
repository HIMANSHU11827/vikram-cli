//! Background gateway worker: one SSE thread plus one HTTP action thread.

use std::io::Read;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::Value;

use super::http::{self, Endpoint};
use super::protocol::{self, APPROVALS_RESOLVE_PATH, Backoff, PERMISSIONS_PATH, SUBMIT_PATH};
use super::sse::{SseFrame, SseParser, decode_envelope};
use crate::model::{Connection, GatewayUpdate};

pub const SSE_READ_TIMEOUT: Duration = Duration::from_millis(300);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(4);
const MAX_HEADER_BYTES: usize = 16 * 1024;

#[derive(Clone, Debug, PartialEq)]
pub enum ActionRequest {
    Submit {
        submission_id: String,
        session_id: String,
        text: String,
    },
    Interrupt {
        submission_id: String,
        session_id: String,
    },
    ResolveApproval {
        submission_id: String,
        session_id: String,
        request_id: String,
        allow_once: bool,
    },
    AnswerAsk {
        submission_id: String,
        session_id: String,
        request_id: String,
        answer: String,
    },
    SetPermission {
        permission: String,
    },
    FetchPermissions,
}

struct ActionCmd {
    action_id: u64,
    request: ActionRequest,
}

/// Handle owned by the UI thread. Dropping it stops both worker threads.
pub struct GatewayHandle {
    rx: Receiver<GatewayUpdate>,
    action_tx: Sender<ActionCmd>,
    stop: Arc<AtomicBool>,
    retry: Arc<AtomicBool>,
}

impl GatewayHandle {
    pub fn spawn(events_url: &str, token: Option<String>) -> Self {
        let (update_tx, update_rx) = mpsc::channel();
        let (action_tx, action_rx) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let retry = Arc::new(AtomicBool::new(false));
        let token = token.map(|t| t.trim().to_owned()).filter(|t| !t.is_empty());
        let url = events_url.trim().to_owned();

        let tx_sse = update_tx.clone();
        let stop_sse = Arc::clone(&stop);
        let retry_sse = Arc::clone(&retry);
        let url_sse = url.clone();
        let token_sse = token.clone();
        let _ = thread::Builder::new()
            .name("vikram-companion-sse".into())
            .spawn(move || {
                sse_loop(
                    &url_sse,
                    token_sse.as_deref(),
                    &tx_sse,
                    &stop_sse,
                    &retry_sse,
                )
            });

        let stop_actions = Arc::clone(&stop);
        let _ = thread::Builder::new()
            .name("vikram-companion-actions".into())
            .spawn(move || {
                action_loop(&url, token.as_deref(), action_rx, &update_tx, &stop_actions)
            });

        Self {
            rx: update_rx,
            action_tx,
            stop,
            retry,
        }
    }

    /// Drains all pending updates without blocking.
    pub fn drain(&self) -> Vec<GatewayUpdate> {
        let mut out = Vec::new();
        while let Ok(update) = self.rx.try_recv() {
            out.push(update);
        }
        out
    }

    pub fn execute(&self, action_id: u64, request: ActionRequest) {
        let _ = self.action_tx.send(ActionCmd { action_id, request });
    }

    /// Requests an immediate reconnect (used by the Index Retry/Reload path).
    pub fn retry(&self) {
        self.retry.store(true, Ordering::SeqCst);
    }
}

impl Drop for GatewayHandle {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        self.retry.store(true, Ordering::SeqCst);
    }
}

fn jitter() -> f32 {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u64)
        .unwrap_or(0);
    let mixed = nanos ^ COUNTER.fetch_add(0x9E37_79B9_7F4A_7C15, Ordering::Relaxed);
    ((mixed % 1000) as f32) / 1000.0
}

enum HeadOutcome {
    Live {
        stream: std::net::TcpStream,
        leftover: Vec<u8>,
    },
    Fatal(String),
    Retry(String),
    ManualRetry,
    Stopped,
}

fn open_and_handshake(
    endpoint: &Endpoint,
    request: &[u8],
    stop: &AtomicBool,
    retry: &AtomicBool,
) -> HeadOutcome {
    let mut stream = match http::open_sse_stream(endpoint, request, SSE_READ_TIMEOUT) {
        Ok(stream) => stream,
        Err(err) => return HeadOutcome::Retry(err),
    };
    let started = Instant::now();
    let mut buf = Vec::new();
    let mut chunk = [0u8; 2048];
    loop {
        if stop.load(Ordering::SeqCst) {
            return HeadOutcome::Stopped;
        }
        if retry.swap(false, Ordering::SeqCst) {
            return HeadOutcome::ManualRetry;
        }
        match stream.read(&mut chunk) {
            Ok(0) => {
                return HeadOutcome::Retry(
                    "gateway closed the connection before SSE headers".into(),
                );
            }
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                match http::parse_response_head(&buf) {
                    Ok(Some((body_start, status, _headers))) => {
                        if status == 200 {
                            return HeadOutcome::Live {
                                stream,
                                leftover: buf[body_start..].to_vec(),
                            };
                        }
                        let mut body = buf[body_start..].to_vec();
                        if body.is_empty()
                            && let Ok(n) = stream.read(&mut chunk)
                            && n > 0
                        {
                            body.extend_from_slice(&chunk[..n.min(1024)]);
                        }
                        let snippet = protocol::sanitize_snippet(&String::from_utf8_lossy(&body));
                        let reason = if snippet.is_empty() {
                            format!("HTTP {status}")
                        } else {
                            format!("HTTP {status}: {snippet}")
                        };
                        return if matches!(status, 401 | 403 | 404) {
                            HeadOutcome::Fatal(reason)
                        } else {
                            HeadOutcome::Retry(reason)
                        };
                    }
                    Ok(None) => {}
                    Err(err) => return HeadOutcome::Retry(err),
                }
                if buf.len() > MAX_HEADER_BYTES {
                    return HeadOutcome::Retry("SSE response headers too large".into());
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
                if started.elapsed() >= HANDSHAKE_TIMEOUT {
                    return HeadOutcome::Retry("timed out waiting for SSE response headers".into());
                }
            }
            Err(err) => return HeadOutcome::Retry(format!("network error: {err}")),
        }
    }
}

fn emit_frames(frames: Vec<SseFrame>, tx: &Sender<GatewayUpdate>) -> bool {
    for frame in frames {
        if let Some(event) = decode_envelope(&frame.data)
            && tx.send(GatewayUpdate::Event(event)).is_err()
        {
            return false;
        }
    }
    true
}

fn wait_delay(stop: &AtomicBool, retry: &AtomicBool, delay_ms: u64) -> bool {
    let deadline = Instant::now() + Duration::from_millis(delay_ms);
    loop {
        if stop.load(Ordering::SeqCst) {
            return false;
        }
        if retry.swap(false, Ordering::SeqCst) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(25));
    }
}

fn wait_for_retry(stop: &AtomicBool, retry: &AtomicBool) {
    while !stop.load(Ordering::SeqCst) {
        if retry.swap(false, Ordering::SeqCst) {
            return;
        }
        thread::sleep(Duration::from_millis(40));
    }
}

fn sse_loop(
    url: &str,
    token: Option<&str>,
    tx: &Sender<GatewayUpdate>,
    stop: &AtomicBool,
    retry: &AtomicBool,
) {
    let target = match http::parse_http_url(url) {
        Ok(target) => target,
        Err(err) => {
            let _ = tx.send(GatewayUpdate::Connection(Connection::Fatal {
                reason: format!("Invalid gateway URL: {err}"),
            }));
            return;
        }
    };
    let endpoint = target.endpoint();
    let request = match http::build_sse_request(&endpoint, &target.request_target(), token) {
        Ok(request) => request,
        Err(err) => {
            let _ = tx.send(GatewayUpdate::Connection(Connection::Fatal {
                reason: protocol::redact_secret(&err, token),
            }));
            return;
        }
    };
    let redact = |text: String| protocol::redact_secret(&text, token);
    let mut backoff = Backoff::new();
    let _ = tx.send(GatewayUpdate::Connection(Connection::Connecting));

    while !stop.load(Ordering::SeqCst) {
        match open_and_handshake(&endpoint, &request, stop, retry) {
            HeadOutcome::Stopped => return,
            HeadOutcome::ManualRetry => {
                backoff.reset();
                let _ = tx.send(GatewayUpdate::Connection(Connection::Connecting));
                continue;
            }
            HeadOutcome::Fatal(reason) => {
                let _ = tx.send(GatewayUpdate::Connection(Connection::Fatal {
                    reason: redact(reason),
                }));
                wait_for_retry(stop, retry);
                if stop.load(Ordering::SeqCst) {
                    return;
                }
                backoff.reset();
                let _ = tx.send(GatewayUpdate::Connection(Connection::Connecting));
            }
            HeadOutcome::Retry(reason) => {
                let (attempt, delay) = backoff.on_failure(jitter());
                let _ = tx.send(GatewayUpdate::Connection(Connection::Reconnecting {
                    attempt,
                    next_retry_in_ms: delay,
                    reason: redact(reason),
                }));
                let manual = wait_delay(stop, retry, delay);
                if stop.load(Ordering::SeqCst) {
                    return;
                }
                if manual {
                    backoff.reset();
                }
                let _ = tx.send(GatewayUpdate::Connection(Connection::Connecting));
            }
            HeadOutcome::Live {
                mut stream,
                leftover,
            } => {
                backoff.reset();
                let _ = tx.send(GatewayUpdate::Connection(Connection::Live));
                let live_started = Instant::now();
                let mut parser = SseParser::new();
                if !emit_frames(parser.feed(&leftover), tx) {
                    return;
                }
                let mut end_reason: Option<String> = None;
                let mut manual = false;
                let mut chunk = [0u8; 4096];
                loop {
                    if stop.load(Ordering::SeqCst) {
                        return;
                    }
                    if retry.swap(false, Ordering::SeqCst) {
                        manual = true;
                        break;
                    }
                    match stream.read(&mut chunk) {
                        Ok(0) => {
                            end_reason = Some("gateway closed the SSE stream".into());
                            break;
                        }
                        Ok(n) => {
                            if !emit_frames(parser.feed(&chunk[..n]), tx) {
                                return;
                            }
                        }
                        Err(err)
                            if matches!(
                                err.kind(),
                                std::io::ErrorKind::WouldBlock
                                    | std::io::ErrorKind::TimedOut
                                    | std::io::ErrorKind::Interrupted
                            ) => {}
                        Err(err) => {
                            end_reason = Some(format!("SSE read error: {err}"));
                            break;
                        }
                    }
                }
                if stop.load(Ordering::SeqCst) {
                    return;
                }
                if manual {
                    backoff.reset();
                    let _ = tx.send(GatewayUpdate::Connection(Connection::Connecting));
                    continue;
                }
                let live_ms = live_started.elapsed().as_millis() as u64;
                backoff.on_live_ended(live_ms);
                let (attempt, delay) = backoff.on_failure(jitter());
                let _ = tx.send(GatewayUpdate::Connection(Connection::Reconnecting {
                    attempt,
                    next_retry_in_ms: delay,
                    reason: redact(end_reason.unwrap_or_else(|| "SSE stream ended".into())),
                }));
                let was_manual = wait_delay(stop, retry, delay);
                if stop.load(Ordering::SeqCst) {
                    return;
                }
                if was_manual {
                    backoff.reset();
                }
                let _ = tx.send(GatewayUpdate::Connection(Connection::Connecting));
            }
        }
    }
}

fn action_loop(
    url: &str,
    token: Option<&str>,
    rx: Receiver<ActionCmd>,
    tx: &Sender<GatewayUpdate>,
    stop: &AtomicBool,
) {
    let endpoint = Endpoint::from_url(url);
    loop {
        match rx.recv_timeout(Duration::from_millis(80)) {
            Ok(cmd) => {
                let result = match &endpoint {
                    Ok(endpoint) => run_action(endpoint, token, cmd.request)
                        .map_err(|err| protocol::redact_secret(&err, token)),
                    Err(err) => Err(format!("Invalid gateway URL: {err}")),
                };
                if tx
                    .send(GatewayUpdate::ActionDone {
                        action_id: cmd.action_id,
                        result,
                    })
                    .is_err()
                {
                    return;
                }
            }
            Err(RecvTimeoutError::Timeout) => {
                if stop.load(Ordering::SeqCst) {
                    return;
                }
            }
            Err(RecvTimeoutError::Disconnected) => return,
        }
    }
}

fn run_action(
    endpoint: &Endpoint,
    token: Option<&str>,
    request: ActionRequest,
) -> Result<Value, String> {
    match request {
        ActionRequest::Submit {
            submission_id,
            session_id,
            text,
        } => {
            let body = protocol::submit_prompt_body(&submission_id, &session_id, &text);
            http::http_action(endpoint, token, "POST", SUBMIT_PATH, Some(&body))
        }
        ActionRequest::Interrupt {
            submission_id,
            session_id,
        } => {
            let body = protocol::interrupt_body(&submission_id, &session_id);
            http::http_action(endpoint, token, "POST", SUBMIT_PATH, Some(&body))
        }
        ActionRequest::ResolveApproval {
            submission_id,
            session_id,
            request_id,
            allow_once,
        } => {
            let body =
                protocol::approval_body(&submission_id, &session_id, &request_id, allow_once);
            http::http_action(endpoint, token, "POST", APPROVALS_RESOLVE_PATH, Some(&body))
        }
        ActionRequest::AnswerAsk {
            submission_id,
            session_id,
            request_id,
            answer,
        } => {
            let body = protocol::answer_ask_body(&submission_id, &session_id, &request_id, &answer);
            http::http_action(endpoint, token, "POST", APPROVALS_RESOLVE_PATH, Some(&body))
        }
        ActionRequest::SetPermission { permission } => {
            let body = protocol::permission_set_body(&permission);
            http::http_action(endpoint, token, "POST", PERMISSIONS_PATH, Some(&body))
        }
        ActionRequest::FetchPermissions => {
            http::http_action(endpoint, token, "GET", PERMISSIONS_PATH, None)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::time::Duration;

    fn read_http_request(stream: &mut std::net::TcpStream) -> (String, String) {
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut head = String::new();
        let mut content_length = 0usize;
        loop {
            let mut line = String::new();
            let n = reader.read_line(&mut line).unwrap();
            if n == 0 || line == "\r\n" {
                break;
            }
            if let Some(v) = line.strip_prefix("Content-Length:") {
                content_length = v.trim().parse().unwrap_or(0);
            }
            head.push_str(&line);
        }
        let mut body = vec![0u8; content_length];
        if content_length > 0 {
            reader.read_exact(&mut body).unwrap();
        }
        (head, String::from_utf8(body).unwrap())
    }

    #[test]
    fn worker_streams_sse_and_posts_actions() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let url = format!("http://{addr}/v2/events?session_id=companion");

        let server = thread::spawn(move || {
            // Connection 1: SSE.
            let (mut sse, _) = listener.accept().unwrap();
            let (head, _) = read_http_request(&mut sse);
            assert!(head.starts_with("GET /v2/events?session_id=companion HTTP/1.1\r\n"));
            assert!(head.contains("Accept: text/event-stream\r\n"));
            assert!(head.contains("Authorization: Bearer tok-123\r\n"));
            sse.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n")
                .unwrap();
            sse.write_all(
                b"data: {\"session_id\":\"companion\",\"msg\":{\"kind\":\"text_delta\",\"text\":\"hi\"}}\n\n",
            )
            .unwrap();
            sse.flush().unwrap();
            // Hold the stream open while the action POST arrives on connection 2.
            let (mut action, _) = listener.accept().unwrap();
            let (head, body) = read_http_request(&mut action);
            assert!(head.starts_with("POST /v2/submit HTTP/1.1\r\n"));
            assert!(head.contains("Content-Type: application/json\r\n"));
            assert!(head.contains("Authorization: Bearer tok-123\r\n"));
            let v: Value = serde_json::from_str(&body).unwrap();
            assert_eq!(v["op"]["op"], "user_prompt");
            assert_eq!(v["op"]["text"], "hello");
            assert_eq!(v["session_id"], "companion");
            assert_eq!(v["epoch"], 0);
            assert!(v["id"].as_str().unwrap().starts_with("ui-"));
            action
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 11\r\n\r\n{\"ok\":true}",
                )
                .unwrap();
            // Close SSE so the worker reports Reconnecting.
            drop(sse);
        });

        let handle = GatewayHandle::spawn(&url, Some("tok-123".into()));
        let mut saw_live = false;
        let mut saw_delta = false;
        let mut first_reconnect: Option<(u32, u64)> = None;
        let note = |update: &GatewayUpdate, first_reconnect: &mut Option<(u32, u64)>| {
            if let GatewayUpdate::Connection(Connection::Reconnecting {
                attempt,
                next_retry_in_ms,
                ..
            }) = update
                && first_reconnect.is_none()
            {
                *first_reconnect = Some((*attempt, *next_retry_in_ms));
            }
        };
        let deadline = Instant::now() + Duration::from_secs(4);
        while Instant::now() < deadline && !(saw_live && saw_delta) {
            for update in handle.drain() {
                note(&update, &mut first_reconnect);
                match update {
                    GatewayUpdate::Connection(Connection::Live) => saw_live = true,
                    GatewayUpdate::Event(ev) => {
                        assert_eq!(ev.kind, "text_delta");
                        assert_eq!(ev.payload["text"], "hi");
                        saw_delta = true;
                    }
                    _ => {}
                }
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(saw_live, "worker should report Live after HTTP 200 headers");
        assert!(saw_delta, "worker should decode the SSE event");
        assert!(
            first_reconnect.is_none(),
            "stream must stay up while server holds it"
        );

        handle.execute(
            7,
            ActionRequest::Submit {
                submission_id: "ui-1-0".into(),
                session_id: "companion".into(),
                text: "hello".into(),
            },
        );
        let mut action_ok = false;
        let deadline = Instant::now() + Duration::from_secs(4);
        while Instant::now() < deadline && !action_ok {
            for update in handle.drain() {
                note(&update, &mut first_reconnect);
                if let GatewayUpdate::ActionDone { action_id, result } = update
                    && action_id == 7
                {
                    assert_eq!(result.unwrap()["ok"], true);
                    action_ok = true;
                }
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(
            action_ok,
            "action POST result should return through the worker"
        );

        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && first_reconnect.is_none() {
            for update in handle.drain() {
                note(&update, &mut first_reconnect);
            }
            thread::sleep(Duration::from_millis(10));
        }
        let (attempt, delay) =
            first_reconnect.expect("closing SSE should move the worker to Reconnecting");
        assert_eq!(attempt, 1);
        assert!((450..=550).contains(&delay), "{delay}");
        drop(handle);
        server.join().unwrap();
    }

    #[test]
    fn worker_handles_fatal_http_status_and_operator_retry() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let url = format!("http://{addr}/v2/events");
        let server = thread::spawn(move || {
            let (mut first, _) = listener.accept().unwrap();
            let _ = read_http_request(&mut first);
            first
                .write_all(
                    b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 15\r\n\r\n\"token invalid\"",
                )
                .unwrap();
            drop(first);
            let (mut second, _) = listener.accept().unwrap();
            let _ = read_http_request(&mut second);
            second
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n")
                .unwrap();
            second
                .write_all(b"data: {\"session_id\":\"companion\",\"msg\":{\"kind\":\"voice_level\",\"level\":0.5}}\n\n")
                .unwrap();
            second.flush().unwrap();
            thread::sleep(Duration::from_millis(300));
        });

        let handle = GatewayHandle::spawn(&url, None);
        let mut fatal = false;
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && !fatal {
            for update in handle.drain() {
                if let GatewayUpdate::Connection(Connection::Fatal { reason }) = update {
                    assert!(reason.starts_with("HTTP 401"), "{reason}");
                    assert!(reason.contains("token invalid"), "{reason}");
                    fatal = true;
                }
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(fatal, "401 must produce a Fatal connection state");
        handle.retry();
        let mut live = false;
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && !live {
            for update in handle.drain() {
                if matches!(update, GatewayUpdate::Connection(Connection::Live)) {
                    live = true;
                }
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(live, "operator retry should reconnect after Fatal");
        drop(handle);
        server.join().unwrap();
    }

    #[test]
    fn worker_action_failure_returns_error_and_http_errors_are_bounded() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let done = Arc::new(AtomicBool::new(false));
        let done_srv = Arc::clone(&done);
        let server = thread::spawn(move || {
            let mut handled_perm = false;
            while !done_srv.load(Ordering::SeqCst) && !handled_perm {
                match listener.accept() {
                    Ok((mut conn, _)) => {
                        conn.set_nonblocking(false).unwrap();
                        conn.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
                        let (head, _) = read_http_request(&mut conn);
                        if head.starts_with("GET /v2/permissions ") {
                            handled_perm = true;
                            conn.write_all(
                                b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 11\r\n\r\n\"boom\nbody\"",
                            )
                            .unwrap();
                        } else {
                            conn.write_all(
                                b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n",
                            )
                            .unwrap();
                            let hold_done = Arc::clone(&done_srv);
                            thread::spawn(move || {
                                while !hold_done.load(Ordering::SeqCst) {
                                    thread::sleep(Duration::from_millis(10));
                                }
                                drop(conn);
                            });
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        let handle = GatewayHandle::spawn(&format!("http://{addr}/v2/events"), None);
        handle.execute(3, ActionRequest::FetchPermissions);
        let mut outcome = None;
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && outcome.is_none() {
            for update in handle.drain() {
                if let GatewayUpdate::ActionDone { action_id, result } = update
                    && action_id == 3
                {
                    outcome = Some(result);
                }
            }
            thread::sleep(Duration::from_millis(10));
        }
        let err = outcome.expect("action result").unwrap_err();
        assert!(err.starts_with("HTTP 500: 'boom body'"), "{err}");
        assert!(err.chars().count() <= 220);
        // A failed action must not mark the SSE connection offline.
        let mut saw_offline = false;
        for update in handle.drain() {
            if let GatewayUpdate::Connection(
                Connection::Reconnecting { .. } | Connection::Fatal { .. },
            ) = update
            {
                saw_offline = true;
            }
        }
        assert!(!saw_offline, "action failure must not touch SSE state");
        drop(handle);
        done.store(true, Ordering::SeqCst);
        server.join().unwrap();

        // Connection failures also surface as typed action errors, not panics.
        let offline = GatewayHandle::spawn("http://127.0.0.1:1/v2/events", None);
        offline.execute(4, ActionRequest::FetchPermissions);
        let mut offline_err = None;
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && offline_err.is_none() {
            for update in offline.drain() {
                if let GatewayUpdate::ActionDone { action_id, result } = update
                    && action_id == 4
                {
                    offline_err = Some(result.unwrap_err());
                }
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(
            offline_err
                .unwrap()
                .to_ascii_lowercase()
                .contains("connect"),
            "offline action error"
        );
    }
}
