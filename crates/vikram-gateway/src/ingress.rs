//! HTTP ingress for webhook-shaped platforms.
//!
//! Slack, Feishu, LINE, WhatsApp Cloud, Teams and friends push events to a URL; they cannot be
//! polled. This module is the smallest server that can receive those pushes: HTTP/1.1, one request
//! per connection, `Content-Length` bodies, exact-path routing. It is deliberately not a framework
//! — the gateway only needs to turn a POST into bytes for an adapter's `parse_webhook`.
//!
//! Verification is the route's job, not the server's: a route handler calls the adapter's own
//! signature/token check before parsing, and returns 403 when it fails.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::{Mutex, Semaphore, mpsc, watch};
use tokio::time::timeout;

use crate::event::MessageEvent;
use crate::host::{GatewayPlatform, ReplyFuture};
use crate::platform::{OutboundMedia, PlatformAdapter, SendResult};

/// Largest request head accepted (request line + headers). Bodies have their own cap.
pub const MAX_HEAD_BYTES: usize = 64 * 1024;
/// Largest webhook body accepted.
pub const MAX_BODY_BYTES: usize = 4 * 1024 * 1024;
/// How long a client has to finish sending the request head.
pub const HEAD_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a client has to finish sending the declared body, starting after the head arrives.
pub const BODY_TIMEOUT: Duration = Duration::from_secs(30);
/// Concurrent connections allowed before new accepts are shed with a 503.
pub const MAX_CONNECTIONS: usize = 256;
/// A shed connection only gets this long to receive its 503 before the socket is dropped.
const BUSY_TIMEOUT: Duration = Duration::from_secs(2);

