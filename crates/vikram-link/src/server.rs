//! The listener: eight routes, one boundary, one audit line per action.
//!
//! One thread per connection, and the thread owns the socket from the first byte to the last. The
//! WebSocket path is the reason: tungstenite's frame codec keeps its partial frame in its own
//! buffer, so a read that times out between frames costs nothing and the same thread can drain the
//! event bus and answer a ping without a second socket handle.

use crate::audit::{Audit, AuditEntry, UNKNOWN_TOKEN};
use crate::http::{self, Request, Response};
use crate::policy::{Action, Denial, Target, authorize};
use crate::tier::{SessionOwner, Tier};
use crate::time::{iso8601, now_ms, remaining_label};
use crate::token::{
    AddRequest, Lifetime, TokenStore, Verdict, constant_time_eq, link_dir, max_temp_ms,
};
use crate::wire;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tungstenite::protocol::{Role, WebSocket, WebSocketConfig};
use vikram_contracts::{ApprovalId, HiveId, Message, PermissionMode, SessionId};
use vikram_runtime::RuntimeHandle;
use vikram_runtime::types::{NoticeLevel, RuntimeEvent};

/// How long a request may take before the connection is dropped.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a WebSocket read waits before the loop drains the event bus again.
const EVENT_TICK: Duration = Duration::from_millis(25);
/// How often the session-ownership map is rebuilt on a live event stream.
const OWNER_REFRESH: Duration = Duration::from_secs(2);
/// The default audit page.
const AUDIT_PAGE: usize = 200;
/// The largest request body a route will parse. Anything above this is refused with a 413 before
/// JSON parsing, so a huge payload never reaches `serde_json`.
const MAX_REQUEST_BODY: usize = 2 * 1024 * 1024;
/// A request id is echoed as a header, so it is kept short and ASCII.
const REQUEST_ID_MAX: usize = 128;
/// The http reader's own body ceiling. It answers this exact text, which the connection turns into
/// a 413 rather than a generic parse failure.
const HTTP_BODY_TOO_LARGE: &str = "the request body is larger than this server accepts";

#[derive(Clone, Debug)]
pub struct ServerConfig {
    /// `127.0.0.1:7717` unless the operator says otherwise.
    pub bind: String,
    pub tls_cert: Option<PathBuf>,
    pub tls_key: Option<PathBuf>,
    /// The bootstrap secret. Required for a non-loopback bind, and accepted as the owner token.
    pub env_token: Option<String>,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            bind: "127.0.0.1:7717".to_owned(),
            tls_cert: None,
            tls_key: None,
            env_token: std::env::var("VIKRAM_LINK_TOKEN")
                .ok()
                .filter(|token| !token.trim().is_empty()),
        }
    }
}

/// One hive run this server started for a caller: running, or landed with the rows it added
/// (or the runtime's error). Keyed by run id in [`Shared`]; a hive's finished records are
/// pruned when its next run starts, so the map holds at most one settled run per hive plus
/// whatever is in flight.
#[derive(Clone)]
struct HiveRunRecord {
    hive: HiveId,
    state: HiveRunState,
    /// Transcript row ids that existed before this run started: a status read diffs the
    /// live transcript against it, so rows appear while the run is still going.
    baseline: std::collections::HashSet<String>,
}

#[derive(Clone)]
enum HiveRunState {
    Running,
    Finished(Vec<vikram_store::HiveMessageRow>),
    Failed(String),
}

struct Shared {
    handle: RuntimeHandle,
    /// Hive runs started through `POST /link/hives/run`, by run id. A batch run's outcome
    /// cannot ride its (promptly answered) request, so the spawned task settles its record
    /// here and the caller reads it back with `POST /link/hives/run/get`.
    hive_runs: Arc<Mutex<HashMap<String, HiveRunRecord>>>,
    /// The runtime's own handle. A connection thread is not inside the async runtime, and a turn is
    /// started with `tokio::spawn`, so the context is entered once per connection and every call
    /// into the runtime inherits it.
    tokio: tokio::runtime::Handle,
    tokens: Arc<Mutex<TokenStore>>,
    audit: Arc<Audit>,
    bootstrap: Option<String>,
    tls: Option<Arc<rustls::ServerConfig>>,
    triggers: Option<Arc<dyn TriggerSink>>,
}

/// Where a fired webhook hook goes.
///
/// The link server owns the HTTP edge — token, tier, audit line — but what a hook *means* belongs
/// to the embedder: for `vikram link serve` that is the daemon's event store, reached through the
/// CLI's daemon bindings. Keeping it a trait is what lets this crate stay free of the daemon's
/// dependency tree, and a server nobody wired a sink into answers 503 rather than pretending.
pub trait TriggerSink: Send + Sync {
    /// Record that hook `name` fired, with `detail` the request body verbatim. The return is a
    /// one-line receipt for the response and the audit detail.
    fn fire(&self, name: &str, detail: &str) -> Result<String, String>;
    /// The hook names something subscribes to, sorted. A bare `on webhook` subscription catches
    /// every name, so the list is what is *named*, not what can fire.
    fn hooks(&self) -> Result<Vec<String>, String>;
}

/// A token that authenticated this request.
#[derive(Clone, Debug)]
struct Auth {
    name: String,
    tier: Tier,
    owner: bool,
}

pub struct Server {
    listener: TcpListener,
    addr: SocketAddr,
    tokens: Arc<Mutex<TokenStore>>,
    audit: Arc<Audit>,
    bootstrap: Option<String>,
    tls: Option<Arc<rustls::ServerConfig>>,
    triggers: Option<Arc<dyn TriggerSink>>,
}

/// Stops a server that was started with [`Server::serve_until`] from another thread.
///
/// `vikram link serve` never needs it — that process serves until it is killed. An embedder does:
/// the accept loop blocks the thread it is on, so the way out is a flag the loop reads, and one
/// connection to the port to wake an `accept` that is already waiting. That is the whole trick, and
/// it is here rather than in the embedder so the loop and its wake-up cannot drift apart.
#[derive(Clone, Debug)]
pub struct Shutdown {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
}

impl Shutdown {
    fn new(addr: SocketAddr) -> Shutdown {
        Shutdown {
            addr,
            stop: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Whether the accept loop has been told to stop.
    pub fn is_stopped(&self) -> bool {
        self.stop.load(Ordering::SeqCst)
    }

    /// Ask the accept loop to stop, and wake it if it is waiting on `accept`. Idempotent.
    pub fn stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
        // Nothing is read from this connection: it exists only to make `accept` return so the loop
        // can see the flag. A failed dial means the listener is already gone, which is the same
        // outcome.
        let _ = TcpStream::connect_timeout(&self.addr, Duration::from_millis(500));
    }
}

impl Server {
    /// Bind and validate. Nothing is served until [`Server::serve`] is called, so a test can bind
    /// port 0 and learn the port before a client connects.
    pub fn bind(config: ServerConfig) -> Result<Server, String> {
        let addr = resolve(&config.bind)?;
        let bootstrap = config
            .env_token
            .map(|token| token.trim().to_owned())
            .filter(|token| !token.is_empty());
        if !addr.ip().is_loopback() && bootstrap.is_none() {
            return Err(format!(
                "refusing to bind {addr}: that address is reachable from outside this machine, so it needs a bootstrap secret — set VIKRAM_LINK_TOKEN (a long random string) or bind 127.0.0.1 and reach it through an SSH tunnel"
            ));
        }
        let tls = match (&config.tls_cert, &config.tls_key) {
            (None, None) => None,
            (Some(cert), Some(key)) => Some(Arc::new(tls_config(cert, key)?)),
            _ => {
                return Err(
                    "TLS needs both --tls-cert and --tls-key; one without the other is a mistake, not a default"
                        .into(),
                );
            }
        };
        let listener = TcpListener::bind(addr).map_err(|e| format!("cannot bind {addr}: {e}"))?;
        let addr = listener
            .local_addr()
            .map_err(|e| format!("cannot read the bound address: {e}"))?;
        let tokens = Arc::new(Mutex::new(TokenStore::at_home()?));
        let audit = Arc::new(Audit::open(link_dir().join("audit.jsonl"))?);
        Ok(Server {
            listener,
            addr,
            tokens,
            audit,
            bootstrap,
            tls,
            triggers: None,
        })
    }

    /// Put the audit lines somewhere else. `vikram link serve` never calls this; an embedded
    /// local hub does, so `link/audit.jsonl` stays about remote access.
    pub fn with_audit(mut self, path: impl Into<PathBuf>) -> Result<Server, String> {
        self.audit = Arc::new(Audit::open(path)?);
        Ok(self)
    }

    /// Attach the trigger surface (`POST /triggers/<name>`, `GET /triggers`). Without one those
    /// routes answer 503 — the API shape is stable, the backend is the embedder's choice.
    pub fn with_triggers(mut self, sink: Arc<dyn TriggerSink>) -> Self {
        self.triggers = Some(sink);
        self
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn scheme(&self) -> &'static str {
        if self.tls.is_some() { "https" } else { "http" }
    }

    /// A handle that stops a [`Server::serve_until`] running on another thread.
    pub fn shutdown(&self) -> Shutdown {
        Shutdown::new(self.addr)
    }

    /// Serve until the process stops. Each connection is a thread; a slow client cannot hold up
    /// the accept loop. The runtime's handle is passed in because a turn is started with
    /// `tokio::spawn`, and these threads are not inside that runtime.
    pub fn serve(self, handle: RuntimeHandle, tokio: tokio::runtime::Handle) -> Result<(), String> {
        // Nothing holds this handle, so the flag it would set is never set: the loop is the same
        // one `serve` always was.
        let shutdown = self.shutdown();
        self.serve_until(handle, tokio, shutdown)
    }

    /// Serve until `shutdown` is stopped.
    ///
    /// This is the entry an embedder wants: `vikram companion` runs the overlay's blocking loop on
    /// its main thread and this server on another, and it has to prove the thread is gone before
    /// the process is.
    pub fn serve_until(
        self,
        handle: RuntimeHandle,
        tokio: tokio::runtime::Handle,
        shutdown: Shutdown,
    ) -> Result<(), String> {
        let shared = Arc::new(Shared {
            handle,
            hive_runs: Arc::new(Mutex::new(HashMap::new())),
            tokio,
            tokens: self.tokens,
            audit: self.audit,
            bootstrap: self.bootstrap,
            tls: self.tls,
            triggers: self.triggers,
        });
        loop {
            if shutdown.is_stopped() {
                break;
            }
            match self.listener.accept() {
                Ok((stream, _peer)) => {
                    // A stop that arrived while `accept` was waiting arrives here as one last
                    // connection; drop it instead of serving a client on the way out.
                    if shutdown.is_stopped() {
                        break;
                    }
                    let shared = Arc::clone(&shared);
                    std::thread::spawn(move || {
                        if let Err(err) = connection(stream, shared) {
                            eprintln!("vikram link: connection failed: {err}");
                        }
                    });
                }
                Err(err) => {
                    // A failed accept is the listener's problem, not a client's: report it and keep
                    // serving, because one transient error must not take every linked device down.
                    eprintln!("vikram link: accept failed: {err}");
                }
            }
        }
        Ok(())
    }
}

fn resolve(bind: &str) -> Result<SocketAddr, String> {
    bind.to_socket_addrs()
        .map_err(|e| format!("`{bind}` is not an address this machine can bind: {e}"))?
        .next()
        .ok_or_else(|| format!("`{bind}` did not resolve to an address"))
}

/// Keep a client-supplied request id to printable ASCII, at most [`REQUEST_ID_MAX`] characters.
/// CR and LF go first: an id is written into a response header, so a newline in it would split the
/// header and let a caller inject one.
fn sanitize_request_id(raw: &str) -> String {
    raw.chars()
        .filter(|ch| ch.is_ascii() && !ch.is_ascii_control())
        .take(REQUEST_ID_MAX)
        .collect()
}

/// A short id for a request that did not carry one: 16 hex digits built from the wall clock and a
/// per-process counter, which is enough to correlate a reply with a log line without a dependency.
fn generate_request_id() -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let sequence = NEXT.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos() as u64)
        .unwrap_or(0);
    format!(
        "{:016x}",
        nanos ^ sequence.wrapping_mul(0x9E37_79B9_7F4A_7C15)
    )
}

/// The id for a response: the caller's if it is non-empty after sanitizing, otherwise a fresh one.
fn request_id_for(request: Option<&Request>) -> String {
    request
        .and_then(|request| request.header("x-request-id"))
        .map(str::trim)
        .map(sanitize_request_id)
        .filter(|id| !id.is_empty())
        .unwrap_or_else(generate_request_id)
}

/// Whether a body is above the ceiling. Kept pure so the limit can be tested without a socket.
fn over_body_limit(len: usize) -> bool {
    len > MAX_REQUEST_BODY
}

/// The 413 for a body over the ceiling, or `None` when the body is small enough to parse.
fn body_limit_response(request: &Request) -> Option<Response> {
    over_body_limit(request.body.len()).then(|| {
        Response::json(
            413,
            json!({"error": format!(
                "the request body is larger than this server accepts ({MAX_REQUEST_BODY} bytes)"
            )}),
        )
    })
}

/// `POST /sessions/<id>/post` — post a host message into a session without
/// starting a turn (imports, scheduled reports), exactly as an in-process
/// caller hands one to `RuntimeHandle::post_message`.
fn post_message(shared: &Shared, auth: &Auth, id: &str, request: &Request) -> Response {
    let target = match target_for(shared, id) {
        Ok(target) => target,
        Err(response) => return response,
    };
    guarded(shared, auth, Action::PostMessage, Some(&target), id, || {
        let body: SubmitBody = match request.json() {
            Ok(body) => body,
            Err(err) => {
                return Response::json(
                    400,
                    json!({"error": err, "expected": {"text": "the host message to post"}}),
                );
            }
        };
        if body.text.trim().is_empty() {
            return Response::json(400, json!({"error": "`text` cannot be empty"}));
        }
        match shared.handle.post_message(&SessionId::new(id), body.text) {
            Ok(()) => Response::json(202, json!({"accepted": true, "session": id})),
            Err(err) => Response::json(409, json!({"error": err.to_string()})),
        }
    })
}

