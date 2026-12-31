//! Hermes Desktop frontend backend: embeds `VikramOsApp` + the v2 gateway and
//! serves the Hermes gateway JSON-RPC protocol the copied React renderer
//! speaks, translated onto Vikram's `/v2/*` HTTP + SSE surface.

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

pub struct HermesBackend {
    pub info: Value,
    pub ui_url: String,
    _tokio: tokio::runtime::Runtime,
    _gateway: Option<vikram_gateway_v2::GatewayHandle>,
    _app: Option<vikram_os::VikramOsApp>,
    _threads: Vec<JoinHandle<()>>,
}

struct Shared0 {
    workspace: PathBuf,
    ui_root: Option<PathBuf>,
    gateway_base: String,
    gateway_token: String,
    ws_token: String,
    ui_session_token: String,
    pending_tickets: Mutex<HashMap<String, Instant>>,
    replay_epoch: String,
    seq: AtomicU64,
    shutdown: Arc<AtomicBool>,
    clients: Mutex<Vec<Arc<std::sync::mpsc::Sender<String>>>>,
    turn_text: Mutex<HashMap<String, String>>,
    titles: Mutex<HashMap<String, String>>,
    known_sessions: Mutex<HashSet<String>>,
    revisions: Mutex<HashMap<String, u64>>,
    running: Mutex<HashSet<String>>,
    transcripts: Mutex<HashMap<String, Vec<Value>>>,
    prompt_history: Mutex<Vec<String>>,
}

pub fn start(workspace_root: PathBuf) -> Result<Arc<HermesBackend>, String> {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .worker_threads(2)
        .build()
        .map_err(|e| format!("hermes backend runtime: {e}"))?;

    let (gateway_base, gateway_token, gateway_handle, app) = rt
        .block_on(start_gateway(workspace_root.as_path()))
        .map_err(|e| format!("hermes gateway: {e}"))?;

    let ws_token = format!("vikram-hermes-{}", uuid::Uuid::new_v4());
    let ui_session_token = format!("vikram-ui-{}", uuid::Uuid::new_v4());
    // Fixed loopback port: the renderer learns it via index.html bootstrap.
    let base_port: u16 = std::env::var("VIKRAM_HERMES_UI_PORT")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(18793);
    let mut listener = None;
    let mut ui_port = 0u16;
    for port in base_port..base_port + 10 {
        match TcpListener::bind(("127.0.0.1", port)) {
            Ok(l) => {
                listener = Some(l);
                ui_port = port;
                break;
            }
            Err(_) => continue,
        }
    }
    let listener = listener.ok_or("no free port for hermes UI bridge")?;

    let shared = Arc::new(Shared0 {
        workspace: workspace_root.clone(),
        ui_root: resolve_ui_root(),
        gateway_base,
        gateway_token,
        ws_token: ws_token.clone(),
        ui_session_token: ui_session_token.clone(),
        pending_tickets: Mutex::new(HashMap::new()),
        replay_epoch: uuid::Uuid::new_v4().to_string(),
        seq: AtomicU64::new(0),
        shutdown: Arc::new(AtomicBool::new(false)),
        clients: Mutex::new(Vec::new()),
        turn_text: Mutex::new(HashMap::new()),
        titles: Mutex::new(HashMap::new()),
        known_sessions: Mutex::new(HashSet::new()),
        revisions: Mutex::new(HashMap::new()),
        running: Mutex::new(HashSet::new()),
        transcripts: Mutex::new(HashMap::new()),
        prompt_history: Mutex::new(Vec::new()),
    });
    load_session_records(&shared);

    {
        let shared = Arc::clone(&shared);
        std::thread::Builder::new()
            .name("hermes-sse".into())
            .spawn(move || sse_forward_loop(shared))
            .map_err(|e| e.to_string())?;
    }
    {
        let shared = Arc::clone(&shared);
        std::thread::Builder::new()
            .name("hermes-http".into())
            .spawn(move || http_accept_loop(listener, shared))
            .map_err(|e| e.to_string())?;
    }

    let ws_url = format!("ws://127.0.0.1:{ui_port}/api/ws?token={ws_token}");
    let info = json!({
        "uiPort": ui_port,
        "gatewayBaseUrl": shared.gateway_base,
        "gatewayToken": shared.gateway_token,
        "wsUrl": ws_url,
        "mode": "local",
        "profile": "default",
    });
    // One-time bootstrap URL used only by the native window navigation below.
    // The server exchanges ?session= for an HttpOnly SameSite cookie and
    // redirects so the secret never stays in the address bar.
    let ui_url = format!("http://127.0.0.1:{ui_port}/?session={ui_session_token}");

    Ok(Arc::new(HermesBackend {
        info,
        ui_url,
        _tokio: rt,
        _gateway: Some(gateway_handle),
        _app: Some(app),
        _threads: Vec::new(),
    }))
}

async fn start_gateway(
    workspace_root: &std::path::Path,
) -> Result<
    (
        String,
        String,
        vikram_gateway_v2::GatewayHandle,
        vikram_os::VikramOsApp,
    ),
    String,
> {
    use vikram_os::runtime::resolve_provider;
    use vikram_sandbox::SandboxProfile;

    let data_dir = workspace_root.join(".vikram");
    let sandbox = SandboxProfile::Strict;
    let app = match resolve_provider(None, None, None) {
        Ok((provider, _label, _model)) => vikram_os::VikramOsApp::open_with_options(
            workspace_root,
            &data_dir,
            provider,
            sandbox,
            false,
            Default::default(),
            Some(Arc::new(vikram_os::verify::CargoCheckRunner::new(sandbox))),
        )
        .await
        .map_err(|e| e.to_string())?,
        Err(_) => vikram_os::VikramOsApp::open_kernel_only(workspace_root, &data_dir, sandbox)
            .await
            .map_err(|e| e.to_string())?,
    };

    let token = format!("vikram-{}", uuid::Uuid::new_v4());
    let (state, _) = vikram_os::commands::gateway_state_with_token(&app, Some(token.clone()));
    let handle = vikram_gateway_v2::GatewayServer::bind(
        "127.0.0.1:0"
            .parse::<std::net::SocketAddr>()
            .map_err(|e| e.to_string())?,
        state,
    )
    .await
    .map_err(|e| e.to_string())?;
    Ok((
        format!("http://{}", handle.local_addr()),
        token,
        handle,
        app,
    ))
}

// ---------------------------------------------------------------------------
// WebSocket JSON-RPC adapter (sync tungstenite, one thread per connection)
// ---------------------------------------------------------------------------

fn http_accept_loop(listener: TcpListener, shared: Arc<Shared0>) {
    for stream in listener.incoming() {
        if shared.shutdown.load(Ordering::Relaxed) {
            break;
        }
        let Ok(stream) = stream else { continue };
        let shared = Arc::clone(&shared);
        std::thread::spawn(move || {
            let _ = handle_conn(stream, shared);
        });
    }
}

struct HttpRequest {
    method: String,
    path: String,
    query: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

fn read_http_request(reader: &mut BufReader<TcpStream>) -> Result<HttpRequest, String> {
    let mut request_line = String::new();
    if reader
        .read_line(&mut request_line)
        .map_err(|e| e.to_string())?
        == 0
    {
        return Err("eof".into());
    }
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let target = parts.next().unwrap_or("/").to_string();
    let (path, query) = match target.split_once('?') {
        Some((p, q)) => (p.to_string(), q.to_string()),
        None => (target, String::new()),
    };
    let mut headers = Vec::new();
    let mut content_length = 0usize;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).map_err(|e| e.to_string())? == 0 {
            break;
        }
        let trimmed = line.trim_end().to_string();
        if trimmed.is_empty() {
            break;
        }
        if let Some((name, value)) = trimmed.split_once(':') {
            let name = name.trim().to_ascii_lowercase();
            let value = value.trim().to_string();
            if name == "content-length" {
                content_length = value.parse().unwrap_or(0);
            }
            headers.push((name, value));
        }
    }
    let mut body = vec![0u8; content_length.min(64 * 1024 * 1024)];
    reader.read_exact(&mut body).map_err(|e| e.to_string())?;
    Ok(HttpRequest {
        method,
        path,
        query,
        headers,
        body,
    })
}

fn header<'a>(req: &'a HttpRequest, name: &str) -> Option<&'a str> {
    req.headers
        .iter()
        .find(|(n, _)| n == name)
        .map(|(_, v)| v.as_str())
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b) {
        diff |= x ^ y;
    }
    diff == 0
}

fn host_is_loopback(host: Option<&str>) -> bool {
    let Some(host) = host.map(str::trim) else {
        return false;
    };
    let hostname = if let Some(rest) = host.strip_prefix('[') {
        match rest.split_once(']') {
            Some((h, _)) => h,
            None => return false,
        }
    } else if host.matches(':').count() == 1 {
        host.split(':').next().unwrap_or(host)
    } else {
        host
    };
    hostname.eq_ignore_ascii_case("localhost")
        || hostname
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// Reject browser requests originating from any origin other than this
/// loopback server (or a Tauri app origin). Non-browser clients omit Origin.
fn origin_allowed(req: &HttpRequest) -> bool {
    let Some(origin) = header(req, "origin") else {
        return true;
    };
    let Some(host) = header(req, "host") else {
        return false;
    };
    let origin = origin.trim().to_ascii_lowercase();
    if matches!(
        origin.as_str(),
        "tauri://localhost" | "http://tauri.localhost" | "https://tauri.localhost"
    ) {
        return true;
    }
    let Some(rest) = origin
        .strip_prefix("http://")
        .or_else(|| origin.strip_prefix("https://"))
    else {
        return false;
    };
    let origin_host = rest.split('/').next().unwrap_or("");
    origin_host.eq_ignore_ascii_case(host.trim())
}

fn http_request_authorized(req: &HttpRequest, shared: &Shared0) -> bool {
    if let Some(cookie) = header(req, "cookie") {
        for pair in cookie.split(';') {
            if let Some(value) = pair.trim().strip_prefix("vikram_ui_session=")
                && constant_time_eq(value.as_bytes(), shared.ui_session_token.as_bytes())
            {
                return true;
            }
        }
    }
    if let Some(auth) = header(req, "authorization")
        && auth
            .as_bytes()
            .get(..7)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"bearer "))
        && let Some(token) = auth.get(7..)
        && constant_time_eq(token.trim().as_bytes(), shared.ui_session_token.as_bytes())
    {
        return true;
    }
    false
}

/// One-use WS tickets stay valid for 60 seconds; a ticket is removed whether or
/// not it is still fresh, so a replay can never succeed.
const TICKET_TTL: Duration = Duration::from_secs(60);
/// Upper bound on outstanding tickets so an authenticated caller cannot grow the
/// set without limit. Oldest tickets are evicted first.
const MAX_PENDING_TICKETS: usize = 256;

fn prune_pending_tickets(tickets: &mut HashMap<String, Instant>, now: Instant) {
    tickets.retain(|_, issued| now.duration_since(*issued) <= TICKET_TTL);
    while tickets.len() >= MAX_PENDING_TICKETS {
        let Some(oldest) = tickets
            .iter()
            .min_by_key(|(_, issued)| **issued)
            .map(|(ticket, _)| ticket.clone())
        else {
            break;
        };
        tickets.remove(&oldest);
    }
}

fn consume_pending_ticket(ticket: &str, shared: &Shared0) -> bool {
    let mut tickets = shared
        .pending_tickets
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    match tickets.remove(ticket) {
        Some(issued) => issued.elapsed() <= TICKET_TTL,
        None => false,
    }
}

fn ws_request_authorized(req: &HttpRequest, shared: &Shared0) -> bool {
    if http_request_authorized(req, shared) {
        return true;
    }
    if let Some(token) = query_param(&req.query, "token")
        && constant_time_eq(token.as_bytes(), shared.ws_token.as_bytes())
    {
        return true;
    }
    if let Some(ticket) = query_param(&req.query, "ticket")
        && consume_pending_ticket(&ticket, shared)
    {
        return true;
    }
    if let Some(protocols) = header(req, "sec-websocket-protocol") {
        for protocol in protocols.split(',') {
            if let Some(ticket) = protocol.trim().strip_prefix("hermes-gateway-ticket.") {
                if constant_time_eq(ticket.as_bytes(), shared.ws_token.as_bytes())
                    || consume_pending_ticket(ticket, shared)
                {
                    return true;
                }
            }
        }
    }
    false
}

fn is_index_path(path: &str) -> bool {
    matches!(
        path,
        "/" | "/index.html" | "/web" | "/web/" | "/web/index.html"
    )
}

fn handle_conn(stream: TcpStream, shared: Arc<Shared0>) -> Result<(), String> {
    stream.set_nodelay(true).ok();
    let mut reader = BufReader::new(match stream.try_clone() {
        Ok(s) => s,
        Err(e) => return Err(e.to_string()),
    });
    let req = read_http_request(&mut reader)?;
    drop(reader);
    eprintln!("[hermes-http] {} {}", req.method, req.path);

    let mut out = stream.try_clone().map_err(|e| e.to_string())?;
    if !host_is_loopback(header(&req, "host")) {
        write_http_response(&mut out, 403, "text/plain", b"forbidden host", &[]);
        return Ok(());
    }
    if !origin_allowed(&req) {
        write_http_response(&mut out, 403, "text/plain", b"forbidden origin", &[]);
        return Ok(());
    }

    let is_ws = header(&req, "upgrade").is_some_and(|v| v.eq_ignore_ascii_case("websocket"));
    if is_ws
        && (req.path == "/api/ws"
            || req.path == "/api/audio/speak-stream"
            || req.path == "/api/audio/transcribe-stream")
    {
        return handle_ws_upgrade(stream, &req, shared);
    }

    let is_protected_api = req.path == "/api"
        || req.path.starts_with("/api/")
        || req.path == "/v2"
        || req.path.starts_with("/v2/");
    if is_protected_api && !http_request_authorized(&req, &shared) {
        write_http_response(&mut out, 401, "text/plain", b"unauthorized", &[]);
        return Ok(());
    }

    // Exchange the native window's one-time bootstrap secret for an HttpOnly
    // session cookie, then redirect so the secret is not left in the URL.
    if req.method == "GET"
        && is_index_path(&req.path)
        && query_param(&req.query, "session").is_some_and(|token| {
            constant_time_eq(token.as_bytes(), shared.ui_session_token.as_bytes())
        })
    {
        let cookie = format!(
            "vikram_ui_session={}; HttpOnly; SameSite=Strict; Path=/",
            shared.ui_session_token
        );
        let extra = vec![
            ("set-cookie".to_string(), cookie),
            ("location".to_string(), "/".to_string()),
            ("cache-control".to_string(), "no-store".to_string()),
        ];
        write_http_response(&mut out, 302, "text/plain", b"", &extra);
        return Ok(());
    }

    if req.path == "/api/webapp/socket-ticket" {
        let ticket = format!("vikram-{}", uuid::Uuid::new_v4().simple());
        let now = Instant::now();
        let mut tickets = shared
            .pending_tickets
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        prune_pending_tickets(&mut tickets, now);
        tickets.insert(ticket.clone(), now);
        let body = json!({ "ticket": ticket }).to_string();
        write_http_response(
            &mut out,
            200,
            "application/json",
            body.as_bytes(),
            &cors_headers(),
        );
        return Ok(());
    }
    if req.path.starts_with("/api/") || req.path == "/api" {
        proxy_api(&mut out, &req, &shared);
        return Ok(());
    }
    if req.path == "/v2" || req.path.starts_with("/v2/") {
        proxy_v2(&mut out, &req, &shared);
        return Ok(());
    }
    if req.method == "GET" && serve_ui(&mut out, &req, &shared) {
        return Ok(());
    }
    write_http_response(&mut out, 404, "text/plain", b"not found", &cors_headers());
    Ok(())
}

fn resolve_ui_root() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("VIKRAM_WEB_UI_DIR") {
        let path = PathBuf::from(dir);
        if path.join("index.html").is_file() {
            return Some(path);
        }
    }
    for rel in [
        "./crates/vikram-desktop/ui/dist",
        "./crates/vikram-desktop/ui",
    ] {
        let p = PathBuf::from(rel);
        if p.join("index.html").is_file() {
            return Some(p);
        }
    }
    for rel in ["/../vikram-desktop/ui/dist", "/../vikram-desktop/ui"] {
        let p = PathBuf::from(format!("{}{}", env!("CARGO_MANIFEST_DIR"), rel));
        if p.join("index.html").is_file() {
            return Some(p);
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            for rel in [
                "ui/dist",
                "ui",
                "../ui/dist",
                "../ui",
                "crates/vikram-desktop/ui/dist",
                "crates/vikram-desktop/ui",
            ] {
                let p = dir.join(rel);
                if p.join("index.html").is_file() {
                    return Some(p);
                }
            }
        }
    }
    None
}