/// Webhook paths whose adapters parse a JSON body. A body that parses as JSON is also treated as
/// JSON on its own, covering platform manifests and raft routes mounted at arbitrary paths.
const JSON_WEBHOOK_PATHS: &[&str] = &[
    "/bluebubbles",
    "/whatsapp_cloud",
    "/dingtalk_robot",
    "/feishu",
    "/line",
    "/slack",
    "/qqbot",
    "/google_chat",
    "/teams",
    "/a2a",
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WebhookRequest {
    pub method: String,
    pub path: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl WebhookRequest {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    pub fn body_text(&self) -> Result<&str, String> {
        std::str::from_utf8(&self.body).map_err(|err| format!("body is not utf-8: {err}"))
    }
}

/// `(method, path, headers, content_length)` from a request head.
pub type ParsedHead = (String, String, Vec<(String, String)>, usize);

/// Parse the head of an HTTP/1.1 request. `head` ends with a blank line; `body` is exactly
/// `Content-Length` bytes.
pub fn parse_head(head: &str) -> Option<ParsedHead> {
    let mut lines = head.split("\r\n");
    let request_line = lines.next()?;
    let mut parts = request_line.split_whitespace();
    let method = parts.next()?.to_string();
    let path = parts.next()?.to_string();
    let version = parts.next()?;
    if !version.starts_with("HTTP/1.") {
        return None;
    }
    let mut headers = Vec::new();
    for line in lines {
        if line.is_empty() {
            break;
        }
        let (name, value) = line.split_once(':')?;
        headers.push((name.trim().to_string(), value.trim().to_string()));
    }
    // Duplicate Content-Length headers are only safe when they agree; conflicting values are a
    // request-smuggling shape, so the head is rejected outright.
    let mut length = None;
    for (name, value) in &headers {
        if !name.eq_ignore_ascii_case("content-length") {
            continue;
        }
        let Ok(declared) = value.parse::<usize>() else {
            return None;
        };
        if let Some(previous) = length
            && previous != declared
        {
            return None;
        }
        length = Some(declared);
    }
    Some((method, path, headers, length.unwrap_or(0)))
}

#[async_trait]
pub trait WebhookHandler: Send + Sync {
    /// Return the status and a short body. Called once per request.
    async fn handle(&self, request: WebhookRequest) -> (u16, String);
}

pub struct WebhookHub {
    routes: HashMap<String, Arc<dyn WebhookHandler>>,
}

impl WebhookHub {
    pub fn new() -> Self {
        Self {
            routes: HashMap::new(),
        }
    }

    pub fn route(mut self, path: impl Into<String>, handler: Arc<dyn WebhookHandler>) -> Self {
        self.routes.insert(path.into(), handler);
        self
    }

    pub fn paths(&self) -> Vec<&str> {
        self.routes.keys().map(String::as_str).collect()
    }
}

impl Default for WebhookHub {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl WebhookHandler for WebhookHub {
    async fn handle(&self, request: WebhookRequest) -> (u16, String) {
        // Match the route on the path component only. Handlers need the query
        // string (`hub.mode`, `?password=`, `?token=`, raft's `?max=`), but a
        // query-bearing webhook must not 404 before it reaches one.
        let path = request
            .path
            .split_once('?')
            .map_or(request.path.as_str(), |(path, _)| path);
        match self.routes.get(path) {
            Some(route) => route.handle(request).await,
            None => (404, "not found".to_string()),
        }
    }
}

/// Bind the ingress listener before serving so a host can report the real port (for example,
/// Raft needs the bound wake endpoint before it spawns its bridge).
pub async fn bind(bind: &str) -> Result<TcpListener, String> {
    TcpListener::bind(bind)
        .await
        .map_err(|err| format!("cannot bind {bind}: {err}"))
}

/// Serve an already-bound listener until `stop` is set, with production connection limits.
pub async fn serve_listener(
    listener: TcpListener,
    hub: Arc<dyn WebhookHandler>,
    stop: watch::Receiver<bool>,
) -> Result<(), String> {
    serve_on(
        listener,
        hub,
        stop,
        MAX_CONNECTIONS,
        HEAD_TIMEOUT,
        BODY_TIMEOUT,
    )
    .await
}

/// Serve the hub until `stop` is set. The bind string is `host:port`.
pub async fn serve(
    addr: &str,
    hub: Arc<dyn WebhookHandler>,
    stop: watch::Receiver<bool>,
) -> Result<(), String> {
    let listener = bind(addr).await?;
    eprintln!("[gateway] webhook ingress listening on {addr}");
    serve_listener(listener, hub, stop).await
}

/// The accept loop, with its limits passed in so tests can bind an ephemeral port and use short
/// timeouts instead of waiting out the production values.
async fn serve_on(
    listener: TcpListener,
    hub: Arc<dyn WebhookHandler>,
    mut stop: watch::Receiver<bool>,
    max_connections: usize,
    head_timeout: Duration,
    body_timeout: Duration,
) -> Result<(), String> {
    let permits = Arc::new(Semaphore::new(max_connections));
    loop {
        tokio::select! {
            changed = stop.changed() => {
                if changed.is_err() || *stop.borrow() {
                    return Ok(());
                }
            }
            accepted = listener.accept() => {
                let Ok((stream, _peer)) = accepted else { continue };
                // Acquire synchronously in the accept loop: two connections accepted back to back
                // then get a deterministic permit/full answer instead of racing inside tasks.
                let permit = Arc::clone(&permits).try_acquire_owned();
                let hub = Arc::clone(&hub);
                tokio::spawn(async move {
                    match permit {
                        Ok(_permit) => {
                            let _ = handle_connection(stream, hub, head_timeout, body_timeout).await;
                        }
                        Err(_) => {
                            let mut stream = stream;
                            let _ = timeout(BUSY_TIMEOUT, respond(&mut stream, 503, "busy")).await;
                        }
                    }
                });
            }
        }
    }
}

enum HeadRead {
    End(usize),
    TooLarge,
    Closed,
}

async fn read_head(
    stream: &mut tokio::net::TcpStream,
    buffer: &mut Vec<u8>,
    chunk: &mut [u8; 4096],
) -> Result<HeadRead, std::io::Error> {
    loop {
        let read = stream.read(chunk).await?;
        if read == 0 {
            return Ok(HeadRead::Closed);
        }
        buffer.extend_from_slice(&chunk[..read]);
        if let Some(position) = find_head_end(buffer) {
            return Ok(HeadRead::End(position));
        }
        if buffer.len() > MAX_HEAD_BYTES {
            return Ok(HeadRead::TooLarge);
        }
    }
}

async fn read_body(
    stream: &mut tokio::net::TcpStream,
    chunk: &mut [u8; 4096],
    mut body: Vec<u8>,
    declared: usize,
) -> Result<Vec<u8>, std::io::Error> {
    while body.len() < declared {
        let read = stream.read(chunk).await?;
        if read == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..read]);
    }
    Ok(body)
}

/// Whether the media type names JSON: `application/json` (parameters such as `charset` ignored)
/// or a structured-syntax `+json` type.
fn is_json_media_type(value: &str) -> bool {
    let media = value
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    media == "application/json" || media.ends_with("+json")
}

/// Whether the body is a JSON object or array. A bare scalar is not treated as a JSON webhook
/// body: form-encoded and other textual payloads must not trip the media-type check.
fn is_json_body(body: &[u8]) -> bool {
    let Some(first) = body
        .iter()
        .find(|byte| !byte.is_ascii_whitespace())
        .copied()
    else {
        return false;
    };
    if !matches!(first, b'{' | b'[') {
        return false;
    }
    serde_json::from_slice::<serde_json::Value>(body).is_ok()
}

/// The 415 decision: a POST whose declared media type is not JSON, on a route whose adapter reads
/// JSON or with a body that already parses as JSON. A request that declares no `Content-Type` stays
/// permissive — several senders omit it, and the route's signature and parse checks still run.
fn rejects_unsupported_media_type(
    method: &str,
    path: &str,
    headers: &[(String, String)],
    body: &[u8],
) -> bool {
    if method != "POST" {
        return false;
    }
    let Some(content_type) = headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("content-type"))
        .map(|(_, value)| value.as_str())
    else {
        return false;
    };
    if content_type.trim().is_empty() || is_json_media_type(content_type) {
        return false;
    }
    let path = path.split_once('?').map_or(path, |(path, _)| path);
    JSON_WEBHOOK_PATHS.contains(&path) || is_json_body(body)
}