/// Whether this route reads a body at all, so the ceiling is applied before any JSON parsing.
fn route_reads_body(method: &str, segments: &[&str]) -> bool {
    matches!(
        (method, segments),
        ("POST", ["sessions", _, "submit"])
            | ("POST", ["sessions", _, "message"])
            | ("POST", ["sessions", _, "post"])
            | ("POST", ["sessions", _, "open"])
            | ("POST", ["sessions", _, "steer"])
            | ("POST", ["sessions", _, "close"])
            | ("POST", ["sessions", _, "rename"])
            | ("POST", ["sessions", _, "pending"])
            | ("POST", ["sessions", _, "run-command"])
            | ("POST", ["sessions", _, "compact"])
            | ("POST", ["sessions", _, "allow"])
            | ("POST", ["link", "allowlist", "remove"])
            | ("POST", ["link", "bots"])
            | ("POST", ["link", "bots", _, "rename"])
            | ("POST", ["link", "bots", _, "role"])
            | ("POST", ["link", "bots", _, "soul"])
            | ("POST", ["link", "bots", _, "delete"])
            | ("POST", ["link", "bots", _, "chat"])
            | ("POST", ["link", "bots", _, "new-chat"])
            | ("POST", ["link", "bots", _, "control"])
            | ("POST", ["link", "hives"])
            | ("POST", ["link", "hives", "get"])
            | ("POST", ["link", "hives", "remove-member"])
            | ("POST", ["link", "hives", "delete"])
            | ("POST", ["link", "hives", "run"])
            | ("POST", ["link", "hives", "run", "get"])
            | ("POST", ["link", "tasks", "complete"])
            | ("POST", ["link", "skills"])
            | ("POST", ["link", "skills", "get"])
            | ("POST", ["link", "skills", "rename"])
            | ("POST", ["link", "skills", "delete"])
            | ("POST", ["link", "skills", "import"])
            | ("POST", ["link", "skills", "enable"])
            | ("POST", ["link", "skills", "disable"])
            | ("POST", ["link", "plugins", "install"])
            | ("POST", ["link", "plugins", "uninstall"])
            | ("POST", ["link", "plugins", "enabled"])
            | ("POST", ["link", "memory"])
            | ("POST", ["link", "memory", "delete"])
            | ("POST", ["link", "mcp", "visibility"])
            | ("POST", ["link", "tools", _, "enable"])
            | ("POST", ["link", "tools", _, "disable"])
            | ("POST", ["link", "provider"])
            | ("POST", ["link", "models", "refresh"])
            | ("POST", ["link", "config", "reload"])
            | ("POST", ["sessions", _, "model"])
            | ("POST", ["link", "questions", _, "answer"])
            | ("POST", ["link", "questions", _, "dismiss"])
            | ("POST", ["sessions"])
            | ("POST", ["sessions", _, "cancel"])
            | ("POST", ["sessions", _, "mode"])
            | ("POST", ["sessions", _, "verify"])
            | ("POST", ["sessions", _, "feedback"])
            | ("POST", ["triggers", _])
            | ("POST", ["link", "tokens"])
            | ("POST", ["link", "approvals", _])
    )
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        201 => "Created",
        202 => "Accepted",
        204 => "No Content",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        413 => "Payload Too Large",
        500 => "Internal Server Error",
        503 => "Service Unavailable",
        _ => "Status",
    }
}

/// Write a response with its request id. This mirrors [`http::write_response`] and adds the one
/// header every answer carries.
fn write_response(
    stream: &mut dyn Write,
    response: &Response,
    request_id: &str,
) -> std::io::Result<()> {
    let head = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nX-Request-Id: {}\r\nConnection: close\r\n\r\n",
        response.status,
        reason(response.status),
        response.content_type,
        response.body.len(),
        request_id
    );
    stream.write_all(head.as_bytes())?;
    stream.write_all(&response.body)?;
    stream.flush()
}

/// A connection is either a plain socket or the same socket under TLS. The variants exist so the
/// read timeout can still be set on the underlying `TcpStream` after the TLS layer is wrapped
/// around it, which is what lets the event loop poll without a second thread.
enum Conn {
    Plain(TcpStream),
    Tls(Box<rustls::StreamOwned<rustls::ServerConnection, TcpStream>>),
}

impl Conn {
    fn socket(&self) -> &TcpStream {
        match self {
            Conn::Plain(stream) => stream,
            Conn::Tls(stream) => &stream.sock,
        }
    }

    fn set_read_timeout(&self, timeout: Option<Duration>) {
        let _ = self.socket().set_read_timeout(timeout);
    }
}

impl Read for Conn {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Conn::Plain(stream) => stream.read(buf),
            Conn::Tls(stream) => stream.read(buf),
        }
    }
}

impl Write for Conn {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            Conn::Plain(stream) => stream.write(buf),
            Conn::Tls(stream) => stream.write(buf),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Conn::Plain(stream) => stream.flush(),
            Conn::Tls(stream) => stream.flush(),
        }
    }
}

fn connection(stream: TcpStream, shared: Arc<Shared>) -> Result<(), String> {
    let _entered = shared.tokio.enter();
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(REQUEST_TIMEOUT));
    let _ = stream.set_write_timeout(Some(REQUEST_TIMEOUT));
    let mut conn = match &shared.tls {
        Some(config) => {
            let session = rustls::ServerConnection::new(Arc::clone(config))
                .map_err(|e| format!("cannot start TLS: {e}"))?;
            Conn::Tls(Box::new(rustls::StreamOwned::new(session, stream)))
        }
        None => Conn::Plain(stream),
    };
    let request = match http::read_request(&mut conn) {
        Ok(request) => request,
        Err(err) => {
            let request_id = generate_request_id();
            // The reader refuses a body over its own ceiling before a `Request` exists. That is a
            // 413 on the wire, not a malformed request, so the status is preserved here.
            let status = if err == HTTP_BODY_TOO_LARGE { 413 } else { 400 };
            let _ = write_response(
                &mut conn,
                &Response::json(status, json!({"error": err})),
                &request_id,
            );
            return Ok(());
        }
    };
    let request_id = request_id_for(Some(&request));
    if request.path == "/events" {
        return events(conn, &request, &shared, &request_id);
    }
    let response = route(&request, &shared);
    write_response(&mut conn, &response, &request_id).map_err(|e| format!("cannot answer: {e}"))
}

/// The liveness payload. `ok` and `service` are kept alongside `status` so an existing probe that
/// reads them does not have to change; `status` is the stable field new probes use.
fn health_body() -> Value {
    json!({
        "status": "ok",
        "version": env!("CARGO_PKG_VERSION"),
        "ok": true,
        "service": "vikram-link",
    })
}

/// The authenticated round trip a client uses to prove its token reaches the daemon.
fn ping_body() -> Value {
    json!({"pong": true})
}

fn route(request: &Request, shared: &Shared) -> Response {
    let segments: Vec<&str> = request
        .path
        .trim_start_matches('/')
        .split('/')
        .filter(|part| !part.is_empty())
        .collect();
    // Liveness is deliberately open: a probe that needs a secret is a probe that pages somebody at
    // three in the morning. It answers one bit and a version, nothing about this runtime.
    if request.method == "GET" && (segments == ["health"] || segments == ["healthz"]) {
        return Response::json(200, health_body());
    }
    let auth = match authenticate(request, shared) {
        Ok(auth) => auth,
        Err(response) => return response,
    };
    // The ceiling is checked after auth, before any body is parsed, and only on routes that read
    // one: a body sent to a GET is ignored exactly as it was before.
    if route_reads_body(&request.method, &segments)
        && let Some(response) = body_limit_response(request)
    {
        return response;
    }
    match (request.method.as_str(), segments.as_slice()) {
        ("GET", ["sessions"]) => guarded(
            shared,
            &auth,
            Action::ListSessions,
            None,
            "sessions",
            || list_sessions(&auth, shared),
        ),
        ("GET", ["link", "catalogue"]) => guarded(
            shared,
            &auth,
            Action::ReadCatalogue,
            None,
            "catalogue",
            || Response::json(200, json!({"sessions": shared.handle.session_catalogue()})),
        ),
        ("GET", ["snapshot"]) => guarded(
            shared,
            &auth,
            Action::ReadSnapshot,
            None,
            "snapshot",
            || read_snapshot(shared),
        ),
        ("GET", ["link", "metrics"]) => {
            guarded(shared, &auth, Action::ReadSnapshot, None, "metrics", || {
                read_metrics(shared)
            })
        }
        ("GET", ["link", "bots"]) => {
            guarded(shared, &auth, Action::ReadSnapshot, None, "bots", || {
                read_bots(shared)
            })
        }
        ("GET", ["link", "tasks"]) => {
            guarded(shared, &auth, Action::ReadSnapshot, None, "tasks", || {
                read_tasks(shared)
            })
        }
        ("GET", ["link", "workspace"]) => guarded(
            shared,
            &auth,
            Action::ReadSnapshot,
            None,
            "workspace",
            || read_workspace(shared),
        ),
        ("GET", ["link", "status"]) => {
            guarded(shared, &auth, Action::ReadSnapshot, None, "status", || {
                read_status(shared)
            })
        }
        ("POST", ["sessions"]) => create_session(shared, &auth, request),
        ("POST", ["sessions", id, "submit"]) => submit(shared, &auth, id, request),
        ("POST", ["sessions", id, "message"]) => submit_message(shared, &auth, id, request),
        ("POST", ["sessions", id, "post"]) => post_message(shared, &auth, id, request),
        ("POST", ["sessions", id, "open"]) => open_session(shared, &auth, id),
        ("POST", ["sessions", id, "steer"]) => steer(shared, &auth, id, request),
        ("POST", ["sessions", id, "close"]) => close_session(shared, &auth, id),
        ("POST", ["sessions", id, "rename"]) => rename_session(shared, &auth, id, request),
        ("POST", ["link", "questions", id, "answer"]) => {
            answer_question(shared, &auth, id, request)
        }
        ("POST", ["link", "questions", id, "dismiss"]) => dismiss_question(shared, &auth, id),
        ("POST", ["sessions", id, "pending"]) => pending_edit(shared, &auth, id, request),
        ("POST", ["sessions", id, "run-command"]) => run_user_command(shared, &auth, id, request),
        ("POST", ["sessions", id, "compact"]) => compact(shared, &auth, id),
        ("GET", ["sessions", id, "export"]) => export(shared, &auth, id, request),
        ("GET", ["link", "allowlist"]) => guarded(
            shared,
            &auth,
            Action::ReadAllowlist,
            None,
            "allowlist",
            || Response::json(200, json!({"rules": shared.handle.allow_list()})),
        ),
        ("POST", ["sessions", id, "allow"]) => allow(shared, &auth, id, request),
        ("POST", ["link", "allowlist", "remove"]) => unallow(shared, &auth, request),
        ("POST", ["link", "bots"]) => bot_create(shared, &auth, request),
        ("POST", ["link", "bots", id, "rename"]) => bot_op(shared, &auth, id, "rename", request),
        ("POST", ["link", "bots", id, "role"]) => bot_op(shared, &auth, id, "role", request),
        ("POST", ["link", "bots", id, "soul"]) => bot_op(shared, &auth, id, "soul", request),
        ("POST", ["link", "bots", id, "delete"]) => bot_op(shared, &auth, id, "delete", request),
        ("POST", ["link", "bots", id, "chat"]) => bot_op(shared, &auth, id, "chat", request),
        ("POST", ["link", "bots", id, "new-chat"]) => {
            bot_op(shared, &auth, id, "new-chat", request)
        }
        ("POST", ["link", "bots", id, "control"]) => bot_op(shared, &auth, id, "control", request),
        ("POST", ["link", "hives"]) => hive_create(shared, &auth, request),
        ("GET", ["link", "hives"]) => {
            guarded(shared, &auth, Action::ManageHives, None, "hives", || {
                Response::json(200, json!({"rosters": shared.handle.hive_roster_list()}))
            })
        }
        ("POST", ["link", "hives", "get"]) => hive_get(shared, &auth, request),
        ("POST", ["link", "hives", "remove-member"]) => hive_remove_member(shared, &auth, request),
        ("POST", ["link", "hives", "delete"]) => hive_delete(shared, &auth, request),
        ("POST", ["link", "hives", "run"]) => hive_run_start(shared, &auth, request),
        ("POST", ["link", "hives", "run", "get"]) => hive_run_get(shared, &auth, request),
        ("POST", ["link", "tasks", "complete"]) => complete_task(shared, &auth, request),
        ("GET", ["link", "skills"]) => panel_read(shared, &auth, "skills", || {
            Response::json(200, json!({"skills": shared.handle.skill_list()}))
        }),
        ("POST", ["link", "skills", "get"]) => skill_get(shared, &auth, request),
        ("POST", ["link", "skills"]) => skill_create(shared, &auth, request),
        ("POST", ["link", "skills", "rename"]) => skill_rename(shared, &auth, request),
        ("POST", ["link", "skills", "delete"]) => skill_named(shared, &auth, request, "delete"),
        ("POST", ["link", "skills", "import"]) => skill_import(shared, &auth, request),
        ("POST", ["link", "skills", "enable"]) => skill_named(shared, &auth, request, "enable"),
        ("POST", ["link", "skills", "disable"]) => skill_named(shared, &auth, request, "disable"),
        ("GET", ["link", "plugins"]) => panel_read(shared, &auth, "plugins", || {
            Response::json(200, json!({"plugins": shared.handle.plugin_states()}))
        }),
        ("POST", ["link", "plugins", "install"]) => plugin_install(shared, &auth, request),
        ("POST", ["link", "plugins", "uninstall"]) => plugin_uninstall(shared, &auth, request),
        ("POST", ["link", "plugins", "enabled"]) => plugin_set_enabled(shared, &auth, request),
        ("GET", ["link", "memory"]) => panel_read(shared, &auth, "memory", || {
            match shared.handle.memory_list_all() {
                Ok(entries) => Response::json(200, json!({"entries": entries})),
                Err(err) => Response::json(409, json!({"error": err.to_string()})),
            }
        }),
        ("POST", ["link", "memory"]) => memory_save(shared, &auth, request),
        ("POST", ["link", "memory", "delete"]) => memory_delete(shared, &auth, request),
        ("GET", ["link", "mcp"]) => panel_read(shared, &auth, "mcp", || {
            Response::json(200, json!({"servers": shared.handle.mcp_servers()}))
        }),
        ("POST", ["link", "mcp", "visibility"]) => mcp_visibility(shared, &auth, request),
        ("GET", ["link", "tools"]) => panel_read(shared, &auth, "tools", || {
            let tools = shared.handle.tools();
            let rows: Vec<Value> = tools
                .names()
                .into_iter()
                .filter_map(|name| {
                    tools.get(&name).map(
                        |tool| json!({"spec": tool.spec(), "enabled": tools.is_enabled(&name)}),
                    )
                })
                .collect();
            Response::json(200, json!({"tools": rows}))
        }),
        ("POST", ["link", "tools", name, "enable"]) => tool_toggle(shared, &auth, name, true),
        ("POST", ["link", "tools", name, "disable"]) => tool_toggle(shared, &auth, name, false),
        ("POST", ["link", "provider"]) => set_provider(shared, &auth, request),
        ("POST", ["link", "models", "refresh"]) => {
            guarded(shared, &auth, Action::RefreshModels, None, "models", || {
                shared.handle.refresh_models();
                Response::json(202, json!({"refreshing": true}))
            })
        }
        ("POST", ["sessions", id, "model"]) => set_model(shared, &auth, id, request),
        ("POST", ["link", "config", "reload"]) => guarded(
            shared,
            &auth,
            Action::ReloadConfig,
            None,
            "config",
            || match shared.handle.reload_config() {
                Ok(()) => Response::json(200, json!({"reloaded": true})),
                Err(err) => Response::json(409, json!({"error": err.to_string()})),
            },
        ),
        ("POST", ["sessions", id, "cancel"]) => cancel(shared, &auth, id),
        ("GET", ["link", "mode"]) => guarded(shared, &auth, Action::ReadMode, None, "mode", || {
            read_mode(shared)
        }),
        ("POST", ["sessions", id, "mode"]) => set_mode(shared, &auth, id, request),
        ("POST", ["sessions", id, "verify"]) => set_verify(shared, &auth, id, request),
        ("POST", ["sessions", id, "feedback"]) => feedback(shared, &auth, id, request),
        ("GET", ["triggers"]) => guarded(
            shared,
            &auth,
            Action::ListTriggers,
            None,
            "triggers",
            || list_triggers(shared),
        ),
        ("POST", ["triggers", name]) => {
            guarded(shared, &auth, Action::FireTrigger, None, name, || {
                fire_trigger(shared, name, request)
            })
        }
        ("GET", ["link", "ping"]) => Response::json(200, ping_body()),
        ("GET", ["link", "tokens"]) => {
            guarded(shared, &auth, Action::ListTokens, None, "tokens", || {
                list_tokens(shared)
            })
        }
        ("POST", ["link", "tokens"]) => create_token(shared, &auth, request),
        ("DELETE", ["link", "tokens", name]) => {
            guarded(shared, &auth, Action::ManageTokens, None, name, || {
                revoke_token(shared, name)
            })
        }
        ("GET", ["link", "audit"]) => {
            guarded(shared, &auth, Action::ReadAudit, None, "audit", || {
                read_audit(shared, request)
            })
        }
        ("GET", ["link", "approvals"]) => guarded(
            shared,
            &auth,
            Action::ListApprovals,
            None,
            "approvals",
            || list_approvals(shared),
        ),
        ("POST", ["link", "approvals", id]) => answer_approval(shared, &auth, id, request),
        _ => Response::json(
            404,
            json!({"error": format!("no route for {} {}", request.method, request.path)}),
        ),
    }
}

