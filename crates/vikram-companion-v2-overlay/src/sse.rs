//! Pure-Rust Gateway v2 SSE client and HTTP action poster for Companion v2.

use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::thread;
use std::time::Duration;

#[derive(Clone, Debug, PartialEq)]
pub enum GatewayMsg {
    Ready,
    Disconnected(String),
    Event {
        session_id: String,
        ts_ms: u64,
        kind: String,
        payload: Value,
    },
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
    stream.write_all(req.as_bytes()).map_err(|e| e.to_string())?;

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

fn post_json(base_url: &str, path: &str, token: Option<&str>, body: Value) -> Result<(), String> {
    let (host, port, _) = parse_http_target(base_url)?;
    let addr = (host.as_str(), port)
        .to_socket_addrs()
        .map_err(|e| e.to_string())?
        .next()
        .ok_or_else(|| "no resolved address".to_owned())?;
    let mut stream =
        TcpStream::connect_timeout(&addr, Duration::from_secs(2)).map_err(|e| e.to_string())?;
    let bytes = serde_json::to_vec(&body).map_err(|e| e.to_string())?;
    let mut req = format!(
        "POST {path} HTTP/1.1\r\nHost: {host}:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
        bytes.len()
    );
    if let Some(tok) = token.filter(|t| !t.trim().is_empty()) {
        req.push_str(&format!("Authorization: Bearer {}\r\n", tok.trim()));
    }
    req.push_str("\r\n");
    stream.write_all(req.as_bytes()).map_err(|e| e.to_string())?;
    stream.write_all(&bytes).map_err(|e| e.to_string())?;
    let mut sink = [0u8; 256];
    let _ = stream.read(&mut sink);
    Ok(())
}

pub fn submit_prompt(base_url: &str, token: Option<&str>, prompt: &str) -> Result<(), String> {
    post_json(
        base_url,
        "/v2/submit",
        token,
        json!({ "prompt": prompt }),
    )
}

pub fn submit_interrupt(base_url: &str, token: Option<&str>, session_id: &str) -> Result<(), String> {
    post_json(
        base_url,
        "/v2/interrupt",
        token,
        json!({ "session_id": session_id }),
    )
}

pub fn resolve_approval(
    base_url: &str,
    token: Option<&str>,
    session_id: &str,
    request_id: &str,
    allow: bool,
) -> Result<(), String> {
    let decision = if allow { "allow_once" } else { "deny" };
    post_json(
        base_url,
        "/v2/approvals/resolve",
        token,
        json!({
            "session_id": session_id,
            "request_id": request_id,
            "decision": decision
        }),
    )
}