async fn handle_connection(
    mut stream: tokio::net::TcpStream,
    hub: Arc<dyn WebhookHandler>,
    head_timeout: Duration,
    body_timeout: Duration,
) -> Result<(), std::io::Error> {
    let mut buffer = Vec::with_capacity(8 * 1024);
    let mut chunk = [0u8; 4096];
    let head_end = match timeout(
        head_timeout,
        read_head(&mut stream, &mut buffer, &mut chunk),
    )
    .await
    {
        Ok(Ok(HeadRead::End(position))) => position,
        Ok(Ok(HeadRead::TooLarge)) => {
            return respond(&mut stream, 431, "request head too large").await;
        }
        Ok(Ok(HeadRead::Closed)) => return Ok(()),
        Ok(Err(err)) => return Err(err),
        Err(_) => return respond(&mut stream, 408, "request timeout").await,
    };

    let head = String::from_utf8_lossy(&buffer[..head_end]).into_owned();
    let Some((method, path, headers, declared)) = parse_head(&head) else {
        return respond(&mut stream, 400, "malformed request").await;
    };
    if method != "POST" && method != "GET" {
        return respond(&mut stream, 405, "method not allowed").await;
    }
    if declared > MAX_BODY_BYTES {
        return respond(&mut stream, 413, "body too large").await;
    }

    let body = buffer[head_end..].to_vec();
    let body = match timeout(
        body_timeout,
        read_body(&mut stream, &mut chunk, body, declared),
    )
    .await
    {
        Ok(Ok(body)) => body,
        Ok(Err(err)) => return Err(err),
        Err(_) => return respond(&mut stream, 408, "request timeout").await,
    };
    // A peer that declares N bytes and hangs up early must not have its truncated body dispatched:
    // a signature or parse check over half a payload is not a check at all.
    if body.len() < declared {
        return respond(&mut stream, 400, "incomplete body").await;
    }
    let mut body = body;
    body.truncate(declared);

    // A well-formed body in the wrong media type is a client error the route should not have to
    // parse: answer 415 before authentication so a text/plain probe never reaches an adapter.
    if rejects_unsupported_media_type(&method, &path, &headers, &body) {
        return respond(&mut stream, 415, "unsupported media type").await;
    }

    let request = WebhookRequest {
        method,
        path,
        headers,
        body,
    };
    let (status, message) = hub.handle(request).await;
    respond(&mut stream, status, &message).await
}

fn find_head_end(buffer: &[u8]) -> Option<usize> {
    buffer
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .map(|position| position + 4)
}

fn reason_phrase(status: u16) -> &'static str {
    match status {
        200 => "OK",
        202 => "Accepted",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        408 => "Request Timeout",
        413 => "Payload Too Large",
        415 => "Unsupported Media Type",
        431 => "Request Header Fields Too Large",
        503 => "Service Unavailable",
        _ => "Error",
    }
}