/// The single gate every route goes through: authorize, run, and write one audit line whatever
/// happened. A denied action is recorded as well as a successful one — that is the point of it.
fn guarded(
    shared: &Shared,
    auth: &Auth,
    action: Action,
    target: Option<&Target>,
    label: &str,
    run: impl FnOnce() -> Response,
) -> Response {
    if let Err(denial) = authorize(&auth.tier, auth.owner, action, target) {
        let reason = denial.to_string();
        let entry = AuditEntry::ok(
            now_ms(),
            &auth.name,
            auth.tier.to_string(),
            action.as_str(),
            label,
        )
        .denied(&reason);
        let _ = shared.audit.record(&entry);
        return refusal(&denial);
    }
    let response = run();
    let entry = AuditEntry::ok(
        now_ms(),
        &auth.name,
        auth.tier.to_string(),
        action.as_str(),
        label,
    );
    let entry = if response.status >= 400 {
        entry.failed(format!("status {}", response.status))
    } else {
        entry
    };
    match shared.audit.record(&entry) {
        Ok(()) => response,
        Err(err) => Response::json(
            500,
            json!({"error": format!("the audit log could not be written: {err}")}),
        ),
    }
}

fn refusal(denial: &Denial) -> Response {
    match denial {
        Denial::Unauthorized(reason) => Response::json(401, json!({"error": reason})),
        Denial::Forbidden { tier, reason } => {
            Response::json(403, json!({"error": reason, "tier": tier}))
        }
    }
}

fn authenticate(request: &Request, shared: &Shared) -> Result<Auth, Response> {
    let bearer = request
        .header("authorization")
        .and_then(|value| {
            value
                .strip_prefix("Bearer ")
                .or_else(|| value.strip_prefix("bearer "))
        })
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let presented = bearer
        .or_else(|| request.header("x-vikram-token").map(str::trim))
        .or_else(|| request.query("token"))
        .filter(|value| !value.is_empty());
    let Some(secret) = presented else {
        let _ = shared.audit.record(
            &AuditEntry::ok(now_ms(), UNKNOWN_TOKEN, "-", "auth", &request.path)
                .denied("no token presented"),
        );
        return Err(Response::json(
            401,
            json!({"error": "missing token: send `Authorization: Bearer <secret>`"}),
        ));
    };

    if let Some(bootstrap) = &shared.bootstrap
        && constant_time_eq(bootstrap.as_bytes(), secret.as_bytes())
    {
        return Ok(Auth {
            name: "env:VIKRAM_LINK_TOKEN".to_owned(),
            tier: Tier::Admin,
            owner: true,
        });
    }

    let outcome = {
        let mut store = match shared.tokens.lock() {
            Ok(store) => store,
            Err(_) => {
                return Err(Response::json(
                    500,
                    json!({"error": "the token store is locked"}),
                ));
            }
        };
        store.verify(secret, now_ms())
    };
    match outcome {
        Verdict::Valid(verified) => Ok(Auth {
            name: verified.name,
            tier: verified.tier,
            owner: verified.owner,
        }),
        Verdict::Revoked { name } => {
            let _ = shared.audit.record(
                &AuditEntry::ok(now_ms(), &name, "-", "auth", &request.path).denied("revoked"),
            );
            Err(Response::json(
                401,
                json!({"error": format!("token `{name}` was revoked")}),
            ))
        }
        Verdict::UnknownTier { name, tier } => {
            let _ = shared.audit.record(
                &AuditEntry::ok(now_ms(), &name, "-", "auth", &request.path).denied("unknown tier"),
            );
            Err(Response::json(
                401,
                json!({
                    "error": format!("token `{name}` carries the unknown tier `{tier}`; fix it in the token store or mint a new token"),
                    "tier": tier,
                }),
            ))
        }
        Verdict::Expired { name, expires_ms } => {
            let _ = shared.audit.record(
                &AuditEntry::ok(now_ms(), &name, "-", "auth", &request.path).denied("expired"),
            );
            Err(Response::json(
                401,
                json!({
                    "error": format!("token `{name}` expired at {}", iso8601(expires_ms)),
                    "expired_at": iso8601(expires_ms),
                }),
            ))
        }
        Verdict::Unknown => {
            let _ = shared.audit.record(
                &AuditEntry::ok(now_ms(), UNKNOWN_TOKEN, "-", "auth", &request.path)
                    .denied("unknown token"),
            );
            Err(Response::json(401, json!({"error": "unknown token"})))
        }
    }
}

/// Who owns each session: a bot's own conversation, a team's group conversation, or the operator's
/// root session. This is what every reach decision is made against.
fn session_owners(shared: &Shared) -> HashMap<String, SessionOwner> {
    let snapshot = shared.handle.snapshot();
    let bots: HashMap<String, String> = snapshot
        .bots
        .iter()
        .map(|bot| (bot.profile.id.to_string(), bot.profile.name.clone()))
        .collect();
    let mut map: HashMap<String, SessionOwner> = snapshot
        .sessions
        .iter()
        .map(|session| {
            let owner = match &session.bot {
                Some(id) => SessionOwner::Bot(
                    bots.get(&id.to_string())
                        .cloned()
                        .unwrap_or_else(|| id.to_string()),
                ),
                None => SessionOwner::Root,
            };
            (session.id.to_string(), owner)
        })
        .collect();
    if let Ok(hives) = shared.handle.hive_list() {
        for hive in hives {
            if let Some(session) = hive.session_id {
                map.insert(session.to_string(), SessionOwner::Team(hive.name));
            }
        }
    }
    map
}

fn owner_of(map: &HashMap<String, SessionOwner>, id: &str) -> SessionOwner {
    map.get(id).cloned().unwrap_or(SessionOwner::Root)
}

fn session_row(session: &vikram_runtime::types::SessionSnapshot, owner: &SessionOwner) -> Value {
    json!({
        "id": session.id.to_string(),
        "title": session.title,
        "model": session.model,
        "kind": owner.kind(),
        "entity": owner.name(),
        "status": session.status,
        "messages": session.messages.len(),
        "queued": session.queued,
        "updated_ms": session.updated_ms,
    })
}

fn list_sessions(auth: &Auth, shared: &Shared) -> Response {
    let snapshot = shared.handle.snapshot();
    let owners = session_owners(shared);
    let rows: Vec<Value> = snapshot
        .sessions
        .iter()
        .filter_map(|session| {
            let owner = owner_of(&owners, session.id.as_str());
            auth.tier
                .reaches(&owner)
                .then(|| session_row(session, &owner))
        })
        .collect();
    Response::json(
        200,
        json!({"tier": auth.tier.to_string(), "sessions": rows}),
    )
}

#[derive(Deserialize)]
struct CreateBody {
    #[serde(default)]
    title: Option<String>,
}

/// `POST /sessions` — open a session in the runtime that owns this hub. The caller is handed the
/// id and reads the rest from the event stream, exactly as a local surface does.
fn create_session(shared: &Shared, auth: &Auth, request: &Request) -> Response {
    guarded(
        shared,
        auth,
        Action::CreateSession,
        None,
        "sessions",
        || {
            let body: CreateBody = if request.body.is_empty() {
                CreateBody { title: None }
            } else {
                match request.json() {
                    Ok(body) => body,
                    Err(err) => {
                        return Response::json(
                            400,
                            json!({"error": err, "expected": {"title": "optional session name"}}),
                        );
                    }
                }
            };
            match shared.handle.create_session(body.title) {
                Ok(id) => Response::json(201, json!({"session": id})),
                Err(err) => Response::json(409, json!({"error": err.to_string()})),
            }
        },
    )
}

/// `POST /sessions/<id>/cancel` — stop the turn that is running. Cancelling an idle session is the
/// runtime's decision, not an error this route invents.
fn cancel(shared: &Shared, auth: &Auth, id: &str) -> Response {
    let Some(session) = live_session(shared, id) else {
        return Response::json(404, json!({"error": format!("no session `{id}`")}));
    };
    let target = Target {
        id: id.to_owned(),
        owner: owner_of(&session_owners(shared), session.id.as_str()),
    };
    guarded(
        shared,
        auth,
        Action::Cancel,
        Some(&target),
        id,
        || match shared.handle.cancel(&SessionId::new(id)) {
            Ok(()) => Response::json(202, json!({"cancelled": true, "session": id})),
            Err(err) => Response::json(409, json!({"error": err.to_string()})),
        },
    )
}

/// The session target a per-session route is aimed at, or the 404 it answers with. Loading
/// the session first is what lets a surface steer a durable row the runtime has not seen yet.
fn target_for(shared: &Shared, id: &str) -> Result<Target, Response> {
    let Some(session) = live_session(shared, id) else {
        return Err(Response::json(
            404,
            json!({"error": format!("no session `{id}`")}),
        ));
    };
    Ok(Target {
        id: id.to_owned(),
        owner: owner_of(&session_owners(shared), session.id.as_str()),
    })
}

/// `GET /snapshot` — the full runtime snapshot, transcripts included. Admin/main only (see
/// [`Action::ReadSnapshot`]): this is the local surfaces' attach path, not a device's.
fn read_snapshot(shared: &Shared) -> Response {
    Response::json(
        200,
        serde_json::to_value(shared.handle.snapshot()).unwrap_or_else(|_| json!({})),
    )
}

/// `GET /link/metrics` — the runtime's meters alone, under the same `metrics`
/// key the snapshot embeds them under, so a peer surface need not pull every
/// live transcript just to draw its status line. Same gate as the snapshot.
fn read_metrics(shared: &Shared) -> Response {
    Response::json(200, json!({"metrics": shared.handle.metrics()}))
}

/// `GET /link/bots` — bot snapshots alone, under the snapshot's `bots` key
/// and with its serialization. Same gate as the snapshot.
fn read_bots(shared: &Shared) -> Response {
    Response::json(200, json!({"bots": shared.handle.bot_snapshots()}))
}

/// `GET /link/tasks` — background tasks alone, under the snapshot's `tasks`
/// key and with its serialization. Same gate as the snapshot.
fn read_tasks(shared: &Shared) -> Response {
    Response::json(200, json!({"tasks": shared.handle.tasks()}))
}

/// `GET /link/workspace` — the workspace root alone, under the snapshot's
/// `workspace_root` key and with its serialization. Same gate as the snapshot.
fn read_workspace(shared: &Shared) -> Response {
    Response::json(
        200,
        json!({"workspace_root": shared.handle.workspace_root()}),
    )
}