fn content_type_for_ui_path(path: &Path) -> &'static str {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "html" | "htm" => "text/html; charset=utf-8",
        "js" | "mjs" => "application/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "ico" => "image/x-icon",
        "woff2" => "font/woff2",
        "woff" => "font/woff",
        "ttf" => "font/ttf",
        "json" | "map" => "application/json",
        "wasm" => "application/wasm",
        "txt" | "md" => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

fn percent_decode_path(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' if i + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
                if let Ok(v) = u8::from_str_radix(hex, 16) {
                    out.push(v);
                    i += 3;
                    continue;
                }
                out.push(b'%');
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn serve_ui(out: &mut TcpStream, req: &HttpRequest, shared: &Shared0) -> bool {
    let Some(ui_root) = shared.ui_root.as_ref() else {
        return false;
    };
    let raw_path = req.path.as_str();
    let is_index = matches!(
        raw_path,
        "/" | "/index.html" | "/web" | "/web/" | "/web/index.html"
    );
    let Ok(canon_root) = ui_root.canonicalize() else {
        return false;
    };
    if is_index {
        let index_path = canon_root.join("index.html");
        let Ok(html) = std::fs::read_to_string(&index_path) else {
            return false;
        };
        // Never embed the gateway bearer token in HTML; API/SSE/WS auth is via
        // the HttpOnly session cookie set at bootstrap.
        let extra = vec![
            ("cache-control".to_string(), "no-store".to_string()),
            ("x-frame-options".to_string(), "DENY".to_string()),
        ];
        write_http_response(
            out,
            200,
            "text/html; charset=utf-8",
            html.as_bytes(),
            &extra,
        );
        return true;
    }
    let rel = if let Some(rest) = raw_path.strip_prefix("/web/") {
        percent_decode_path(rest)
    } else {
        percent_decode_path(raw_path.trim_start_matches('/'))
    };
    if rel.is_empty()
        || rel.starts_with('/')
        || rel.starts_with('\\')
        || rel.contains('\0')
        || rel.contains("..")
        || rel
            .split('/')
            .any(|part| part.is_empty() || part == "." || part == "..")
    {
        return false;
    }
    let Ok(canon_file) = canon_root.join(&rel).canonicalize() else {
        return false;
    };
    if !canon_file.starts_with(&canon_root) || !canon_file.is_file() {
        return false;
    }
    let Ok(bytes) = std::fs::read(&canon_file) else {
        return false;
    };
    let cache = if rel.starts_with("assets/") {
        "public, max-age=31536000, immutable"
    } else {
        "no-cache"
    };
    let extra = vec![("cache-control".to_string(), cache.to_string())];
    write_http_response(
        out,
        200,
        content_type_for_ui_path(&canon_file),
        &bytes,
        &extra,
    );
    true
}

fn proxy_v2(out: &mut TcpStream, req: &HttpRequest, shared: &Shared0) {
    if req.method == "OPTIONS" {
        write_http_response(out, 200, "text/plain", b"", &cors_headers());
        return;
    }
    let url = format!(
        "{}{}{}",
        shared.gateway_base,
        req.path,
        if req.query.is_empty() {
            String::new()
        } else {
            format!("?{}", req.query)
        }
    );

    let is_sse = req.method == "GET" && req.path == "/v2/events";
    let client = if is_sse {
        reqwest::blocking::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .timeout(None)
            .build()
    } else {
        reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(120))
            .build()
    };
    let client = match client {
        Ok(c) => c,
        Err(e) => {
            write_http_response(
                out,
                500,
                "text/plain",
                e.to_string().as_bytes(),
                &cors_headers(),
            );
            return;
        }
    };

    if is_sse {
        let mut builder = client.get(&url).bearer_auth(&shared.gateway_token).header(
            "accept",
            header(req, "accept").unwrap_or("text/event-stream"),
        );
        if let Some(last) = header(req, "last-event-id") {
            builder = builder.header("last-event-id", last);
        }
        match builder.send() {
            Ok(mut resp) => {
                let status = resp.status().as_u16();
                let ctype = resp
                    .headers()
                    .get("content-type")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("text/event-stream")
                    .to_string();
                let reason = if status == 200 { "OK" } else { "Status" };
                let head = format!(
                    "HTTP/1.1 {status} {reason}\r\ncontent-type: {ctype}\r\ncache-control: no-cache\r\nconnection: close\r\n\r\n"
                );
                if out.write_all(head.as_bytes()).is_err() {
                    return;
                }
                let _ = out.flush();
                let mut buf = [0u8; 8192];
                loop {
                    match resp.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => {
                            if out.write_all(&buf[..n]).is_err() {
                                break;
                            }
                            let _ = out.flush();
                        }
                        Err(_) => break,
                    }
                }
            }
            Err(e) => {
                write_http_response(
                    out,
                    502,
                    "text/plain",
                    e.to_string().as_bytes(),
                    &cors_headers(),
                );
            }
        }
        return;
    }

    let mut r = match req.method.as_str() {
        "GET" => client.get(&url),
        "DELETE" => client.delete(&url),
        "PUT" => client.put(&url),
        "PATCH" => client.patch(&url),
        _ => client.post(&url),
    };
    r = r.bearer_auth(&shared.gateway_token);
    let content_type = header(req, "content-type").unwrap_or("").to_string();
    if !req.body.is_empty() {
        if content_type.contains("application/json") || content_type.is_empty() {
            if let Ok(v) = serde_json::from_slice::<Value>(&req.body) {
                r = r.json(&v);
            } else {
                r = r.body(req.body.clone());
            }
        } else {
            r = r.body(req.body.clone());
            r = r.header("content-type", content_type);
        }
    }
    match r.send() {
        Ok(resp) => {
            let status = resp.status().as_u16();
            let ctype = resp
                .headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("application/octet-stream")
                .to_string();
            let cache = resp
                .headers()
                .get("cache-control")
                .and_then(|v| v.to_str().ok())
                .map(str::to_string);
            let bytes = resp.bytes().unwrap_or_default();
            let mut extra = cors_headers();
            if let Some(c) = cache {
                extra.push(("cache-control".into(), c));
            }
            write_http_response(out, status, &ctype, &bytes, &extra);
        }
        Err(e) => {
            write_http_response(
                out,
                502,
                "text/plain",
                e.to_string().as_bytes(),
                &cors_headers(),
            );
        }
    }
}

fn cors_headers() -> Vec<(String, String)> {
    // The UI is served from this same origin; cross-origin browser access is
    // neither needed nor safe.
    Vec::new()
}