async fn respond(
    stream: &mut tokio::net::TcpStream,
    status: u16,
    body: &str,
) -> Result<(), std::io::Error> {
    let reason = reason_phrase(status);
    let content_type = if body.trim_start().starts_with(['{', '[']) {
        "application/json"
    } else {
        "text/plain; charset=utf-8"
    };
    let response = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(response.as_bytes()).await?;
    stream.shutdown().await
}

/// A platform whose events arrive over the ingress listener rather than a poll.
///
/// The HTTP route pushes parsed events into the channel this type drains; `send` goes through the
/// adapter exactly like a polled platform.
pub struct WebhookPlatform {
    name: String,
    sender: mpsc::Sender<MessageEvent>,
    receiver: Mutex<mpsc::Receiver<MessageEvent>>,
    adapter: Arc<dyn PlatformAdapter>,
}

impl WebhookPlatform {
    pub fn new(name: impl Into<String>, adapter: Arc<dyn PlatformAdapter>) -> Arc<Self> {
        let (sender, receiver) = mpsc::channel(64);
        Arc::new(Self {
            name: name.into(),
            sender,
            receiver: Mutex::new(receiver),
            adapter,
        })
    }

    /// The route handler's half: every event pushed here becomes one turn.
    pub fn sender(&self) -> mpsc::Sender<MessageEvent> {
        self.sender.clone()
    }
}

#[async_trait]
impl GatewayPlatform for WebhookPlatform {
    fn name(&self) -> &str {
        &self.name
    }

    fn adapter(&self) -> Option<&dyn PlatformAdapter> {
        Some(self.adapter.as_ref())
    }

    async fn next_events(&self) -> Result<Vec<MessageEvent>, String> {
        let mut receiver = self.receiver.lock().await;
        match receiver.recv().await {
            Some(event) => Ok(vec![event]),
            None => Err("webhook channel closed".to_string()),
        }
    }

    async fn send(&self, chat_id: &str, content: &str) -> SendResult {
        self.adapter.send(chat_id, content, None, None).await
    }

    async fn send_media(
        &self,
        chat_id: &str,
        media: &OutboundMedia,
        reply_to: Option<&str>,
    ) -> SendResult {
        self.adapter.send_media(chat_id, media, reply_to).await
    }
}

/// Build a handler that verifies, parses, and forwards events to a platform's channel.
pub fn event_route<F>(handler: F) -> Arc<dyn WebhookHandler>
where
    F: Fn(WebhookRequest) -> Pin<Box<dyn Future<Output = (u16, String)> + Send>>
        + Send
        + Sync
        + 'static,
{
    Arc::new(EventRoute {
        handler: Box::new(handler),
    })
}

/// The boxed async handler a route is built from.
pub type RouteFn =
    dyn Fn(WebhookRequest) -> Pin<Box<dyn Future<Output = (u16, String)> + Send>> + Send + Sync;

struct EventRoute {
    handler: Box<RouteFn>,
}

#[async_trait]
impl WebhookHandler for EventRoute {
    async fn handle(&self, request: WebhookRequest) -> (u16, String) {
        (self.handler)(request).await
    }
}