/// `GET /link/status` — the runtime status alone, under the snapshot's
/// `status` key and with its serialization. Same gate as the snapshot.
fn read_status(shared: &Shared) -> Response {
    Response::json(200, json!({"status": shared.handle.status()}))
}

/// `GET /link/mode` — the posture in force and the postures this runtime may take, so a
/// surface can offer exactly the choices that will be accepted.
fn read_mode(shared: &Shared) -> Response {
    let modes: Vec<&str> = shared
        .handle
        .modes()
        .iter()
        .map(|mode| mode.as_str())
        .collect();
    Response::json(
        200,
        json!({"mode": shared.handle.mode().as_str(), "modes": modes}),
    )
}

#[derive(Deserialize)]
struct ModeBody {
    mode: String,
}

/// `POST /sessions/<id>/mode` — change the session's permission posture. Admin only: the
/// choice persists as the runtime's standing posture, not as one turn's steering.
fn set_mode(shared: &Shared, auth: &Auth, id: &str, request: &Request) -> Response {
    let target = match target_for(shared, id) {
        Ok(target) => target,
        Err(response) => return response,
    };
    guarded(shared, auth, Action::SetMode, Some(&target), id, || {
        let body: ModeBody = match request.json() {
            Ok(body) => body,
            Err(err) => {
                return Response::json(
                    400,
                    json!({"error": err, "expected": {"mode": "one of the modes GET /link/mode lists"}}),
                );
            }
        };
        let Some(mode) = PermissionMode::parse(&body.mode) else {
            return Response::json(
                400,
                json!({"error": format!("unknown permission mode `{}`", body.mode)}),
            );
        };
        match shared.handle.set_mode(&SessionId::new(id), mode) {
            Ok(()) => Response::json(200, json!({"session": id, "mode": mode.as_str()})),
            Err(err) => Response::json(409, json!({"error": err.to_string()})),
        }
    })
}

#[derive(Deserialize)]
struct VerifyBody {
    #[serde(default)]
    command: Option<String>,
}

/// `POST /sessions/<id>/verify` — declare the session's acceptance check, or clear it with
/// `null` (an empty string clears too, matching the CLI's `--verify-command ''`).
fn set_verify(shared: &Shared, auth: &Auth, id: &str, request: &Request) -> Response {
    let target = match target_for(shared, id) {
        Ok(target) => target,
        Err(response) => return response,
    };
    guarded(shared, auth, Action::SetVerify, Some(&target), id, || {
        let body: VerifyBody = match request.json() {
            Ok(body) => body,
            Err(err) => {
                return Response::json(
                    400,
                    json!({"error": err, "expected": {"command": "the acceptance check, or null to clear it"}}),
                );
            }
        };
        let command = body.command.filter(|command| !command.trim().is_empty());
        match shared
            .handle
            .set_verify_command(&SessionId::new(id), command.clone())
        {
            Ok(()) => Response::json(200, json!({"session": id, "command": command})),
            Err(err) => Response::json(409, json!({"error": err.to_string()})),
        }
    })
}

#[derive(Deserialize)]
struct FeedbackBody {
    text: String,
}

/// `POST /sessions/<id>/feedback` — annotate the last turn's recorded experience. The reply
/// is the runtime's own note back, the same sentence the interactive prompt prints.
fn feedback(shared: &Shared, auth: &Auth, id: &str, request: &Request) -> Response {
    let target = match target_for(shared, id) {
        Ok(target) => target,
        Err(response) => return response,
    };
    guarded(shared, auth, Action::Feedback, Some(&target), id, || {
        let body: FeedbackBody = match request.json() {
            Ok(body) => body,
            Err(err) => {
                return Response::json(
                    400,
                    json!({"error": err, "expected": {"text": "the annotation to record"}}),
                );
            }
        };
        if body.text.trim().is_empty() {
            return Response::json(400, json!({"error": "`text` cannot be empty"}));
        }
        match shared
            .handle
            .record_feedback(&SessionId::new(id), &body.text)
        {
            Ok(note) => Response::json(200, json!({"session": id, "note": note})),
            Err(err) => Response::json(409, json!({"error": err.to_string()})),
        }
    })
}

#[derive(Deserialize)]
struct SubmitBody {
    text: String,
    /// A model pinned to this one turn. Absent (or `null`) is an ordinary submit on the
    /// session's standing model; present, it never switches that model.
    #[serde(default)]
    model: Option<String>,
}

/// The session a route names, loaded if this runtime has not seen it yet.
///
/// A surface that resolves the presence session after the hub's runtime booted (the TUI does,
/// lazily, on first use) creates a durable row the runtime has not loaded. Submitting to the
/// recorded id must reach that same conversation, not a 404 that pushes the surface into a
/// second session; so a durable row is opened before the route gives up.
fn live_session(shared: &Shared, id: &str) -> Option<vikram_runtime::types::SessionSnapshot> {
    let find = || {
        shared
            .handle
            .snapshot()
            .sessions
            .into_iter()
            .find(|session| session.id.as_str() == id)
    };
    if let Some(session) = find() {
        return Some(session);
    }
    shared.handle.open_session(&SessionId::new(id)).ok()?;
    find()
}

fn submit(shared: &Shared, auth: &Auth, id: &str, request: &Request) -> Response {
    let Some(session) = live_session(shared, id) else {
        return Response::json(404, json!({"error": format!("no session `{id}`")}));
    };
    let owner = owner_of(&session_owners(shared), session.id.as_str());
    let target = Target {
        id: id.to_owned(),
        owner,
    };
    guarded(shared, auth, Action::Submit, Some(&target), id, || {
        let body: SubmitBody = match request.json() {
            Ok(body) => body,
            Err(err) => {
                return Response::json(
                    400,
                    json!({"error": err, "expected": {"text": "the turn to run", "model": "optional; a model pinned to this turn only"}}),
                );
            }
        };
        if body.text.trim().is_empty() {
            return Response::json(400, json!({"error": "`text` cannot be empty"}));
        }
        let model = body.model.as_deref().map(str::trim);
        if model == Some("") {
            return Response::json(400, json!({"error": "`model` cannot be empty"}));
        }
        match shared.handle.submit_with_model(
            &SessionId::new(id),
            body.text,
            model.map(str::to_owned),
        ) {
            Ok(()) => {
                let mut reply = json!({"accepted": true, "session": id});
                if let Some(model) = model {
                    reply["model"] = json!(model);
                }
                Response::json(202, reply)
            }
            Err(err) => Response::json(409, json!({"error": err.to_string()})),
        }
    })
}

#[derive(Deserialize)]
struct MessageBody {
    message: Message,
}

/// `POST /sessions/<id>/message` — submit a whole message, image blocks included, exactly as
/// an in-process caller hands one to `submit_message`. The request-body ceiling is the only
/// attachment limit here; a larger payload is a 413, not a silent drop of the images.
fn submit_message(shared: &Shared, auth: &Auth, id: &str, request: &Request) -> Response {
    let target = match target_for(shared, id) {
        Ok(target) => target,
        Err(response) => return response,
    };
    guarded(
        shared,
        auth,
        Action::SubmitMessage,
        Some(&target),
        id,
        || {
            let body: MessageBody = match request.json() {
                Ok(body) => body,
                Err(err) => {
                    return Response::json(
                        400,
                        json!({"error": err, "expected": {"message": "the turn to run, as a Message"}}),
                    );
                }
            };
            match shared
                .handle
                .submit_message(&SessionId::new(id), body.message)
            {
                Ok(()) => Response::json(202, json!({"accepted": true, "session": id})),
                Err(err) => Response::json(409, json!({"error": err.to_string()})),
            }
        },
    )
}

/// `POST /sessions/<id>/open` — load a durable session into the runtime and name it back, so
/// a surface can pick a conversation it has only seen in the catalogue.
fn open_session(shared: &Shared, auth: &Auth, id: &str) -> Response {
    let target = match target_for(shared, id) {
        Ok(target) => target,
        Err(response) => return response,
    };
    guarded(
        shared,
        auth,
        Action::OpenSession,
        Some(&target),
        id,
        || match shared.handle.open_session(&SessionId::new(id)) {
            Ok(opened) => Response::json(200, json!({"session": opened})),
            Err(err) => Response::json(409, json!({"error": err.to_string()})),
        },
    )
}

#[derive(Deserialize)]
struct SteerBody {
    text: String,
}

/// `POST /sessions/<id>/steer` — hand the running turn a follow-up instruction.
fn steer(shared: &Shared, auth: &Auth, id: &str, request: &Request) -> Response {
    let target = match target_for(shared, id) {
        Ok(target) => target,
        Err(response) => return response,
    };
    guarded(shared, auth, Action::Steer, Some(&target), id, || {
        let body: SteerBody = match request.json() {
            Ok(body) => body,
            Err(err) => {
                return Response::json(
                    400,
                    json!({"error": err, "expected": {"text": "the steering instruction"}}),
                );
            }
        };
        if body.text.trim().is_empty() {
            return Response::json(400, json!({"error": "`text` cannot be empty"}));
        }
        match shared.handle.steer(&SessionId::new(id), body.text) {
            Ok(()) => Response::json(202, json!({"accepted": true, "session": id})),
            Err(err) => Response::json(409, json!({"error": err.to_string()})),
        }
    })
}

/// `POST /sessions/<id>/close` — set a session aside: its tab closes, its journal stays.
fn close_session(shared: &Shared, auth: &Auth, id: &str) -> Response {
    let target = match target_for(shared, id) {
        Ok(target) => target,
        Err(response) => return response,
    };
    guarded(
        shared,
        auth,
        Action::CloseSession,
        Some(&target),
        id,
        || match shared.handle.close_session(&SessionId::new(id)) {
            Ok(()) => Response::json(200, json!({"closed": true, "session": id})),
            Err(err) => Response::json(409, json!({"error": err.to_string()})),
        },
    )
}

#[derive(Deserialize)]
struct RenameBody {
    title: String,
}

/// `POST /sessions/<id>/rename` — retitle a session.
fn rename_session(shared: &Shared, auth: &Auth, id: &str, request: &Request) -> Response {
    let target = match target_for(shared, id) {
        Ok(target) => target,
        Err(response) => return response,
    };
    guarded(
        shared,
        auth,
        Action::RenameSession,
        Some(&target),
        id,
        || {
            let body: RenameBody = match request.json() {
                Ok(body) => body,
                Err(err) => {
                    return Response::json(
                        400,
                        json!({"error": err, "expected": {"title": "the new session title"}}),
                    );
                }
            };
            if body.title.trim().is_empty() {
                return Response::json(400, json!({"error": "`title` cannot be empty"}));
            }
            match shared
                .handle
                .rename_session(&SessionId::new(id), body.title)
            {
                Ok(()) => Response::json(200, json!({"session": id})),
                Err(err) => Response::json(409, json!({"error": err.to_string()})),
            }
        },
    )
}

#[derive(Deserialize)]
struct QuestionAnswerBody {
    answer: String,
}

/// `POST /link/questions/<id>/answer` — answer a question the agent put to its operator.
fn answer_question(shared: &Shared, auth: &Auth, id: &str, request: &Request) -> Response {
    guarded(shared, auth, Action::AnswerQuestion, None, id, || {
        let body: QuestionAnswerBody = match request.json() {
            Ok(body) => body,
            Err(err) => {
                return Response::json(
                    400,
                    json!({"error": err, "expected": {"answer": "the operator's answer"}}),
                );
            }
        };
        match shared.handle.answer_question(id, body.answer) {
            Ok(()) => Response::json(200, json!({"answered": true, "question": id})),
            Err(err) => Response::json(409, json!({"error": err.to_string()})),
        }
    })
}

/// `POST /link/questions/<id>/dismiss` — set a pending question aside without answering.
fn dismiss_question(shared: &Shared, auth: &Auth, id: &str) -> Response {
    guarded(shared, auth, Action::DismissQuestion, None, id, || {
        shared.handle.dismiss_question(id);
        Response::json(200, json!({"dismissed": true, "question": id}))
    })
}

#[derive(Deserialize)]
struct PendingBody {
    op: String,
    target: String,
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    delta: Option<isize>,
}

/// `POST /sessions/<id>/pending` — rewrite, remove, reorder or flip one message queued
/// behind the running turn. One route for the four edits a queue panel offers.
fn pending_edit(shared: &Shared, auth: &Auth, id: &str, request: &Request) -> Response {
    let target = match target_for(shared, id) {
        Ok(target) => target,
        Err(response) => return response,
    };
    guarded(shared, auth, Action::PendingEdit, Some(&target), id, || {
        let expected = json!({
            "op": "update | remove | move | flip",
            "target": "steer or q<index>, as pending_list names them",
        });
        let body: PendingBody = match request.json() {
            Ok(body) => body,
            Err(err) => {
                return Response::json(400, json!({"error": err, "expected": expected}));
            }
        };
        let session = SessionId::new(id);
        let result = match body.op.as_str() {
            "update" => match body.text {
                Some(text) => shared.handle.pending_update(&session, &body.target, text),
                None => {
                    return Response::json(
                        400,
                        json!({"error": "`text` is required for op update", "expected": expected}),
                    );
                }
            },
            "remove" => shared.handle.pending_remove(&session, &body.target),
            "move" => match body.delta {
                Some(delta) => shared.handle.pending_move(&session, &body.target, delta),
                None => {
                    return Response::json(
                        400,
                        json!({"error": "`delta` is required for op move", "expected": expected}),
                    );
                }
            },
            "flip" => shared.handle.pending_flip(&session, &body.target),
            _ => {
                return Response::json(
                    400,
                    json!({"error": format!("unknown pending op `{}`", body.op), "expected": expected}),
                );
            }
        };
        match result {
            Ok(()) => Response::json(200, json!({"session": id, "op": body.op})),
            Err(err) => Response::json(409, json!({"error": err.to_string()})),
        }
    })
}

#[derive(Deserialize)]
struct RunCommandBody {
    command: String,
}