fn write_http_response(
    out: &mut TcpStream,
    status: u16,
    content_type: &str,
    body: &[u8],
    extra: &[(String, String)],
) {
    let reason = match status {
        200 => "OK",
        302 => "Found",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        _ => "Status",
    };
    let mut head = format!(
        "HTTP/1.1 {status} {reason}\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n",
        body.len()
    );
    for (k, v) in extra {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("\r\n");
    let _ = out.write_all(head.as_bytes());
    let _ = out.write_all(body);
    let _ = out.flush();
}

fn query_param(query: &str, name: &str) -> Option<String> {
    query.split('&').find_map(|pair| {
        let (k, v) = pair.split_once('=')?;
        if percent_decode(k) == name {
            Some(percent_decode(v))
        } else {
            None
        }
    })
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' if i + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
                if let Ok(v) = u8::from_str_radix(hex, 16) {
                    out.push(v);
                    i += 3;
                    continue;
                }
                out.push(b'%');
                i += 1;
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn write_json(out: &mut TcpStream, status: u16, value: &Value) {
    write_http_response(
        out,
        status,
        "application/json",
        value.to_string().as_bytes(),
        &cors_headers(),
    );
}

fn dev_error(status: u16, message: &str) -> Value {
    json!({ "error": message, "detail": message, "message": message, "status": status })
}

fn resolve_workspace_path(shared: &Shared0, raw: &str) -> Result<PathBuf, String> {
    let root = shared
        .workspace
        .canonicalize()
        .unwrap_or_else(|_| shared.workspace.clone());
    let candidate = PathBuf::from(raw);
    let joined = if candidate.is_absolute() {
        candidate
    } else {
        root.join(candidate)
    };
    let normalized = if joined.exists() {
        joined.canonicalize().map_err(|e| e.to_string())?
    } else {
        let parent = joined.parent().unwrap_or(&root);
        let canonical_parent = parent.canonicalize().map_err(|e| e.to_string())?;
        let name = joined.file_name().ok_or("invalid path")?;
        canonical_parent.join(name)
    };
    if !normalized.starts_with(&root) && normalized != root {
        return Err("path is outside the workspace".into());
    }
    Ok(normalized)
}

fn handle_fs_api(out: &mut TcpStream, req: &HttpRequest, shared: &Shared0, op: &str) -> bool {
    let parse_body = || -> Option<Value> {
        if req.body.is_empty() {
            return Some(Value::Null);
        }
        serde_json::from_slice::<Value>(&req.body).ok()
    };
    match op {
        "default-cwd" => {
            let cwd = shared
                .workspace
                .canonicalize()
                .unwrap_or_else(|_| shared.workspace.clone())
                .to_string_lossy()
                .to_string();
            write_json(out, 200, &json!({ "cwd": cwd, "branch": "" }));
            true
        }
        "git-root" => {
            let path = query_param(&req.query, "path").unwrap_or_default();
            let resolved = match resolve_workspace_path(shared, &path) {
                Ok(p) => p,
                Err(e) => {
                    write_json(out, 403, &dev_error(403, &e));
                    return true;
                }
            };
            let mut cur = if resolved.is_dir() {
                resolved
            } else {
                resolved
                    .parent()
                    .map(|p| p.to_path_buf())
                    .unwrap_or_else(|| shared.workspace.clone())
            };
            let mut root = None;
            loop {
                if cur.join(".git").exists() {
                    root = Some(cur.to_string_lossy().to_string());
                    break;
                }
                match cur.parent() {
                    Some(p) if p != cur => cur = p.to_path_buf(),
                    _ => break,
                }
            }
            write_json(out, 200, &json!({ "root": root }));
            true
        }
        "read-text" => {
            let path = query_param(&req.query, "path").unwrap_or_default();
            let full = query_param(&req.query, "full").as_deref() == Some("1")
                || query_param(&req.query, "full_html").is_some();
            let resolved = match resolve_workspace_path(shared, &path) {
                Ok(p) => p,
                Err(e) => {
                    write_json(out, 403, &dev_error(403, &e));
                    return true;
                }
            };
            match std::fs::metadata(&resolved) {
                Ok(meta) if meta.is_file() => {
                    let cap: u64 = if full { 8 * 1024 * 1024 } else { 512 * 1024 };
                    let bytes = match std::fs::read(&resolved) {
                        Ok(b) => b,
                        Err(e) => {
                            write_json(out, 500, &dev_error(500, &e.to_string()));
                            return true;
                        }
                    };
                    let byte_size = bytes.len() as u64;
                    let truncated = byte_size > cap;
                    let slice = &bytes[..byte_size.min(cap) as usize];
                    let is_binary = slice[..slice.len().min(4096)].iter().any(|b| *b == 0);
                    let text = if is_binary {
                        String::new()
                    } else {
                        String::from_utf8_lossy(slice).to_string()
                    };
                    let ext = resolved
                        .extension()
                        .and_then(|e| e.to_str())
                        .unwrap_or("")
                        .to_string();
                    let mime = match ext.as_str() {
                        "md" | "markdown" => "text/markdown",
                        "rs" => "text/x-rust",
                        "ts" | "tsx" => "text/typescript",
                        "js" | "jsx" => "text/javascript",
                        "json" => "application/json",
                        "html" => "text/html",
                        "css" => "text/css",
                        "toml" => "text/plain",
                        "png" => "image/png",
                        "jpg" | "jpeg" => "image/jpeg",
                        _ => "text/plain",
                    };
                    write_json(
                        out,
                        200,
                        &json!({
                            "path": resolved.to_string_lossy(),
                            "text": text,
                            "byteSize": byte_size,
                            "truncated": truncated,
                            "binary": is_binary,
                            "mimeType": mime,
                            "language": ext,
                        }),
                    );
                }
                Ok(_) => write_json(out, 400, &dev_error(400, "path is not a file")),
                Err(_) => write_json(out, 404, &dev_error(404, "file not found")),
            }
            true
        }
        "write-text" => {
            if req.method != "POST" {
                write_json(out, 405, &dev_error(405, "POST required"));
                return true;
            }
            let Some(body) = parse_body() else {
                write_json(out, 400, &dev_error(400, "invalid JSON body"));
                return true;
            };
            let path = body.get("path").and_then(Value::as_str).unwrap_or("");
            let content = body.get("content").and_then(Value::as_str).unwrap_or("");
            let resolved = match resolve_workspace_path(shared, path) {
                Ok(p) => p,
                Err(e) => {
                    write_json(out, 403, &dev_error(403, &e));
                    return true;
                }
            };
            let parent_ok = resolved.parent().map(|p| p.exists()).unwrap_or(false);
            if !parent_ok {
                write_json(out, 400, &dev_error(400, "parent folder does not exist"));
                return true;
            }
            match std::fs::write(&resolved, content.as_bytes()) {
                Ok(()) => write_json(
                    out,
                    200,
                    &json!({ "ok": true, "path": resolved.to_string_lossy() }),
                ),
                Err(e) => write_json(out, 500, &dev_error(500, &e.to_string())),
            }
            true
        }
        "stat" => {
            let path = query_param(&req.query, "path").unwrap_or_default();
            let resolved = match resolve_workspace_path(shared, &path) {
                Ok(p) => p,
                Err(e) => {
                    write_json(out, 403, &dev_error(403, &e));
                    return true;
                }
            };
            match std::fs::metadata(&resolved) {
                Ok(meta) => {
                    let mtime = meta
                        .modified()
                        .ok()
                        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                        .map(|d| d.as_millis() as u64)
                        .unwrap_or(0);
                    write_json(
                        out,
                        200,
                        &json!({
                            "path": resolved.to_string_lossy(),
                            "exists": true,
                            "size": meta.len(),
                            "mtimeMs": mtime,
                            "isDirectory": meta.is_dir(),
                        }),
                    );
                }
                Err(_) => write_json(
                    out,
                    200,
                    &json!({ "path": resolved.to_string_lossy(), "exists": false }),
                ),
            }
            true
        }
        "list" => {
            let path = query_param(&req.query, "path").unwrap_or_else(|| ".".into());
            let resolved = match resolve_workspace_path(shared, &path) {
                Ok(p) => p,
                Err(e) => {
                    write_json(out, 403, &dev_error(403, &e));
                    return true;
                }
            };
            let mut entries: Vec<(String, bool)> = Vec::new();
            match std::fs::read_dir(&resolved) {
                Ok(rd) => {
                    for entry in rd.flatten() {
                        let name = entry.file_name().to_string_lossy().to_string();
                        if name == ".git" || name == "node_modules" || name == "target" {
                            continue;
                        }
                        let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
                        entries.push((name, is_dir));
                    }
                }
                Err(e) => {
                    write_json(out, 404, &dev_error(404, &e.to_string()));
                    return true;
                }
            }
            entries.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
            let list: Vec<Value> = entries
                .into_iter()
                .map(|(name, is_dir)| {
                    let full = resolved.join(&name);
                    json!({ "name": name, "path": full.to_string_lossy(), "isDirectory": is_dir })
                })
                .collect();
            write_json(
                out,
                200,
                &json!({ "entries": list, "path": resolved.to_string_lossy() }),
            );
            true
        }
        "mkdir" => {
            let Some(body) = parse_body() else {
                write_json(out, 400, &dev_error(400, "invalid JSON body"));
                return true;
            };
            let path = body.get("path").and_then(Value::as_str).unwrap_or("");
            let resolved = match resolve_workspace_path(shared, path) {
                Ok(p) => p,
                Err(e) => {
                    write_json(out, 403, &dev_error(403, &e));
                    return true;
                }
            };
            match std::fs::create_dir_all(&resolved) {
                Ok(()) => write_json(
                    out,
                    200,
                    &json!({ "ok": true, "path": resolved.to_string_lossy() }),
                ),
                Err(e) => write_json(out, 500, &dev_error(500, &e.to_string())),
            }
            true
        }
        "rename" => {
            let Some(body) = parse_body() else {
                write_json(out, 400, &dev_error(400, "invalid JSON body"));
                return true;
            };
            let path = body.get("path").and_then(Value::as_str).unwrap_or("");
            let name = body.get("name").and_then(Value::as_str).unwrap_or("");
            if name.is_empty()
                || name.contains('/')
                || name.contains('\\')
                || name == "."
                || name == ".."
            {
                write_json(out, 400, &dev_error(400, "invalid name"));
                return true;
            }
            let resolved = match resolve_workspace_path(shared, path) {
                Ok(p) => p,
                Err(e) => {
                    write_json(out, 403, &dev_error(403, &e));
                    return true;
                }
            };
            let target = resolved.parent().unwrap_or(&shared.workspace).join(name);
            match std::fs::rename(&resolved, &target) {
                Ok(()) => write_json(
                    out,
                    200,
                    &json!({ "ok": true, "path": target.to_string_lossy() }),
                ),
                Err(e) => write_json(out, 500, &dev_error(500, &e.to_string())),
            }
            true
        }
        _ => false,
    }
}

fn handle_local_api(out: &mut TcpStream, req: &HttpRequest, shared: &Shared0) -> bool {
    let path = req.path.as_str();
    if req.method == "GET" && path == "/api/status" {
        write_json(out, 200, &gateway_status_value(shared));
        return true;
    }
    if req.method == "GET" && path == "/api/health" {
        write_json(out, 200, &json!({ "ok": true, "status": "ok" }));
        return true;
    }
    if req.method == "GET" && path == "/api/desktop-plugins/root" {
        let root = shared.workspace.join(".vikram").join("desktop-plugins");
        write_json(out, 200, &json!({ "root": root.to_string_lossy() }));
        return true;
    }
    if req.method == "GET" && path == "/api/profiles" {
        let (model, provider) = model_provider(shared);
        let cwd = workspace_cwd(shared);
        write_json(
            out,
            200,
            &json!({
                "profiles": [{
                    "name": "default",
                    "path": cwd,
                    "is_default": true,
                    "model": model,
                    "provider": provider,
                    "has_env": false,
                    "skill_count": 0,
                }],
                "bot_mode_protocol": false,
                "install_id": "vikram",
            }),
        );
        return true;
    }
    if req.method == "GET" && (path == "/api/profiles/active" || path == "/api/profiles/current") {
        write_json(
            out,
            200,
            &json!({ "current": "default", "profile": "default" }),
        );
        return true;
    }
    if req.method == "GET" && path == "/api/profiles/sessions/sidebar" {
        let limit = query_param(&req.query, "recents_limit")
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(50);
        let rows = gateway_session_list(shared).unwrap_or_default();
        let recents: Vec<Value> = rows.into_iter().take(limit).collect();
        write_json(
            out,
            200,
            &json!({
                "recents": { "sessions": recents, "profiles_truncated": {}, "profiles_usage": {} },
                "cron": { "sessions": [] },
                "messaging": { "sessions": [] },
            }),
        );
        return true;
    }
    if req.method == "GET" && (path == "/api/profiles/sessions" || path == "/api/sessions") {
        let limit = query_param(&req.query, "limit")
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(40);
        let offset = query_param(&req.query, "offset")
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(0);
        let rows = gateway_session_list(shared).unwrap_or_default();
        let total = rows.len();
        let page: Vec<Value> = rows.into_iter().skip(offset).take(limit).collect();
        write_json(
            out,
            200,
            &json!({ "sessions": page, "total": total, "offset": offset, "limit": limit, "has_more": false }),
        );
        return true;
    }
    if req.method == "GET" && path == "/api/sessions/search" {
        let q = query_param(&req.query, "q")
            .unwrap_or_default()
            .to_lowercase();
        let rows: Vec<Value> = gateway_session_list(shared)
            .unwrap_or_default()
            .into_iter()
            .filter(|r| {
                let title = r
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_lowercase();
                title.contains(&q)
            })
            .collect();
        write_json(out, 200, &json!({ "sessions": rows, "total": rows.len() }));
        return true;
    }
    if req.method == "GET" && path == "/api/config" {
        let cfg = gateway_request(shared, "GET", "/v2/config", None).unwrap_or(json!({}));
        let (model, provider) = model_provider(shared);
        let mut out_cfg = cfg;
        if !out_cfg.is_object() {
            out_cfg = json!({});
        }
        out_cfg["model"] = json!(model);
        out_cfg["provider"] = json!(provider);
        out_cfg["display"] =
            json!({ "timestamps": true, "tool_progress": true, "show_reasoning": true });
        out_cfg["agent"] = json!({ "reasoning_effort": "medium" });
        let voice = gateway_request(shared, "GET", "/v2/voice/status", None).unwrap_or(json!({}));
        out_cfg["stt"] = json!({
            "enabled": voice.get("stt_enabled").and_then(Value::as_bool).unwrap_or(false),
            "ready": voice.get("ready").and_then(Value::as_bool).unwrap_or(false),
            "provider": "local",
        });
        out_cfg["voice"] = json!({
            "enabled": voice.get("enabled").and_then(Value::as_bool).unwrap_or(false),
            "ready": voice.get("ready").and_then(Value::as_bool).unwrap_or(false),
            "tts_enabled": voice.get("tts_enabled").and_then(Value::as_bool).unwrap_or(false),
            "wake_enabled": voice.get("wake_enabled").and_then(Value::as_bool).unwrap_or(false),
            "wake_word": voice.get("wake_word").cloned().unwrap_or(Value::Null),
            "barge_in": voice.get("barge_in").and_then(Value::as_bool).unwrap_or(false),
            "tts_provider": voice.get("tts_provider").cloned().unwrap_or(Value::Null),
            "tts_voice": voice.get("tts_voice").cloned().unwrap_or(Value::Null),
        });
        out_cfg["terminal"] = json!({});
        out_cfg["desktop"] = json!({});
        write_json(out, 200, &out_cfg);
        return true;
    }
    if req.method == "GET" && (path == "/api/config/defaults" || path == "/api/config/schema") {
        write_json(out, 200, &json!({}));
        return true;
    }
    if req.method == "GET" && path == "/api/config/issues" {
        write_json(out, 200, &json!({ "issues": [] }));
        return true;
    }
    if req.method == "GET" && path == "/api/model/info" {
        let (model, provider) = model_provider(shared);
        write_json(
            out,
            200,
            &json!({
                "model": model,
                "provider": provider,
                "context_length": null,
                "max_output_tokens": null,
                "supports_tools": true,
                "supports_reasoning": false,
            }),
        );
        return true;
    }
    if req.method == "GET" && path == "/api/model/options" {
        let (model, provider) = model_provider(shared);
        let models = gateway_request(shared, "GET", "/v2/models", None)
            .ok()
            .and_then(|v| v.get("models").and_then(Value::as_array).cloned())
            .unwrap_or_default();
        let mut ids: Vec<String> = models
            .iter()
            .filter_map(|m| {
                m.as_str()
                    .map(str::to_owned)
                    .or_else(|| m.get("id").and_then(Value::as_str).map(str::to_owned))
            })
            .collect();
        if ids.is_empty() {
            ids.push(model.clone());
        }
        write_json(
            out,
            200,
            &json!({
                "providers": [{ "slug": provider, "name": provider, "models": ids, "is_current": true, "authenticated": true }],
                "model": model,
                "provider": provider,
            }),
        );
        return true;
    }
    if req.method == "GET" && path == "/api/models" {
        let (model, provider) = model_provider(shared);
        let models = gateway_request(shared, "GET", "/v2/models", None)
            .ok()
            .and_then(|v| v.get("models").and_then(Value::as_array).cloned())
            .unwrap_or_default();
        write_json(
            out,
            200,
            &json!({ "models": models, "model": model, "provider": provider }),
        );
        return true;
    }
    if req.method == "GET" && path == "/api/ui-preferences" {
        let prefs_path = shared
            .workspace
            .join(".vikram")
            .join("desktop-ui-preferences.json");
        let snapshot = std::fs::read(&prefs_path)
            .ok()
            .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
            .unwrap_or_else(|| json!({ "exists": false, "revision": 0, "values": {} }));
        write_json(out, 200, &snapshot);
        return true;
    }
    if (req.method == "PATCH" || req.method == "POST") && path == "/api/ui-preferences" {
        let prefs_path = shared
            .workspace
            .join(".vikram")
            .join("desktop-ui-preferences.json");
        let mut current = std::fs::read(&prefs_path)
            .ok()
            .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
            .unwrap_or_else(|| json!({ "exists": true, "revision": 0, "values": {} }));
        let body: Value = serde_json::from_slice(&req.body).unwrap_or(Value::Null);
        if let Some(values) = body.get("values").and_then(Value::as_object) {
            if !current["values"].is_object() {
                current["values"] = json!({});
            }
            for (k, v) in values {
                current["values"][k] = v.clone();
            }
        }
        let rev = current.get("revision").and_then(Value::as_u64).unwrap_or(0) + 1;
        current["revision"] = json!(rev);
        current["exists"] = json!(true);
        if let Some(parent) = prefs_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::write(&prefs_path, current.to_string());
        write_json(out, 200, &current);
        return true;
    }
    if req.method == "GET" && path == "/api/audio/voice-live/status" {
        let voice = gateway_request(shared, "GET", "/v2/voice/status", None).unwrap_or(json!({}));
        let ready = voice.get("ready").and_then(Value::as_bool).unwrap_or(false);
        write_json(
            out,
            200,
            &json!({
                "ok": true,
                "mode": "chained",
                "selected": "chained",
                "available": ready,
                "model": voice.get("tts_voice").and_then(Value::as_str).unwrap_or(""),
                "reason": if ready { Value::Null } else { json!("voice runtime not ready") },
                "source": "local",
                "voice": voice.get("tts_voice").cloned().unwrap_or(Value::Null),
                "engines": {},
                "greeting": false,
            }),
        );
        return true;
    }
    if req.method == "POST" && path == "/api/audio/voice-live/session" {
        write_json(
            out,
            200,
            &json!({
                "ok": false,
                "detail": "voice-live WebRTC sessions are not available on this local-first gateway; use the chained local voice path",
            }),
        );
        return true;
    }
    if req.method == "POST" && path == "/api/audio/voice-live/release" {
        write_json(out, 200, &json!({ "ok": true }));
        return true;
    }
    if req.method == "GET" && path == "/api/audio/voice-config" {
        let voice = gateway_request(shared, "GET", "/v2/voice/status", None).unwrap_or(json!({}));
        let ready = voice.get("ready").and_then(Value::as_bool).unwrap_or(false);
        write_json(
            out,
            200,
            &json!({
                "ok": true,
                "stt": { "mode": "relay", "reason": "speech recognition runs on the gateway host" },
                "tts": {
                    "mode": "relay",
                    "available": ready,
                    "reason": if ready { Value::Null } else { json!("voice runtime not ready") },
                },
            }),
        );
        return true;
    }
    if req.method == "GET" && path == "/api/actions/hermes-update/status" {
        write_json(
            out,
            200,
            &json!({
                "exit_code": null,
                "lines": [],
                "name": "hermes-update",
                "pid": null,
                "running": false,
            }),
        );
        return true;
    }
    if req.method == "GET" && path == "/api/hermes/update/check" {
        write_json(
            out,
            200,
            &json!({
                "install_method": "source",
                "current_version": env!("CARGO_PKG_VERSION"),
                "behind": null,
                "update_available": false,
                "can_apply": false,
                "update_command": null,
                "message": "Updates are managed by Vikram.",
            }),
        );
        return true;
    }
    if req.method == "GET" && path == "/api/desktop-plugins/list" {
        let root = shared.workspace.join(".vikram").join("desktop-plugins");
        let mut entries: Vec<Value> = Vec::new();
        if let Ok(rd) = std::fs::read_dir(&root) {
            for entry in rd.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                let full = entry.path();
                let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
                entries.push(
                    json!({ "name": name, "path": full.to_string_lossy(), "isDirectory": is_dir }),
                );
            }
        }
        entries.sort_by(|a, b| {
            let a_name = a.get("name").and_then(Value::as_str).unwrap_or("");
            let b_name = b.get("name").and_then(Value::as_str).unwrap_or("");
            a_name.cmp(b_name)
        });
        write_json(
            out,
            200,
            &json!({ "entries": entries, "path": root.to_string_lossy() }),
        );
        return true;
    }
    if req.method == "GET" && path == "/api/git/status" {
        write_json(out, 200, &Value::Null);
        return true;
    }
    if req.method == "GET" && path == "/api/cron/jobs" {
        write_json(out, 200, &json!([]));
        return true;
    }
    if req.method == "GET" && path == "/api/cron/delivery-targets" {
        write_json(out, 200, &json!({ "targets": [] }));
        return true;
    }
    if req.method == "GET" && path == "/api/tools/toolsets" {
        write_json(out, 200, &json!([]));
        return true;
    }
    if req.method == "GET" && path == "/api/tools/terminal/backends" {
        write_json(
            out,
            200,
            &json!({
                "active": "local",
                "backends": [{
                    "name": "local",
                    "label": "Vikram shell",
                    "description": "Vikram built-in shell tool",
                    "active": true,
                    "status": "ready",
                    "detail": "",
                }],
            }),
        );
        return true;
    }
    if req.method == "GET" && path == "/api/messaging/platforms" {
        write_json(out, 200, &json!({ "platforms": [], "available": [] }));
        return true;
    }
    if req.method == "GET" && path == "/api/profiles/projects/tree" {
        let preview_limit = query_param(&req.query, "preview_limit")
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(3);
        write_json(out, 200, &projects_tree_value(shared, preview_limit));
        return true;
    }
    if req.method == "GET" && path == "/api/chat/workspaces" {
        let cwd = shared
            .workspace
            .canonicalize()
            .unwrap_or_else(|_| shared.workspace.clone())
            .to_string_lossy()
            .to_string();
        write_json(
            out,
            200,
            &json!({
                "home": cwd,
                "repos": [],
                "scan_enabled": false,
            }),
        );
        return true;
    }
    if req.method == "GET" && path.starts_with("/api/profiles/") && path.ends_with("/soul") {
        write_json(out, 200, &json!({ "content": "", "exists": false }));
        return true;
    }
    if req.method == "GET" && path == "/api/audio/elevenlabs/voices" {
        write_json(out, 200, &json!({ "available": false, "voices": [] }));
        return true;
    }
    if req.method == "GET" && path == "/api/pairing" {
        write_json(out, 200, &json!({ "approved": [], "pending": [] }));
        return true;
    }
    if req.method == "GET" && path == "/api/cron/blueprints" {
        write_json(out, 200, &json!({ "blueprints": [] }));
        return true;
    }
    if req.method == "GET" && path == "/api/analytics/usage" {
        let days = query_param(&req.query, "days")
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(30);
        write_json(
            out,
            200,
            &json!({
                "by_model": [],
                "daily": [],
                "period_days": days,
                "skills": {
                    "summary": {
                        "distinct_skills_used": 0,
                        "total_skill_actions": 0,
                        "total_skill_edits": 0,
                        "total_skill_loads": 0,
                    },
                    "top_skills": [],
                },
                "tools": [],
                "totals": {
                    "total_actual_cost": 0.0,
                    "total_api_calls": null,
                    "total_cache_read": null,
                    "total_estimated_cost": 0.0,
                    "total_input": null,
                    "total_output": null,
                    "total_reasoning": null,
                    "total_sessions": gateway_session_list(shared).map(|r| r.len()).unwrap_or(0),
                },
            }),
        );
        return true;
    }
    if req.method == "GET" && path == "/api/webhooks" {
        write_json(
            out,
            200,
            &json!({
                "base_url": "",
                "enabled": false,
                "subscriptions": [],
            }),
        );
        return true;
    }
    if req.method == "GET" && path == "/api/learning/graph" {
        write_json(
            out,
            200,
            &json!({
                "nodes": [],
                "edges": [],
                "clusters": [],
                "memory": [],
                "stats": {},
            }),
        );
        return true;
    }
    if let Some(rest) = path.strip_prefix("/api/sessions/") {
        if handle_session_read_api(out, req, shared, rest) {
            return true;
        }
    }
    if path.starts_with("/api/fs/") {
        let op = path.trim_start_matches("/api/fs/");
        return handle_fs_api(out, req, shared, op);
    }
    if path == "/api/files/mkdir" {
        return handle_fs_api(out, req, shared, "mkdir");
    }
    false
}

fn proxy_api(out: &mut TcpStream, req: &HttpRequest, shared: &Shared0) {
    if req.method == "OPTIONS" {
        write_http_response(out, 200, "text/plain", b"", &cors_headers());
        return;
    }
    if handle_local_api(out, req, shared) {
        return;
    }
    // /api/<x> -> /v2/<x>; keep the query string.
    let rest = req.path.strip_prefix("/api").unwrap_or("");
    let rest = rest.strip_prefix('/').unwrap_or(rest);
    let mapped = if rest.is_empty() {
        "/v2/status".to_string()
    } else {
        format!("/v2/{rest}")
    };
    let url = format!(
        "{}{}{}",
        shared.gateway_base,
        mapped,
        if req.query.is_empty() {
            String::new()
        } else {
            format!("?{}", req.query)
        }
    );

    let client = match reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(120))
        .build()
    {
        Ok(c) => c,
        Err(e) => {
            write_http_response(
                out,
                500,
                "text/plain",
                e.to_string().as_bytes(),
                &cors_headers(),
            );
            return;
        }
    };
    let mut r = match req.method.as_str() {
        "GET" => client.get(&url),
        "DELETE" => client.delete(&url),
        "PUT" => client.put(&url),
        "PATCH" => client.patch(&url),
        _ => client.post(&url),
    };
    r = r.bearer_auth(&shared.gateway_token);
    let content_type = header(req, "content-type").unwrap_or("").to_string();
    if !req.body.is_empty() {
        if content_type.contains("application/json") || content_type.is_empty() {
            if let Ok(v) = serde_json::from_slice::<Value>(&req.body) {
                r = r.json(&v);
            } else {
                r = r.body(req.body.clone());
            }
        } else {
            r = r.body(req.body.clone());
            r = r.header("content-type", content_type);
        }
    }
    match r.send() {
        Ok(resp) => {
            let status = resp.status().as_u16();
            let ctype = resp
                .headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("application/octet-stream")
                .to_string();
            let bytes = resp.bytes().unwrap_or_default();
            write_http_response(out, status, &ctype, &bytes, &cors_headers());
        }
        Err(e) => {
            write_http_response(
                out,
                502,
                "text/plain",
                e.to_string().as_bytes(),
                &cors_headers(),
            );
        }
    }
}