/// One turn's reply for a webhook event; provided so routes do not need to import the host type.
pub type WebhookReply = ReplyFuture;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_request_head_is_parsed_with_content_length() {
        let (method, path, headers, length) = parse_head(
            "POST /feishu HTTP/1.1\r\nHost: x\r\nContent-Length: 12\r\nContent-Type: application/json\r\n",
        )
        .expect("parsed");
        assert_eq!(method, "POST");
        assert_eq!(path, "/feishu");
        assert_eq!(length, 12);
        assert!(
            headers
                .iter()
                .any(|(name, value)| name == "Host" && value == "x")
        );
    }

    #[test]
    fn a_request_without_content_length_has_an_empty_body() {
        let (_, _, _, length) = parse_head("POST /x HTTP/1.1\r\nHost: y\r\n").unwrap();
        assert_eq!(length, 0);
    }

    #[test]
    fn duplicate_content_length_headers_must_agree() {
        let head = "POST /x HTTP/1.1\r\nHost: y\r\nContent-Length: 3\r\ncontent-length: 3\r\n";
        assert_eq!(parse_head(head).expect("parsed").3, 3);
        let head = "POST /x HTTP/1.1\r\nHost: y\r\nContent-Length: 3\r\nContent-Length: 4\r\n";
        assert!(parse_head(head).is_none());
        let head = "POST /x HTTP/1.1\r\nHost: y\r\nContent-Length: nope\r\n";
        assert!(parse_head(head).is_none());
    }

    #[test]
    fn malformed_heads_are_rejected() {
        assert!(parse_head("").is_none());
        assert!(parse_head("POST /x").is_none());
        assert!(parse_head("POST /x HTTP/1.1\r\nBroken-Header\r\n").is_none());
    }

    #[test]
    fn the_head_end_finds_the_blank_line() {
        assert_eq!(find_head_end(b"POST / HTTP/1.1\r\n\r\nbody"), Some(19));
        assert_eq!(find_head_end(b"POST / HTTP/1.1\r\n"), None);
    }

    #[test]
    fn status_codes_carry_a_reason_phrase() {
        assert_eq!(reason_phrase(408), "Request Timeout");
        assert_eq!(reason_phrase(503), "Service Unavailable");
        assert_eq!(reason_phrase(431), "Request Header Fields Too Large");
        assert_eq!(reason_phrase(413), "Payload Too Large");
        assert_eq!(reason_phrase(415), "Unsupported Media Type");
        assert_eq!(reason_phrase(999), "Error");
    }

    #[test]
    fn a_non_json_content_type_on_a_json_webhook_is_415() {
        let headers = |value: &str| vec![("Content-Type".to_string(), value.to_string())];
        let json_body = br#"{"type":"message","id":"a-1"}"#;

        // A charset parameter does not stop `application/json` from being JSON.
        assert!(!rejects_unsupported_media_type(
            "POST",
            "/teams",
            &headers("application/json; charset=utf-8"),
            json_body,
        ));
        assert!(!rejects_unsupported_media_type(
            "POST",
            "/teams",
            &headers("application/vnd.api+json"),
            json_body,
        ));
        // The route is a JSON webhook even when the body itself does not parse.
        assert!(rejects_unsupported_media_type(
            "POST",
            "/teams",
            &headers("text/plain"),
            b"not json",
        ));
        // A body that parses as JSON is enough on a route the list does not name.
        assert!(rejects_unsupported_media_type(
            "POST",
            "/manifest-hook",
            &headers("text/plain"),
            json_body,
        ));
        // A form post to an unknown route is not JSON and keeps its existing handling.
        assert!(!rejects_unsupported_media_type(
            "POST",
            "/sms",
            &headers("application/x-www-form-urlencoded"),
            b"Body=hi&From=%2B1",
        ));
        // A missing header stays permissive; GET is never a JSON body route.
        assert!(!rejects_unsupported_media_type(
            "POST",
            "/teams",
            &[],
            json_body,
        ));
        assert!(!rejects_unsupported_media_type(
            "GET",
            "/teams",
            &headers("text/plain"),
            json_body,
        ));
    }

    #[test]
    fn ingress_limits_are_wired_to_bounded_values() {
        assert_eq!(HEAD_TIMEOUT, Duration::from_secs(10));
        assert_eq!(BODY_TIMEOUT, Duration::from_secs(30));
        assert_eq!(MAX_CONNECTIONS, 256);
        assert!(HEAD_TIMEOUT < BODY_TIMEOUT);
    }

    #[tokio::test]
    async fn a_stalled_request_head_gets_408_and_the_connection_closes() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let hub: Arc<dyn WebhookHandler> = Arc::new(WebhookHub::new());
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("accept");
            // Short timeouts keep the test well under a second.
            handle_connection(
                stream,
                hub,
                Duration::from_millis(100),
                Duration::from_millis(500),
            )
            .await
        });

        let mut client = tokio::net::TcpStream::connect(addr).await.expect("connect");
        // A complete request line is not a complete head; the server waits for CRLFCRLF.
        client
            .write_all(b"POST /hook HTTP/1.1\r\nHost: local")
            .await
            .expect("write partial head");
        let mut response = Vec::new();
        client
            .read_to_end(&mut response)
            .await
            .expect("read response");
        let response = String::from_utf8_lossy(&response);
        assert!(
            response.starts_with("HTTP/1.1 408 Request Timeout"),
            "unexpected response: {response:?}"
        );
        let result = server.await.expect("server task");
        assert!(result.is_ok(), "408 write failed: {result:?}");
    }

    #[tokio::test]
    async fn a_stalled_body_gets_408_after_the_head() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let hub: Arc<dyn WebhookHandler> = Arc::new(WebhookHub::new());
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("accept");
            handle_connection(
                stream,
                hub,
                Duration::from_millis(500),
                Duration::from_millis(100),
            )
            .await
        });

        let mut client = tokio::net::TcpStream::connect(addr).await.expect("connect");
        // The head is complete, but only two of the ten declared body bytes ever arrive.
        client
            .write_all(b"POST /hook HTTP/1.1\r\nHost: local\r\nContent-Length: 10\r\n\r\nab")
            .await
            .expect("write head and partial body");
        let mut response = Vec::new();
        client
            .read_to_end(&mut response)
            .await
            .expect("read response");
        let response = String::from_utf8_lossy(&response);
        assert!(
            response.starts_with("HTTP/1.1 408 Request Timeout"),
            "unexpected response: {response:?}"
        );
        let result = server.await.expect("server task");
        assert!(result.is_ok(), "408 write failed: {result:?}");
    }

    #[tokio::test]
    async fn a_full_connection_cap_answers_503() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        // Keep the sender alive so `stop.changed()` does not end the accept loop.
        let (_stop_tx, stop_rx) = watch::channel(false);
        let hub: Arc<dyn WebhookHandler> = Arc::new(WebhookHub::new());
        let server = tokio::spawn(serve_on(
            listener,
            hub,
            stop_rx,
            1,
            Duration::from_secs(5),
            Duration::from_secs(5),
        ));

        // The first connection holds the only permit by never finishing its head.
        let first = tokio::net::TcpStream::connect(addr)
            .await
            .expect("first connect");
        let mut shed = tokio::net::TcpStream::connect(addr)
            .await
            .expect("second connect");
        let mut response = Vec::new();
        shed.read_to_end(&mut response).await.expect("read 503");
        let response = String::from_utf8_lossy(&response);
        assert!(
            response.starts_with("HTTP/1.1 503 Service Unavailable"),
            "unexpected response: {response:?}"
        );

        drop(first);
        server.abort();
    }

    #[tokio::test]
    async fn the_hub_routes_by_exact_path_and_404s_otherwise() {
        let hub = WebhookHub::new().route(
            "/ok",
            event_route(|request| {
                Box::pin(async move { (200, format!("got {} bytes", request.body.len())) })
            }),
        );
        let request = WebhookRequest {
            method: "POST".into(),
            path: "/ok".into(),
            headers: Vec::new(),
            body: b"abc".to_vec(),
        };
        assert_eq!(hub.handle(request).await, (200, "got 3 bytes".into()));

        let missing = WebhookRequest {
            method: "POST".into(),
            path: "/nope".into(),
            headers: Vec::new(),
            body: Vec::new(),
        };
        assert_eq!(hub.handle(missing).await.0, 404);
    }

    #[tokio::test]
    async fn a_route_matches_when_the_request_carries_a_query_string() {
        let hub = WebhookHub::new().route(
            "/whatsapp_cloud",
            event_route(|request| Box::pin(async move { (200, request.path.clone()) })),
        );
        let request = WebhookRequest {
            method: "GET".into(),
            path: "/whatsapp_cloud?hub.mode=subscribe&hub.verify_token=t".into(),
            headers: Vec::new(),
            body: Vec::new(),
        };
        assert_eq!(
            hub.handle(request).await,
            (
                200,
                "/whatsapp_cloud?hub.mode=subscribe&hub.verify_token=t".into()
            ),
            "the handler still sees the full target"
        );
    }

    #[tokio::test]
    async fn a_webhook_platform_delivers_pushed_events() {
        struct Dummy;
        #[async_trait]
        impl PlatformAdapter for Dummy {
            async fn connect(&mut self, _: bool) -> bool {
                true
            }
            async fn disconnect(&mut self) {}
            async fn send(
                &self,
                chat_id: &str,
                content: &str,
                _: Option<&str>,
                _: Option<serde_json::Value>,
            ) -> SendResult {
                SendResult::ok(format!("{chat_id}:{content}"))
            }
            async fn get_chat_info(&self, chat_id: &str) -> crate::platform::ChatInfo {
                crate::platform::ChatInfo {
                    name: chat_id.into(),
                    chat_type: "dm".into(),
                }
            }
        }

        let platform = WebhookPlatform::new("dummy", Arc::new(Dummy));
        let sender = platform.sender();
        let event = MessageEvent::new(
            "hello",
            crate::event::SessionSource::new(
                crate::event::Platform::new("dummy").unwrap(),
                "chat-1",
            ),
        );
        sender.send(event).await.unwrap();
        let events = platform.next_events().await.unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].text, "hello");
        assert!(platform.send("chat-1", "reply").await.success);
    }

    // -- arbitrary-input tests: head parsing and body decoding must never panic ----------------

    /// Deterministic xorshift for the arbitrary-input tests.
    struct FuzzRng(u64);

    impl FuzzRng {
        fn next(&mut self) -> u64 {
            let mut state = self.0;
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            self.0 = state;
            state
        }

        fn below(&mut self, bound: usize) -> usize {
            if bound == 0 {
                0
            } else {
                (self.next() % bound as u64) as usize
            }
        }
    }

    /// A pseudo-random HTTP-head-shaped string: request lines, header lines, CRLFs and hostile
    /// bytes mixed together.
    fn fuzz_head(rng: &mut FuzzRng) -> String {
        const PIECES: &[&str] = &[
            "POST",
            "GET",
            "/path",
            "HTTP/1.1",
            "\r\n",
            "\n",
            "Content-Length",
            ":",
            " ",
            "abc",
            "999999999999999999999",
            "-1",
            "Host: x",
            "content-length: 5",
            "\r",
            "\t",
            "\"",
            "é",
            "🙂",
            "Transfer-Encoding: chunked",
        ];
        let mut out = String::new();
        for _ in 0..1 + rng.below(24) {
            out.push_str(PIECES[rng.below(PIECES.len())]);
        }
        out
    }

    /// `parse_head` on arbitrary input: `Some` or `None`, never a panic.
    #[test]
    fn parse_head_never_panics_on_arbitrary_input() {
        let mut rng = FuzzRng(0x11CE_5EED_0BAD_F00D);
        for _ in 0..3000 {
            let head = fuzz_head(&mut rng);
            let _ = parse_head(&head);
        }
        // Edge cases: empty, only CRLF, NULs, huge content-length digits, duplicate headers.
        for head in [
            "",
            "\r\n\r\n",
            "POST /x HTTP/1.1\r\n\r\n",
            "POST /x HTTP/1.1\r\nContent-Length: 18446744073709551616\r\n\r\n",
            "POST /x HTTP/1.1\r\nContent-Length: -1\r\n\r\n",
            "POST /x HTTP/1.1\r\nContent-Length: 1\r\ncontent-length: 2\r\n\r\n",
            "POST /x HTTP/1.1\r\nBadHeaderLine\r\n\r\n",
            "\u{0}\u{fffd} /x HTTP/1.1\r\n\r\n",
        ] {
            let _ = parse_head(head);
        }
    }

    /// `find_head_end` and `WebhookRequest::body_text` on arbitrary bytes.
    #[test]
    fn body_helpers_never_panics_on_arbitrary_bytes() {
        let mut rng = FuzzRng(0xABCD_EF01_2345_6789);
        for _ in 0..3000 {
            let len = rng.below(512);
            let body: Vec<u8> = (0..len).map(|_| rng.next() as u8).collect();
            let _ = find_head_end(&body);
            let request = WebhookRequest {
                method: "POST".to_string(),
                path: "/x".to_string(),
                headers: Vec::new(),
                body: body.clone(),
            };
            let _ = request.body_text();
            let _ = request.header("content-length");
        }
        // Valid-then-garbage: a real head followed by arbitrary tail bytes.
        let mut buffer = b"POST /x HTTP/1.1\r\nHost: h\r\n\r\n".to_vec();
        buffer.extend((0..200).map(|i| (i * 31 + 7) as u8));
        let end = find_head_end(&buffer).expect("head end found");
        assert_eq!(&buffer[..end], b"POST /x HTTP/1.1\r\nHost: h\r\n\r\n");
        let request = WebhookRequest {
            method: "POST".to_string(),
            path: "/x".to_string(),
            headers: Vec::new(),
            body: buffer[end..].to_vec(),
        };
        let _ = request.body_text();
    }
}