/// `POST /sessions/<id>/run-command` — run a user command in the session, exactly as the
/// interactive prompt submits one.
fn run_user_command(shared: &Shared, auth: &Auth, id: &str, request: &Request) -> Response {
    let target = match target_for(shared, id) {
        Ok(target) => target,
        Err(response) => return response,
    };
    guarded(
        shared,
        auth,
        Action::RunUserCommand,
        Some(&target),
        id,
        || {
            let body: RunCommandBody = match request.json() {
                Ok(body) => body,
                Err(err) => {
                    return Response::json(
                        400,
                        json!({"error": err, "expected": {"command": "the user command to run"}}),
                    );
                }
            };
            if body.command.trim().is_empty() {
                return Response::json(400, json!({"error": "`command` cannot be empty"}));
            }
            match shared
                .handle
                .run_user_command(&SessionId::new(id), body.command)
            {
                Ok(()) => Response::json(202, json!({"accepted": true, "session": id})),
                Err(err) => Response::json(409, json!({"error": err.to_string()})),
            }
        },
    )
}

/// `POST /sessions/<id>/compact` — fold the session's context now, and report what it did.
fn compact(shared: &Shared, auth: &Auth, id: &str) -> Response {
    let target = match target_for(shared, id) {
        Ok(target) => target,
        Err(response) => return response,
    };
    guarded(
        shared,
        auth,
        Action::CompactSession,
        Some(&target),
        id,
        || match shared.handle.compact_now(&SessionId::new(id)) {
            Ok(report) => Response::json(200, json!({"session": id, "report": report})),
            Err(err) => Response::json(409, json!({"error": err.to_string()})),
        },
    )
}

/// `GET /sessions/<id>/export?format=json|markdown` — the session's transcript as text,
/// the same rendering `export_session` produces in process.
fn export(shared: &Shared, auth: &Auth, id: &str, request: &Request) -> Response {
    let target = match target_for(shared, id) {
        Ok(target) => target,
        Err(response) => return response,
    };
    guarded(
        shared,
        auth,
        Action::ExportSession,
        Some(&target),
        id,
        || {
            let format = match request.query("format") {
                None => vikram_store::ExportFormat::default(),
                Some(spelling) => match vikram_store::ExportFormat::parse(spelling) {
                    Some(format) => format,
                    None => {
                        return Response::json(
                            400,
                            json!({"error": format!("unknown export format `{spelling}`"), "expected": {"format": "json | markdown"}}),
                        );
                    }
                },
            };
            match shared.handle.export_session(&SessionId::new(id), format) {
                Ok(text) => Response::json(200, json!({"session": id, "text": text})),
                Err(err) => Response::json(409, json!({"error": err.to_string()})),
            }
        },
    )
}

#[derive(Deserialize)]
struct AllowBody {
    amendment: String,
}

/// `POST /sessions/<id>/allow` — keep an approval past this request by saving its
/// amendment as a durable rule. Owner admin only (see [`Action::ManageAllowlist`]).
fn allow(shared: &Shared, auth: &Auth, id: &str, request: &Request) -> Response {
    let target = match target_for(shared, id) {
        Ok(target) => target,
        Err(response) => return response,
    };
    guarded(
        shared,
        auth,
        Action::ManageAllowlist,
        Some(&target),
        id,
        || {
            let body: AllowBody = match request.json() {
                Ok(body) => body,
                Err(err) => {
                    return Response::json(
                        400,
                        json!({"error": err, "expected": {"amendment": "the approval amendment to keep"}}),
                    );
                }
            };
            match shared.handle.allow(&SessionId::new(id), &body.amendment) {
                Ok(()) => Response::json(200, json!({"session": id})),
                Err(err) => Response::json(409, json!({"error": err.to_string()})),
            }
        },
    )
}

#[derive(Deserialize)]
struct UnallowBody {
    index: usize,
}

/// `POST /link/allowlist/remove` — drop the rule at `index` from the durable allow-list.
fn unallow(shared: &Shared, auth: &Auth, request: &Request) -> Response {
    guarded(
        shared,
        auth,
        Action::ManageAllowlist,
        None,
        "allowlist",
        || {
            let body: UnallowBody = match request.json() {
                Ok(body) => body,
                Err(err) => {
                    return Response::json(
                        400,
                        json!({"error": err, "expected": {"index": "the rule's position in GET /link/allowlist"}}),
                    );
                }
            };
            match shared.handle.unallow(body.index) {
                Ok(rule) => Response::json(200, json!({"rule": rule})),
                Err(err) => Response::json(409, json!({"error": err.to_string()})),
            }
        },
    )
}

#[derive(Deserialize)]
struct BotCreateBody {
    name: String,
    role: String,
    #[serde(default)]
    description: String,
}

/// `POST /link/bots` — create a bot: a named saved agent with its own conversation.
fn bot_create(shared: &Shared, auth: &Auth, request: &Request) -> Response {
    guarded(shared, auth, Action::ManageBots, None, "bots", || {
        let body: BotCreateBody = match request.json() {
            Ok(body) => body,
            Err(err) => {
                return Response::json(
                    400,
                    json!({"error": err, "expected": {"name": "bot name", "role": "bot role", "description": "optional"}}),
                );
            }
        };
        match shared
            .handle
            .bot_create(&body.name, &body.role, &body.description)
        {
            Ok(id) => Response::json(201, json!({"bot": id})),
            Err(err) => Response::json(409, json!({"error": err.to_string()})),
        }
    })
}

#[derive(Deserialize)]
struct BotFieldBody {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    role: Option<String>,
    #[serde(default)]
    soul: Option<String>,
    #[serde(default)]
    control: Option<String>,
}

/// The per-bot verbs (`rename`, `role`, `soul`, `delete`, `chat`, `new-chat`, `control`)
/// behind one dispatch, each parsing just the field it needs.
fn bot_op(shared: &Shared, auth: &Auth, id: &str, op: &str, request: &Request) -> Response {
    let bot = vikram_contracts::BotId::new(id);
    guarded(shared, auth, Action::ManageBots, None, id, || {
        let body: BotFieldBody = if request.body.is_empty() {
            BotFieldBody {
                name: None,
                role: None,
                soul: None,
                control: None,
            }
        } else {
            match request.json() {
                Ok(body) => body,
                Err(err) => return Response::json(400, json!({"error": err})),
            }
        };
        let handle = &shared.handle;
        let done = |session: Option<SessionId>| match session {
            Some(session) => Response::json(200, json!({"bot": id, "session": session})),
            None => Response::json(200, json!({"bot": id})),
        };
        let result: Result<Option<SessionId>, vikram_runtime::RuntimeError> = match op {
            "rename" => match body.name {
                Some(name) => handle.bot_rename(&bot, &name).map(|()| None),
                None => return Response::json(400, json!({"error": "`name` is required"})),
            },
            "role" => match body.role {
                Some(role) => handle.bot_set_role(&bot, &role).map(|()| None),
                None => return Response::json(400, json!({"error": "`role` is required"})),
            },
            "soul" => match body.soul {
                Some(soul) => handle.bot_set_soul(&bot, &soul).map(|()| None),
                None => return Response::json(400, json!({"error": "`soul` is required"})),
            },
            "delete" => handle.bot_delete(&bot).map(|()| None),
            "chat" => handle.bot_chat(&bot).map(Some),
            "new-chat" => handle.bot_new_chat(&bot).map(Some),
            "control" => {
                let control = match body.control.as_deref() {
                    Some("pause") | Some("Pause") => vikram_runtime::BotControl::Pause,
                    Some("resume") | Some("Resume") => vikram_runtime::BotControl::Resume,
                    Some("stop") | Some("Stop") => vikram_runtime::BotControl::Stop,
                    _ => {
                        return Response::json(
                            400,
                            json!({"error": "control must be pause, resume or stop"}),
                        );
                    }
                };
                handle.control_bot(&bot, control).map(|()| None)
            }
            _ => return Response::json(400, json!({"error": format!("unknown bot op `{op}`")})),
        };
        match result {
            Ok(session) => done(session),
            Err(err) => Response::json(409, json!({"error": err.to_string()})),
        }
    })
}

#[derive(Deserialize)]
struct HiveNameBody {
    name: String,
}

/// `POST /link/hives` — create a HIVE roster.
fn hive_create(shared: &Shared, auth: &Auth, request: &Request) -> Response {
    guarded(shared, auth, Action::ManageHives, None, "hives", || {
        let body: HiveNameBody = match request.json() {
            Ok(body) => body,
            Err(err) => {
                return Response::json(
                    400,
                    json!({"error": err, "expected": {"name": "roster name"}}),
                );
            }
        };
        match shared.handle.hive_roster_create(body.name) {
            Ok(()) => Response::json(201, json!({"created": true})),
            Err(err) => Response::json(409, json!({"error": err.to_string()})),
        }
    })
}

/// `POST /link/hives/get` — read one roster by name, or a 404 that says so.
fn hive_get(shared: &Shared, auth: &Auth, request: &Request) -> Response {
    guarded(shared, auth, Action::ManageHives, None, "hives", || {
        let body: HiveNameBody = match request.json() {
            Ok(body) => body,
            Err(err) => return Response::json(400, json!({"error": err})),
        };
        match shared.handle.hive_roster_get(body.name.clone()) {
            Some(roster) => Response::json(200, json!({"roster": roster})),
            None => Response::json(
                404,
                json!({"error": format!("no hive roster `{}`", body.name)}),
            ),
        }
    })
}

#[derive(Deserialize)]
struct HiveRemoveBody {
    roster: String,
    bot: vikram_contracts::BotId,
}

/// `POST /link/hives/remove-member` — take a bot out of a roster.
fn hive_remove_member(shared: &Shared, auth: &Auth, request: &Request) -> Response {
    guarded(shared, auth, Action::ManageHives, None, "hives", || {
        let body: HiveRemoveBody = match request.json() {
            Ok(body) => body,
            Err(err) => {
                return Response::json(
                    400,
                    json!({"error": err, "expected": {"roster": "roster name", "bot": "bot id"}}),
                );
            }
        };
        match shared
            .handle
            .hive_roster_remove_member(body.roster, body.bot)
        {
            Ok(()) => Response::json(200, json!({"removed": true})),
            Err(err) => Response::json(409, json!({"error": err.to_string()})),
        }
    })
}

/// `POST /link/hives/delete` — delete a roster whole.
fn hive_delete(shared: &Shared, auth: &Auth, request: &Request) -> Response {
    guarded(shared, auth, Action::ManageHives, None, "hives", || {
        let body: HiveNameBody = match request.json() {
            Ok(body) => body,
            Err(err) => return Response::json(400, json!({"error": err})),
        };
        match shared.handle.hive_roster_delete(body.name) {
            Ok(()) => Response::json(200, json!({"deleted": true})),
            Err(err) => Response::json(409, json!({"error": err.to_string()})),
        }
    })
}

#[derive(Deserialize)]
struct HiveRunBody {
    /// The hive session's id — what `vikram hive run` names. `name` is accepted as the same
    /// value for callers shaped like the roster routes, which name their target `name`.
    #[serde(default)]
    hive: Option<String>,
    #[serde(default)]
    name: Option<String>,
    message: String,
    #[serde(default)]
    parallel: bool,
}

/// `POST /link/hives/run` — run a hive conversation to its transcript end on this runtime.
///
/// A run is a batch: it can take minutes, past any request timeout, so the route does the
/// dispatch checks (the hive exists, is active, has no run in flight) synchronously, spawns
/// the very `hive_run` a direct CLI shares, and answers 202 with the run's id. The outcome
/// is followed two ways, both already the hub's shapes: session-less notices on the event
/// stream (`hive-run <run> started|finished|failed hive=<id>` — ids only, never transcript
/// text, which the stream would broadcast past the run's gate) and the settled record at
/// `POST /link/hives/run/get`, which carries the rows the run added or its error.
fn hive_run_start(shared: &Shared, auth: &Auth, request: &Request) -> Response {
    guarded(shared, auth, Action::RunHive, None, "hives", || {
        let body: HiveRunBody = match request.json() {
            Ok(body) => body,
            Err(err) => {
                return Response::json(
                    400,
                    json!({"error": err, "expected": {"hive": "hive id", "message": "initial prompt", "parallel": "optional, default false"}}),
                );
            }
        };
        let HiveRunBody {
            hive,
            name,
            message,
            parallel,
        } = body;
        let Some(raw) = hive.or(name).filter(|value| !value.trim().is_empty()) else {
            return Response::json(
                400,
                json!({"error": "`hive` (a hive id) is required", "expected": {"hive": "hive id", "message": "initial prompt"}}),
            );
        };
        if message.trim().is_empty() {
            return Response::json(400, json!({"error": "`message` cannot be empty"}));
        }
        let hid = HiveId::new(raw.trim());
        let row = match shared.handle.hive_get(&hid) {
            Ok(row) => row,
            Err(err) => return Response::json(409, json!({"error": err.to_string()})),
        };
        let Some(row) = row else {
            let hint = if shared.handle.hive_roster_get(raw.trim()).is_some() {
                " (that names a hive roster; a run takes a hive session's id, as `vikram hive list` shows)"
            } else {
                ""
            };
            return Response::json(
                404,
                json!({"error": format!("no hive `{}`{hint}", raw.trim())}),
            );
        };
        if row.state != "active" {
            return Response::json(
                409,
                json!({"error": format!("hive {} is {}, not active", hid, row.state)}),
            );
        }
        // The rows already in the transcript, so the settled record carries only what this
        // run adds — a re-read of the whole transcript would re-report earlier runs' words.
        let baseline: HashSet<String> = match shared.handle.hive_messages(&hid) {
            Ok(rows) => rows.iter().map(|row| row.id.as_str().to_owned()).collect(),
            Err(err) => return Response::json(409, json!({"error": err.to_string()})),
        };
        let run = generate_request_id();
        {
            let mut runs = match shared.hive_runs.lock() {
                Ok(runs) => runs,
                Err(_) => {
                    return Response::json(
                        500,
                        json!({"error": "the hive run registry is locked"}),
                    );
                }
            };
            if runs
                .values()
                .any(|record| record.hive == hid && matches!(record.state, HiveRunState::Running))
            {
                return Response::json(
                    409,
                    json!({"error": format!("hive {} already has a run in progress", hid)}),
                );
            }
            runs.retain(|_, record| {
                record.hive != hid || matches!(record.state, HiveRunState::Running)
            });
            runs.insert(
                run.clone(),
                HiveRunRecord {
                    hive: hid.clone(),
                    state: HiveRunState::Running,
                    baseline: baseline.clone(),
                },
            );
        }
        let handle = shared.handle.clone();
        let runs = Arc::clone(&shared.hive_runs);
        let task_run = run.clone();
        let task_hive = hid.clone();
        shared.tokio.spawn(async move {
            handle.emit(RuntimeEvent::Notice {
                level: NoticeLevel::Info,
                text: format!("hive-run {task_run} started hive={task_hive}"),
            });
            let state = match handle.hive_run(&task_hive, &message, parallel).await {
                Ok(transcript) => HiveRunState::Finished(
                    transcript
                        .into_iter()
                        .filter(|row| !baseline.contains(row.id.as_str()))
                        .collect(),
                ),
                Err(err) => HiveRunState::Failed(err.to_string()),
            };
            let (word, level) = match &state {
                HiveRunState::Failed(_) => ("failed", NoticeLevel::Error),
                _ => ("finished", NoticeLevel::Info),
            };
            // Settle the record before the terminal notice, so a caller woken by the notice
            // reads the outcome, not a still-running record.
            {
                let mut runs = runs.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(record) = runs.get_mut(&task_run) {
                    record.state = state;
                }
            }
            handle.emit(RuntimeEvent::Notice {
                level,
                text: format!("hive-run {task_run} {word} hive={task_hive}"),
            });
        });
        Response::json(202, json!({"accepted": true, "run": run, "hive": hid}))
    })
}