fn handle_ws_upgrade(
    mut stream: TcpStream,
    req: &HttpRequest,
    shared: Arc<Shared0>,
) -> Result<(), String> {
    // Same-origin session cookie, an exact ws token, or a minted one-use
    // ticket are the only accepted credentials.
    if !ws_request_authorized(req, &shared) {
        let mut out = stream.try_clone().map_err(|e| e.to_string())?;
        write_http_response(&mut out, 403, "text/plain", b"forbidden", &[]);
        return Ok(());
    }
    let proto = header(req, "sec-websocket-protocol").unwrap_or("");
    let offered: Vec<&str> = proto
        .split(',')
        .map(|p| p.trim())
        .filter(|p| !p.is_empty())
        .collect();
    let key = header(req, "sec-websocket-key").ok_or("missing Sec-WebSocket-Key")?;
    if header(req, "sec-websocket-version") != Some("13") {
        return Err("bad websocket version".into());
    }
    let accept = tungstenite::handshake::derive_accept_key(key.as_bytes());
    // A browser fails the handshake when the client offered subprotocols and
    // the server selects none: echo the canonical protocol when offered.
    let selected = offered
        .iter()
        .find(|p| **p == "hermes-gateway-v1")
        .or_else(|| offered.first())
        .copied();
    let mut handshake = format!(
        "HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Accept: {accept}\r\n"
    );
    if let Some(p) = selected {
        handshake.push_str(&format!("Sec-WebSocket-Protocol: {p}\r\n"));
    }
    handshake.push_str("\r\n");
    write!(stream, "{handshake}")
        .and_then(|()| stream.flush())
        .map_err(|e| e.to_string())?;
    // Never log the query string: it carries the long-lived WS token or a ticket.
    eprintln!("[hermes-ws] upgrade ok {}", req.path);
    match req.path.as_str() {
        "/api/audio/speak-stream" => ws_audio_speak(stream),
        "/api/audio/transcribe-stream" => ws_audio_transcribe(stream),
        _ => ws_session(stream, shared),
    }
}

fn ws_session(stream: TcpStream, shared: Arc<Shared0>) -> Result<(), String> {
    let mut ws = tungstenite::WebSocket::from_raw_socket(
        stream,
        tungstenite::protocol::Role::Server,
        Some(tungstenite::protocol::WebSocketConfig::default()),
    );
    let _ = ws
        .get_mut()
        .set_read_timeout(Some(Duration::from_millis(100)));

    let (event_tx, event_rx) = std::sync::mpsc::channel::<String>();
    let event_tx = Arc::new(event_tx);
    if let Ok(mut guard) = shared.clients.lock() {
        guard.push(Arc::clone(&event_tx));
    }

    eprintln!("[hermes-ws] session start");
    let ready = json!({
        "jsonrpc": "2.0",
        "method": "event",
        "params": {
            "type": "gateway.ready",
            "payload": {
                "skin": {},
                "change_events": true,
                "replay_epoch": shared.replay_epoch,
                "heartbeat": true,
                "session_authority": true,
                "reply_surface": true,
                "resumed_handshake": false,
            }
        }
    });
    send_text(&mut ws, &ready.to_string())?;

    let mut pending: VecDeque<String> = VecDeque::new();
    loop {
        if shared.shutdown.load(Ordering::Relaxed) {
            break;
        }
        while let Ok(frame) = event_rx.try_recv() {
            send_text(&mut ws, &frame)?;
        }
        while let Some(frame) = pending.pop_front() {
            send_text(&mut ws, &frame)?;
        }

        match ws.read() {
            Ok(tungstenite::Message::Text(text)) => {
                if let Some(reply) = handle_rpc(&shared, text.as_str()) {
                    pending.push_back(reply);
                }
            }
            Ok(tungstenite::Message::Ping(payload)) => {
                let _ = ws.send(tungstenite::Message::Pong(payload));
            }
            Ok(tungstenite::Message::Close(_)) | Err(tungstenite::Error::ConnectionClosed) => break,
            Err(tungstenite::Error::Io(ref e))
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) => {}
            Err(_) => break,
            _ => {}
        }
    }

    if let Ok(mut guard) = shared.clients.lock() {
        guard.retain(|tx| !Arc::ptr_eq(tx, &event_tx));
    }
    eprintln!("[hermes-ws] session end");
    Ok(())
}

fn ws_audio_speak(stream: TcpStream) -> Result<(), String> {
    let mut ws = tungstenite::WebSocket::from_raw_socket(
        stream,
        tungstenite::protocol::Role::Server,
        Some(tungstenite::protocol::WebSocketConfig::default()),
    );
    let _ = ws
        .get_mut()
        .set_read_timeout(Some(Duration::from_millis(80)));
    let config = vikram_voice::VoiceConfig::load().map_err(|e| format!("voice config: {e}"))?;
    let synth = vikram_voice::HelperSynth::new(&config);
    let mut pending = String::new();
    let mut stream_rate: Option<u32> = None;
    let mut started = false;

    loop {
        match ws.read() {
            Ok(tungstenite::Message::Text(text)) => {
                let Ok(frame) = serde_json::from_str::<Value>(text.as_str()) else {
                    continue;
                };
                if let Some(delta) = frame.get("text").and_then(Value::as_str) {
                    pending.push_str(delta);
                    for sentence in take_complete_sentences(&mut pending) {
                        if let Err(err) = audio_speak_sentence(
                            &mut ws,
                            &synth,
                            &sentence,
                            &mut stream_rate,
                            &mut started,
                        ) {
                            let fallback = json!({"type": "fallback", "error": err}).to_string();
                            let _ = send_text(&mut ws, &fallback);
                            return Ok(());
                        }
                    }
                }
                if frame.get("done").and_then(Value::as_bool) == Some(true) {
                    let rest = pending.trim().to_owned();
                    pending.clear();
                    if !rest.is_empty()
                        && let Err(err) = audio_speak_sentence(
                            &mut ws,
                            &synth,
                            &rest,
                            &mut stream_rate,
                            &mut started,
                        )
                    {
                        let fallback = json!({"type": "fallback", "error": err}).to_string();
                        let _ = send_text(&mut ws, &fallback);
                        return Ok(());
                    }
                    send_text(&mut ws, &json!({"type": "end"}).to_string())?;
                    return Ok(());
                }
            }
            Ok(tungstenite::Message::Ping(payload)) => {
                let _ = ws.send(tungstenite::Message::Pong(payload));
            }
            Ok(tungstenite::Message::Close(_)) | Err(tungstenite::Error::ConnectionClosed) => {
                return Ok(());
            }
            Err(tungstenite::Error::Io(ref e))
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) => {}
            Err(_) => return Ok(()),
            _ => {}
        }
    }
}

fn take_complete_sentences(pending: &mut String) -> Vec<String> {
    let mut out = Vec::new();
    loop {
        let Some(end) = pending.find(['.', '!', '?', '\n']) else {
            break;
        };
        let cut = end
            + pending[end..]
                .chars()
                .next()
                .map(char::len_utf8)
                .unwrap_or(1);
        if cut < pending.len()
            && pending.as_bytes().get(end) == Some(&b'.')
            && pending.as_bytes().get(cut) == Some(&b'.')
        {
            break;
        }
        let sentence = pending[..cut].trim().to_owned();
        pending.drain(..cut);
        if !sentence.is_empty() {
            out.push(sentence);
        }
    }
    out
}

fn audio_speak_sentence(
    ws: &mut tungstenite::WebSocket<TcpStream>,
    synth: &vikram_voice::HelperSynth,
    sentence: &str,
    stream_rate: &mut Option<u32>,
    started: &mut bool,
) -> Result<(), String> {
    use vikram_voice::Synthesizer;
    let wav = synth
        .synthesize(sentence)
        .map_err(|e| format!("speech synthesis failed: {e}"))?;
    let (mut pcm, rate) = decode_wav_mono(&wav)?;
    let target = *stream_rate.get_or_insert(rate.max(1));
    if rate != target {
        pcm = resample_i16(&pcm, rate, target);
    }
    if pcm.is_empty() {
        return Ok(());
    }
    if !*started {
        send_text(
            ws,
            &json!({"type": "start", "sample_rate": target, "channels": 1}).to_string(),
        )?;
        *started = true;
    }
    for chunk in pcm.chunks(8192) {
        let mut bytes = Vec::with_capacity(chunk.len() * 2);
        for sample in chunk {
            bytes.extend_from_slice(&sample.to_le_bytes());
        }
        ws.send(tungstenite::Message::Binary(bytes.into()))
            .map_err(|e| e.to_string())?;
    }
    ws.flush().map_err(|e| e.to_string())
}

fn decode_wav_mono(wav: &[u8]) -> Result<(Vec<i16>, u32), String> {
    let reader =
        hound::WavReader::new(std::io::Cursor::new(wav)).map_err(|e| format!("wav decode: {e}"))?;
    let spec = reader.spec();
    let samples: Vec<i16> = match spec.sample_format {
        hound::SampleFormat::Int => reader
            .into_samples::<i16>()
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|e| format!("wav samples: {e}"))?,
        hound::SampleFormat::Float => reader
            .into_samples::<f32>()
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|e| format!("wav samples: {e}"))?
            .into_iter()
            .map(|s| (s.clamp(-1.0, 1.0) * i16::MAX as f32) as i16)
            .collect(),
    };
    let channels = spec.channels.max(1) as usize;
    let mono = if channels <= 1 {
        samples
    } else {
        samples
            .chunks(channels)
            .map(|frame| {
                (frame.iter().map(|s| i32::from(*s)).sum::<i32>() / channels as i32) as i16
            })
            .collect()
    };
    Ok((mono, spec.sample_rate.max(1)))
}

fn resample_i16(mono: &[i16], from: u32, to: u32) -> Vec<i16> {
    if mono.is_empty() || from == to || from == 0 || to == 0 {
        return mono.to_vec();
    }
    let target_len = ((mono.len() as u64 * u64::from(to)) / u64::from(from)) as usize;
    let mut out = Vec::with_capacity(target_len.max(1));
    for i in 0..target_len {
        let src = ((i as u64 * u64::from(from)) / u64::from(to)) as usize;
        if let Some(sample) = mono.get(src.min(mono.len() - 1)) {
            out.push(*sample);
        }
    }
    out
}

fn ws_audio_transcribe(stream: TcpStream) -> Result<(), String> {
    let mut ws = tungstenite::WebSocket::from_raw_socket(
        stream,
        tungstenite::protocol::Role::Server,
        Some(tungstenite::protocol::WebSocketConfig::default()),
    );
    let _ = ws
        .get_mut()
        .set_read_timeout(Some(Duration::from_millis(80)));
    let config = vikram_voice::VoiceConfig::load().map_err(|e| format!("voice config: {e}"))?;
    let target_rate = config.sample_rate.max(1) as u32;
    let mut recognizer = vikram_voice::VoiceRecognizer::new(&config);
    let mut sample_rate: u32 = 0;
    let mut carry: Option<u8> = None;
    let mut pcm: Vec<i16> = Vec::new();
    let mut last_partial_len = 0usize;
    let mut last_partial_at = std::time::Instant::now();
    let mut last_partial_text = String::new();

    loop {
        match ws.read() {
            Ok(tungstenite::Message::Text(text)) => {
                let Ok(frame) = serde_json::from_str::<Value>(text.as_str()) else {
                    continue;
                };
                if let Some(rate) = frame.get("sample_rate").and_then(Value::as_u64) {
                    sample_rate = rate as u32;
                }
                if frame.get("eos").and_then(Value::as_bool) == Some(true) {
                    let outcome = transcribe_pcm(&mut recognizer, &pcm, sample_rate, target_rate);
                    let reply = match outcome {
                        Ok(text) => json!({"type": "final", "transcript": text}),
                        Err(message) => json!({"type": "error", "message": message}),
                    };
                    let _ = send_text(&mut ws, &reply.to_string());
                    let _ = ws.close(None);
                    return Ok(());
                }
            }
            Ok(tungstenite::Message::Binary(data)) => {
                let mut bytes = data.to_vec();
                if let Some(first) = carry.take() {
                    let mut joined = Vec::with_capacity(bytes.len() + 1);
                    joined.push(first);
                    joined.extend_from_slice(&bytes);
                    bytes = joined;
                }
                let usable = bytes.len() - (bytes.len() % 2);
                if usable < bytes.len() {
                    carry = Some(bytes[usable]);
                }
                for pair in bytes[..usable].chunks_exact(2) {
                    pcm.push(i16::from_le_bytes([pair[0], pair[1]]));
                }
            }
            Ok(tungstenite::Message::Ping(payload)) => {
                let _ = ws.send(tungstenite::Message::Pong(payload));
            }
            Ok(tungstenite::Message::Close(_)) | Err(tungstenite::Error::ConnectionClosed) => {
                return Ok(());
            }
            Err(tungstenite::Error::Io(ref e))
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) => {}
            Err(_) => return Ok(()),
            _ => {}
        }

        // Best-effort partial transcript for live dictation: decode ~every 500 ms
        // of new audio once at least 700 ms has elapsed. Failures are ignored;
        // the authoritative final transcript is still produced at `eos`.
        let step = sample_rate.max(1) as usize / 2;
        if sample_rate >= 8_000
            && pcm.len() >= last_partial_len.saturating_add(step)
            && last_partial_at.elapsed() >= Duration::from_millis(700)
        {
            last_partial_len = pcm.len();
            last_partial_at = std::time::Instant::now();
            if let Ok(text) = partial_pcm(&mut recognizer, &pcm, sample_rate, target_rate) {
                let text = text.trim().to_owned();
                if !text.is_empty() && text != last_partial_text {
                    last_partial_text = text.clone();
                    let _ = send_text(
                        &mut ws,
                        &json!({"type": "partial", "text": text}).to_string(),
                    );
                }
            }
        }
    }
}

fn audio_to_target(pcm: &[i16], sample_rate: u32, target_rate: u32) -> Vec<i16> {
    if sample_rate == 0 {
        return Vec::new();
    }
    let mut audio = if sample_rate == target_rate {
        pcm.to_vec()
    } else {
        resample_i16(pcm, sample_rate, target_rate)
    };
    if !audio.is_empty() {
        vikram_voice::condition_for_stt(&mut audio, target_rate as u16, true);
    }
    audio
}

fn partial_pcm(
    recognizer: &mut vikram_voice::VoiceRecognizer,
    pcm: &[i16],
    sample_rate: u32,
    target_rate: u32,
) -> Result<String, String> {
    use vikram_voice::Captioner;
    let audio = audio_to_target(pcm, sample_rate, target_rate);
    if audio.is_empty() {
        return Ok(String::new());
    }
    recognizer
        .transcribe_partial(&audio)
        .map_err(|e| format!("partial transcription failed: {e}"))
}