#[derive(Deserialize)]
struct HiveRunGetBody {
    run: String,
}

/// `POST /link/hives/run/get` — one started run's outcome: still running, the rows it added,
/// or the runtime's error. The caller that follows the event stream reads this once the
/// terminal notice lands; a caller that missed it (a lagged stream) reads the same record.
fn hive_run_get(shared: &Shared, auth: &Auth, request: &Request) -> Response {
    guarded(shared, auth, Action::RunHive, None, "hives", || {
        let body: HiveRunGetBody = match request.json() {
            Ok(body) => body,
            Err(err) => {
                return Response::json(
                    400,
                    json!({"error": err, "expected": {"run": "run id from POST /link/hives/run"}}),
                );
            }
        };
        let record = {
            let runs = match shared.hive_runs.lock() {
                Ok(runs) => runs,
                Err(_) => {
                    return Response::json(
                        500,
                        json!({"error": "the hive run registry is locked"}),
                    );
                }
            };
            runs.get(&body.run).cloned()
        };
        let Some(record) = record else {
            return Response::json(404, json!({"error": format!("no hive run `{}`", body.run)}));
        };
        let (status, messages, error) = match record.state {
            HiveRunState::Running => {
                let rows = shared
                    .handle
                    .hive_messages(&record.hive)
                    .map(|rows| {
                        rows.into_iter()
                            .filter(|row| !record.baseline.contains(row.id.as_str()))
                            .collect()
                    })
                    .unwrap_or_default();
                ("running", rows, None)
            }
            HiveRunState::Finished(rows) => ("finished", rows, None),
            HiveRunState::Failed(err) => ("failed", Vec::new(), Some(err)),
        };
        Response::json(
            200,
            json!({"run": body.run, "hive": record.hive, "status": status, "messages": messages, "error": error}),
        )
    })
}

#[derive(Deserialize)]
struct CompleteTaskBody {
    id: String,
    state: vikram_runtime::types::TaskState,
}

/// `POST /link/tasks/complete` — mark a background task done (or failed, per its state).
fn complete_task(shared: &Shared, auth: &Auth, request: &Request) -> Response {
    guarded(shared, auth, Action::ManageTasks, None, "tasks", || {
        let body: CompleteTaskBody = match request.json() {
            Ok(body) => body,
            Err(err) => {
                return Response::json(
                    400,
                    json!({"error": err, "expected": {"id": "task id", "state": "task state"}}),
                );
            }
        };
        shared.handle.complete_task(&body.id, body.state);
        Response::json(200, json!({"task": body.id, "state": body.state}))
    })
}

/// The admin-panel reads (skills, plugins, memory, MCP, tools) share one gate.
fn panel_read<F>(shared: &Shared, auth: &Auth, label: &str, run: F) -> Response
where
    F: FnOnce() -> Response,
{
    guarded(shared, auth, Action::ReadPanels, None, label, run)
}

#[derive(Deserialize)]
struct SkillNameBody {
    name: String,
}

/// `POST /link/skills/get` — one skill by name, body included, or a 404 that says so.
fn skill_get(shared: &Shared, auth: &Auth, request: &Request) -> Response {
    panel_read(shared, auth, "skills", || {
        let body: SkillNameBody = match request.json() {
            Ok(body) => body,
            Err(err) => return Response::json(400, json!({"error": err})),
        };
        match shared.handle.skill_get(&body.name) {
            Some(skill) => Response::json(200, json!({"skill": skill})),
            None => Response::json(404, json!({"error": format!("no skill `{}`", body.name)})),
        }
    })
}

#[derive(Deserialize)]
struct SkillCreateBody {
    name: String,
    description: String,
    body: String,
}

/// `POST /link/skills` — create a skill from its parts. Owner admin only.
fn skill_create(shared: &Shared, auth: &Auth, request: &Request) -> Response {
    guarded(shared, auth, Action::ManageSkills, None, "skills", || {
        let body: SkillCreateBody = match request.json() {
            Ok(body) => body,
            Err(err) => {
                return Response::json(
                    400,
                    json!({"error": err, "expected": {"name": "skill name", "description": "one line", "body": "SKILL.md body"}}),
                );
            }
        };
        match shared
            .handle
            .skill_create(&body.name, &body.description, &body.body)
        {
            Ok(()) => Response::json(201, json!({"created": true, "name": body.name})),
            Err(err) => Response::json(409, json!({"error": err.to_string()})),
        }
    })
}

#[derive(Deserialize)]
struct SkillRenameBody {
    name: String,
    new_name: String,
}

/// `POST /link/skills/rename` — rename a skill. Owner admin only.
fn skill_rename(shared: &Shared, auth: &Auth, request: &Request) -> Response {
    guarded(shared, auth, Action::ManageSkills, None, "skills", || {
        let body: SkillRenameBody = match request.json() {
            Ok(body) => body,
            Err(err) => return Response::json(400, json!({"error": err})),
        };
        match shared.handle.skill_rename(&body.name, &body.new_name) {
            Ok(()) => Response::json(200, json!({"renamed": true})),
            Err(err) => Response::json(409, json!({"error": err.to_string()})),
        }
    })
}

/// `POST /link/skills/<delete|enable|disable>` — the by-name skill verbs. Owner admin only.
fn skill_named(shared: &Shared, auth: &Auth, request: &Request, op: &str) -> Response {
    guarded(shared, auth, Action::ManageSkills, None, "skills", || {
        let body: SkillNameBody = match request.json() {
            Ok(body) => body,
            Err(err) => return Response::json(400, json!({"error": err})),
        };
        let result = match op {
            "delete" => shared.handle.skill_delete(&body.name),
            "enable" => shared.handle.skill_enable(&body.name),
            _ => shared.handle.skill_disable(&body.name),
        };
        match result {
            Ok(()) => Response::json(200, json!({"skill": body.name, "op": op})),
            Err(err) => Response::json(409, json!({"error": err.to_string()})),
        }
    })
}

#[derive(Deserialize)]
struct SkillImportBody {
    path: String,
}

/// `POST /link/skills/import` — import a skill from a directory on this host. Owner admin
/// only: the path is the server's filesystem, not the caller's.
fn skill_import(shared: &Shared, auth: &Auth, request: &Request) -> Response {
    guarded(shared, auth, Action::ManageSkills, None, "skills", || {
        let body: SkillImportBody = match request.json() {
            Ok(body) => body,
            Err(err) => return Response::json(400, json!({"error": err})),
        };
        match shared.handle.skill_import(&body.path) {
            Ok(()) => Response::json(201, json!({"imported": true})),
            Err(err) => Response::json(409, json!({"error": err.to_string()})),
        }
    })
}

#[derive(Deserialize)]
struct PluginPathBody {
    path: String,
}

/// `POST /link/plugins/install` — install a plugin from a path on this host. Owner admin only.
fn plugin_install(shared: &Shared, auth: &Auth, request: &Request) -> Response {
    guarded(shared, auth, Action::ManagePlugins, None, "plugins", || {
        let body: PluginPathBody = match request.json() {
            Ok(body) => body,
            Err(err) => return Response::json(400, json!({"error": err})),
        };
        match shared
            .handle
            .plugin_install(std::path::Path::new(&body.path))
        {
            Ok(id) => Response::json(201, json!({"id": id})),
            Err(err) => Response::json(409, json!({"error": err.to_string()})),
        }
    })
}

#[derive(Deserialize)]
struct PluginIdBody {
    id: String,
}

/// `POST /link/plugins/uninstall` — remove an installed plugin. Owner admin only.
fn plugin_uninstall(shared: &Shared, auth: &Auth, request: &Request) -> Response {
    guarded(shared, auth, Action::ManagePlugins, None, "plugins", || {
        let body: PluginIdBody = match request.json() {
            Ok(body) => body,
            Err(err) => return Response::json(400, json!({"error": err})),
        };
        match shared.handle.plugin_uninstall(&body.id) {
            Ok(()) => Response::json(200, json!({"removed": true, "id": body.id})),
            Err(err) => Response::json(409, json!({"error": err.to_string()})),
        }
    })
}

#[derive(Deserialize)]
struct PluginEnabledBody {
    id: String,
    enabled: bool,
}

/// `POST /link/plugins/enabled` — flip a plugin's enabled flag. Owner admin only.
fn plugin_set_enabled(shared: &Shared, auth: &Auth, request: &Request) -> Response {
    guarded(shared, auth, Action::ManagePlugins, None, "plugins", || {
        let body: PluginEnabledBody = match request.json() {
            Ok(body) => body,
            Err(err) => return Response::json(400, json!({"error": err})),
        };
        match shared.handle.plugin_set_enabled(&body.id, body.enabled) {
            Ok(()) => Response::json(200, json!({"id": body.id, "enabled": body.enabled})),
            Err(err) => Response::json(409, json!({"error": err.to_string()})),
        }
    })
}

#[derive(Deserialize)]
struct MemorySaveBody {
    key: String,
    value: String,
    scope: String,
}

/// `POST /link/memory` — save one memory entry by hand. Owner admin only.
fn memory_save(shared: &Shared, auth: &Auth, request: &Request) -> Response {
    guarded(shared, auth, Action::ManageMemory, None, "memory", || {
        let body: MemorySaveBody = match request.json() {
            Ok(body) => body,
            Err(err) => return Response::json(400, json!({"error": err})),
        };
        match shared
            .handle
            .memory_save(&body.key, &body.value, &body.scope)
        {
            Ok(()) => Response::json(200, json!({"saved": true})),
            Err(err) => Response::json(409, json!({"error": err.to_string()})),
        }
    })
}

#[derive(Deserialize)]
struct MemoryDeleteBody {
    key: String,
    scope: String,
}

/// `POST /link/memory/delete` — forget one memory entry. Owner admin only.
fn memory_delete(shared: &Shared, auth: &Auth, request: &Request) -> Response {
    guarded(shared, auth, Action::ManageMemory, None, "memory", || {
        let body: MemoryDeleteBody = match request.json() {
            Ok(body) => body,
            Err(err) => return Response::json(400, json!({"error": err})),
        };
        match shared.handle.memory_delete(&body.key, &body.scope) {
            Ok(deleted) => Response::json(200, json!({"deleted": deleted})),
            Err(err) => Response::json(409, json!({"error": err.to_string()})),
        }
    })
}

#[derive(Deserialize)]
struct McpVisibilityBody {
    server: String,
}

/// `POST /link/mcp/visibility` — flip one MCP server's visibility. Owner admin only.
fn mcp_visibility(shared: &Shared, auth: &Auth, request: &Request) -> Response {
    guarded(shared, auth, Action::ManageMcp, None, "mcp", || {
        let body: McpVisibilityBody = match request.json() {
            Ok(body) => body,
            Err(err) => return Response::json(400, json!({"error": err})),
        };
        match shared.handle.toggle_mcp_visibility(&body.server) {
            Ok(message) => Response::json(200, json!({"message": message})),
            Err(err) => Response::json(409, json!({"error": err.to_string()})),
        }
    })
}

/// `POST /link/tools/<name>/enable|disable` — flip a tool in the registry. Owner admin only.
fn tool_toggle(shared: &Shared, auth: &Auth, name: &str, enabled: bool) -> Response {
    guarded(shared, auth, Action::ManageTools, None, "tools", || {
        let tools = shared.handle.tools();
        if enabled {
            tools.tool_enable(name);
        } else {
            tools.tool_disable(name);
        }
        Response::json(200, json!({"tool": name, "enabled": enabled}))
    })
}

#[derive(Deserialize)]
struct ProviderBody {
    base_url: String,
    api_key_env: String,
    provider: String,
}

/// `POST /link/provider` — rewire the provider this runtime talks to. Owner admin only.
fn set_provider(shared: &Shared, auth: &Auth, request: &Request) -> Response {
    guarded(
        shared,
        auth,
        Action::ManageProvider,
        None,
        "provider",
        || {
            let body: ProviderBody = match request.json() {
                Ok(body) => body,
                Err(err) => {
                    return Response::json(
                        400,
                        json!({"error": err, "expected": {"base_url": "endpoint", "api_key_env": "env var name", "provider": "provider name"}}),
                    );
                }
            };
            match shared
                .handle
                .set_provider(body.base_url, body.api_key_env, body.provider)
            {
                Ok(()) => Response::json(200, json!({"updated": true})),
                Err(err) => Response::json(409, json!({"error": err.to_string()})),
            }
        },
    )
}

#[derive(Deserialize)]
struct ModelBody {
    model: String,
}

/// `POST /sessions/<id>/model` — switch one session's model. Submit's reach.
fn set_model(shared: &Shared, auth: &Auth, id: &str, request: &Request) -> Response {
    let target = match target_for(shared, id) {
        Ok(target) => target,
        Err(response) => return response,
    };
    guarded(shared, auth, Action::SetModel, Some(&target), id, || {
        let body: ModelBody = match request.json() {
            Ok(body) => body,
            Err(err) => return Response::json(400, json!({"error": err})),
        };
        match shared.handle.set_model(&SessionId::new(id), body.model) {
            Ok(()) => Response::json(200, json!({"session": id})),
            Err(err) => Response::json(409, json!({"error": err.to_string()})),
        }
    })
}

/// `GET /triggers`: the hook names something subscribes to. No sink wired means the route exists
/// but there is nothing to ask, which is a 503 and not an empty list — an empty list would lie
/// about whether hooks can fire at all.
fn list_triggers(shared: &Shared) -> Response {
    let Some(sink) = &shared.triggers else {
        return Response::json(
            503,
            json!({"error": "this server has no trigger backend; `vikram link serve` wires the daemon's"}),
        );
    };
    match sink.hooks() {
        Ok(hooks) => Response::json(200, json!({"hooks": hooks})),
        Err(err) => Response::json(500, json!({"error": err})),
    }
}

/// `POST /triggers/<name>`: fire a hook. The name is checked against the shared contract before
/// the sink is asked — the daemon re-checks at the write boundary, but a bad name is the caller's
/// mistake and deserves a 400, not a 500. A non-empty body must be a JSON value; it is stored
/// verbatim as the event's detail.
fn fire_trigger(shared: &Shared, name: &str, request: &Request) -> Response {
    if !vikram_contracts::hook::hook_name_ok(name) {
        return Response::json(
            400,
            json!({"error": format!(
                "`{name}` is not a hook name: letters, digits and `-._~`, at most {} characters",
                vikram_contracts::hook::HOOK_NAME_MAX
            )}),
        );
    }
    let Some(sink) = &shared.triggers else {
        return Response::json(
            503,
            json!({"error": "this server has no trigger backend; `vikram link serve` wires the daemon's"}),
        );
    };
    let detail = match std::str::from_utf8(&request.body) {
        Ok(text) => {
            if !text.trim().is_empty() && serde_json::from_str::<Value>(text).is_err() {
                return Response::json(
                    400,
                    json!({"error": "the body must be a JSON value (or empty)"}),
                );
            }
            text.to_owned()
        }
        Err(err) => {
            return Response::json(400, json!({"error": format!("body is not utf-8: {err}")}));
        }
    };
    match sink.fire(name, &detail) {
        Ok(receipt) => Response::json(
            202,
            json!({"accepted": true, "hook": name, "receipt": receipt}),
        ),
        Err(err) => Response::json(500, json!({"error": err})),
    }
}

fn token_row(summary: crate::token::TokenSummary, now: u64) -> Value {
    json!({
        "name": summary.name,
        "tier": summary.tier.to_string(),
        "created": iso8601(summary.created_ms),
        "expires": summary.expires_ms.map(iso8601),
        "expires_in": summary.expires_ms.map(|expires| remaining_label(now, expires)),
        "permanent": summary.permanent(),
        "last_seen": summary.last_seen_ms.map(iso8601),
        "revoked": summary.revoked,
        "owner": summary.owner,
        "state": summary.state(now),
    })
}

fn list_tokens(shared: &Shared) -> Response {
    let now = now_ms();
    let rows = match shared.tokens.lock() {
        Ok(store) => store
            .summaries(now)
            .into_iter()
            .map(|summary| token_row(summary, now))
            .collect::<Vec<_>>(),
        Err(_) => {
            return Response::json(500, json!({"error": "the token store is locked"}));
        }
    };
    Response::json(200, json!({"tokens": rows}))
}

#[derive(Deserialize)]
struct CreateToken {
    name: String,
    tier: String,
    /// `--for`: a duration such as `30m`.
    #[serde(rename = "for")]
    span: Option<String>,
    #[serde(default)]
    permanent: bool,
    #[serde(default)]
    owner: bool,
}

fn create_token(shared: &Shared, auth: &Auth, request: &Request) -> Response {
    guarded(shared, auth, Action::ManageTokens, None, "tokens", || {
        let body: CreateToken = match request.json() {
            Ok(body) => body,
            Err(err) => return Response::json(400, json!({"error": err})),
        };
        let lifetime = match (body.span, body.permanent) {
            (Some(span), false) => Lifetime::For(span),
            (None, true) => Lifetime::Permanent,
            (Some(_), true) => {
                return Response::json(
                    400,
                    json!({"error": "give `for` or `permanent`, not both"}),
                );
            }
            (None, false) => {
                return Response::json(
                    400,
                    json!({"error": "give `for` (a duration such as `30m`) or `permanent`"}),
                );
            }
        };
        let ceiling = match max_temp_ms() {
            Ok(ceiling) => ceiling,
            Err(err) => return Response::json(400, json!({"error": err})),
        };
        let mut store = match shared.tokens.lock() {
            Ok(store) => store,
            Err(_) => {
                return Response::json(500, json!({"error": "the token store is locked"}));
            }
        };
        let minted = match store.add(
            AddRequest {
                name: body.name,
                tier: body.tier,
                lifetime,
                owner: body.owner,
            },
            now_ms(),
            ceiling,
        ) {
            Ok(minted) => minted,
            Err(err) => return Response::json(400, json!({"error": err})),
        };
        Response::json(
            201,
            json!({
                "name": minted.name,
                "tier": minted.tier.to_string(),
                "secret": minted.secret,
                "expires": minted.expires_ms.map(iso8601),
            }),
        )
    })
}

fn revoke_token(shared: &Shared, name: &str) -> Response {
    let mut store = match shared.tokens.lock() {
        Ok(store) => store,
        Err(_) => return Response::json(500, json!({"error": "the token store is locked"})),
    };
    match store.revoke(name) {
        Ok(true) => Response::json(200, json!({"revoked": name})),
        Ok(false) => Response::json(404, json!({"error": format!("no token `{name}`")})),
        Err(err) => Response::json(500, json!({"error": err})),
    }
}

fn read_audit(shared: &Shared, request: &Request) -> Response {
    let limit = request
        .query("limit")
        .and_then(|raw| raw.parse::<usize>().ok())
        .unwrap_or(AUDIT_PAGE)
        .clamp(1, 2_000);
    match shared.audit.tail(limit) {
        Ok(records) => Response::json(200, json!({"records": records})),
        Err(err) => Response::json(500, json!({"error": err})),
    }
}

fn list_approvals(shared: &Shared) -> Response {
    let rows: Vec<Value> = shared
        .handle
        .approvals()
        .iter()
        .map(wire::approval)
        .collect();
    Response::json(200, json!({"approvals": rows}))
}

#[derive(Deserialize)]
struct AnswerBody {
    allow: bool,
    #[serde(default)]
    persist: bool,
}

fn answer_approval(shared: &Shared, auth: &Auth, id: &str, request: &Request) -> Response {
    let approvals = shared.handle.approvals();
    let Some(prompt) = approvals
        .iter()
        .find(|prompt| prompt.approval.as_str() == id)
    else {
        return Response::json(
            404,
            json!({"error": format!("no approval `{id}` is pending")}),
        );
    };
    let target = Target {
        id: prompt.session.to_string(),
        owner: owner_of(&session_owners(shared), prompt.session.as_str()),
    };
    let body: AnswerBody = match request.json() {
        Ok(body) => body,
        Err(err) => return Response::json(400, json!({"error": err})),
    };
    guarded(
        shared,
        auth,
        Action::AnswerApproval {
            persist: body.persist,
        },
        Some(&target),
        id,
        || match shared
            .handle
            .answer_approval(&ApprovalId::new(id), body.allow, body.persist)
        {
            Ok(()) => Response::json(
                200,
                json!({"approval": id, "allowed": body.allow, "persisted": body.persist}),
            ),
            Err(err) => Response::json(409, json!({"error": err.to_string()})),
        },
    )
}

fn events(
    mut conn: Conn,
    request: &Request,
    shared: &Shared,
    request_id: &str,
) -> Result<(), String> {
    let auth = match authenticate(request, shared) {
        Ok(auth) => auth,
        Err(response) => {
            let _ = write_response(&mut conn, &response, request_id);
            return Ok(());
        }
    };
    if let Err(denial) = authorize(&auth.tier, auth.owner, Action::ReadEvents, None) {
        let _ = shared.audit.record(
            &AuditEntry::ok(
                now_ms(),
                &auth.name,
                auth.tier.to_string(),
                Action::ReadEvents.as_str(),
                "events",
            )
            .denied(denial.to_string()),
        );
        let _ = write_response(&mut conn, &refusal(&denial), request_id);
        return Ok(());
    }
    if !request.wants_upgrade() {
        let response = Response::json(400, json!({"error": "`/events` needs a WebSocket upgrade"}));
        let _ = write_response(&mut conn, &response, request_id);
        return Ok(());
    }
    let Some(key) = request.header("sec-websocket-key") else {
        let response = Response::json(400, json!({"error": "missing Sec-WebSocket-Key"}));
        let _ = write_response(&mut conn, &response, request_id);
        return Ok(());
    };
    let version = request.header("sec-websocket-version").unwrap_or_default();
    if version != "13" {
        let response = Response::json(400, json!({"error": "Sec-WebSocket-Version must be 13"}));
        let _ = write_response(&mut conn, &response, request_id);
        return Ok(());
    }

    let accept = tungstenite::handshake::derive_accept_key(key.as_bytes());
    let head = format!(
        "HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Accept: {accept}\r\nX-Request-Id: {request_id}\r\n\r\n"
    );
    conn.write_all(head.as_bytes())
        .and_then(|()| conn.flush())
        .map_err(|e| format!("cannot complete the WebSocket handshake: {e}"))?;

    shared
        .audit
        .record(&AuditEntry::ok(
            now_ms(),
            &auth.name,
            auth.tier.to_string(),
            Action::ReadEvents.as_str(),
            "events",
        ))
        .map_err(|err| format!("the audit log could not be written: {err}"))?;

    conn.set_read_timeout(Some(EVENT_TICK));
    let mut socket =
        WebSocket::from_raw_socket(conn, Role::Server, Some(WebSocketConfig::default()));
    let mut bus = shared.handle.events();
    let mut owners = session_owners(shared);
    let mut refreshed = Instant::now();
    loop {
        loop {
            match bus.try_recv() {
                Ok(event) => {
                    if let Some(session) = wire::event_session(&event) {
                        let owner = owner_of(&owners, session.as_str());
                        if !auth.tier.reaches(&owner) {
                            continue;
                        }
                    }
                    let payload = wire::event(&event).to_string();
                    if socket
                        .send(tungstenite::Message::Text(payload.into()))
                        .is_err()
                    {
                        return Ok(());
                    }
                }
                Err(tokio::sync::broadcast::error::TryRecvError::Empty) => break,
                Err(tokio::sync::broadcast::error::TryRecvError::Lagged(missed)) => {
                    let payload = wire::lagged(missed).to_string();
                    if socket
                        .send(tungstenite::Message::Text(payload.into()))
                        .is_err()
                    {
                        return Ok(());
                    }
                }
                Err(tokio::sync::broadcast::error::TryRecvError::Closed) => return Ok(()),
            }
        }
        match socket.read() {
            Ok(tungstenite::Message::Close(_)) => {
                let _ = socket.close(None);
                return Ok(());
            }
            Ok(_) => {}
            Err(tungstenite::Error::Io(err))
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) => {}
            Err(tungstenite::Error::ConnectionClosed) | Err(tungstenite::Error::AlreadyClosed) => {
                return Ok(());
            }
            Err(_) => return Ok(()),
        }
        if refreshed.elapsed() >= OWNER_REFRESH {
            owners = session_owners(shared);
            refreshed = Instant::now();
        }
    }
}