fn transcribe_pcm(
    recognizer: &mut vikram_voice::VoiceRecognizer,
    pcm: &[i16],
    sample_rate: u32,
    target_rate: u32,
) -> Result<String, String> {
    use vikram_voice::Recognizer;
    let audio = audio_to_target(pcm, sample_rate, target_rate);
    if audio.is_empty() {
        return Ok(String::new());
    }
    let cancel = vikram_voice::CancelToken::new();
    let text = recognizer
        .transcribe_local(&audio, &cancel)
        .map_err(|e| format!("speech recognition failed: {e}"))?;
    Ok(text.unwrap_or_default())
}

fn send_text(ws: &mut tungstenite::WebSocket<TcpStream>, text: &str) -> Result<(), String> {
    ws.send(tungstenite::Message::Text(text.to_string().into()))
        .and_then(|()| ws.flush())
        .map_err(|e| e.to_string())
}

fn rpc_result(id: &Value, result: Value) -> String {
    json!({ "jsonrpc": "2.0", "id": id, "result": result }).to_string()
}

fn rpc_error(id: &Value, code: i64, message: &str) -> String {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } }).to_string()
}

fn rpc_capabilities() -> Value {
    json!({
        "server_requests": ["approval", "clarify"],
        "declines_not_shown": false,
        "canonical_clarify_batch": false,
        "client_activity": false,
        "client_activity_connection": false,
        "project_sessions_paging": false,
        "device_bridge": false,
    })
}

fn model_provider(shared: &Shared0) -> (String, String) {
    let cfg = gateway_request(shared, "GET", "/v2/config", None).unwrap_or(Value::Null);
    let model = cfg
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("default")
        .to_string();
    let provider = cfg
        .get("provider")
        .and_then(Value::as_str)
        .unwrap_or("vikram")
        .to_string();
    (model, provider)
}