fn tls_config(cert: &Path, key_path: &Path) -> Result<rustls::ServerConfig, String> {
    use rustls::pki_types::pem::PemObject;
    use rustls::pki_types::{
        CertificateDer, PrivateKeyDer, PrivatePkcs1KeyDer, PrivatePkcs8KeyDer, PrivateSec1KeyDer,
    };
    let _ = rustls::crypto::ring::default_provider().install_default();
    let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_file_iter(cert)
        .map_err(|e| format!("cannot read {}: {e}", cert.display()))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("{} is not a PEM certificate: {e}", cert.display()))?;
    if certs.is_empty() {
        return Err(format!("{} holds no certificate", cert.display()));
    }
    let bytes =
        std::fs::read(key_path).map_err(|e| format!("cannot read {}: {e}", key_path.display()))?;
    let key = PrivatePkcs8KeyDer::from_pem_slice(&bytes)
        .map(PrivateKeyDer::Pkcs8)
        .or_else(|_| PrivateSec1KeyDer::from_pem_slice(&bytes).map(PrivateKeyDer::Sec1))
        .or_else(|_| PrivatePkcs1KeyDer::from_pem_slice(&bytes).map(PrivateKeyDer::Pkcs1))
        .map_err(|_| {
            format!(
                "{} is not a PEM private key (PKCS#8, SEC1 or PKCS#1)",
                key_path.display()
            )
        })?;
    rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .map_err(|e| format!("the certificate and key do not match: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use vikram_runtime::{Config, Runtime};

    fn request_with_id(id: &str) -> Request {
        Request {
            method: "GET".into(),
            path: "/health".into(),
            headers: vec![("X-Request-Id".into(), id.into())],
            ..Request::default()
        }
    }

    #[test]
    fn health_and_ping_payloads_have_the_contract_shape() {
        let health = health_body();
        assert_eq!(health["status"], "ok");
        assert_eq!(health["version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(ping_body(), json!({"pong": true}));
    }

    #[test]
    fn request_ids_are_clean_ascii_and_bounded() {
        assert_eq!(sanitize_request_id("abc\r\ndef\n"), "abcdef");
        assert_eq!(sanitize_request_id("héllo"), "hllo");
        let long = "a".repeat(REQUEST_ID_MAX + 50);
        assert_eq!(sanitize_request_id(&long).len(), REQUEST_ID_MAX);
        assert_eq!(
            request_id_for(Some(&request_with_id(" trace-1 \r\n"))),
            "trace-1"
        );
        // An id that sanitizes to nothing falls back to a generated one.
        let blank = request_id_for(Some(&request_with_id("\r\n")));
        assert_eq!(blank.len(), 16, "a generated id is short and non-empty");
    }

    #[test]
    fn generated_request_ids_are_short_ascii_and_distinct() {
        let first = generate_request_id();
        let second = generate_request_id();
        assert_eq!(first.len(), 16);
        assert!(first.bytes().all(|byte| byte.is_ascii_hexdigit()));
        assert_ne!(first, second, "the counter keeps two ids apart");
    }

    #[test]
    fn a_body_is_refused_only_above_the_ceiling() {
        assert!(!over_body_limit(0));
        assert!(!over_body_limit(MAX_REQUEST_BODY));
        assert!(over_body_limit(MAX_REQUEST_BODY + 1));

        let small = Request {
            body: vec![0u8; MAX_REQUEST_BODY],
            ..Request::default()
        };
        assert!(body_limit_response(&small).is_none());

        let large = Request {
            body: vec![0u8; MAX_REQUEST_BODY + 1],
            ..Request::default()
        };
        let response = body_limit_response(&large).expect("over the ceiling");
        assert_eq!(response.status, 413);
    }

    #[test]
    fn routes_that_read_a_body_are_the_post_endpoints() {
        assert!(route_reads_body("POST", &["sessions"]));
        assert!(route_reads_body("POST", &["sessions", "ses_1", "submit"]));
        assert!(route_reads_body("POST", &["sessions", "ses_1", "cancel"]));
        assert!(route_reads_body("POST", &["triggers", "deploy"]));
        assert!(route_reads_body("POST", &["link", "tokens"]));
        assert!(route_reads_body("POST", &["link", "approvals", "apr_1"]));
        assert!(!route_reads_body("GET", &["sessions"]));
        assert!(!route_reads_body("GET", &["link", "ping"]));
        assert!(!route_reads_body("DELETE", &["link", "tokens", "laptop"]));
    }

    #[test]
    fn health_is_open_and_ping_needs_a_token() {
        let dir = tempfile::tempdir().unwrap();
        let _guard = vikram_runtime::config::lock_security_env();
        unsafe { std::env::set_var("VIKRAM_HOME", dir.path().join("home")) };
        let tokio = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let runtime = tokio
            .block_on(Runtime::start(Config {
                model: "test-model".into(),
                workspace_root: Some(dir.path().to_path_buf()),
                ..Config::default()
            }))
            .unwrap();
        let secret = {
            let mut store = TokenStore::at_home().unwrap();
            store
                .add(
                    AddRequest {
                        name: "probe".into(),
                        tier: "read".into(),
                        lifetime: Lifetime::Permanent,
                        owner: false,
                    },
                    now_ms(),
                    crate::token::DEFAULT_MAX_TEMP_MS,
                )
                .unwrap()
                .secret
        };
        let server = Server::bind(ServerConfig {
            bind: "127.0.0.1:0".into(),
            tls_cert: None,
            tls_key: None,
            env_token: None,
        })
        .unwrap();
        let addr = server.local_addr();
        let shutdown = server.shutdown();
        let stopper = shutdown.clone();
        let handle = runtime.handle();
        let runtime_handle = tokio.handle().clone();
        let serving = std::thread::spawn(move || {
            let _ = server.serve_until(handle, runtime_handle, shutdown);
        });

        let (status, body, id) = raw_request(addr, "GET", "/health", None, None);
        assert_eq!(status, 200, "health needs no token: {body}");
        assert_eq!(body["status"], "ok");
        assert_eq!(body["version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(id.as_deref().map(str::len), Some(16), "an id is generated");

        let (status, body, id) = raw_request(addr, "GET", "/healthz", None, Some("healthz-1"));
        assert_eq!(status, 200, "the alias needs no token: {body}");
        assert_eq!(id.as_deref(), Some("healthz-1"), "a caller id is echoed");

        let (status, body, id) = raw_request(addr, "GET", "/link/ping", None, Some("ping-1"));
        assert_eq!(status, 401, "ping needs a token: {body}");
        assert_eq!(
            id.as_deref(),
            Some("ping-1"),
            "even a refusal carries the id"
        );

        let (status, body, _) = raw_request(addr, "GET", "/link/ping", Some(&secret), None);
        assert_eq!(status, 200, "a read token may ping: {body}");
        assert_eq!(body["pong"], true);

        stopper.stop();
        let _ = serving.join();
    }

    #[test]
    fn slim_routes_answer_the_snapshots_own_fields_behind_its_gate() {
        let dir = tempfile::tempdir().unwrap();
        let _guard = vikram_runtime::config::lock_security_env();
        unsafe { std::env::set_var("VIKRAM_HOME", dir.path().join("home")) };
        let tokio = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let runtime = tokio
            .block_on(Runtime::start(Config {
                model: "test-model".into(),
                workspace_root: Some(dir.path().to_path_buf()),
                ..Config::default()
            }))
            .unwrap();
        let handle = runtime.handle();
        handle
            .bot_create("probe bot", "probe role", "probe description")
            .unwrap();
        let read_secret = {
            let mut store = TokenStore::at_home().unwrap();
            store
                .add(
                    AddRequest {
                        name: "probe-read".into(),
                        tier: "read".into(),
                        lifetime: Lifetime::Permanent,
                        owner: false,
                    },
                    now_ms(),
                    crate::token::DEFAULT_MAX_TEMP_MS,
                )
                .unwrap()
                .secret
        };
        let server = Server::bind(ServerConfig {
            bind: "127.0.0.1:0".into(),
            tls_cert: None,
            tls_key: None,
            env_token: Some("probe-admin-secret".into()),
        })
        .unwrap();
        let addr = server.local_addr();
        let shutdown = server.shutdown();
        let stopper = shutdown.clone();
        let runtime_handle = tokio.handle().clone();
        let serving = std::thread::spawn(move || {
            let _ = server.serve_until(handle, runtime_handle, shutdown);
        });

        for path in [
            "/link/metrics",
            "/link/bots",
            "/link/tasks",
            "/link/workspace",
            "/link/status",
            "/link/approvals",
        ] {
            let (status, body, _) = raw_request(addr, "GET", path, None, None);
            assert_eq!(status, 401, "{path} needs a token: {body}");
            let (status, body, _) = raw_request(addr, "GET", path, Some(&read_secret), None);
            assert_eq!(status, 403, "{path} keeps the snapshot's gate: {body}");
        }

        let (status, snapshot, _) =
            raw_request(addr, "GET", "/snapshot", Some("probe-admin-secret"), None);
        assert_eq!(status, 200, "the snapshot answers its admin: {snapshot}");

        let (status, body, _) = raw_request(
            addr,
            "GET",
            "/link/metrics",
            Some("probe-admin-secret"),
            None,
        );
        assert_eq!(status, 200, "metrics answers: {body}");
        assert_eq!(
            body["metrics"]["context_used"], snapshot["metrics"]["context_used"],
            "the slim metrics are the snapshot's metrics, key for key"
        );
        assert!(body["metrics"]["elapsed_ms"].as_u64().is_some());
        assert!(body["metrics"]["background_tasks"].as_u64().is_some());

        let (status, body, _) =
            raw_request(addr, "GET", "/link/bots", Some("probe-admin-secret"), None);
        assert_eq!(status, 200, "bots answers: {body}");
        assert_eq!(body["bots"], snapshot["bots"]);
        assert_eq!(body["bots"][0]["profile"]["name"], "probe bot");

        let (status, body, _) =
            raw_request(addr, "GET", "/link/tasks", Some("probe-admin-secret"), None);
        assert_eq!(status, 200, "tasks answers: {body}");
        assert_eq!(body["tasks"], snapshot["tasks"]);
        assert!(body["tasks"].is_array());

        let (status, body, _) = raw_request(
            addr,
            "GET",
            "/link/workspace",
            Some("probe-admin-secret"),
            None,
        );
        assert_eq!(status, 200, "workspace answers: {body}");
        assert_eq!(body["workspace_root"], snapshot["workspace_root"]);

        let (status, body, _) = raw_request(
            addr,
            "GET",
            "/link/status",
            Some("probe-admin-secret"),
            None,
        );
        assert_eq!(status, 200, "status answers: {body}");
        assert_eq!(body["status"], snapshot["status"]);

        let (status, body, _) = raw_request(
            addr,
            "GET",
            "/link/approvals",
            Some("probe-admin-secret"),
            None,
        );
        assert_eq!(status, 200, "approvals answers: {body}");
        assert_eq!(body["approvals"], snapshot["approvals"]);

        stopper.stop();
        let _ = serving.join();
    }

    /// A submit may carry a model pinned to that one turn. The client sends it, the server
    /// accepts and echoes it, an empty pin is a 400, and none of it moves the session's own
    /// (standing) model on the hosting runtime.
    #[test]
    fn a_submit_can_pin_a_model_for_one_turn_only() {
        let dir = tempfile::tempdir().unwrap();
        let _guard = vikram_runtime::config::lock_security_env();
        unsafe { std::env::set_var("VIKRAM_HOME", dir.path().join("home")) };
        let tokio = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let runtime = tokio
            .block_on(Runtime::start(Config {
                model: "test-model".into(),
                workspace_root: Some(dir.path().to_path_buf()),
                ..Config::default()
            }))
            .unwrap();
        let handle = runtime.handle();
        let session = handle
            .create_session(Some("pin probe".into()))
            .expect("the session is created");
        let model_before = handle
            .snapshot()
            .sessions
            .iter()
            .find(|row| row.id == session)
            .and_then(|row| row.model.clone());

        let server = Server::bind(ServerConfig {
            bind: "127.0.0.1:0".into(),
            tls_cert: None,
            tls_key: None,
            env_token: Some("probe-admin-secret".into()),
        })
        .unwrap();
        let addr = server.local_addr();
        let shutdown = server.shutdown();
        let stopper = shutdown.clone();
        let serving_handle = handle.clone();
        let runtime_handle = tokio.handle().clone();
        let serving = std::thread::spawn(move || {
            let _ = server.serve_until(serving_handle, runtime_handle, shutdown);
        });

        let client = crate::local::Client::from_file(crate::local::HubFile {
            version: 1,
            pid: 0,
            addr: addr.to_string(),
            token: "probe-admin-secret".into(),
            surface: "test".into(),
            started_ms: 0,
        });
        client
            .submit_with_model(&session, "check the door", Some("pinned-model"))
            .expect("the pinned submit is accepted");
        client
            .submit(&session, "an ordinary turn")
            .expect("the plain submit still works");

        let path = format!("/sessions/{session}/submit");
        let (status, body, _) = raw_request_with_body(
            addr,
            "POST",
            &path,
            Some("probe-admin-secret"),
            r#"{"text":"raw pinned","model":"raw-model"}"#,
        );
        assert_eq!(status, 202, "the raw pinned submit is accepted: {body}");
        assert_eq!(body["model"], "raw-model", "the pin is echoed: {body}");

        let (status, body, _) = raw_request_with_body(
            addr,
            "POST",
            &path,
            Some("probe-admin-secret"),
            r#"{"text":"x","model":"  "}"#,
        );
        assert_eq!(status, 400, "an empty pin is refused: {body}");

        let model_after = handle
            .snapshot()
            .sessions
            .iter()
            .find(|row| row.id == session)
            .and_then(|row| row.model.clone());
        assert_eq!(
            model_after, model_before,
            "a one-turn pin never becomes the session's standing model"
        );

        stopper.stop();
        let _ = serving.join();
    }

    fn raw_request_with_body(
        addr: SocketAddr,
        method: &str,
        path: &str,
        token: Option<&str>,
        body: &str,
    ) -> (u16, Value, Option<String>) {
        let mut stream = TcpStream::connect(addr).expect("connect");
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let mut head = format!(
            "{method} {path} HTTP/1.1\r\nHost: link\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n",
            body.len()
        );
        if let Some(token) = token {
            head.push_str(&format!("Authorization: Bearer {token}\r\n"));
        }
        head.push_str("\r\n");
        stream.write_all(head.as_bytes()).unwrap();
        stream.write_all(body.as_bytes()).unwrap();
        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).expect("read the answer");
        let text = String::from_utf8_lossy(&raw).to_string();
        let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
        let status = head
            .split_whitespace()
            .nth(1)
            .and_then(|code| code.parse().ok())
            .unwrap_or(0);
        let id = head
            .lines()
            .find_map(|line| line.strip_prefix("X-Request-Id: "))
            .map(str::to_owned);
        (
            status,
            serde_json::from_str(body).unwrap_or(Value::Null),
            id,
        )
    }

    fn raw_request(
        addr: SocketAddr,
        method: &str,
        path: &str,
        token: Option<&str>,
        request_id: Option<&str>,
    ) -> (u16, Value, Option<String>) {
        let mut stream = TcpStream::connect(addr).expect("connect");
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let mut head = format!("{method} {path} HTTP/1.1\r\nHost: link\r\nConnection: close\r\n");
        if let Some(token) = token {
            head.push_str(&format!("Authorization: Bearer {token}\r\n"));
        }
        if let Some(request_id) = request_id {
            head.push_str(&format!("X-Request-Id: {request_id}\r\n"));
        }
        head.push_str("\r\n");
        stream.write_all(head.as_bytes()).unwrap();
        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).expect("read the answer");
        let text = String::from_utf8_lossy(&raw).to_string();
        let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
        let status = head
            .split_whitespace()
            .nth(1)
            .and_then(|code| code.parse().ok())
            .unwrap_or(0);
        let id = head
            .lines()
            .find_map(|line| line.strip_prefix("X-Request-Id: "))
            .map(str::to_owned);
        (
            status,
            serde_json::from_str(body).unwrap_or(Value::Null),
            id,
        )
    }
}