fn workspace_cwd(shared: &Shared0) -> String {
    gateway_request(shared, "GET", "/v2/status", None)
        .ok()
        .and_then(|s| {
            s.get("workspace")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .unwrap_or_else(|| ".".to_string())
}

fn session_revision(shared: &Shared0, sid: &str) -> u64 {
    shared
        .revisions
        .lock()
        .ok()
        .and_then(|m| m.get(sid).copied())
        .unwrap_or(1)
}

fn bump_revision(shared: &Shared0, sid: &str) -> u64 {
    if let Ok(mut m) = shared.revisions.lock() {
        let e = m.entry(sid.to_string()).or_insert(1);
        *e += 1;
        return *e;
    }
    1
}

fn title_for(shared: &Shared0, sid: &str) -> String {
    shared
        .titles
        .lock()
        .ok()
        .and_then(|m| m.get(sid).cloned())
        .unwrap_or_else(|| "New chat".to_string())
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn complete_path_items(shared: &Shared0, word: &str, cwd: Option<&str>) -> Vec<Value> {
    let raw = word.strip_prefix('@').unwrap_or(word);
    let (kind_filter, query) = match raw.split_once(':') {
        Some((kind, rest)) if matches!(kind, "file" | "folder") => (Some(kind), rest),
        Some((_, rest)) => (None, rest),
        None => (None, raw),
    };
    let query = query.trim_start_matches('"');
    let (dir_part, leaf) = match query.rfind('/') {
        Some(idx) => (&query[..=idx], &query[idx + 1..]),
        None => ("", query),
    };
    let base_raw = match cwd.map(str::trim).filter(|value| !value.is_empty()) {
        Some(cwd_value) => {
            let joined = PathBuf::from(cwd_value).join(dir_part);
            joined.to_string_lossy().to_string()
        }
        None => dir_part.to_string(),
    };
    let base = match resolve_workspace_path(shared, &base_raw) {
        Ok(path) if path.is_dir() => path,
        _ => return Vec::new(),
    };
    let root = shared
        .workspace
        .canonicalize()
        .unwrap_or_else(|_| shared.workspace.clone());
    let mut rows: Vec<Value> = Vec::new();
    let Ok(read_dir) = std::fs::read_dir(&base) else {
        return rows;
    };
    for entry in read_dir.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with('.') || name == "node_modules" || name == "target" {
            continue;
        }
        if !leaf.is_empty() && !name.to_lowercase().starts_with(&leaf.to_lowercase()) {
            continue;
        }
        let path = entry.path();
        let is_dir = path.is_dir();
        let kind = if is_dir { "folder" } else { "file" };
        if let Some(filter) = kind_filter {
            if kind != filter {
                continue;
            }
        }
        let rel = path
            .strip_prefix(&root)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/");
        let value = if is_dir { format!("{rel}/") } else { rel };
        let text = format!("@{kind}:{value}");
        rows.push(json!({
            "text": text,
            "display": text,
            "meta": if is_dir { "folder" } else { "file" },
        }));
        if rows.len() >= 40 {
            break;
        }
    }
    rows.sort_by(|a, b| {
        let a_dir = a.get("meta").and_then(Value::as_str) == Some("folder");
        let b_dir = b.get("meta").and_then(Value::as_str) == Some("folder");
        b_dir.cmp(&a_dir).then_with(|| {
            let a_text = a.get("text").and_then(Value::as_str).unwrap_or("");
            let b_text = b.get("text").and_then(Value::as_str).unwrap_or("");
            a_text.to_lowercase().cmp(&b_text.to_lowercase())
        })
    });
    rows
}

fn live_info(shared: &Shared0, sid: &str, running: bool) -> Value {
    let (model, provider) = model_provider(shared);
    json!({
        "model": model,
        "provider": provider,
        "cwd": workspace_cwd(shared),
        "title": title_for(shared, sid),
        "stored_session_id": sid,
        "profile_name": "default",
        "profile_id": "default",
        "running": running,
        "source": "desktop",
        "desktop_protocol": "hermes-gateway-v1",
        "desktop_contract": 1,
        "version": env!("CARGO_PKG_VERSION"),
        "approval_mode": "ask",
        "yolo": false,
    })
}

fn messages_from_rows(rows: &[Value]) -> Vec<Value> {
    let mut out = Vec::new();
    let mut pending_reasoning: Vec<String> = Vec::new();
    for row in rows {
        let role = row.get("role").and_then(Value::as_str).unwrap_or("");
        let text = row.get("text").and_then(Value::as_str).unwrap_or("");
        match role {
            "user" => {
                pending_reasoning.clear();
                out.push(json!({ "role": "user", "text": text }));
            }
            "reasoning" => pending_reasoning.push(text.to_string()),
            "assistant" => {
                let mut m = json!({ "role": "assistant", "text": text });
                if !pending_reasoning.is_empty() {
                    m["reasoning"] = json!(pending_reasoning.join("\n"));
                    pending_reasoning.clear();
                }
                out.push(m);
            }
            "tool" => {
                pending_reasoning.clear();
                out.push(json!({
                    "role": "tool",
                    "name": row.get("name").cloned().unwrap_or(Value::Null),
                    "text": text,
                }));
            }
            "status" => {
                pending_reasoning.clear();
                out.push(json!({ "role": "status", "text": text }));
            }
            _ => {}
        }
    }
    out
}

fn session_records_path(shared: &Shared0) -> PathBuf {
    shared
        .workspace
        .join(".vikram")
        .join("desktop-sessions.json")
}

fn save_session_records(shared: &Shared0) {
    let mut sessions = serde_json::Map::new();
    if let Ok(transcripts) = shared.transcripts.lock() {
        for (sid, messages) in transcripts.iter() {
            sessions.insert(
                sid.clone(),
                json!({
                    "title": title_for(shared, sid),
                    "messages": messages,
                }),
            );
        }
    }
    if let Ok(titles) = shared.titles.lock() {
        for (sid, title) in titles.iter() {
            if !sessions.contains_key(sid) {
                sessions.insert(sid.clone(), json!({ "title": title, "messages": [] }));
            }
        }
    }
    let path = session_records_path(shared);
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(path, json!({ "sessions": sessions }).to_string());
}

fn load_session_records(shared: &Shared0) {
    let path = session_records_path(shared);
    let Ok(bytes) = std::fs::read(path) else {
        return;
    };
    let Ok(value) = serde_json::from_slice::<Value>(&bytes) else {
        return;
    };
    let Some(sessions) = value.get("sessions").and_then(Value::as_object) else {
        return;
    };
    for (sid, data) in sessions {
        if let Ok(mut known) = shared.known_sessions.lock() {
            known.insert(sid.clone());
        }
        if let Some(title) = data.get("title").and_then(Value::as_str) {
            if let Ok(mut titles) = shared.titles.lock() {
                titles.insert(sid.clone(), title.to_string());
            }
        }
        if let Some(messages) = data.get("messages").and_then(Value::as_array) {
            if !messages.is_empty() {
                if let Ok(mut transcripts) = shared.transcripts.lock() {
                    transcripts.insert(sid.clone(), messages.clone());
                }
            }
        }
    }
}

fn append_transcript_message(shared: &Shared0, sid: &str, message: Value) {
    if let Ok(mut transcripts) = shared.transcripts.lock() {
        transcripts
            .entry(sid.to_string())
            .or_default()
            .push(message);
    }
    save_session_records(shared);
}

fn remember_prompt_text(shared: &Shared0, text: &str) {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return;
    }
    if let Ok(mut history) = shared.prompt_history.lock() {
        history.retain(|item| item != trimmed);
        history.insert(0, trimmed.to_string());
        history.truncate(200);
    }
}

fn record_user_prompt(shared: &Shared0, sid: &str, text: &str) {
    remember_prompt_text(shared, text);
    let had_title = !title_for(shared, sid).eq("New chat");
    if let Ok(mut transcripts) = shared.transcripts.lock() {
        transcripts
            .entry(sid.to_string())
            .or_default()
            .push(json!({ "role": "user", "text": text }));
    }
    if !had_title {
        let auto: String = text.trim().chars().take(60).collect();
        let title = if auto.is_empty() {
            "New chat".to_string()
        } else {
            auto
        };
        if let Ok(mut titles) = shared.titles.lock() {
            titles.insert(sid.to_string(), title.clone());
        }
        send_hermes_event(
            shared,
            "session.title",
            sid,
            json!({ "session_id": sid, "title": title }),
        );
    }
    save_session_records(shared);
}

fn gateway_session_rows(shared: &Shared0, sid: &str) -> Result<(Vec<Value>, String), String> {
    let local = shared
        .transcripts
        .lock()
        .ok()
        .and_then(|t| t.get(sid).cloned())
        .filter(|m| !m.is_empty());
    if let Some(messages) = local {
        let mut title = title_for(shared, sid);
        if title == "New chat" {
            title = String::new();
        }
        return Ok((messages, title));
    }
    let v = gateway_request(shared, "GET", &format!("/v2/sessions/{sid}"), None)?;
    let rows = v
        .get("rows")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let title = v
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    Ok((messages_from_rows(&rows), title))
}

fn canonical_snapshot(
    shared: &Shared0,
    sid: &str,
    messages: Vec<Value>,
    running: bool,
    omit_messages: bool,
) -> Value {
    let seq = shared.seq.load(Ordering::Relaxed);
    let count = messages.len();
    let revision = session_revision(shared, sid);
    let execution_generation = if running { seq.max(1) } else { seq.max(1) };
    let info = live_info(shared, sid, running);
    let shown = if omit_messages { Vec::new() } else { messages };
    json!({
        "session_id": sid,
        "stored_session_id": sid,
        "messages": shown,
        "clean_messages": shown,
        "message_count": count,
        "running": running,
        "authority_epoch": 0,
        "replay_epoch": shared.replay_epoch,
        "last_sequence": seq,
        "subscription_id": format!("vikram-sub-{sid}"),
        "revision": revision,
        "execution_generation": execution_generation,
        "pending": [],
        "prompts": [],
        "info": info,
    })
}

fn session_is_running(shared: &Shared0, sid: &str) -> bool {
    shared
        .running
        .lock()
        .map(|s| s.contains(sid))
        .unwrap_or(false)
}

fn send_hermes_event(shared: &Shared0, event_type: &str, session_id: &str, payload: Value) {
    let seq = shared.seq.fetch_add(1, Ordering::Relaxed) + 1;
    let frame = json!({
        "jsonrpc": "2.0",
        "method": "event",
        "params": {
            "type": event_type,
            "payload": payload,
            "session_id": session_id,
            "profile": "default",
            "seq": seq,
            "replay_epoch": shared.replay_epoch,
        }
    });
    let text = frame.to_string();
    if let Ok(mut guard) = shared.clients.lock() {
        guard.retain(|tx| tx.send(text.clone()).is_ok());
    }
}

fn hermes_session_row(r: &Value, shared: &Shared0) -> Value {
    let sid = r
        .get("session_id")
        .or_else(|| r.get("id"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let ts = r
        .get("last_ts_ms")
        .or_else(|| r.get("started_at"))
        .cloned()
        .unwrap_or(Value::Null);
    let count = r
        .get("event_count")
        .or_else(|| r.get("message_count"))
        .cloned()
        .unwrap_or(json!(0));
    let title = shared
        .titles
        .lock()
        .ok()
        .and_then(|m| m.get(sid).cloned())
        .or_else(|| r.get("title").and_then(Value::as_str).map(str::to_owned))
        .unwrap_or_else(|| "New chat".to_string());
    json!({
        "id": sid,
        "session_id": sid,
        "title": title,
        "preview": r.get("preview").cloned().unwrap_or(Value::Null),
        "started_at": ts,
        "last_active": ts,
        "last_ts_ms": ts,
        "message_count": count,
        "event_count": count,
        "source": "desktop",
        "profile": "default",
        "running": session_is_running(shared, sid),
        "archived": false,
        "cwd": Value::Null,
    })
}

fn gateway_session_list(shared: &Shared0) -> Result<Vec<Value>, String> {
    let v = gateway_request(shared, "GET", "/v2/sessions", None)?;
    let rows = v
        .get("sessions")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut out: Vec<Value> = rows.iter().map(|r| hermes_session_row(r, shared)).collect();
    if let Ok(known) = shared.known_sessions.lock() {
        for sid in known.iter() {
            if !out
                .iter()
                .any(|r| r.get("session_id").and_then(Value::as_str) == Some(sid.as_str()))
            {
                out.push(hermes_session_row(
                    &json!({ "session_id": sid, "event_count": 0 }),
                    shared,
                ));
            }
        }
    }
    Ok(out)
}

fn projects_tree_value(shared: &Shared0, preview_limit: usize) -> Value {
    let rows = gateway_session_list(shared).unwrap_or_default();
    let ids: Vec<Value> = rows
        .iter()
        .filter_map(|row| row.get("session_id").cloned())
        .collect();
    let preview: Vec<Value> = rows.iter().take(preview_limit.max(1)).cloned().collect();
    let last_active = preview
        .first()
        .and_then(|row| {
            row.get("last_active")
                .or_else(|| row.get("updated_at"))
                .and_then(Value::as_f64)
        })
        .unwrap_or(0.0);
    json!({
        "projects": [{
            "id": "__no_project__",
            "label": "Home",
            "path": null,
            "isNoProject": true,
            "repos": [],
            "sessionCount": rows.len(),
            "totalTokens": 0,
            "totalCostUsd": 0.0,
            "lastActive": last_active,
            "previewSessions": preview,
            "sessionIds": ids,
        }],
        "active_id": null,
        "scoped_session_ids": rows
            .iter()
            .filter_map(|row| row.get("session_id").cloned())
            .collect::<Vec<Value>>(),
    })
}

fn session_message_rows(shared: &Shared0, sid: &str) -> Vec<Value> {
    let messages = shared
        .transcripts
        .lock()
        .ok()
        .and_then(|t| t.get(sid).cloned())
        .unwrap_or_default();
    let mut rows = Vec::new();
    for (idx, msg) in messages.iter().enumerate() {
        let row_id = idx + 1;
        let role = msg
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or("assistant");
        let text = msg.get("text").and_then(Value::as_str).unwrap_or("");
        let mut row = json!({
            "id": row_id,
            "row_id": row_id,
            "role": role,
            "content": text,
            "text": text,
            "active": 1,
            "session_id": sid,
        });
        if let Some(name) = msg.get("name").and_then(Value::as_str) {
            row["name"] = json!(name);
            row["tool_name"] = json!(name);
        }
        if let Some(reasoning) = msg.get("reasoning").and_then(Value::as_str) {
            row["reasoning"] = json!(reasoning);
            row["reasoning_content"] = json!(reasoning);
        }
        rows.push(row);
    }
    rows
}

fn session_messages_page(shared: &Shared0, sid: &str, query: &str) -> Value {
    let all = session_message_rows(shared, sid);
    let total = all.len();
    let order = query_param(query, "order").unwrap_or_else(|| "latest".to_string());
    let limit = query_param(query, "limit")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(120)
        .clamp(1, 500);
    let offset = query_param(query, "offset")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(0);
    let (start, page): (usize, Vec<Value>) = if order == "oldest" {
        let start = offset.min(total);
        let end = (start + limit).min(total);
        (start, all[start..end].to_vec())
    } else {
        let end = total.saturating_sub(offset);
        let start = end.saturating_sub(limit);
        (start, all[start..end].to_vec())
    };
    let has_more = if order == "oldest" {
        start + page.len() < total
    } else {
        start > 0
    };
    let returned = page.len();
    json!({
        "profile": "default",
        "session_id": sid,
        "messages": page,
        "pagination": {
            "has_more": has_more,
            "limit": limit,
            "offset": offset,
            "order": order,
            "returned": returned,
            "has_older": start > 0,
            "has_newer": start + returned < total,
        },
    })
}

fn session_timeline_value(shared: &Shared0, sid: &str) -> Value {
    let rows = session_message_rows(shared, sid);
    let entries: Vec<Value> = rows
        .iter()
        .filter(|row| row.get("role").and_then(Value::as_str) == Some("user"))
        .filter_map(|row| {
            let row_id = row.get("row_id")?.as_u64()?;
            let preview: String = row
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or("")
                .chars()
                .take(90)
                .collect();
            Some(json!({ "row_id": row_id, "preview": preview }))
        })
        .collect();
    json!({
        "entries": entries,
        "pagination": { "next_cursor": null, "has_more": false },
    })
}

fn handle_session_read_api(
    out: &mut TcpStream,
    req: &HttpRequest,
    shared: &Shared0,
    rest: &str,
) -> bool {
    if req.method != "GET" {
        return false;
    }
    let parts: Vec<&str> = rest.split('/').collect();
    if parts.len() < 2 {
        return false;
    }
    let sid = percent_decode(parts[0]);
    match parts[1] {
        "messages" if parts.len() == 2 => {
            write_json(out, 200, &session_messages_page(shared, &sid, &req.query));
            true
        }
        "messages" if parts.len() == 3 && parts[2] == "around" => {
            let page = session_messages_page(shared, &sid, &req.query);
            write_json(out, 200, &page);
            true
        }
        "messages" if parts.len() == 3 => {
            let row_id = parts[2].parse::<u64>().ok();
            let rows = session_message_rows(shared, &sid);
            match row_id.and_then(|id| {
                rows.into_iter()
                    .find(|r| r.get("row_id").and_then(Value::as_u64) == Some(id))
            }) {
                Some(message) => {
                    write_json(
                        out,
                        200,
                        &json!({ "message": message, "session_id": sid, "profile": "default" }),
                    );
                }
                None => write_json(out, 404, &dev_error(404, "message not found")),
            }
            true
        }
        "timeline" if parts.len() == 2 => {
            write_json(out, 200, &session_timeline_value(shared, &sid));
            true
        }
        _ => false,
    }
}

fn gateway_status_value(shared: &Shared0) -> Value {
    let status = gateway_request(shared, "GET", "/v2/status", None).unwrap_or(Value::Null);
    let (model, provider) = model_provider(shared);
    json!({
        "ok": true,
        "version": status.get("version").cloned().unwrap_or(json!(env!("CARGO_PKG_VERSION"))),
        "model": model,
        "provider": provider,
        "mode": status.get("mode").cloned().unwrap_or(json!("code")),
        "workspace": status.get("workspace").cloned().unwrap_or(Value::Null),
        "active_session_count": status.get("active_session_count").cloned().unwrap_or(json!(0)),
        "config_unset": status.get("config_unset").cloned().unwrap_or(json!(["personalities", "agent.personalities"])),
    })
}

fn handle_rpc(shared: &Shared0, text: &str) -> Option<String> {
    let frame: Value = match serde_json::from_str(text) {
        Ok(v) => v,
        Err(_) => return Some(rpc_error(&Value::Null, -32700, "parse error")),
    };
    let method = frame.get("method").and_then(Value::as_str).unwrap_or("");
    eprintln!(
        "[hermes-ws] rpc {method} id={}",
        frame
            .get("id")
            .map(|v| v.to_string())
            .unwrap_or_else(|| "notify".into())
    );
    let id = frame.get("id").cloned().unwrap_or(Value::Null);
    let params = frame.get("params").cloned().unwrap_or(Value::Null);

    // Notifications (no id) are fire-and-forget; log and drop.
    if frame.get("id").is_none() {
        if !method.is_empty() {
            eprintln!("[hermes-ws] notify {method}");
        }
        return None;
    }

    let reply = match method {
        "client.capabilities" => rpc_result(&id, rpc_capabilities()),
        "client.hello" => rpc_result(
            &id,
            json!({
                "capabilities_result": rpc_capabilities(),
                "open_requests": [],
            }),
        ),
        "gateway.ping" => rpc_result(&id, json!({})),
        "gateway.info" | "runtime.describe" => rpc_result(
            &id,
            json!({
                "version": env!("CARGO_PKG_VERSION"),
                "protocol": "hermes-gateway-v1",
                "runtime": "vikram",
            }),
        ),
        "plugins.manage" => {
            let action = params
                .get("action")
                .and_then(Value::as_str)
                .unwrap_or("list");
            let result = match action {
                "list" => json!({ "plugins": [], "user_count": 0, "bundled_count": 0 }),
                "check" => json!({ "ok": true, "current": 0, "check_results": [] }),
                "auto_update" => json!({ "ok": true, "auto_apply": false, "check_hours": 24 }),
                "update_all" => json!({ "ok": true, "results": [], "skipped": [] }),
                _ => {
                    json!({ "ok": false, "error": "Plugin management is not available in Vikram Desktop." })
                }
            };
            rpc_result(&id, result)
        }
        "connectors.list" => rpc_result(&id, json!({ "available": false, "connectors": [] })),
        "connectors.catalog" => rpc_result(&id, json!({ "connectors": [] })),
        "connectors.accounts" => rpc_result(&id, json!({ "accounts": [] })),
        "connectors.policy.get" => rpc_result(
            &id,
            json!({
                "layers": [],
                "effective": {
                    "version": 1,
                    "revision": "0",
                    "issued_at_ms": now_ms(),
                    "mode": "unrestricted",
                },
            }),
        ),
        "projects.list" => rpc_result(&id, json!({ "projects": [], "active_id": null })),
        "projects.tree" => {
            let preview_limit = params
                .get("preview_limit")
                .and_then(Value::as_u64)
                .unwrap_or(3) as usize;
            rpc_result(&id, projects_tree_value(shared, preview_limit))
        }
        "projects.discover_repos" => rpc_result(&id, json!({ "accepted": true, "repos": [] })),
        "session.list" | "sessions.list" => match gateway_session_list(shared) {
            Ok(rows) => {
                let scope = params
                    .get("scope")
                    .and_then(Value::as_str)
                    .unwrap_or("stored");
                rpc_result(&id, json!({ "sessions": rows, "scope": scope }))
            }
            Err(e) => rpc_error(&id, -32000, &e),
        },
        "session.active_list" => {
            let rows: Vec<Value> = gateway_session_list(shared)
                .unwrap_or_default()
                .into_iter()
                .filter(|r| r.get("running").and_then(Value::as_bool) == Some(true))
                .map(|r| json!({ "id": r.get("session_id"), "session_id": r.get("session_id"), "status": "running" }))
                .collect();
            rpc_result(&id, json!({ "sessions": rows }))
        }
        "profiles.list" => {
            let (model, provider) = model_provider(shared);
            rpc_result(
                &id,
                json!({
                    "profiles": [{
                        "name": "default",
                        "path": workspace_cwd(shared),
                        "is_default": true,
                        "model": model,
                        "provider": provider,
                        "skill_count": 0,
                    }],
                    "bot_mode_protocol": false,
                    "install_id": "vikram",
                }),
            )
        }
        "profiles.describe" => {
            let (model, provider) = model_provider(shared);
            rpc_result(
                &id,
                json!({
                    "name": "default",
                    "description": "Vikram Desktop profile",
                    "model": { "provider": provider, "default": model },
                    "skills": [],
                    "toolsets": [],
                    "toolsets_pinned": false,
                    "mcp_servers": [],
                }),
            )
        }
        "session.create" => {
            let sid = params
                .get("session_id")
                .or_else(|| params.get("pass_session_id"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| format!("vikram-{}", uuid::Uuid::new_v4().simple()));
            if let Ok(mut known) = shared.known_sessions.lock() {
                known.insert(sid.clone());
            }
            if let Some(title) = params.get("title").and_then(Value::as_str) {
                if let Ok(mut titles) = shared.titles.lock() {
                    titles.insert(sid.clone(), title.to_string());
                }
            }
            let running = session_is_running(shared, &sid);
            let snap = canonical_snapshot(shared, &sid, Vec::new(), running, false);
            rpc_result(&id, snap)
        }
        "session.resume" | "session.activate" => {
            let sid = params
                .get("session_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            if sid.is_empty() {
                rpc_error(&id, -32602, "session_id required")
            } else {
                let omit = params
                    .get("omit_messages")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let running = session_is_running(shared, &sid);
                match gateway_session_rows(shared, &sid) {
                    Ok((messages, title)) => {
                        if !title.is_empty() && title != sid {
                            if let Ok(mut titles) = shared.titles.lock() {
                                titles.insert(sid.clone(), title);
                            }
                        }
                        if let Ok(mut known) = shared.known_sessions.lock() {
                            known.insert(sid.clone());
                        }
                        rpc_result(
                            &id,
                            canonical_snapshot(shared, &sid, messages, running, omit),
                        )
                    }
                    Err(e) => {
                        let known = shared
                            .known_sessions
                            .lock()
                            .map(|k| k.contains(&sid))
                            .unwrap_or(false);
                        if known || e.contains("404") || e.contains("not found") {
                            rpc_result(
                                &id,
                                canonical_snapshot(shared, &sid, Vec::new(), running, omit),
                            )
                        } else {
                            rpc_error(&id, -32000, &e)
                        }
                    }
                }
            }
        }
        "session.info" => {
            let sid = params
                .get("session_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            if sid.is_empty() {
                rpc_error(&id, -32602, "session_id required")
            } else {
                let running = session_is_running(shared, sid);
                let mut info = live_info(shared, sid, running);
                info["source"] = json!("desktop");
                rpc_result(&id, info)
            }
        }
        "session.resume_progress" | "session.stats" => rpc_result(&id, json!({})),
        "session.events.since" => rpc_result(
            &id,
            json!({
                "events": [],
                "replay_epoch": shared.replay_epoch,
                "last_sequence": shared.seq.load(Ordering::Relaxed),
                "latest_seq": shared.seq.load(Ordering::Relaxed),
                "truncated": false,
            }),
        ),
        "session.history" | "session.transcript" => {
            let sid = params
                .get("session_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            match gateway_request(shared, "GET", &format!("/v2/sessions/{sid}"), None) {
                Ok(v) => rpc_result(&id, v),
                Err(e) => rpc_error(&id, -32000, &e),
            }
        }
        "prompt.submit" => {
            let sid = params
                .get("session_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let text = params
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let submission_id = params
                .get("submission_id")
                .or_else(|| params.get("input_id"))
                .and_then(Value::as_str)
                .map(str::to_owned)
                .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
            if sid.is_empty() {
                rpc_error(&id, -32602, "session_id required")
            } else if text.trim().is_empty() {
                rpc_error(&id, -32602, "text required")
            } else {
                if let Ok(mut known) = shared.known_sessions.lock() {
                    known.insert(sid.clone());
                }
                let already_running = session_is_running(shared, &sid);
                if !already_running {
                    if let Ok(mut tt) = shared.turn_text.lock() {
                        tt.insert(sid.clone(), String::new());
                    }
                    if let Ok(mut running) = shared.running.lock() {
                        running.insert(sid.clone());
                    }
                }
                let body = json!({
                    "id": submission_id,
                    "session_id": sid,
                    "epoch": 0,
                    "op": { "op": "user_prompt", "text": text.clone(), "delivery": "queue" }
                });
                match gateway_request(shared, "POST", "/v2/submit", Some(body)) {
                    Ok(_) => {
                        record_user_prompt(shared, &sid, &text);
                        let generation = session_revision(shared, &sid).max(1);
                        rpc_result(
                            &id,
                            json!({
                                "admission_id": submission_id,
                                "ref": { "profile_id": "default", "session_id": sid },
                                "sequence": 0,
                                "status": "queued",
                                "outcome": null,
                                "authority_epoch": 0,
                                "execution_generation": generation,
                            }),
                        )
                    }
                    Err(e) => {
                        if let Ok(mut running) = shared.running.lock() {
                            running.remove(&sid);
                        }
                        if e.contains("submission channel closed") || e.contains("503") {
                            rpc_error(
                                &id,
                                -32000,
                                "No model provider is configured. Add a provider (for example `vikram-os provider add`) and reopen Desktop.",
                            )
                        } else {
                            rpc_error(&id, -32000, &format!("prompt.submit failed: {e}"))
                        }
                    }
                }
            }
        }
        "session.interrupt" => {
            let sid = params
                .get("session_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            if sid.is_empty() {
                rpc_error(&id, -32602, "session_id required")
            } else {
                let body = json!({
                    "id": uuid::Uuid::new_v4().to_string(),
                    "session_id": sid,
                    "epoch": 0,
                    "op": { "op": "interrupt" }
                });
                let ok = gateway_request(shared, "POST", "/v2/submit", Some(body)).is_ok();
                if ok {
                    let revision = bump_revision(shared, sid);
                    rpc_result(
                        &id,
                        json!({
                            "ref": { "profile_id": "default", "session_id": sid },
                            "instance_id": "vikram",
                            "authority_epoch": 0,
                            "revision": revision,
                            "execution_generation": revision,
                            "execution_state": "idle",
                        }),
                    )
                } else {
                    rpc_error(&id, -32000, "interrupt failed")
                }
            }
        }
        "session.mutate" => {
            let sid = params
                .get("session_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let operation = params
                .get("operation")
                .and_then(Value::as_str)
                .unwrap_or("");
            if sid.is_empty() {
                rpc_error(&id, -32602, "session_id required")
            } else {
                let payload = params.get("payload").cloned().unwrap_or(Value::Null);
                if operation == "rename" {
                    if let Some(title) = payload.get("title").and_then(Value::as_str) {
                        if let Ok(mut titles) = shared.titles.lock() {
                            titles.insert(sid.to_string(), title.to_string());
                        }
                        send_hermes_event(
                            shared,
                            "session.title",
                            sid,
                            json!({ "session_id": sid, "title": title }),
                        );
                    }
                }
                let revision = bump_revision(shared, sid);
                let mut result = json!({
                    "session_id": sid,
                    "operation": operation,
                    "revision": revision,
                    "title": title_for(shared, sid),
                });
                if operation == "archive" {
                    result["archived"] = payload.get("archived").cloned().unwrap_or(json!(true));
                }
                rpc_result(&id, result)
            }
        }
        "session.title" => {
            let sid = params
                .get("session_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let title = params.get("title").and_then(Value::as_str).unwrap_or("");
            if !sid.is_empty() {
                if let Ok(mut titles) = shared.titles.lock() {
                    titles.insert(sid.to_string(), title.to_string());
                }
                send_hermes_event(
                    shared,
                    "session.title",
                    sid,
                    json!({ "session_id": sid, "title": title }),
                );
            }
            rpc_result(&id, json!({ "session_id": sid, "title": title }))
        }
        "approval.respond" => {
            let sid = params
                .get("session_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let prompt_id = params
                .get("prompt_id")
                .or_else(|| params.get("request_id"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let choice = params
                .get("choice")
                .and_then(Value::as_str)
                .unwrap_or("deny");
            let decision = match choice {
                "once" => json!("AllowOnce"),
                "session" => json!("AllowSession"),
                "always" => json!("AllowAlways"),
                _ => json!({ "Deny": { "reason": null } }),
            };
            let body = json!({
                "id": uuid::Uuid::new_v4().to_string(),
                "session_id": sid,
                "epoch": 0,
                "op": { "op": "approve", "request_id": prompt_id, "decision": decision }
            });
            match gateway_request(shared, "POST", "/v2/approvals/resolve", Some(body)) {
                Ok(_) => rpc_result(&id, json!({ "status": "resolved", "prompt_id": prompt_id })),
                Err(e) => rpc_error(&id, -32000, &e),
            }
        }
        "clarify.respond" => {
            let sid = params
                .get("session_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let request_id = params
                .get("request_id")
                .or_else(|| params.get("prompt_id"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let answer = params.get("answer").and_then(Value::as_str).unwrap_or("");
            let body = json!({
                "id": uuid::Uuid::new_v4().to_string(),
                "session_id": sid,
                "epoch": 0,
                "op": { "op": "answer_ask_user", "request_id": request_id, "answer": answer }
            });
            match gateway_request(shared, "POST", "/v2/approvals/resolve", Some(body)) {
                Ok(_) => rpc_result(
                    &id,
                    json!({ "status": "resolved", "prompt_id": request_id }),
                ),
                Err(e) => rpc_error(&id, -32000, &e),
            }
        }
        "model.options" => {
            let (model, provider) = model_provider(shared);
            let models = gateway_request(shared, "GET", "/v2/models", None)
                .ok()
                .and_then(|v| v.get("models").and_then(Value::as_array).cloned())
                .unwrap_or_default();
            let mut opts: Vec<String> = models
                .iter()
                .filter_map(|m| {
                    m.as_str()
                        .map(str::to_owned)
                        .or_else(|| m.get("id").and_then(Value::as_str).map(str::to_owned))
                })
                .filter(|s| !s.is_empty())
                .collect();
            if opts.is_empty() {
                opts.push(model.clone());
            }
            let total_models = opts.len();
            rpc_result(
                &id,
                json!({
                    "providers": [{
                        "slug": provider,
                        "name": provider,
                        "models": opts,
                        "total_models": total_models,
                        "is_current": true,
                        "authenticated": true,
                        "auth_type": "api_key",
                        "source": "vikram",
                    }],
                    "model": model,
                    "provider": provider,
                }),
            )
        }
        "config.get" => {
            let key = params.get("key").and_then(Value::as_str).unwrap_or("");
            let (model, provider) = model_provider(shared);
            let result = match key {
                "project" => json!({
                    "cwd": params
                        .get("cwd")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                        .unwrap_or_else(|| workspace_cwd(shared)),
                    "branch": "",
                }),
                "model" => json!({ "model": model, "provider": provider }),
                "provider" => json!({
                    "model": model,
                    "provider": provider,
                    "providers": [{ "id": provider, "label": provider, "authenticated": true }],
                }),
                "full" => json!({
                    "config": gateway_request(shared, "GET", "/v2/config", None).unwrap_or(json!({}))
                }),
                "busy" => json!({ "value": "queue" }),
                "verbose" => json!({ "value": false }),
                "yolo" => json!({ "value": false }),
                "show_reasoning" => json!({ "value": true }),
                "display" => json!({ "display": "timestamps,tool_progress" }),
                "tool_progress" => json!({ "tool_progress": "on" }),
                "profile" => json!({ "home": workspace_cwd(shared), "display": "default" }),
                _ => json!({ "value": null }),
            };
            rpc_result(&id, result)
        }
        "setup.status" => {
            let (_model, provider) = model_provider(shared);
            rpc_result(
                &id,
                json!({
                    "provider_configured": true,
                    "ready": true,
                    "ok": true,
                    "inference_provider": provider,
                    "profile": "default",
                }),
            )
        }
        "setup.runtime_check" => {
            let (model, provider) = model_provider(shared);
            rpc_result(
                &id,
                json!({
                    "ok": true,
                    "provider": provider,
                    "model": model,
                    "source": "vikram",
                    "profile": "default",
                }),
            )
        }
        "inbox.list" => rpc_result(&id, json!({ "items": [], "unread_count": 0 })),
        "mcp.servers.status" => rpc_result(&id, json!({ "servers": [], "checked_at": 0 })),
        "subagent.roster" => rpc_result(&id, json!({ "sessions": [] })),
        "pet.info" | "pet.info.meta" => rpc_result(&id, json!({ "enabled": false })),
        "i18n.languages" => rpc_result(&id, json!({ "languages": [] })),
        "wake.status" => rpc_result(
            &id,
            json!({
                "listening": false,
                "owned_by_caller": false,
                "phrase": "",
                "provider": "",
                "configured_surface": "desktop",
                "input_device": "default",
                "available": false,
                "hint": "",
                "enabled": false,
                "audio_silent": false,
            }),
        ),
        "bot_relay.roster.sync" => rpc_result(&id, json!({ "count": 0 })),
        "shared_metrics.status" => rpc_result(
            &id,
            json!({ "enabled": false, "send": false, "decided": true }),
        ),
        "prompt.cancel" | "prompt.resolve_unknown" | "prompt.resume_queue" => {
            rpc_result(&id, json!({ "status": "ok" }))
        }
        "prompt.history.list" => {
            let entries = shared
                .prompt_history
                .lock()
                .map(|h| h.clone())
                .unwrap_or_default();
            rpc_result(&id, json!({ "entries": entries }))
        }
        "prompt.history.add" => {
            let text = params.get("text").and_then(Value::as_str).unwrap_or("");
            remember_prompt_text(shared, text);
            rpc_result(&id, json!({ "remembered": true }))
        }
        "subagent.list" => rpc_result(&id, json!({ "subagents": [], "delegations": [] })),
        "process.list" => rpc_result(&id, json!({ "processes": [] })),
        "approval.pending" => rpc_result(&id, json!({ "approvals": [] })),
        "approval.received" => rpc_result(&id, json!({ "received": true })),
        "session.control.read" => {
            let sid = params
                .get("session_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let revision = session_revision(shared, sid).max(1).to_string();
            rpc_result(
                &id,
                json!({
                    "control": {
                        "goal": null,
                        "loop": null,
                        "heartbeat": null,
                        "revision": revision,
                        "updated_at": now_ms(),
                    }
                }),
            )
        }
        "commands.catalog" => rpc_result(
            &id,
            json!({
                "pairs": [],
                "categories": [],
                "commands": {},
                "canon": {},
                "skills": {},
                "skill_count": 0,
            }),
        ),
        "complete.path" => {
            let word = params.get("word").and_then(Value::as_str).unwrap_or("@");
            let cwd = params.get("cwd").and_then(Value::as_str);
            let items = complete_path_items(shared, word, cwd);
            rpc_result(&id, json!({ "items": items }))
        }
        "free_tier.status" => {
            let (model, _provider) = model_provider(shared);
            rpc_result(
                &id,
                json!({
                    "available": false,
                    "enabled": false,
                    "has_guest": false,
                    "label": "Vikram",
                    "model": model,
                    "notice_pending": false,
                }),
            )
        }
        "profiles.configure" => rpc_result(&id, json!({ "ok": true, "applied": {} })),
        other => {
            eprintln!("[hermes-ws] unimplemented method: {other} params={params}");
            rpc_error(&id, -32601, &format!("method `{other}` not implemented"))
        }
    };
    Some(reply)
}

// ---------------------------------------------------------------------------
// Gateway HTTP helpers (blocking reqwest)
// ---------------------------------------------------------------------------

fn gateway_request(
    shared: &Shared0,
    method: &str,
    path: &str,
    body: Option<Value>,
) -> Result<Value, String> {
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(60))
        .build()
        .map_err(|e| e.to_string())?;
    let url = format!("{}{}", shared.gateway_base, path);
    let req = match method {
        "GET" => client.get(&url),
        "DELETE" => client.delete(&url),
        "PUT" => client.put(&url),
        _ => client.post(&url),
    };
    let mut req = req.bearer_auth(&shared.gateway_token);
    if let Some(b) = body {
        req = req.json(&b);
    }
    let resp = req.send().map_err(|e| e.to_string())?;
    let status = resp.status();
    let text = resp.text().map_err(|e| e.to_string())?;
    if !status.is_success() {
        return Err(format!("gateway {status}: {text}"));
    }
    serde_json::from_str(&text).or_else(|_| Ok(Value::String(text)))
}

fn sse_forward_loop(shared: Arc<Shared0>) {
    let client = match reqwest::blocking::Client::builder()
        .connect_timeout(Duration::from_secs(5))
        .build()
    {
        Ok(c) => c,
        Err(_) => return,
    };
    let url = format!("{}/v2/events", shared.gateway_base);
    loop {
        if shared.shutdown.load(Ordering::Relaxed) {
            break;
        }
        let resp = client.get(&url).bearer_auth(&shared.gateway_token).send();
        let Ok(resp) = resp else {
            std::thread::sleep(Duration::from_secs(2));
            continue;
        };
        if !resp.status().is_success() {
            std::thread::sleep(Duration::from_secs(2));
            continue;
        }
        let mut reader = BufReader::new(resp);
        let mut data_lines: Vec<String> = Vec::new();
        loop {
            let mut line = String::new();
            match reader.read_line(&mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
            let trimmed = line.trim_end();
            if trimmed.is_empty() {
                if !data_lines.is_empty() {
                    let payload = data_lines.join("\n");
                    data_lines.clear();
                    if let Ok(v) = serde_json::from_str::<Value>(&payload) {
                        broadcast_event(&shared, &v);
                    }
                }
            } else if let Some(rest) = trimmed.strip_prefix("data:") {
                data_lines.push(rest.trim().to_string());
            }
        }
        std::thread::sleep(Duration::from_secs(1));
    }
}

fn broadcast_event(shared: &Shared0, event: &Value) {
    let sid = event
        .get("session_id")
        .or_else(|| event.get("sessionId"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let msg = event.get("msg").unwrap_or(event);
    let kind = msg
        .get("kind")
        .or_else(|| event.get("kind"))
        .or_else(|| event.get("type"))
        .and_then(Value::as_str)
        .unwrap_or("");

    match kind {
        "turn_started" => {
            if let Ok(mut tt) = shared.turn_text.lock() {
                tt.insert(sid.clone(), String::new());
            }
            if let Ok(mut running) = shared.running.lock() {
                running.insert(sid.clone());
            }
            let running = true;
            send_hermes_event(
                shared,
                "message.start",
                &sid,
                json!({ "display_kind": null, "display_text": null }),
            );
            send_hermes_event(
                shared,
                "session.info",
                &sid,
                live_info(shared, &sid, running),
            );
        }
        "text_delta" => {
            let text = msg.get("text").and_then(Value::as_str).unwrap_or("");
            if text.is_empty() {
                return;
            }
            if let Ok(mut tt) = shared.turn_text.lock() {
                tt.entry(sid.clone()).or_default().push_str(text);
            }
            send_hermes_event(shared, "message.delta", &sid, json!({ "text": text }));
        }
        "thinking_delta" => {
            let text = msg.get("text").and_then(Value::as_str).unwrap_or("");
            if !text.is_empty() {
                send_hermes_event(shared, "reasoning.delta", &sid, json!({ "text": text }));
            }
        }
        "tool_call_started" => {
            let tool_id = msg.get("call_id").and_then(Value::as_str).unwrap_or("");
            let name = msg.get("tool").and_then(Value::as_str).unwrap_or("tool");
            let preview = msg
                .get("summary")
                .or_else(|| msg.get("input_preview"))
                .cloned()
                .unwrap_or(Value::Null);
            append_transcript_message(
                shared,
                &sid,
                json!({
                    "role": "tool",
                    "name": name,
                    "text": format!("Running {name}..."),
                    "preview": preview,
                }),
            );
            send_hermes_event(
                shared,
                "tool.start",
                &sid,
                json!({
                    "tool_id": tool_id,
                    "name": name,
                    "args": {},
                    "args_text": msg.get("input_preview").cloned().unwrap_or(Value::Null),
                    "preview": preview,
                }),
            );
        }
        "tool_call_completed" => {
            let tool_id = msg.get("call_id").and_then(Value::as_str).unwrap_or("");
            let name = msg.get("tool").and_then(Value::as_str).unwrap_or("tool");
            let ok = msg.get("ok").and_then(Value::as_bool).unwrap_or(true);
            let duration_ms = msg.get("duration_ms").and_then(Value::as_u64).unwrap_or(0);
            let output = msg
                .get("output_preview")
                .and_then(Value::as_str)
                .unwrap_or("");
            append_transcript_message(
                shared,
                &sid,
                json!({
                    "role": "tool",
                    "name": name,
                    "text": if ok { format!("{name} completed") } else { format!("{name} failed") },
                    "result": output,
                }),
            );
            send_hermes_event(
                shared,
                "tool.complete",
                &sid,
                json!({
                    "tool_id": tool_id,
                    "name": name,
                    "duration_s": (duration_ms as f64) / 1000.0,
                    "summary": if ok { "completed" } else { "failed" },
                    "result_text": output,
                }),
            );
        }
        "tool_call_aborted" => {
            let tool_id = msg.get("call_id").and_then(Value::as_str).unwrap_or("");
            let name = msg.get("tool").and_then(Value::as_str).unwrap_or("tool");
            send_hermes_event(
                shared,
                "tool.complete",
                &sid,
                json!({
                    "tool_id": tool_id,
                    "name": name,
                    "duration_s": 0.0,
                    "summary": "aborted",
                    "result_text": msg.get("reason").and_then(Value::as_str).unwrap_or(""),
                }),
            );
        }
        "approval_requested" => {
            let request_id = msg.get("request_id").and_then(Value::as_str).unwrap_or("");
            let tool = msg.get("tool").and_then(Value::as_str).unwrap_or("tool");
            let preview = msg.get("preview").and_then(Value::as_str).unwrap_or("");
            let generation = session_revision(shared, &sid);
            send_hermes_event(
                shared,
                "approval.request",
                &sid,
                json!({
                    "session_id": sid,
                    "prompt_id": request_id,
                    "request_id": request_id,
                    "execution_generation": generation,
                    "kind": "command",
                    "tool_name": tool,
                    "command": preview,
                    "description": format!("{tool}: {preview}"),
                    "choices": ["once", "always", "deny"],
                    "allow_permanent": true,
                    "allow_session": true,
                }),
            );
        }
        "ask_user_requested" => {
            let request_id = msg.get("request_id").and_then(Value::as_str).unwrap_or("");
            let question = msg.get("question").and_then(Value::as_str).unwrap_or("");
            let choices = msg
                .get("choices")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let generation = session_revision(shared, &sid);
            send_hermes_event(
                shared,
                "clarify.request",
                &sid,
                json!({
                    "session_id": sid,
                    "prompt_id": request_id,
                    "request_id": request_id,
                    "execution_generation": generation,
                    "question": question,
                    "questions": [{ "qid": request_id, "question": question, "choices": choices, "multi_select": false }],
                    "answers": null,
                    "choices": choices,
                }),
            );
        }
        "turn_finished" => {
            let outcome = msg.get("outcome").cloned().unwrap_or(Value::Null);
            let (status, error) = match outcome.as_str() {
                Some("completed") => ("complete", None),
                Some("cancelled") => ("interrupted", None),
                Some("refused") => ("error", Some("The turn was refused.".to_string())),
                Some("budget_exhausted") => ("error", Some("The step budget ran out.".to_string())),
                Some(other) => ("error", Some(format!("Turn ended: {other}"))),
                None => {
                    if outcome.get("failed").is_some() {
                        let err = outcome
                            .get("failed")
                            .and_then(|f| f.get("error"))
                            .and_then(Value::as_str)
                            .unwrap_or("Turn failed")
                            .to_string();
                        ("error", Some(err))
                    } else if outcome.get("budget_exhausted").is_some() {
                        let reason = outcome
                            .get("budget_exhausted")
                            .and_then(|b| b.get("reason"))
                            .and_then(Value::as_str)
                            .unwrap_or("Step budget ran out")
                            .to_string();
                        ("error", Some(reason))
                    } else {
                        ("complete", None)
                    }
                }
            };
            let text = shared
                .turn_text
                .lock()
                .ok()
                .and_then(|mut tt| tt.remove(&sid))
                .unwrap_or_default();
            if let Ok(mut running) = shared.running.lock() {
                running.remove(&sid);
            }
            let mut payload = json!({
                "text": text,
                "status": status,
                "warning": null,
                "error": error,
                "failure_reason": error,
                "partial": status != "complete",
            });
            if status == "error" && payload["text"].as_str().unwrap_or("").is_empty() {
                payload["text"] = json!(
                    error
                        .clone()
                        .unwrap_or_else(|| "The turn failed.".to_string())
                );
            }
            let final_text = payload["text"].as_str().unwrap_or("").to_string();
            if !final_text.is_empty() {
                if status == "complete" {
                    append_transcript_message(
                        shared,
                        &sid,
                        json!({ "role": "assistant", "text": final_text }),
                    );
                } else if status == "error" {
                    append_transcript_message(
                        shared,
                        &sid,
                        json!({ "role": "assistant", "text": final_text }),
                    );
                }
            }
            send_hermes_event(shared, "message.complete", &sid, payload);
            send_hermes_event(shared, "session.info", &sid, live_info(shared, &sid, false));
        }
        "error" => {
            let message = msg
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("error");
            send_hermes_event(
                shared,
                "status.update",
                &sid,
                json!({ "kind": "error", "text": message }),
            );
        }
        _ => {}
    }
}

// ---------------------------------------------------------------------------
// Tauri-facing helpers
// ---------------------------------------------------------------------------

/// REST proxy used by `window.hermesDesktop.api`: maps `/api/*` onto the
/// embedded gateway's `/v2/*` surface. Unknown paths surface the gateway's
/// own error rather than a fabricated response.
pub async fn api_call(info: &Value, request: &Value) -> Result<Value, String> {
    let base = info
        .get("gatewayBaseUrl")
        .and_then(Value::as_str)
        .ok_or("hermes backend not started")?;
    let token = info
        .get("gatewayToken")
        .and_then(Value::as_str)
        .ok_or("hermes backend not started")?;
    let path = request.get("path").and_then(Value::as_str).unwrap_or("/");
    let method = request
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or("GET")
        .to_uppercase();
    let body = request.get("body").cloned();

    // /api/<x> -> /v2/<x>; already-/v2 paths pass through.
    let mapped = if let Some(rest) = path.strip_prefix("/api/") {
        format!("/v2/{rest}")
    } else if path == "/api" {
        "/v2/status".to_string()
    } else {
        path.to_string()
    };
    let url = format!("{}{}", base, mapped);

    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(120))
        .build()
        .map_err(|e| e.to_string())?;
    let mut req = match method.as_str() {
        "GET" => client.get(&url),
        "DELETE" => client.delete(&url),
        "PUT" => client.put(&url),
        "PATCH" => client.patch(&url),
        _ => client.post(&url),
    };
    req = req.bearer_auth(token);
    if let Some(b) = body {
        if !b.is_null() {
            req = req.json(&b);
        }
    }
    let resp = req.send().map_err(|e| e.to_string())?;
    let status = resp.status();
    let text = resp.text().map_err(|e| e.to_string())?;
    if !status.is_success() {
        return Err(format!("{status}: {text}"));
    }
    serde_json::from_str(&text).or_else(|_| Ok(Value::String(text)))
}

fn ui_prefs_path() -> PathBuf {
    vikram_runtime::config::vikram_home().join("desktop-ui-preferences.json")
}

pub fn ui_prefs_read() -> Value {
    std::fs::read_to_string(ui_prefs_path())
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_else(|| json!({ "prefs": {} }))
}

pub fn ui_prefs_write(payload: &Value) -> Result<(), String> {
    let prefs = payload
        .get("prefs")
        .cloned()
        .unwrap_or_else(|| payload.clone());
    let path = ui_prefs_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    std::fs::write(
        &path,
        serde_json::to_string_pretty(&json!({ "prefs": prefs })).map_err(|e| e.to_string())?,
    )
    .map_err(|e| e.to_string())
}

/// Freedesktop trash: move `path` into ~/.local/share/Trash (files + info).
pub fn trash_path(path: &str) -> Result<(), String> {
    let src = PathBuf::from(path);
    if !src.exists() {
        return Err(format!("path does not exist: {path}"));
    }
    let trash = dirs_home().join(".local/share/Trash");
    let files = trash.join("files");
    let info = trash.join("info");
    std::fs::create_dir_all(&files).map_err(|e| e.to_string())?;
    std::fs::create_dir_all(&info).map_err(|e| e.to_string())?;
    let name = src
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or("invalid path")?;
    let dest = files.join(name);
    let dest = if dest.exists() {
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        files.join(format!("{ts}-{name}"))
    } else {
        dest
    };
    std::fs::rename(&src, &dest).map_err(|e| format!("trash move failed: {e}"))?;
    let info_path = info.join(format!(
        "{}.trashinfo",
        dest.file_name().and_then(|n| n.to_str()).unwrap_or(name)
    ));
    let _ = std::fs::write(
        info_path,
        format!(
            "[Trash Info]\nPath={}\nDeletionDate={}\n",
            src.display(),
            chrono_free_date()
        ),
    );
    Ok(())
}

fn dirs_home() -> PathBuf {
    std::env::var("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("/"))
}

fn chrono_free_date() -> String {
    // Minimal YYYY-MM-DD from system time (no chrono dep).
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let days = secs / 86400;
    // Civil-from-days algorithm (Howard Hinnant).
    let z = days as i64 + 719468;
    let era = z.div_euclid(146097);
    let doe = z.rem_euclid(146097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02}T00:00:00")
}

// ---------------------------------------------------------------------------
// Tauri commands (window.hermesDesktop backend)
// ---------------------------------------------------------------------------

type HermesSlot = Arc<Mutex<Option<Result<Arc<HermesBackend>, String>>>>;

async fn backend_info(slot: &HermesSlot) -> Result<Value, String> {
    for _ in 0..1200 {
        {
            let guard = slot.lock().map_err(|e| e.to_string())?;
            if let Some(res) = guard.as_ref() {
                return res.as_ref().map(|b| b.info.clone()).map_err(Clone::clone);
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    Err("hermes backend did not start within 120s".to_string())
}

#[tauri::command]
pub async fn hermes_bootstrap(
    state: tauri::State<'_, crate::DesktopState>,
) -> Result<Value, String> {
    backend_info(&state.hermes).await
}

#[tauri::command]
pub async fn hermes_api(
    state: tauri::State<'_, crate::DesktopState>,
    request: Value,
) -> Result<Value, String> {
    let info = backend_info(&state.hermes).await?;
    api_call(&info, &request).await
}

#[tauri::command]
pub fn hermes_ui_prefs(payload: Option<Value>) -> Result<Value, String> {
    match payload {
        Some(p) if p.get("prefs").is_some() || p.get("patch").is_some() => {
            let mut current = ui_prefs_read();
            if let Some(patch) = p.get("patch").and_then(Value::as_object) {
                if let Some(obj) = current.get_mut("prefs").and_then(Value::as_object_mut) {
                    for (k, v) in patch {
                        obj.insert(k.clone(), v.clone());
                    }
                }
            } else if let Some(prefs) = p.get("prefs") {
                current["prefs"] = prefs.clone();
            }
            ui_prefs_write(&current)?;
            Ok(current)
        }
        Some(p) => {
            ui_prefs_write(&p)?;
            Ok(ui_prefs_read())
        }
        None => Ok(ui_prefs_read()),
    }
}

#[tauri::command]
pub fn hermes_trash_path(path: String) -> Result<(), String> {
    trash_path(&path)
}

#[tauri::command]
pub fn hermes_read_file(path: String) -> Result<Value, String> {
    let bytes = std::fs::read(&path).map_err(|e| format!("read {path}: {e}"))?;
    if bytes.len() > 32 * 1024 * 1024 {
        return Err("file too large (>32MB)".to_string());
    }
    let content = String::from_utf8_lossy(&bytes).to_string();
    Ok(json!({ "path": path, "content": content }))
}

#[tauri::command]
pub fn hermes_dir_list(path: String) -> Result<Value, String> {
    let rd = std::fs::read_dir(&path).map_err(|e| format!("list {path}: {e}"))?;
    let mut entries = Vec::new();
    for ent in rd.flatten().take(5000) {
        let p = ent.path();
        let meta = ent.metadata().ok();
        entries.push(json!({
            "name": ent.file_name().to_string_lossy().to_string(),
            "path": p.to_string_lossy().to_string(),
            "isDir": meta.as_ref().map(|m| m.is_dir()).unwrap_or(false),
            "isFile": meta.as_ref().map(|m| m.is_file()).unwrap_or(false),
            "size": meta.as_ref().map(|m| m.len()).unwrap_or(0),
        }));
    }
    entries.sort_by(|a, b| {
        let ad = a["isDir"].as_bool().unwrap_or(false);
        let bd = b["isDir"].as_bool().unwrap_or(false);
        bd.cmp(&ad).then_with(|| {
            a["name"]
                .as_str()
                .unwrap_or("")
                .cmp(b["name"].as_str().unwrap_or(""))
        })
    });
    Ok(json!({ "entries": entries }))
}

#[tauri::command]
pub fn hermes_write_file(path: String, content: String) -> Result<(), String> {
    if let Some(parent) = std::path::Path::new(&path).parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    std::fs::write(&path, content).map_err(|e| format!("write {path}: {e}"))
}

#[tauri::command]
pub fn hermes_window(
    window: tauri::Window,
    action: String,
    value: Option<bool>,
    title: Option<String>,
) -> Result<(), String> {
    match action.as_str() {
        "minimize" => window.minimize().map_err(|e| e.to_string()),
        "maximize" => {
            if value.unwrap_or(true) {
                window.maximize().map_err(|e| e.to_string())
            } else {
                window.unmaximize().map_err(|e| e.to_string())
            }
        }
        "toggleMaximize" => {
            if window.is_maximized().map_err(|e| e.to_string())? {
                window.unmaximize().map_err(|e| e.to_string())
            } else {
                window.maximize().map_err(|e| e.to_string())
            }
        }
        "close" => window.close().map_err(|e| e.to_string()),
        "focus" => window.set_focus().map_err(|e| e.to_string()),
        "hide" => window.hide().map_err(|e| e.to_string()),
        "show" => window.show().map_err(|e| e.to_string()),
        "setTitle" => window
            .set_title(title.as_deref().unwrap_or(""))
            .map_err(|e| e.to_string()),
        "isMaximized" => Ok(()),
        _ => Err(format!("unsupported window action: {action}")),
    }
}

#[tauri::command]
pub fn hermes_info() -> Result<Value, String> {
    Ok(json!({
        "platform": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
        "version": env!("CARGO_PKG_VERSION"),
        "appDataDir": dirs_home().join(".local/share/vikram"),
        "homeDir": dirs_home(),
        "isPackaged": true,
    }))
}

#[cfg(test)]
mod audio_relay_tests {
    use super::*;

    #[test]
    fn complete_sentences_are_split_from_streamed_text() {
        let mut pending = String::from("Hello there. How are you? I am");
        let sentences = take_complete_sentences(&mut pending);
        assert_eq!(sentences, vec!["Hello there.", "How are you?"]);
        assert_eq!(pending.trim(), "I am");
        pending.push_str(" fine.");
        assert_eq!(take_complete_sentences(&mut pending), vec!["I am fine."]);
    }

    #[test]
    fn mono_resample_changes_length() {
        let input = vec![0i16; 4_800];
        let out = resample_i16(&input, 48_000, 16_000);
        assert_eq!(out.len(), 1_600);
        assert_eq!(resample_i16(&input, 16_000, 16_000), input);
    }

    #[test]
    fn wav_decode_mixes_to_mono_and_keeps_rate() {
        let mut cursor = std::io::Cursor::new(Vec::new());
        {
            let spec = hound::WavSpec {
                channels: 2,
                sample_rate: 22_050,
                bits_per_sample: 16,
                sample_format: hound::SampleFormat::Int,
            };
            let mut writer = hound::WavWriter::new(&mut cursor, spec).unwrap();
            for (left, right) in [(1000i16, 2000i16), (-1000, -2000)] {
                writer.write_sample(left).unwrap();
                writer.write_sample(right).unwrap();
            }
            writer.finalize().unwrap();
        }
        let (pcm, rate) = decode_wav_mono(cursor.get_ref()).unwrap();
        assert_eq!(rate, 22_050);
        assert_eq!(pcm, vec![1500, -1500]);
    }
}

#[cfg(test)]
mod request_auth_tests {
    use super::*;

    fn test_shared() -> Shared0 {
        Shared0 {
            workspace: PathBuf::from("."),
            ui_root: None,
            gateway_base: String::new(),
            gateway_token: "gateway-secret".into(),
            ws_token: "ws-secret".into(),
            ui_session_token: "ui-session-secret".into(),
            pending_tickets: Mutex::new(HashMap::new()),
            replay_epoch: "epoch".into(),
            seq: AtomicU64::new(0),
            shutdown: Arc::new(AtomicBool::new(false)),
            clients: Mutex::new(Vec::new()),
            turn_text: Mutex::new(HashMap::new()),
            titles: Mutex::new(HashMap::new()),
            known_sessions: Mutex::new(HashSet::new()),
            revisions: Mutex::new(HashMap::new()),
            running: Mutex::new(HashSet::new()),
            transcripts: Mutex::new(HashMap::new()),
            prompt_history: Mutex::new(Vec::new()),
        }
    }

    fn req(path: &str, query: &str, headers: &[(&str, &str)]) -> HttpRequest {
        HttpRequest {
            method: "GET".into(),
            path: path.into(),
            query: query.into(),
            headers: headers
                .iter()
                .map(|(k, v)| ((*k).into(), (*v).into()))
                .collect(),
            body: Vec::new(),
        }
    }

    #[test]
    fn loopback_host_validation_rejects_foreign_hosts() {
        assert!(host_is_loopback(Some("127.0.0.1:18793")));
        assert!(host_is_loopback(Some("localhost:18793")));
        assert!(host_is_loopback(Some("[::1]:18793")));
        assert!(!host_is_loopback(Some("attacker.example:18793")));
        assert!(!host_is_loopback(None));
    }

    #[test]
    fn origin_validation_only_allows_same_origin_or_tauri() {
        let same = req(
            "/api/status",
            "",
            &[
                ("host", "127.0.0.1:18793"),
                ("origin", "http://127.0.0.1:18793"),
            ],
        );
        assert!(origin_allowed(&same));
        let foreign = req(
            "/api/status",
            "",
            &[
                ("host", "127.0.0.1:18793"),
                ("origin", "https://attacker.example"),
            ],
        );
        assert!(!origin_allowed(&foreign));
        let none = req("/api/status", "", &[("host", "127.0.0.1:18793")]);
        assert!(origin_allowed(&none));
    }

    #[test]
    fn api_requires_session_cookie_or_bearer() {
        let shared = test_shared();
        let anon = req("/api/status", "", &[("host", "127.0.0.1:18793")]);
        assert!(!http_request_authorized(&anon, &shared));
        let cookie = req(
            "/api/status",
            "",
            &[
                ("host", "127.0.0.1:18793"),
                ("cookie", "foo=bar; vikram_ui_session=ui-session-secret"),
            ],
        );
        assert!(http_request_authorized(&cookie, &shared));
        let bad_cookie = req(
            "/api/status",
            "",
            &[
                ("host", "127.0.0.1:18793"),
                ("cookie", "vikram_ui_session=wrong"),
            ],
        );
        assert!(!http_request_authorized(&bad_cookie, &shared));
        let bearer = req(
            "/api/status",
            "",
            &[
                ("host", "127.0.0.1:18793"),
                ("authorization", "Bearer ui-session-secret"),
            ],
        );
        assert!(http_request_authorized(&bearer, &shared));
        // A multi-byte character spanning byte index 7 must not panic the parser.
        let multibyte = req(
            "/api/status",
            "",
            &[
                ("host", "127.0.0.1:18793"),
                ("authorization", "Béarer-nope"),
            ],
        );
        assert!(!http_request_authorized(&multibyte, &shared));
    }

    #[test]
    fn websocket_auth_requires_exact_token_or_minted_ticket() {
        let shared = test_shared();
        let wrong = req(
            "/api/ws",
            "token=not-the-token",
            &[("host", "127.0.0.1:18793")],
        );
        assert!(!ws_request_authorized(&wrong, &shared));
        let exact = req("/api/ws", "token=ws-secret", &[("host", "127.0.0.1:18793")]);
        assert!(ws_request_authorized(&exact, &shared));

        shared
            .pending_tickets
            .lock()
            .unwrap()
            .insert("ticket-1".into(), Instant::now());
        let ticketed = req("/api/ws", "ticket=ticket-1", &[("host", "127.0.0.1:18793")]);
        assert!(ws_request_authorized(&ticketed, &shared));
        // One-use: replaying the same ticket fails.
        assert!(!ws_request_authorized(&ticketed, &shared));
        // Expired tickets are rejected.
        shared.pending_tickets.lock().unwrap().insert(
            "ticket-old".into(),
            Instant::now() - TICKET_TTL - Duration::from_secs(1),
        );
        let expired = req(
            "/api/ws",
            "ticket=ticket-old",
            &[("host", "127.0.0.1:18793")],
        );
        assert!(!ws_request_authorized(&expired, &shared));
    }
}
