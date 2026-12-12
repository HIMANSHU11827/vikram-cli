//! `vikram web` — the terminal interface served to a browser.
//!
//! The browser tab runs a terminal emulator (xterm.js); the interface itself runs unchanged in a
//! PTY child of this process. There is no second UI and no reimplementation of the layout: bytes
//! from the TUI go up the WebSocket, keystrokes come back down, and a resize becomes `TIOCSWINSZ`.
//!
//! Security posture: loopback by default, a real account from Vikram's user store (username +
//! PBKDF2 password), an `HttpOnly`/`SameSite=Strict` session cookie, and a Host/Origin allow-list.
//! A non-loopback bind needs `--public` *and* TLS either directly (`--tls-cert`/`--tls-key`) or
//! terminated by a reverse proxy (`--trust-proxy`).

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU64, Ordering};
use std::sync::mpsc::{TryRecvError, sync_channel};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use vikram_runtime::config::{Config, UsageMode, WebConfig};
use vikram_store::Store;

use crate::password;

use portable_pty::{Child, CommandBuilder, MasterPty, PtySize, native_pty_system};
use tungstenite::protocol::{Role, WebSocket, WebSocketConfig};

const XTERM_JS: &[u8] = include_bytes!("../assets/xterm.js");
const XTERM_CSS: &[u8] = include_bytes!("../assets/xterm.css");
const ADDON_FIT_JS: &[u8] = include_bytes!("../assets/addon-fit.js");
const INDEX_HTML: &[u8] = include_bytes!("../assets/index.html");
const APP_JS: &[u8] = include_bytes!("../assets/app.js");

const COOKIE: &str = "vikram_web";
const MAX_HEADER: usize = 16 * 1024;
const MAX_BODY: usize = 4 * 1024;
const WS_POLL: Duration = Duration::from_millis(15);

/// Everything the command line can change about the server.
#[derive(Clone, Debug)]
pub struct Options {
    pub listen: String,
    pub port: u16,
    pub public: bool,
    pub trust_proxy: bool,
    pub tls_cert: Option<PathBuf>,
    pub tls_key: Option<PathBuf>,
    pub allow_host: Vec<String>,
    pub command: Option<String>,
    /// The starting posture for `user` accounts. Owners keep the server's configured posture.
    pub user_permission: String,
    /// Open the page in this machine's browser once the listener is up.
    pub open_browser: bool,
    /// Which roles may sign in at all (config.usage_mode).
    pub usage_mode: UsageMode,
    /// Where the owner console persists server settings. Defaults to `config.json`.
    pub settings_path: Option<PathBuf>,
    /// Password work factor for accounts created in the owner console. Tests lower it.
    pub password_iterations: u32,
    /// Parent of the per-account homes. Defaults to `$VIKRAM_HOME/accounts`.
    pub accounts_root: Option<PathBuf>,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            listen: "127.0.0.1".to_owned(),
            port: 7777,
            public: false,
            trust_proxy: false,
            tls_cert: None,
            tls_key: None,
            allow_host: Vec::new(),
            command: None,
            user_permission: "ask".to_owned(),
            open_browser: false,
            usage_mode: UsageMode::Owner,
            settings_path: None,
            password_iterations: crate::password::ITERATIONS,
            accounts_root: None,
        }
    }
}

/// How long a browser sign-in lasts. Long enough to be useful, short enough that a forgotten tab
/// does not stay a way in forever.
const SESSION_TTL_MS: u64 = 7 * 24 * 60 * 60 * 1000;

#[derive(Clone, Debug)]
struct Session {
    user: String,
    name: String,
    role: String,
    expires_ms: u64,
}

struct State {
    options: Options,
    tls: Option<Arc<rustls::ServerConfig>>,
    stop: Arc<AtomicBool>,
    store: Store,
    settings_path: PathBuf,
    accounts_root: PathBuf,
    sessions: Mutex<HashMap<String, Session>>,
    /// One TUI child per account, kept across tab reloads and reconnects.
    ptys: Mutex<HashMap<String, Arc<PtySession>>>,
}

/// A running server. Dropping it stops the accept loop.
pub struct Running {
    addr: SocketAddr,
    state: Arc<State>,
    accept: Option<thread::JoinHandle<()>>,
}

impl Running {
    pub fn url(&self) -> String {
        let scheme = if self.state.tls.is_some() || self.state.options.trust_proxy {
            "https"
        } else {
            "http"
        };
        let host = if self.addr.ip().is_unspecified() {
            if self.addr.is_ipv6() {
                "[::1]".to_owned()
            } else {
                "127.0.0.1".to_owned()
            }
        } else if self.addr.is_ipv6() {
            format!("[{}]", self.addr.ip())
        } else {
            self.addr.ip().to_string()
        };
        format!("{scheme}://{host}:{}", self.addr.port())
    }

    #[cfg(test)]
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn stop(&mut self) {
        self.state.stop.store(true, Ordering::Relaxed);
        shutdown_sessions(&self.state);
        if let Some(handle) = self.accept.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Start the server and wait for Ctrl+C.
pub async fn run(options: Options) -> Result<(), String> {
    let open = options.open_browser;
    let running = start(options)?;
    println!("vikram web: {}", running.url());
    println!("sign in with a user created here: `vikram users list`");
    if running.state.options.public {
        println!(
            "warning: listening on a non-loopback address. Anyone with an account can run the \
             agent with your user's rights."
        );
    }
    if open && running.addr.ip().is_loopback() {
        open_browser(&running.url());
        println!("Opening the page in your browser (--no-open disables this).");
    } else {
        println!("Open the URL and sign in with the username and password you set locally.");
    }
    println!("Ctrl+C stops it.");
    tokio::signal::ctrl_c()
        .await
        .map_err(|error| format!("cannot wait for Ctrl+C: {error}"))?;
    drop(running);
    Ok(())
}

/// Bind, check that an account exists, and start accepting. Returns once the listener is live.
pub fn start(options: Options) -> Result<Running, String> {
    // The pre-account build kept a shared bearer secret here. Accounts replaced it; leaving an
    // old secret on disk would only invite it back.
    let legacy = vikram_runtime::config::vikram_home().join("web.token");
    if legacy.is_file() {
        let _ = std::fs::remove_file(&legacy);
    }
    let store = Store::open(&vikram_runtime::config::database_path())
        .map_err(|error| format!("cannot open the store: {error}"))?;
    start_with_store(options, store)
}

pub fn start_with_store(options: Options, store: Store) -> Result<Running, String> {
    validate(&options)?;
    let users = store
        .list_users()
        .map_err(|error| format!("cannot read the user store: {error}"))?;
    let eligible = users
        .iter()
        .filter(|user| user.has_password && options.usage_mode.allows(&user.role))
        .count();
    if eligible == 0 {
        return Err(format!(
            "no account can sign in in `{}` mode ({}). Create one locally:\n  \
             vikram users new alice --role {}\nThen run `vikram web` again.",
            options.usage_mode.as_str(),
            options.usage_mode.description(),
            if options.usage_mode == UsageMode::Users {
                "user"
            } else {
                "owner"
            }
        ));
    }
    let tls = match (&options.tls_cert, &options.tls_key) {
        (Some(cert), Some(key)) => Some(Arc::new(build_tls(cert, key)?)),
        _ => None,
    };
    let bind = bind_address(&options)?;
    let listener =
        TcpListener::bind(bind).map_err(|error| format!("cannot bind {bind}: {error}"))?;
    let addr = listener
        .local_addr()
        .map_err(|error| format!("cannot read the listening address: {error}"))?;
    listener
        .set_nonblocking(true)
        .map_err(|error| format!("cannot configure the listener: {error}"))?;

    let settings_path = options
        .settings_path
        .clone()
        .unwrap_or_else(vikram_runtime::config::config_path);
    let accounts_root = options
        .accounts_root
        .clone()
        .unwrap_or_else(|| vikram_runtime::config::vikram_home().join("accounts"));
    let state = Arc::new(State {
        options,
        tls,
        settings_path,
        accounts_root,
        stop: Arc::new(AtomicBool::new(false)),
        store,
        sessions: Mutex::new(HashMap::new()),
        ptys: Mutex::new(HashMap::new()),
    });
    let accept_state = state.clone();
    let accept = thread::spawn(move || {
        while !accept_state.stop.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((stream, _peer)) => {
                    let _ = stream.set_nonblocking(false);
                    let connection_state = accept_state.clone();
                    thread::spawn(move || serve(stream, connection_state));
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
    });
    Ok(Running {
        addr,
        state,
        accept: Some(accept),
    })
}

/// Refuse configurations that would put an agent on the network without a secret transport.
fn validate(options: &Options) -> Result<(), String> {
    match (&options.tls_cert, &options.tls_key) {
        (Some(_), None) => return Err("--tls-cert needs --tls-key".to_owned()),
        (None, Some(_)) => return Err("--tls-key needs --tls-cert".to_owned()),
        _ => {}
    }
    if !listen_is_loopback(&options.listen)? {
        if !options.public {
            return Err(format!(
                "refusing to listen on `{}` without --public; loopback is the default",
                options.listen
            ));
        }
        if options.tls_cert.is_none() && !options.trust_proxy {
            return Err(
                "--public needs TLS (--tls-cert/--tls-key) or --trust-proxy behind a TLS \
                 reverse proxy"
                    .to_owned(),
            );
        }
    }
    if !options.listen.is_empty() && options.listen.chars().any(char::is_whitespace) {
        return Err("--listen cannot contain whitespace".to_owned());
    }
    if vikram_contracts::PermissionMode::parse(&options.user_permission).is_none() {
        return Err(format!(
            "unknown --user-permission `{}`; use a permission method such as ask, plan, \
             accept-edit, auto, auto-safe, unattended, bypass or allow",
            options.user_permission
        ));
    }
    Ok(())
}

fn listen_is_loopback(listen: &str) -> Result<bool, String> {
    if listen.eq_ignore_ascii_case("localhost") {
        return Ok(true);
    }
    let ip: IpAddr = listen
        .parse()
        .map_err(|_| format!("`{listen}` is not an IP address or `localhost`"))?;
    Ok(ip.is_loopback())
}

fn bind_address(options: &Options) -> Result<SocketAddr, String> {
    let mut resolved = (options.listen.as_str(), options.port)
        .to_socket_addrs()
        .map_err(|error| format!("cannot resolve `{}`: {error}", options.listen))?;
    resolved
        .next()
        .ok_or_else(|| format!("`{}` resolved to no address", options.listen))
}

fn random_hex(bytes: usize) -> String {
    use rand::RngCore;
    let mut buffer = vec![0u8; bytes];
    rand::rng().fill_bytes(&mut buffer);
    let mut text = String::with_capacity(bytes * 2);
    for byte in buffer {
        text.push_str(&format!("{byte:02x}"));
    }
    text
}

fn build_tls(cert_path: &Path, key_path: &Path) -> Result<rustls::ServerConfig, String> {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let cert_text = std::fs::read_to_string(cert_path)
        .map_err(|error| format!("cannot read {}: {error}", cert_path.display()))?;
    let key_text = std::fs::read_to_string(key_path)
        .map_err(|error| format!("cannot read {}: {error}", key_path.display()))?;

    let certs: Vec<rustls::pki_types::CertificateDer<'static>> =
        pem_blocks(&cert_text, "CERTIFICATE")
            .into_iter()
            .map(rustls::pki_types::CertificateDer::from)
            .collect();
    if certs.is_empty() {
        return Err(format!("{} has no CERTIFICATE block", cert_path.display()));
    }
    let key = if let Some(der) = pem_blocks(&key_text, "PRIVATE KEY").into_iter().next() {
        rustls::pki_types::PrivateKeyDer::Pkcs8(rustls::pki_types::PrivatePkcs8KeyDer::from(der))
    } else if let Some(der) = pem_blocks(&key_text, "RSA PRIVATE KEY").into_iter().next() {
        rustls::pki_types::PrivateKeyDer::Pkcs1(rustls::pki_types::PrivatePkcs1KeyDer::from(der))
    } else if let Some(der) = pem_blocks(&key_text, "EC PRIVATE KEY").into_iter().next() {
        rustls::pki_types::PrivateKeyDer::Sec1(rustls::pki_types::PrivateSec1KeyDer::from(der))
    } else {
        return Err(format!(
            "{} has no PRIVATE KEY, RSA PRIVATE KEY, or EC PRIVATE KEY block",
            key_path.display()
        ));
    };

    rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .map_err(|error| format!("TLS certificate/key rejected: {error}"))
}

fn pem_blocks(text: &str, label: &str) -> Vec<Vec<u8>> {
    use base64::Engine;
    let begin = format!("-----BEGIN {label}-----");
    let end = format!("-----END {label}-----");
    let mut blocks = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find(&begin) {
        let after = &rest[start + begin.len()..];
        let Some(stop) = after.find(&end) else {
            break;
        };
        let body: String = after[..stop]
            .chars()
            .filter(|character| !character.is_whitespace())
            .collect();
        if let Ok(der) = base64::engine::general_purpose::STANDARD.decode(body) {
            blocks.push(der);
        }
        rest = &after[stop + end.len()..];
    }
    blocks
}

/// A stream the WebSocket layer can drive and whose timeouts we can still change.
trait WebStream: Read + Write {
    fn read_timeout(&self, timeout: Option<Duration>) -> std::io::Result<()>;
    fn write_timeout(&self, timeout: Option<Duration>) -> std::io::Result<()>;
}

impl WebStream for TcpStream {
    fn read_timeout(&self, timeout: Option<Duration>) -> std::io::Result<()> {
        self.set_read_timeout(timeout)
    }

    fn write_timeout(&self, timeout: Option<Duration>) -> std::io::Result<()> {
        self.set_write_timeout(timeout)
    }
}

struct TlsStream {
    inner: rustls::StreamOwned<rustls::ServerConnection, TcpStream>,
}

impl Read for TlsStream {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        self.inner.read(buffer)
    }
}

impl Write for TlsStream {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        self.inner.write(buffer)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

impl WebStream for TlsStream {
    fn read_timeout(&self, timeout: Option<Duration>) -> std::io::Result<()> {
        self.inner.sock.set_read_timeout(timeout)
    }

    fn write_timeout(&self, timeout: Option<Duration>) -> std::io::Result<()> {
        self.inner.sock.set_write_timeout(timeout)
    }
}

/// Bytes already read while parsing the request, replayed before the socket.
struct Prefixed<S> {
    prefix: Vec<u8>,
    offset: usize,
    inner: S,
}

impl<S> Prefixed<S> {
    fn new(inner: S, prefix: Vec<u8>) -> Self {
        Self {
            prefix,
            offset: 0,
            inner,
        }
    }
}

impl<S: Read> Read for Prefixed<S> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        if self.offset < self.prefix.len() {
            let available = &self.prefix[self.offset..];
            let take = available.len().min(buffer.len());
            buffer[..take].copy_from_slice(&available[..take]);
            self.offset += take;
            return Ok(take);
        }
        self.inner.read(buffer)
    }
}

impl<S: Write> Write for Prefixed<S> {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        self.inner.write(buffer)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

impl<S: WebStream> WebStream for Prefixed<S> {
    fn read_timeout(&self, timeout: Option<Duration>) -> std::io::Result<()> {
        self.inner.read_timeout(timeout)
    }

    fn write_timeout(&self, timeout: Option<Duration>) -> std::io::Result<()> {
        self.inner.write_timeout(timeout)
    }
}

fn serve(stream: TcpStream, state: Arc<State>) {
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(15)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
    if let Some(config) = state.tls.clone() {
        if let Ok(connection) = rustls::ServerConnection::new(config) {
            let stream = TlsStream {
                inner: rustls::StreamOwned::new(connection, stream),
            };
            let _ = handle(stream, state);
        }
        return;
    }
    let _ = handle(stream, state);
}

#[derive(Debug)]
struct Request {
    method: String,
    path: String,
    query: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Request {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }

    fn form(&self, name: &str) -> Option<String> {
        let text = std::str::from_utf8(&self.body).ok()?;
        text.split('&').find_map(|pair| {
            let (key, value) = pair.split_once('=')?;
            if percent_decode(key) == name {
                Some(percent_decode(value))
            } else {
                None
            }
        })
    }
}

fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'+' => {
                out.push(b' ');
                index += 1;
            }
            b'%' if index + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[index + 1..index + 3]).unwrap_or("");
                match u8::from_str_radix(hex, 16) {
                    Ok(byte) => {
                        out.push(byte);
                        index += 3;
                    }
                    Err(_) => {
                        out.push(b'%');
                        index += 1;
                    }
                }
            }
            byte => {
                out.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn read_request<S: Read>(stream: &mut S) -> Result<(Request, Vec<u8>), String> {
    let mut buffer = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    let header_end = loop {
        if let Some(position) = find(&buffer, b"\r\n\r\n") {
            break position;
        }
        if buffer.len() > MAX_HEADER {
            return Err("request headers are too large".to_owned());
        }
        let read = stream
            .read(&mut chunk)
            .map_err(|error| format!("cannot read the request: {error}"))?;
        if read == 0 {
            return Err("the connection closed before a request arrived".to_owned());
        }
        buffer.extend_from_slice(&chunk[..read]);
    };

    let head = String::from_utf8_lossy(&buffer[..header_end]);
    let mut lines = head.split("\r\n");
    let request_line = lines.next().unwrap_or_default();
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_ascii_uppercase();
    let target = parts.next().unwrap_or_default();
    if method.is_empty() || target.is_empty() {
        return Err("malformed request line".to_owned());
    }
    let (path, query) = match target.split_once('?') {
        Some((path, query)) => (path.to_owned(), query.to_owned()),
        None => (target.to_owned(), String::new()),
    };
    let mut headers = Vec::new();
    for line in lines {
        if line.is_empty() {
            continue;
        }
        if let Some((key, value)) = line.split_once(':') {
            headers.push((key.trim().to_ascii_lowercase(), value.trim().to_owned()));
        }
    }

    let length = headers
        .iter()
        .find(|(key, _)| key == "content-length")
        .and_then(|(_, value)| value.parse::<usize>().ok())
        .unwrap_or(0);
    if length > MAX_BODY {
        return Err("request body is too large".to_owned());
    }
    let mut rest = buffer[header_end + 4..].to_vec();
    while rest.len() < length {
        let read = stream
            .read(&mut chunk)
            .map_err(|error| format!("cannot read the request body: {error}"))?;
        if read == 0 {
            return Err("the connection closed mid-body".to_owned());
        }
        rest.extend_from_slice(&chunk[..read]);
    }
    let body = rest[..length].to_vec();
    let leftover = rest[length..].to_vec();

    Ok((
        Request {
            method,
            path,
            query,
            headers,
            body,
        },
        leftover,
    ))
}

fn handle<S: WebStream>(mut stream: S, state: Arc<State>) -> Result<(), String> {
    let (request, leftover) = read_request(&mut stream)?;

    if !host_allowed(&request, &state) {
        return write_response(
            &mut stream,
            403,
            "Forbidden",
            "text/plain; charset=utf-8",
            &[],
            b"host not allowed; restart `vikram web` with --allow-host <host>\n",
        );
    }

    match (request.method.as_str(), request.path.as_str()) {
        ("GET", "/healthz") => write_response(
            &mut stream,
            200,
            "OK",
            "text/plain; charset=utf-8",
            &[("Cache-Control", "no-store".to_owned())],
            b"ok\n",
        ),
        ("GET", "/") => {
            if session_for(&request, &state).is_some() {
                write_response(
                    &mut stream,
                    200,
                    "OK",
                    "text/html; charset=utf-8",
                    &page_headers(),
                    INDEX_HTML,
                )
            } else {
                write_login(&mut stream, None)
            }
        }
        ("POST", "/auth") => login(&mut stream, &request, &state),
        ("GET", "/admin") => admin_get(&mut stream, &request, &state),
        ("POST", "/admin/account") => admin_account(&mut stream, &request, &state),
        ("POST", "/admin/mode") => admin_mode(&mut stream, &request, &state),
        ("POST", "/admin/server") => admin_server(&mut stream, &request, &state),
        ("GET", path) if path.starts_with("/assets/") => {
            let asset = match path {
                "/assets/xterm.js" => Some(("text/javascript; charset=utf-8", XTERM_JS)),
                "/assets/xterm.css" => Some(("text/css; charset=utf-8", XTERM_CSS)),
                "/assets/addon-fit.js" => Some(("text/javascript; charset=utf-8", ADDON_FIT_JS)),
                "/assets/app.js" => Some(("text/javascript; charset=utf-8", APP_JS)),
                _ => None,
            };
            match asset {
                Some((kind, bytes)) => write_response(
                    &mut stream,
                    200,
                    "OK",
                    kind,
                    &[("Cache-Control", "public, max-age=86400".to_owned())],
                    bytes,
                ),
                None => write_response(
                    &mut stream,
                    404,
                    "Not Found",
                    "text/plain; charset=utf-8",
                    &[],
                    b"not found\n",
                ),
            }
        }
        ("GET", "/ws") => {
            let Some(session) = session_for(&request, &state) else {
                return write_response(
                    &mut stream,
                    401,
                    "Unauthorized",
                    "text/plain; charset=utf-8",
                    &[("Cache-Control", "no-store".to_owned())],
                    b"sign in first\n",
                );
            };
            if !origin_allowed(&request, &state) {
                return write_response(
                    &mut stream,
                    403,
                    "Forbidden",
                    "text/plain; charset=utf-8",
                    &[],
                    b"origin not allowed\n",
                );
            }
            upgrade(stream, leftover, request, state, session)
        }
        _ => write_response(
            &mut stream,
            404,
            "Not Found",
            "text/plain; charset=utf-8",
            &[],
            b"not found\n",
        ),
    }
}

fn page_headers() -> Vec<(&'static str, String)> {
    vec![
        ("Cache-Control", "no-store".to_owned()),
        ("X-Content-Type-Options", "nosniff".to_owned()),
        ("X-Frame-Options", "DENY".to_owned()),
        ("Referrer-Policy", "no-referrer".to_owned()),
        (
            "Content-Security-Policy",
            "default-src 'none'; script-src 'self'; style-src 'self' 'unsafe-inline'; \
             connect-src 'self'; img-src 'self' data:; font-src 'self'"
                .to_owned(),
        ),
    ]
}

fn write_login<S: Write>(stream: &mut S, message: Option<&str>) -> Result<(), String> {
    let message =
        message.unwrap_or("Sign in with the username and password printed by `vikram web`.");
    let page = format!(
        r#"<!doctype html>
<html lang="en"><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>vikram web</title>
<style>
  html,body{{margin:0;height:100%;background:#141414;color:#e6e6e6;
    font-family:ui-sans-serif,system-ui,sans-serif;display:grid;place-items:center}}
  form{{width:min(360px,88vw);border:1px solid #3a3a3a;border-radius:8px;padding:22px;background:#1d1d1d}}
  h1{{font-size:16px;margin:0 0 6px;color:#ff9f1c;font-weight:600;letter-spacing:.02em}}
  p{{margin:0 0 14px;font-size:13px;line-height:1.5;color:#b9b9b9}}
  input{{width:100%;box-sizing:border-box;padding:9px 10px;border-radius:6px;border:1px solid #4a4a4a;
    background:#141414;color:#e6e6e6;font:inherit;font-family:ui-monospace,monospace}}
  input + input{{margin-top:9px}}
  button{{margin-top:12px;width:100%;padding:9px 10px;border-radius:6px;border:1px solid #5a5a5a;
    background:#2a2a2a;color:#e6e6e6;font:inherit;cursor:pointer}}
  button:hover{{background:#333}}
</style></head>
<body><form method="post" action="/auth">
  <h1>vikram web</h1>
  <p>{message}</p>
  <input type="text" name="username" autocomplete="username" placeholder="username" autofocus required>
  <input type="password" name="password" autocomplete="current-password" placeholder="password" required>
  <button type="submit">Sign in</button>
</form></body></html>
"#
    );
    write_response(
        stream,
        200,
        "OK",
        "text/html; charset=utf-8",
        &page_headers(),
        page.as_bytes(),
    )
}

/// A deliberately valid-looking verifier for an unknown username, so a failed login costs the
/// same PBKDF2 work whether the account exists or not.
const DUMMY_SALT: &str = "00000000000000000000000000000000";
const DUMMY_HASH: &str = "0000000000000000000000000000000000000000000000000000000000000000";

fn login<S: Write>(stream: &mut S, request: &Request, state: &State) -> Result<(), String> {
    // Signing in sets a cookie, so a foreign page must not be able to do it for a victim: the
    // console's other mutating routes already check the Origin, and login was the one that did
    // not. A browser that sends no Origin (curl, the test client) still signs in.
    if !origin_allowed(request, state) {
        return write_response(
            stream,
            403,
            "Forbidden",
            "text/plain; charset=utf-8",
            &[],
            b"origin not allowed\n",
        );
    }
    let username = request.form("username").unwrap_or_default();
    let password = request.form("password").unwrap_or_default();
    let credential = state
        .store
        .find_user_credential(username.trim())
        .map_err(|error| format!("cannot read the user store: {error}"))?;
    let (salt, hash, iterations) = match &credential {
        Some(credential) => (
            credential.password_salt.as_str(),
            credential.password_hash.as_str(),
            credential.password_iters,
        ),
        None => (DUMMY_SALT, DUMMY_HASH, password::ITERATIONS),
    };
    let password_ok = password::verify(&password, salt, hash, iterations);
    let username_ok = credential
        .as_ref()
        .map(|credential| constant_time_eq(username.trim(), &credential.user.name))
        .unwrap_or(false);

    match credential {
        Some(credential) if password_ok && username_ok => {
            if !state.options.usage_mode.allows(&credential.user.role) {
                thread::sleep(Duration::from_millis(250));
                return write_login(
                    stream,
                    Some(&format!(
                        "This account cannot sign in in `{}` mode.",
                        state.options.usage_mode.as_str()
                    )),
                );
            }
            let now = vikram_runtime::types::now_ms();
            let sid = random_hex(32);
            {
                let mut sessions = state
                    .sessions
                    .lock()
                    .unwrap_or_else(|error| error.into_inner());
                sessions.retain(|_, session| session.expires_ms > now);
                sessions.insert(
                    sid.clone(),
                    Session {
                        user: credential.user.id.as_str().to_owned(),
                        name: credential.user.name.clone(),
                        role: credential.user.role.clone(),
                        expires_ms: now + SESSION_TTL_MS,
                    },
                );
            }
            let secure = state.tls.is_some() || state.options.trust_proxy;
            let cookie = format!(
                "{COOKIE}={sid}; HttpOnly; SameSite=Strict; Path=/; Max-Age=604800{}",
                if secure { "; Secure" } else { "" }
            );
            write_response(
                stream,
                303,
                "See Other",
                "text/plain; charset=utf-8",
                &[
                    ("Location", "/".to_owned()),
                    ("Set-Cookie", cookie),
                    ("Cache-Control", "no-store".to_owned()),
                ],
                b"",
            )
        }
        _ => {
            // A short, fixed delay makes an online guessing loop cost something without turning a
            // correct login into a waiting game.
            thread::sleep(Duration::from_millis(250));
            write_login(stream, Some("That username or password is not correct."))
        }
    }
}

fn cookie_value<'a>(header: &'a str, name: &str) -> Option<&'a str> {
    header.split(';').find_map(|pair| {
        let (key, value) = pair.split_once('=')?;
        if key.trim() == name {
            Some(value.trim())
        } else {
            None
        }
    })
}

/// The session behind this request's cookie, or `None` when it is expired, gone, or no longer
/// backed by an account. The store is authoritative: a cookie records who signed in, not what
/// the account is now. A role change, a password reset or a removal therefore takes effect on the
/// next request instead of at cookie expiry, and the role used to gate `/admin` is always the
/// current one.
fn session_for(request: &Request, state: &State) -> Option<Session> {
    let sid = cookie_value(request.header("cookie")?, COOKIE)?;
    let now = vikram_runtime::types::now_ms();
    let session = {
        let mut sessions = state
            .sessions
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        match sessions.get(sid) {
            Some(session) if session.expires_ms > now => session.clone(),
            Some(_) => {
                sessions.remove(sid);
                return None;
            }
            None => return None,
        }
    };
    let user = match state
        .store
        .get_user(&vikram_contracts::UserId::new(session.user.clone()))
    {
        Ok(Some(user)) => user,
        // Fail closed: a store that cannot answer or an account that is gone ends the session.
        // An operator who removed the account (from the console or the local CLI) expects the
        // browser to lose it too.
        Ok(None) | Err(_) => {
            let mut sessions = state
                .sessions
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            sessions.remove(sid);
            return None;
        }
    };
    let refreshed = Session {
        user: session.user,
        name: user.name,
        role: user.role,
        expires_ms: session.expires_ms,
    };
    let mut sessions = state
        .sessions
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    sessions.insert(sid.to_owned(), refreshed.clone());
    Some(refreshed)
}

fn write_redirect<S: Write>(stream: &mut S, location: &str) -> Result<(), String> {
    write_response(
        stream,
        303,
        "See Other",
        "text/plain; charset=utf-8",
        &[
            ("Location", location.to_owned()),
            ("Cache-Control", "no-store".to_owned()),
        ],
        b"",
    )
}

fn admin_get<S: Write>(stream: &mut S, request: &Request, state: &State) -> Result<(), String> {
    let Some(session) = session_for(request, state) else {
        return write_redirect(stream, "/");
    };
    if session.role != "owner" {
        return write_response(
            stream,
            403,
            "Forbidden",
            "text/plain; charset=utf-8",
            &[],
            b"the console is for owner accounts\n",
        );
    }
    let page = admin_page(state, notice_text(&request.query).as_deref())?;
    write_response(
        stream,
        200,
        "OK",
        "text/html; charset=utf-8",
        &page_headers(),
        page.as_bytes(),
    )
}

fn admin_guard<S: Write>(
    stream: &mut S,
    request: &Request,
    state: &State,
) -> Result<Option<Session>, String> {
    let Some(session) = session_for(request, state) else {
        write_redirect(stream, "/")?;
        return Ok(None);
    };
    if session.role != "owner" {
        write_response(
            stream,
            403,
            "Forbidden",
            "text/plain; charset=utf-8",
            &[],
            b"the console is for owner accounts\n",
        )?;
        return Ok(None);
    }
    // SameSite already blocks a cross-site form; the Origin check is the second lock.
    if !origin_allowed(request, state) {
        write_response(
            stream,
            403,
            "Forbidden",
            "text/plain; charset=utf-8",
            &[],
            b"origin not allowed\n",
        )?;
        return Ok(None);
    }
    Ok(Some(session))
}

fn admin_account<S: Write>(stream: &mut S, request: &Request, state: &State) -> Result<(), String> {
    let Some(session) = admin_guard(stream, request, state)? else {
        return Ok(());
    };
    let action = request.form("action").unwrap_or_default();
    match admin_account_action(&action, request, state, &session) {
        Ok(code) => write_redirect(stream, &format!("/admin?ok={code}")),
        Err(code) => write_redirect(stream, &format!("/admin?err={code}")),
    }
}

/// End every browser session belonging to `user`. The next request on that cookie signs in again.
fn revoke_sessions(state: &State, user: &str) {
    let mut sessions = state
        .sessions
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    sessions.retain(|_, session| session.user != user);
}

/// Kill the account's terminal, if it has one. Used when a change makes the running child wrong
/// (a new role posture) or impossible (the account is gone).
fn drop_pty(state: &State, user: &str) {
    let removed = state
        .ptys
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .remove(user);
    if let Some(pty) = removed {
        pty.kill();
    }
}

fn admin_account_action(
    action: &str,
    request: &Request,
    state: &State,
    session: &Session,
) -> Result<&'static str, &'static str> {
    let field = |name: &str| request.form(name).unwrap_or_default();
    let now = vikram_runtime::types::now_ms();
    match action {
        "add" => {
            let name = field("name");
            let name = name.trim();
            if name.is_empty() {
                return Err("name");
            }
            if state
                .store
                .find_user_by_name(name)
                .map_err(|_| "store")?
                .is_some()
            {
                return Err("name-taken");
            }
            let role = match field("role").as_str() {
                "owner" => "owner",
                "user" => "user",
                _ => return Err("role"),
            };
            let password = field("password");
            let verifier = crate::password::hash_with(&password, state.options.password_iterations)
                .map_err(|_| "password")?;
            let user = state
                .store
                .create_user_with_role(name, role, now)
                .map_err(|_| "store")?;
            state
                .store
                .set_user_password(
                    &user.id,
                    &verifier.salt,
                    &verifier.hash,
                    verifier.iterations,
                    Some(role),
                    now,
                )
                .map_err(|_| "store")?;
            Ok("added")
        }
        "passwd" => {
            let id = vikram_contracts::UserId::new(field("id"));
            let user = state
                .store
                .get_user(&id)
                .map_err(|_| "store")?
                .ok_or("account")?;
            let password = field("password");
            let verifier = crate::password::hash_with(&password, state.options.password_iterations)
                .map_err(|_| "password")?;
            state
                .store
                .set_user_password(
                    &user.id,
                    &verifier.salt,
                    &verifier.hash,
                    verifier.iterations,
                    None,
                    now,
                )
                .map_err(|_| "store")?;
            // The old password may be why the reset was needed. Every browser session for the
            // account signs in again with the new one.
            revoke_sessions(state, user.id.as_str());
            Ok("password")
        }
        "role" => {
            let role = match field("role").as_str() {
                "owner" => "owner",
                "user" => "user",
                _ => return Err("role"),
            };
            let id = vikram_contracts::UserId::new(field("id"));
            let users = state.store.list_users().map_err(|_| "store")?;
            let target = users.iter().find(|user| user.id == id).ok_or("account")?;
            // Demoting yourself would take away the console you are using; removal refuses the
            // same thing for the same reason.
            if id.as_str() == session.user && role != target.role {
                return Err("self");
            }
            let owners = users.iter().filter(|user| user.role == "owner").count();
            if target.role == "owner" && role != "owner" && owners <= 1 {
                return Err("last-owner");
            }
            state
                .store
                .set_user_role(&id, role, now)
                .map_err(|_| "account")?;
            // The role picks the child's posture (`--permission`), so the running terminal keeps
            // the old one until it exits. End it; the next tab opens at the new posture.
            revoke_sessions(state, id.as_str());
            drop_pty(state, id.as_str());
            Ok("role")
        }
        "remove" => {
            let id = vikram_contracts::UserId::new(field("id"));
            if id.as_str() == session.user {
                return Err("self");
            }
            let users = state.store.list_users().map_err(|_| "store")?;
            let target = users.iter().find(|user| user.id == id).ok_or("account")?;
            let owners = users.iter().filter(|user| user.role == "owner").count();
            if target.role == "owner" && owners <= 1 {
                return Err("last-owner");
            }
            state.store.delete_user(&id).map_err(|_| "store")?;
            revoke_sessions(state, id.as_str());
            drop_pty(state, id.as_str());
            Ok("removed")
        }
        _ => Err("action"),
    }
}

fn admin_mode<S: Write>(stream: &mut S, request: &Request, state: &State) -> Result<(), String> {
    if admin_guard(stream, request, state)?.is_none() {
        return Ok(());
    }
    let Some(mode) = request
        .form("mode")
        .and_then(|value| UsageMode::parse(&value))
    else {
        return write_redirect(stream, "/admin?err=mode");
    };
    let mut config = load_settings(state)?;
    config.usage_mode = mode;
    save_settings(state, &config)?;
    write_redirect(stream, &format!("/admin?ok={}", mode.as_str()))
}

fn admin_server<S: Write>(stream: &mut S, request: &Request, state: &State) -> Result<(), String> {
    if admin_guard(stream, request, state)?.is_none() {
        return Ok(());
    }
    let field = |name: &str| request.form(name).unwrap_or_default();
    let listen = field("listen").trim().to_owned();
    let Ok(port) = field("port").trim().parse::<u16>() else {
        return write_redirect(stream, "/admin?err=server");
    };
    let tls_cert = optional_path(field("tls_cert"));
    let tls_key = optional_path(field("tls_key"));
    let allow_host = field("allow_host")
        .split(',')
        .map(str::trim)
        .filter(|host| !host.is_empty())
        .map(str::to_owned)
        .collect::<Vec<_>>();
    let user_permission = match field("user_permission").trim() {
        "" => "ask".to_owned(),
        value => value.to_owned(),
    };
    let next = WebConfig {
        listen: listen.clone(),
        port,
        public: !field("public").is_empty(),
        trust_proxy: !field("trust_proxy").is_empty(),
        tls_cert: tls_cert.clone(),
        tls_key: tls_key.clone(),
        allow_host: allow_host.clone(),
        user_permission: user_permission.clone(),
        open_browser: !field("open_browser").is_empty(),
    };
    let probe = Options {
        listen,
        port,
        public: next.public,
        trust_proxy: next.trust_proxy,
        tls_cert,
        tls_key,
        allow_host,
        command: None,
        user_permission,
        open_browser: next.open_browser,
        usage_mode: UsageMode::Owner,
        settings_path: None,
        password_iterations: 1,
        accounts_root: None,
    };
    if validate(&probe).is_err() {
        return write_redirect(stream, "/admin?err=server");
    }
    let mut config = load_settings(state)?;
    config.web = next;
    save_settings(state, &config)?;
    write_redirect(stream, "/admin?ok=server")
}

fn optional_path(value: String) -> Option<PathBuf> {
    let value = value.trim();
    if value.is_empty() {
        None
    } else {
        Some(PathBuf::from(value))
    }
}

fn load_settings(state: &State) -> Result<Config, String> {
    match std::fs::read_to_string(&state.settings_path) {
        Ok(text) => serde_json::from_str(&text)
            .map_err(|error| format!("cannot parse {}: {error}", state.settings_path.display())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Config::default()),
        Err(error) => Err(format!(
            "cannot read {}: {error}",
            state.settings_path.display()
        )),
    }
}

fn save_settings(state: &State, config: &Config) -> Result<(), String> {
    if let Some(parent) = state.settings_path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("cannot create {}: {error}", parent.display()))?;
    }
    let text = serde_json::to_string_pretty(config)
        .map_err(|error| format!("cannot encode settings: {error}"))?;
    let temporary = state.settings_path.with_extension("json.tmp");
    std::fs::write(&temporary, text.as_bytes())
        .map_err(|error| format!("cannot write {}: {error}", temporary.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&temporary, std::fs::Permissions::from_mode(0o600));
    }
    std::fs::rename(&temporary, &state.settings_path)
        .map_err(|error| format!("cannot replace {}: {error}", state.settings_path.display()))
}

fn notice_text(query: &str) -> Option<String> {
    let (key, code) = query
        .split('&')
        .find_map(|pair| pair.split_once('='))
        .unwrap_or(("", ""));
    let text = match (key, code) {
        ("ok", "added") => "Account created.",
        ("ok", "password") => "Password updated.",
        ("ok", "role") => "Role updated.",
        ("ok", "removed") => "Account removed.",
        ("ok", "owner") | ("ok", "team") | ("ok", "users") => {
            "Usage mode saved; restart `vikram web` to apply it."
        }
        ("ok", "server") => "Server settings saved; restart `vikram web` to apply them.",
        ("err", "name") => "A name is required.",
        ("err", "name-taken") => "A user with that name already exists.",
        ("err", "password") => "The password must be at least 8 characters.",
        ("err", "role") => "Choose a valid role.",
        ("err", "account") => "That account no longer exists.",
        ("err", "self") => "You cannot remove or demote the account you are signed in with.",
        ("err", "last-owner") => "The last owner cannot be removed or demoted.",
        ("err", "mode") => "Choose owner, team, or users.",
        ("err", "server") => "Those server settings are not valid together.",
        ("err", "action") => "Unknown action.",
        ("err", "store") => "The store could not be updated.",
        _ => return None,
    };
    Some(text.to_owned())
}

fn escape_html(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

const ADMIN_HTML: &str = r#"<!doctype html>
<html lang="en"><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>vikram console</title>
<style>
  :root { color-scheme: dark; }
  body{margin:0;background:#141414;color:#e6e6e6;font:14px/1.5 ui-sans-serif,system-ui,sans-serif}
  main{max-width:1050px;margin:0 auto;padding:24px 18px 60px}
  h1{font-size:18px;color:#ff9f1c;margin:0 0 4px}
  h2{font-size:14px;margin:28px 0 8px;color:#b9b9b9;text-transform:uppercase;letter-spacing:.08em}
  p{margin:6px 0 12px;color:#b9b9b9}
  .notice{border:1px solid #4a6a3a;background:#1d2a1a;color:#cfe6c4;padding:8px 10px;border-radius:6px}
  table{width:100%;border-collapse:collapse}
  th,td{text-align:left;padding:8px 6px;border-bottom:1px solid #2c2c2c;vertical-align:top}
  th{font-size:11px;text-transform:uppercase;letter-spacing:.06em;color:#8d8d8d}
  code{font-family:ui-monospace,monospace;color:#9cdcfe}
  form{display:inline-flex;gap:4px;margin:0 4px 4px 0;align-items:center}
  input,select,button{font:inherit;padding:6px 8px;border-radius:5px;border:1px solid #4a4a4a;background:#1d1d1d;color:#e6e6e6}
  input[type=password]{width:150px}
  input[type=text]{width:170px}
  button{cursor:pointer;background:#2a2a2a}
  button:hover{background:#343434}
  button.danger{border-color:#7a3a3a;color:#ffb4b4}
  .grid{display:grid;grid-template-columns:repeat(auto-fit,minmax(230px,1fr));gap:10px;align-items:end}
  .grid label{display:flex;flex-direction:column;gap:4px;font-size:12px;color:#b9b9b9}
  .check{flex-direction:row;align-items:center;gap:8px;margin-top:18px}
  .hint{font-size:12px;color:#8d8d8d}
  a{color:#61afef}
</style></head>
<body><main>
<h1>vikram console</h1>
<p class="hint">Owner-only. Account changes apply immediately; mode and server changes apply on the
next <code>vikram web</code> start.</p>
__NOTICE__
<h2>Usage mode</h2>
<p>__MODE_DESC__</p>
<form method="post" action="/admin/mode">
  <select name="mode">__MODE_OPTIONS__</select>
  <button>Save mode</button>
</form>

<h2>Web server</h2>
<form method="post" action="/admin/server">
  <div class="grid">
    <label>Listen address<input type="text" name="listen" value="__LISTEN__"></label>
    <label>Port<input type="text" name="port" value="__PORT__"></label>
    <label>User posture<input type="text" name="user_permission" value="__USER_PERM__"></label>
    <label>Allowed hosts (comma separated)<input type="text" name="allow_host" value="__HOSTS__"></label>
    <label>TLS certificate path<input type="text" name="tls_cert" value="__CERT__"></label>
    <label>TLS key path<input type="text" name="tls_key" value="__KEY__"></label>
  </div>
  <label class="check"><input type="checkbox" name="public" __PUBLIC__> public (non-loopback) bind</label>
  <label class="check"><input type="checkbox" name="trust_proxy" __TRUST__> TLS is terminated by a reverse proxy</label>
  <label class="check"><input type="checkbox" name="open_browser" __OPEN__> open the page on launch</label>
  <button>Save server settings</button>
</form>

<h2>Accounts</h2>
<table>
<thead><tr><th>id</th><th>name</th><th>role</th><th>password</th><th>actions</th></tr></thead>
<tbody>__USERS__</tbody>
</table>
<form method="post" action="/admin/account">
  <input type="hidden" name="action" value="add">
  <input type="text" name="name" placeholder="username" required>
  <select name="role"><option value="user">user</option><option value="owner">owner</option></select>
  <input type="password" name="password" placeholder="password (8+)" required>
  <button>Add account</button>
</form>
<p class="hint">Accounts can also be created and repaired locally with <code>vikram users</code>.
Passwords are stored as salted PBKDF2 verifiers; the password itself is never written.</p>
</main></body></html>"#;

fn admin_page(state: &State, notice: Option<&str>) -> Result<String, String> {
    let config = load_settings(state)?;
    let users = state.store.list_users().map_err(|e| e.to_string())?;
    let notice = notice
        .map(|text| format!("<p class=\"notice\">{}</p>", escape_html(text)))
        .unwrap_or_default();
    let mut mode_options = String::new();
    for mode in UsageMode::ALL {
        mode_options.push_str(&format!(
            "<option value=\"{}\"{}>{}</option>",
            mode.as_str(),
            if mode == config.usage_mode {
                " selected"
            } else {
                ""
            },
            escape_html(mode.as_str())
        ));
    }
    let mut rows = String::new();
    for user in &users {
        let id = escape_html(user.id.as_str());
        let name = escape_html(&user.name);
        let role = escape_html(&user.role);
        let user_selected = if user.role == "user" { " selected" } else { "" };
        let owner_selected = if user.role == "owner" {
            " selected"
        } else {
            ""
        };
        rows.push_str(&format!(
            "<tr><td><code>{id}</code></td><td>{name}</td><td>{role}</td><td>{}</td><td>\
             <form method=\"post\" action=\"/admin/account\"><input type=\"hidden\" name=\"action\" \
             value=\"passwd\"><input type=\"hidden\" name=\"id\" value=\"{id}\"><input type=\"password\" \
             name=\"password\" placeholder=\"new password\" required><button>Reset</button></form>\
             <form method=\"post\" action=\"/admin/account\"><input type=\"hidden\" name=\"action\" \
             value=\"role\"><input type=\"hidden\" name=\"id\" value=\"{id}\"><select name=\"role\">\
             <option value=\"user\"{user_selected}>user</option>\
             <option value=\"owner\"{owner_selected}>owner</option></select><button>Set role</button></form>\
             <form method=\"post\" action=\"/admin/account\"><input type=\"hidden\" name=\"action\" \
             value=\"remove\"><input type=\"hidden\" name=\"id\" value=\"{id}\">\
             <button class=\"danger\">Remove</button></form></td></tr>",
            if user.has_password { "yes" } else { "no" },
        ));
    }
    let cert = config
        .web
        .tls_cert
        .as_ref()
        .map(|path| path.display().to_string())
        .unwrap_or_default();
    let key = config
        .web
        .tls_key
        .as_ref()
        .map(|path| path.display().to_string())
        .unwrap_or_default();
    Ok(ADMIN_HTML
        .replace("__NOTICE__", &notice)
        .replace(
            "__MODE_DESC__",
            &escape_html(config.usage_mode.description()),
        )
        .replace("__MODE_OPTIONS__", &mode_options)
        .replace("__LISTEN__", &escape_html(&config.web.listen))
        .replace("__PORT__", &config.web.port.to_string())
        .replace("__USER_PERM__", &escape_html(&config.web.user_permission))
        .replace("__HOSTS__", &escape_html(&config.web.allow_host.join(", ")))
        .replace("__CERT__", &escape_html(&cert))
        .replace("__KEY__", &escape_html(&key))
        .replace("__PUBLIC__", if config.web.public { "checked" } else { "" })
        .replace(
            "__TRUST__",
            if config.web.trust_proxy {
                "checked"
            } else {
                ""
            },
        )
        .replace(
            "__OPEN__",
            if config.web.open_browser {
                "checked"
            } else {
                ""
            },
        )
        .replace("__USERS__", &rows))
}

fn constant_time_eq(left: &str, right: &str) -> bool {
    let left = left.as_bytes();
    let right = right.as_bytes();
    if left.len() != right.len() {
        return false;
    }
    let mut difference = 0u8;
    for (a, b) in left.iter().zip(right) {
        difference |= a ^ b;
    }
    difference == 0
}

/// The host part of a `Host` or `Origin` value, without scheme, user info, or port.
fn host_only(value: &str) -> String {
    let value = value
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or(value);
    let value = value.split('/').next().unwrap_or(value);
    let value = value.rsplit('@').next().unwrap_or(value);
    let value = value.trim();
    if value.starts_with('[') {
        return value
            .split(']')
            .next()
            .map(|head| format!("{head}]"))
            .unwrap_or_else(|| value.to_owned());
    }
    value
        .split(':')
        .next()
        .unwrap_or(value)
        .to_ascii_lowercase()
}

fn allowed_hosts(state: &State) -> Vec<String> {
    let mut hosts = vec![
        "localhost".to_owned(),
        "127.0.0.1".to_owned(),
        "[::1]".to_owned(),
        "::1".to_owned(),
    ];
    if let Ok(ip) = state.options.listen.parse::<IpAddr>()
        && !ip.is_unspecified()
    {
        hosts.push(ip.to_string());
    }
    for host in &state.options.allow_host {
        hosts.push(host_only(host));
    }
    hosts.sort();
    hosts.dedup();
    hosts
}

fn host_allowed(request: &Request, state: &State) -> bool {
    let hosts = allowed_hosts(state);
    let Some(host) = request.header("host") else {
        // HTTP/1.1 requires Host. A client that omits it is not a browser and gets no page.
        return false;
    };
    hosts
        .iter()
        .any(|allowed| allowed.eq_ignore_ascii_case(&host_only(host)))
}

fn origin_allowed(request: &Request, state: &State) -> bool {
    let Some(origin) = request.header("origin") else {
        // Non-browser clients (the test client, curl) send no Origin; the token still applies.
        return true;
    };
    if origin.eq_ignore_ascii_case("null") {
        return false;
    }
    let hosts = allowed_hosts(state);
    hosts
        .iter()
        .any(|allowed| allowed.eq_ignore_ascii_case(&host_only(origin)))
}

fn write_response<S: Write>(
    stream: &mut S,
    status: u16,
    reason: &str,
    content_type: &str,
    extra: &[(&str, String)],
    body: &[u8],
) -> Result<(), String> {
    let mut head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    for (name, value) in extra {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str("\r\n");
    stream
        .write_all(head.as_bytes())
        .and_then(|()| stream.write_all(body))
        .and_then(|()| stream.flush())
        .map_err(|error| format!("cannot write the response: {error}"))
}

fn query_u16(query: &str, name: &str) -> Option<u16> {
    query.split('&').find_map(|pair| {
        let (key, value) = pair.split_once('=')?;
        if key == name {
            value.parse().ok()
        } else {
            None
        }
    })
}

#[derive(serde::Deserialize)]
struct Control {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    cols: Option<u16>,
    #[serde(default)]
    rows: Option<u16>,
}

fn upgrade<S: WebStream>(
    stream: S,
    leftover: Vec<u8>,
    request: Request,
    state: Arc<State>,
    session: Session,
) -> Result<(), String> {
    if !request
        .header("upgrade")
        .map(|value| value.eq_ignore_ascii_case("websocket"))
        .unwrap_or(false)
    {
        let mut conn = Prefixed::new(stream, leftover);
        return write_response(
            &mut conn,
            400,
            "Bad Request",
            "text/plain; charset=utf-8",
            &[],
            b"`/ws` needs a WebSocket upgrade\n",
        );
    }
    let Some(key) = request.header("sec-websocket-key") else {
        let mut conn = Prefixed::new(stream, leftover);
        return write_response(
            &mut conn,
            400,
            "Bad Request",
            "text/plain; charset=utf-8",
            &[],
            b"missing Sec-WebSocket-Key\n",
        );
    };
    if request.header("sec-websocket-version") != Some("13") {
        let mut conn = Prefixed::new(stream, leftover);
        return write_response(
            &mut conn,
            400,
            "Bad Request",
            "text/plain; charset=utf-8",
            &[],
            b"Sec-WebSocket-Version must be 13\n",
        );
    }

    let cols = query_u16(&request.query, "cols")
        .unwrap_or(120)
        .clamp(20, 500);
    let rows = query_u16(&request.query, "rows")
        .unwrap_or(40)
        .clamp(5, 300);

    let accept = tungstenite::handshake::derive_accept_key(key.as_bytes());
    let head = format!(
        "HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\
         Sec-WebSocket-Accept: {accept}\r\n\r\n"
    );
    let mut conn = Prefixed::new(stream, leftover);
    conn.write_all(head.as_bytes())
        .and_then(|()| conn.flush())
        .map_err(|error| format!("cannot complete the WebSocket handshake: {error}"))?;
    let _ = conn.read_timeout(Some(WS_POLL));
    let _ = conn.write_timeout(Some(Duration::from_secs(10)));
    let socket = WebSocket::from_raw_socket(conn, Role::Server, Some(WebSocketConfig::default()));
    bridge(socket, state, cols, rows, session)
}

/// Open the page on this machine. Best effort: a headless host has no opener, and that is not an
/// error worth failing a server over.
fn open_browser(url: &str) {
    #[cfg(target_os = "linux")]
    let (program, args) = ("xdg-open", vec![url.to_owned()]);
    #[cfg(target_os = "macos")]
    let (program, args) = ("open", vec![url.to_owned()]);
    #[cfg(target_os = "android")]
    let (program, args) = ("termux-open-url", vec![url.to_owned()]);
    #[cfg(windows)]
    let (program, args) = (
        "cmd",
        vec![
            "/C".to_owned(),
            "start".to_owned(),
            String::new(),
            url.to_owned(),
        ],
    );
    let _ = std::process::Command::new(program)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
}

/// The flags a web account's TUI gets. Owners keep the server's configured posture; users start
/// at `--user-permission` (default `ask`). This is a posture, not an OS sandbox: every account runs
/// as the same host user.
fn child_args(options: &Options, session: &Session) -> Vec<String> {
    if session.role == "owner" {
        Vec::new()
    } else {
        vec!["--permission".to_owned(), options.user_permission.clone()]
    }
}

#[cfg(unix)]
fn child_command(options: &Options, session: &Session) -> Result<CommandBuilder, String> {
    match options.command.as_deref() {
        Some(command) => {
            let mut builder = CommandBuilder::new("/bin/sh");
            builder.arg("-c");
            builder.arg(command);
            Ok(builder)
        }
        None => {
            let mut builder = CommandBuilder::new(
                std::env::current_exe()
                    .map_err(|error| format!("cannot find this binary: {error}"))?,
            );
            for argument in child_args(options, session) {
                builder.arg(argument);
            }
            Ok(builder)
        }
    }
}

#[cfg(windows)]
fn child_command(options: &Options, session: &Session) -> Result<CommandBuilder, String> {
    match options.command.as_deref() {
        Some(command) => {
            let mut builder = CommandBuilder::new("cmd.exe");
            builder.arg("/C");
            builder.arg(command);
            Ok(builder)
        }
        None => {
            let mut builder = CommandBuilder::new(
                std::env::current_exe()
                    .map_err(|error| format!("cannot find this binary: {error}"))?,
            );
            for argument in child_args(options, session) {
                builder.arg(argument);
            }
            Ok(builder)
        }
    }
}

/// How much output a detached session keeps for replay. A TUI repaints often, so this is hours of
/// ordinary work; past it the oldest bytes go, which can only cost the first frame after a
/// reattach.
const OUTPUT_CAP: usize = 8 * 1024 * 1024;

/// A detached session is kept this long. Output and input both refresh it, so a long turn keeps
/// its session even when nobody is looking at the tab.
const SESSION_IDLE_MS: u64 = 30 * 60 * 1000;

struct Output {
    log: Vec<u8>,
    subscribers: Vec<std::sync::mpsc::SyncSender<Arc<Vec<u8>>>>,
    truncated: bool,
}

/// One live TUI process and the bytes it has produced. Detaching a browser only removes a
/// subscriber; the child keeps running, and the next connection replays the log and continues.
struct PtySession {
    writer: Mutex<Box<dyn Write + Send>>,
    master: Mutex<Box<dyn MasterPty + Send>>,
    child: Mutex<Box<dyn Child + Send + Sync>>,
    output: Mutex<Output>,
    last_active_ms: AtomicU64,
    alive: AtomicBool,
    cols: AtomicU16,
    rows: AtomicU16,
}

impl PtySession {
    fn touch(&self) {
        self.last_active_ms
            .store(vikram_runtime::types::now_ms(), Ordering::Relaxed);
    }

    fn push(&self, chunk: &[u8]) {
        self.touch();
        let mut output = self.output.lock().unwrap_or_else(|e| e.into_inner());
        output.log.extend_from_slice(chunk);
        if output.log.len() > OUTPUT_CAP {
            let excess = output.log.len() - OUTPUT_CAP;
            output.log.drain(..excess);
            output.truncated = true;
        }
        let payload = Arc::new(chunk.to_vec());
        output.subscribers.retain(|sender| {
            !matches!(
                sender.try_send(payload.clone()),
                Err(std::sync::mpsc::TrySendError::Disconnected(_))
            )
        });
    }

    fn subscribe(&self) -> (Vec<u8>, bool, std::sync::mpsc::Receiver<Arc<Vec<u8>>>) {
        let (sender, receiver) = sync_channel(64);
        let mut output = self.output.lock().unwrap_or_else(|e| e.into_inner());
        let snapshot = output.log.clone();
        let truncated = output.truncated;
        output.subscribers.push(sender);
        self.touch();
        (snapshot, truncated, receiver)
    }

    fn write_input(&self, data: &[u8]) {
        self.touch();
        let mut writer = self.writer.lock().unwrap_or_else(|e| e.into_inner());
        let _ = writer.write_all(data).and_then(|()| writer.flush());
    }

    fn resize(&self, cols: u16, rows: u16) {
        self.cols.store(cols, Ordering::Relaxed);
        self.rows.store(rows, Ordering::Relaxed);
        let master = self.master.lock().unwrap_or_else(|e| e.into_inner());
        let _ = master.resize(PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        });
    }

    fn kill(&self) {
        self.alive.store(false, Ordering::Relaxed);
        let mut child = self.child.lock().unwrap_or_else(|e| e.into_inner());
        let _ = child.kill();
    }
}

/// The account's own Vikram home and workspace. Data written by one account is not visible to
/// another through Vikram, and provider settings are copied once so a fresh account still works.
/// This is separation of Vikram's state, not an OS sandbox: a shell command still runs as the host
/// user.
fn account_home(state: &State, session: &Session) -> Result<PathBuf, String> {
    account_home_in(
        &vikram_runtime::config::vikram_home(),
        &state.accounts_root,
        &session.user,
    )
}

/// A failure here must refuse the terminal rather than fall through: portable-pty would then run
/// the child in the operator's passwd home, which is the opposite of isolation.
fn account_home_in(base: &Path, accounts_root: &Path, user: &str) -> Result<PathBuf, String> {
    // Ids are generated by `UserId::generate`, so this only defends against a future caller that
    // passes a name or form value: nothing may traverse out of the accounts root.
    if user.is_empty()
        || !user
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_')
    {
        return Err(format!(
            "refusing an account id that is not a path segment: {user:?}"
        ));
    }
    let home = accounts_root.join(user);
    let workspace = home.join("workspace");
    std::fs::create_dir_all(&workspace)
        .map_err(|error| format!("cannot create {}: {error}", workspace.display()))?;
    // `create_dir_all` follows a symlink a sibling account may have pre-planted (same uid), which
    // would put this account's HOME wherever it points. Require real directories.
    for path in [&home, &workspace] {
        let meta = std::fs::symlink_metadata(path)
            .map_err(|error| format!("cannot inspect {}: {error}", path.display()))?;
        if !meta.is_dir() || meta.file_type().is_symlink() {
            return Err(format!(
                "{} is not a real directory; refusing to run this account there",
                path.display()
            ));
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // The same rule `ensure_home` applies to a runtime home: the account's state and the
        // files its tools write are its own. Both directories are re-tightened on every call so
        // an account home left group/world-readable by an older build is repaired.
        for path in [&home, &workspace] {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
                .map_err(|error| format!("cannot restrict {}: {error}", path.display()))?;
        }
    }
    for name in ["config.json", ".env"] {
        let from = base.join(name);
        let to = home.join(name);
        if from.is_file() && !to.exists() {
            std::fs::copy(&from, &to)
                .map_err(|error| format!("cannot copy settings into {}: {error}", to.display()))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&to, std::fs::Permissions::from_mode(0o600))
                    .map_err(|error| format!("cannot restrict {}: {error}", to.display()))?;
            }
        }
    }
    pin_workspace(&home.join("config.json"), &workspace)?;
    Ok(home)
}

/// Make the account's copied config name its own workspace.
///
/// The operator's `config.json` may carry an absolute `workspace_root`, and the runtime prefers
/// that key over the process directory — every account would then share one tree, whatever
/// `cwd` says. Rewriting it on each spawn also repairs an older build's copy and keeps a
/// deliberate operator setting from silently defeating the per-account workspace.
fn pin_workspace(config: &Path, workspace: &Path) -> Result<(), String> {
    if !config.is_file() {
        return Ok(());
    }
    let text = std::fs::read_to_string(config)
        .map_err(|error| format!("cannot read {}: {error}", config.display()))?;
    let mut value: serde_json::Value = serde_json::from_str(&text).unwrap_or_else(|_| {
        // A config the parser cannot read is not one the runtime would load either; replace it
        // with the one key that matters instead of leaving the account without a workspace pin.
        serde_json::json!({})
    });
    if !value.is_object() {
        value = serde_json::json!({});
    }
    let object = value
        .as_object_mut()
        .ok_or_else(|| format!("{} is not an object", config.display()))?;
    let pinned = workspace.to_string_lossy().to_string();
    if object.get("workspace_root").and_then(|root| root.as_str()) == Some(pinned.as_str()) {
        return Ok(());
    }
    object.insert(
        "workspace_root".to_owned(),
        serde_json::Value::String(pinned),
    );
    let text = serde_json::to_string_pretty(&value)
        .map_err(|error| format!("cannot write {}: {error}", config.display()))?;
    std::fs::write(config, text)
        .map_err(|error| format!("cannot write {}: {error}", config.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(config, std::fs::Permissions::from_mode(0o600))
            .map_err(|error| format!("cannot restrict {}: {error}", config.display()))?;
    }
    Ok(())
}

fn spawn_pty(
    state: &State,
    session: &Session,
    cols: u16,
    rows: u16,
) -> Result<Arc<PtySession>, String> {
    let pair = native_pty_system()
        .openpty(PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        })
        .map_err(|error| format!("cannot open a PTY: {error}"))?;
    let home = account_home(state, session)?;
    let mut command = child_command(&state.options, session)?;
    command.env("TERM", "xterm-256color");
    command.env("COLORTERM", "truecolor");
    command.env("VIKRAM_WEB", "1");
    command.env("VIKRAM_WEB_USER_ID", &session.user);
    command.env("VIKRAM_WEB_USER", &session.name);
    command.env("VIKRAM_WEB_ROLE", &session.role);
    command.env("VIKRAM_HOME", &home);
    // `vikram web` may itself have been started from a shell holding the operator's link
    // credential or a hub switch. An account must not inherit either: the token reaches the
    // owner-admin routes of whatever hub this server is attached to, and `VIKRAM_HUB=0` would
    // silently turn the account's own hub off.
    command.env_remove("VIKRAM_LINK_TOKEN");
    command.env_remove("VIKRAM_HUB");
    // These carry the machine's permission floor, not a credential: a host that forbade a
    // posture or pointed at its own requirements file must keep that floor for browser users
    // too, or an account's copied config could re-open a mode the operator banned.
    for name in [
        "VIKRAM_DISABLE_BYPASS",
        "VIKRAM_DISABLE_YOLO",
        "VIKRAM_DISABLE_AUTO_APPROVE",
        "VIKRAM_DISABLE_ALWAYS_ALLOW",
        "VIKRAM_ALLOWED_MODES",
        "VIKRAM_REQUIREMENTS",
    ] {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    command.cwd(home.join("workspace"));
    let child = pair
        .slave
        .spawn_command(command)
        .map_err(|error| format!("cannot start the terminal process: {error}"))?;
    drop(pair.slave);

    let master = pair.master;
    let writer = master
        .take_writer()
        .map_err(|error| format!("cannot write to the PTY: {error}"))?;
    let mut reader = master
        .try_clone_reader()
        .map_err(|error| format!("cannot read from the PTY: {error}"))?;
    let now = vikram_runtime::types::now_ms();
    let pty = Arc::new(PtySession {
        writer: Mutex::new(writer),
        master: Mutex::new(master),
        child: Mutex::new(child),
        output: Mutex::new(Output {
            log: Vec::new(),
            subscribers: Vec::new(),
            truncated: false,
        }),
        last_active_ms: AtomicU64::new(now),
        alive: AtomicBool::new(true),
        cols: AtomicU16::new(cols),
        rows: AtomicU16::new(rows),
    });
    let reader_session = pty.clone();
    thread::spawn(move || {
        let mut buffer = [0u8; 8192];
        loop {
            match reader.read(&mut buffer) {
                Ok(0) => break,
                Ok(read) => reader_session.push(&buffer[..read]),
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        reader_session.alive.store(false, Ordering::Relaxed);
        reader_session
            .output
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .subscribers
            .clear();
    });
    Ok(pty)
}

fn sweep_sessions(state: &State) {
    let now = vikram_runtime::types::now_ms();
    let mut ptys = state.ptys.lock().unwrap_or_else(|e| e.into_inner());
    ptys.retain(|_, pty| {
        let idle = now.saturating_sub(pty.last_active_ms.load(Ordering::Relaxed));
        if idle > SESSION_IDLE_MS {
            pty.kill();
            false
        } else {
            true
        }
    });
}

fn shutdown_sessions(state: &State) {
    let mut ptys = state.ptys.lock().unwrap_or_else(|e| e.into_inner());
    for (_, pty) in ptys.drain() {
        pty.kill();
    }
}

fn attach_pty(
    state: &State,
    session: &Session,
    cols: u16,
    rows: u16,
) -> Result<Arc<PtySession>, String> {
    sweep_sessions(state);
    let mut ptys = state.ptys.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(existing) = ptys.get(&session.user) {
        if existing.alive.load(Ordering::Relaxed) {
            existing.resize(cols, rows);
            existing.touch();
            return Ok(existing.clone());
        }
        ptys.remove(&session.user);
    }
    let spawned = spawn_pty(state, session, cols, rows)?;
    ptys.insert(session.user.clone(), spawned.clone());
    Ok(spawned)
}

fn bridge<S: WebStream>(
    mut socket: WebSocket<Prefixed<S>>,
    state: Arc<State>,
    cols: u16,
    rows: u16,
    session: Session,
) -> Result<(), String> {
    let pty = attach_pty(&state, &session, cols, rows)?;
    let (snapshot, truncated, incoming) = pty.subscribe();
    if truncated {
        // The log lost its beginning; a blank screen is better than a half-parsed one. The TUI
        // repaints on the next resize or key, and the replay below follows.
        let _ = socket.send(tungstenite::Message::Binary(
            b"\x1b[2J\x1b[H".to_vec().into(),
        ));
    }
    if !snapshot.is_empty() {
        let _ = socket.send(tungstenite::Message::Binary(snapshot.into()));
    }

    // A removal or role change made from another process (the local CLI) cannot kill this
    // socket the way the console does, so the bridge re-reads the account every few seconds and
    // hangs up when it is gone or changed role. The console path also kills the PTY, which ends
    // the socket immediately; this covers the rest.
    let mut checked_at = std::time::Instant::now();
    let mut open = true;
    while open && !state.stop.load(Ordering::Relaxed) {
        if checked_at.elapsed() >= Duration::from_secs(5) {
            checked_at = std::time::Instant::now();
            let current = state
                .store
                .get_user(&vikram_contracts::UserId::new(session.user.clone()))
                .ok()
                .flatten();
            let still_valid = current.is_some_and(|user| user.role == session.role);
            if !still_valid {
                break;
            }
        }
        let mut drained = false;
        loop {
            match incoming.try_recv() {
                Ok(chunk) => {
                    if socket
                        .send(tungstenite::Message::Binary((*chunk).clone().into()))
                        .is_err()
                    {
                        open = false;
                        break;
                    }
                    drained = true;
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    open = false;
                    break;
                }
            }
        }
        if !open {
            break;
        }
        if drained {
            continue;
        }
        match socket.read() {
            Ok(tungstenite::Message::Binary(data)) => pty.write_input(&data),
            Ok(tungstenite::Message::Text(text)) => {
                if let Ok(control) = serde_json::from_str::<Control>(&text)
                    && control.kind == "resize"
                {
                    let cols = control.cols.unwrap_or(cols).clamp(20, 500);
                    let rows = control.rows.unwrap_or(rows).clamp(5, 300);
                    pty.resize(cols, rows);
                }
            }
            Ok(tungstenite::Message::Ping(payload)) => {
                let _ = socket.send(tungstenite::Message::Pong(payload));
            }
            Ok(tungstenite::Message::Close(_)) => break,
            Ok(_) => {}
            Err(tungstenite::Error::Io(error))
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) => {}
            Err(tungstenite::Error::ConnectionClosed) | Err(tungstenite::Error::AlreadyClosed) => {
                break;
            }
            Err(_) => break,
        }
    }
    let _ = socket.close(None);
    Ok(())
}

#[cfg(test)]
mod web_tests {
    use super::*;
    use vikram_store::Store;

    struct Fixture {
        running: Running,
        store: Store,
        _dir: tempfile::TempDir,
    }

    fn options(command: &str) -> Options {
        Options {
            listen: "127.0.0.1".to_owned(),
            port: 0,
            command: Some(command.to_owned()),
            ..Options::default()
        }
    }

    fn fixture(command: &str) -> Fixture {
        fixture_mode(command, UsageMode::Owner)
    }

    fn fixture_mode(command: &str, mode: UsageMode) -> Fixture {
        let directory = tempfile::tempdir().expect("tempdir");
        let store = Store::open(&directory.path().join("vikram.sqlite")).expect("store");
        let user = store
            .create_user_with_role("vikram", "owner", 1)
            .expect("user");
        let verifier = crate::password::hash_with("test-password", 2_000).expect("hash");
        store
            .set_user_password(
                &user.id,
                &verifier.salt,
                &verifier.hash,
                verifier.iterations,
                Some("owner"),
                1,
            )
            .expect("password");
        let mut options = options(command);
        options.usage_mode = mode;
        options.settings_path = Some(directory.path().join("config.json"));
        options.accounts_root = Some(directory.path().join("accounts"));
        options.password_iterations = 1_000;
        let running = start_with_store(options, store.clone()).expect("start");
        Fixture {
            running,
            store,
            _dir: directory,
        }
    }

    fn add_user(store: &Store, name: &str, role: &str, password: &str) {
        let user = store
            .create_user_with_role(name, role, 1)
            .expect("create user");
        let verifier = crate::password::hash_with(password, 1_000).expect("hash");
        store
            .set_user_password(
                &user.id,
                &verifier.salt,
                &verifier.hash,
                verifier.iterations,
                Some(role),
                1,
            )
            .expect("password");
    }

    fn post_admin(addr: SocketAddr, path: &str, cookie: &str, body: &str) -> String {
        raw(
            addr,
            &format!(
                "POST {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nCookie: {COOKIE}={cookie}\r\n\
                 Content-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\n\
                 Connection: close\r\n\r\n{body}",
                body.len()
            ),
        )
    }

    fn raw(addr: SocketAddr, request: &str) -> String {
        let mut stream = TcpStream::connect(addr).expect("connect");
        stream
            .set_read_timeout(Some(Duration::from_secs(30)))
            .expect("read timeout");
        stream.write_all(request.as_bytes()).expect("write request");
        let mut response = String::new();
        let _ = stream.read_to_string(&mut response);
        response
    }

    fn get(addr: SocketAddr, target: &str, cookie: Option<&str>) -> String {
        let cookie = cookie
            .map(|value| format!("Cookie: {COOKIE}={value}\r\n"))
            .unwrap_or_default();
        raw(
            addr,
            &format!(
                "GET {target} HTTP/1.1\r\nHost: 127.0.0.1\r\n{cookie}Connection: close\r\n\r\n"
            ),
        )
    }

    fn login(addr: SocketAddr, user: &str, password: &str) -> String {
        let body = format!("username={user}&password={password}");
        raw(
            addr,
            &format!(
                "POST /auth HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: \
                 application/x-www-form-urlencoded\r\nContent-Length: {}\r\nConnection: \
                 close\r\n\r\n{body}",
                body.len()
            ),
        )
    }

    fn cookie_from(response: &str) -> String {
        response
            .lines()
            .find_map(|line| {
                let (key, value) = line.split_once(':')?;
                if !key.eq_ignore_ascii_case("set-cookie") {
                    return None;
                }
                value
                    .trim()
                    .strip_prefix("vikram_web=")
                    .map(|rest| rest.split(';').next().unwrap_or(rest).to_owned())
            })
            .unwrap_or_else(|| panic!("no session cookie in {response}"))
    }

    fn signed_in(addr: SocketAddr) -> String {
        let response = login(addr, "vikram", "test-password");
        assert!(response.starts_with("HTTP/1.1 303"), "{response}");
        cookie_from(&response)
    }

    fn websocket(addr: SocketAddr, cookie: &str, origin: Option<&str>) -> TcpStream {
        let origin = origin
            .map(|origin| format!("Origin: {origin}\r\n"))
            .unwrap_or_default();
        let mut stream = TcpStream::connect(addr).expect("connect");
        stream
            .set_read_timeout(Some(Duration::from_secs(30)))
            .expect("timeout");
        stream
            .write_all(
                format!(
                    "GET /ws?cols=80&rows=24 HTTP/1.1\r\nHost: 127.0.0.1\r\n\
                     Connection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\n\
                     Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n{origin}\
                     Cookie: {COOKIE}={cookie}\r\n\r\n"
                )
                .as_bytes(),
            )
            .expect("handshake");
        stream
    }

    fn read_head(stream: &mut TcpStream) -> String {
        let mut head = Vec::new();
        let mut byte = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            let read = stream.read(&mut byte).expect("read handshake");
            assert_eq!(read, 1, "connection closed during the handshake");
            head.push(byte[0]);
        }
        String::from_utf8_lossy(&head).into_owned()
    }

    #[test]
    fn comparison_is_exact() {
        assert!(constant_time_eq("abc", "abc"));
        assert!(!constant_time_eq("abc", "abd"));
        assert!(!constant_time_eq("abc", "abcd"));
        assert!(!constant_time_eq("", "a"));
    }

    #[test]
    fn hosts_and_origins_are_parsed_without_ports() {
        assert_eq!(host_only("http://localhost:7777"), "localhost");
        assert_eq!(
            host_only("https://vikram.example.com"),
            "vikram.example.com"
        );
        assert_eq!(host_only("127.0.0.1:9000"), "127.0.0.1");
        assert_eq!(host_only("[::1]:7777"), "[::1]");
    }

    #[test]
    fn public_bind_needs_a_secret_transport() {
        let mut options = Options {
            listen: "0.0.0.0".to_owned(),
            ..Options::default()
        };
        assert!(validate(&options).is_err());
        options.public = true;
        assert!(validate(&options).is_err());
        options.trust_proxy = true;
        assert!(validate(&options).is_ok());
        let loopback = Options {
            public: true,
            ..Options::default()
        };
        assert!(validate(&loopback).is_ok());
    }

    #[test]
    fn malformed_listen_is_refused() {
        let options = Options {
            listen: "not an address".to_owned(),
            ..Options::default()
        };
        assert!(validate(&options).is_err());
    }

    #[test]
    fn unknown_user_permission_is_refused() {
        let options = Options {
            user_permission: "not-a-method".to_owned(),
            ..Options::default()
        };
        assert!(validate(&options).is_err());
    }

    #[test]
    fn a_server_without_accounts_refuses_to_start() {
        let directory = tempfile::tempdir().expect("tempdir");
        let store = Store::open(&directory.path().join("vikram.sqlite")).expect("store");
        let error = match start_with_store(options("cat"), store) {
            Ok(_) => panic!("a server with no account must refuse to start"),
            Err(error) => error,
        };
        assert!(error.contains("no account"), "{error}");
    }

    #[test]
    fn login_page_has_no_terminal() {
        let fixture = fixture("cat");
        let page = get(fixture.running.addr(), "/", None);
        assert!(page.starts_with("HTTP/1.1 200"), "{page}");
        assert!(page.contains("action=\"/auth\""), "{page}");
        assert!(page.contains("name=\"username\""), "{page}");
        assert!(page.contains("name=\"password\""), "{page}");
        assert!(!page.contains("xterm.js"), "login must not leak the app");
    }

    #[test]
    fn login_grants_the_page() {
        let fixture = fixture("cat");

        let wrong_password = login(fixture.running.addr(), "vikram", "wrong-password");
        assert!(
            wrong_password.starts_with("HTTP/1.1 200"),
            "wrong password shows the form: {wrong_password}"
        );
        assert!(wrong_password.contains("not correct"));
        assert!(!wrong_password.contains("Set-Cookie"));

        let wrong_user = login(fixture.running.addr(), "nobody", "test-password");
        assert!(wrong_user.starts_with("HTTP/1.1 200"), "{wrong_user}");
        assert!(wrong_user.contains("not correct"));
        assert!(!wrong_user.contains("Set-Cookie"));

        let session = signed_in(fixture.running.addr());
        assert_eq!(session.len(), 64, "a 32-byte session id");

        let page = get(fixture.running.addr(), "/", Some(&session));
        assert!(page.starts_with("HTTP/1.1 200"), "{page}");
        assert!(page.contains("/assets/xterm.js"), "{page}");
    }

    #[test]
    fn the_store_keeps_a_verifier_not_the_password() {
        let fixture = fixture("cat");
        let credential = fixture
            .store
            .find_user_credential("vikram")
            .expect("read")
            .expect("account");
        assert_eq!(credential.user.role, "owner");
        assert_ne!(credential.password_hash, "test-password");
        assert!(crate::password::verify(
            "test-password",
            &credential.password_salt,
            &credential.password_hash,
            credential.password_iters
        ));
        assert!(fixture.store.has_web_accounts().expect("exists"));
    }

    #[test]
    fn foreign_host_is_refused() {
        let fixture = fixture("cat");
        let response = raw(
            fixture.running.addr(),
            "GET / HTTP/1.1\r\nHost: evil.example\r\nConnection: close\r\n\r\n",
        );
        assert!(response.starts_with("HTTP/1.1 403"), "{response}");
    }

    #[test]
    fn assets_are_served_from_the_binary() {
        let fixture = fixture("cat");
        let response = get(fixture.running.addr(), "/assets/app.js", None);
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
        assert!(response.contains("new WebSocket"), "{response}");
        assert!(response.contains("text/javascript"));
    }

    #[test]
    fn roles_pick_the_child_posture() {
        let options = Options::default();
        let owner = Session {
            user: "u".to_owned(),
            name: "owner".to_owned(),
            role: "owner".to_owned(),
            expires_ms: u64::MAX,
        };
        assert!(child_args(&options, &owner).is_empty());
        let user = Session {
            role: "user".to_owned(),
            ..owner
        };
        assert_eq!(
            child_args(&options, &user),
            vec!["--permission".to_owned(), "ask".to_owned()]
        );
        let plan = Options {
            user_permission: "plan".to_owned(),
            ..Options::default()
        };
        assert_eq!(
            child_args(&plan, &user),
            vec!["--permission".to_owned(), "plan".to_owned()]
        );
    }

    #[cfg(unix)]
    #[test]
    fn websocket_carries_bytes_to_the_pty() {
        let fixture = fixture("cat");
        let cookie = signed_in(fixture.running.addr());
        let mut stream = websocket(fixture.running.addr(), &cookie, Some("http://127.0.0.1"));
        let head = read_head(&mut stream);
        assert!(head.starts_with("HTTP/1.1 101"), "{head}");

        let mut socket = WebSocket::from_raw_socket(stream, Role::Client, None);
        socket
            .send(tungstenite::Message::Binary(
                b"hello from the browser\n".to_vec().into(),
            ))
            .expect("send");
        socket
            .send(tungstenite::Message::Text(
                "{\"type\":\"resize\",\"cols\":100,\"rows\":30}".into(),
            ))
            .expect("resize");

        let mut seen = Vec::new();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            match socket.read() {
                Ok(tungstenite::Message::Binary(data)) => {
                    seen.extend_from_slice(&data);
                    if String::from_utf8_lossy(&seen).contains("hello from the browser") {
                        break;
                    }
                }
                Ok(_) => {}
                Err(_) => break,
            }
        }
        let seen = String::from_utf8_lossy(&seen);
        assert!(
            seen.contains("hello from the browser"),
            "PTY output was {seen:?}"
        );
        let _ = socket.close(None);
    }

    #[cfg(unix)]
    #[test]
    fn websocket_rejects_a_foreign_origin() {
        let fixture = fixture("cat");
        let cookie = signed_in(fixture.running.addr());
        let mut stream = websocket(fixture.running.addr(), &cookie, Some("http://evil.example"));
        let mut response = String::new();
        let _ = stream.read_to_string(&mut response);
        assert!(response.starts_with("HTTP/1.1 403"), "{response}");
    }

    #[test]
    fn websocket_needs_a_session() {
        let fixture = fixture("cat");
        let response = raw(
            fixture.running.addr(),
            "GET /ws HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: Upgrade\r\n\
             Upgrade: websocket\r\nSec-WebSocket-Version: 13\r\n\
             Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n",
        );
        assert!(response.starts_with("HTTP/1.1 401"), "{response}");
    }

    #[test]
    fn owner_console_is_owner_only() {
        let fixture = fixture_mode("cat", UsageMode::Team);
        add_user(&fixture.store, "carol", "user", "carol-password");

        let anonymous = get(fixture.running.addr(), "/admin", None);
        assert!(anonymous.starts_with("HTTP/1.1 303"), "{anonymous}");

        let owner = signed_in(fixture.running.addr());
        let page = get(fixture.running.addr(), "/admin", Some(&owner));
        assert!(page.starts_with("HTTP/1.1 200"), "{page}");
        assert!(page.contains("Usage mode"), "{page}");
        assert!(page.contains("carol"), "{page}");

        let user_session = login(fixture.running.addr(), "carol", "carol-password");
        assert!(user_session.starts_with("HTTP/1.1 303"), "{user_session}");
        let user_cookie = cookie_from(&user_session);
        let denied = get(fixture.running.addr(), "/admin", Some(&user_cookie));
        assert!(denied.starts_with("HTTP/1.1 403"), "{denied}");
    }

    #[test]
    fn owner_adds_an_account_from_the_console() {
        let fixture = fixture("cat");
        let cookie = signed_in(fixture.running.addr());
        let response = post_admin(
            fixture.running.addr(),
            "/admin/account",
            &cookie,
            "action=add&name=carol&role=user&password=carol-password",
        );
        assert!(response.starts_with("HTTP/1.1 303"), "{response}");
        assert!(response.contains("ok=added"), "{response}");
        let credential = fixture
            .store
            .find_user_credential("carol")
            .expect("read")
            .expect("account");
        assert_eq!(credential.user.role, "user");
        assert!(crate::password::verify(
            "carol-password",
            &credential.password_salt,
            &credential.password_hash,
            credential.password_iters
        ));
    }

    #[test]
    fn the_last_owner_cannot_be_removed_from_the_console() {
        let fixture = fixture("cat");
        let cookie = signed_in(fixture.running.addr());
        let owner = fixture
            .store
            .find_user_by_name("vikram")
            .expect("read")
            .expect("owner");
        let response = post_admin(
            fixture.running.addr(),
            "/admin/account",
            &cookie,
            &format!("action=remove&id={}", owner.id.as_str()),
        );
        assert!(response.starts_with("HTTP/1.1 303"), "{response}");
        assert!(response.contains("err=self") || response.contains("err=last-owner"));
        assert!(
            fixture
                .store
                .find_user_by_name("vikram")
                .expect("read")
                .is_some()
        );
    }

    #[test]
    fn server_settings_are_saved_for_the_next_run() {
        let fixture = fixture("cat");
        let cookie = signed_in(fixture.running.addr());
        let response = post_admin(
            fixture.running.addr(),
            "/admin/server",
            &cookie,
            "listen=0.0.0.0&port=8443&public=on&trust_proxy=on&allow_host=vikram.example.com&user_permission=plan&open_browser=on&tls_cert=&tls_key=",
        );
        assert!(response.starts_with("HTTP/1.1 303"), "{response}");
        assert!(response.contains("ok=server"), "{response}");
        let path = fixture._dir.path().join("config.json");
        let text = std::fs::read_to_string(&path).expect("config written");
        assert!(text.contains("\"listen\": \"0.0.0.0\""), "{text}");
        assert!(text.contains("\"port\": 8443"), "{text}");
        assert!(text.contains("\"public\": true"), "{text}");
        assert!(text.contains("\"trust_proxy\": true"), "{text}");
        assert!(text.contains("vikram.example.com"), "{text}");
        assert!(text.contains("\"user_permission\": \"plan\""), "{text}");
    }

    #[test]
    fn mode_controls_who_can_sign_in() {
        let team = fixture_mode("cat", UsageMode::Team);
        add_user(&team.store, "carol", "user", "carol-password");
        let allowed = login(team.running.addr(), "carol", "carol-password");
        assert!(allowed.starts_with("HTTP/1.1 303"), "{allowed}");

        let owner_only = fixture("cat");
        add_user(&owner_only.store, "dave", "user", "dave-password");
        let denied = login(owner_only.running.addr(), "dave", "dave-password");
        assert!(denied.starts_with("HTTP/1.1 200"), "{denied}");
        assert!(denied.contains("cannot sign in"), "{denied}");
        assert!(!denied.contains("Set-Cookie"));
    }

    #[cfg(unix)]
    #[test]
    fn a_reload_reuses_the_same_pty() {
        let fixture = fixture("cat");
        let cookie = signed_in(fixture.running.addr());

        let mut first = websocket(fixture.running.addr(), &cookie, None);
        let head = read_head(&mut first);
        assert!(head.starts_with("HTTP/1.1 101"), "{head}");
        let mut socket = WebSocket::from_raw_socket(first, Role::Client, None);
        socket
            .send(tungstenite::Message::Binary(
                b"first-marker\n".to_vec().into(),
            ))
            .expect("send");
        let mut seen = Vec::new();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            match socket.read() {
                Ok(tungstenite::Message::Binary(data)) => {
                    seen.extend_from_slice(&data);
                    if String::from_utf8_lossy(&seen).contains("first-marker") {
                        break;
                    }
                }
                Ok(_) => {}
                Err(_) => break,
            }
        }
        assert!(
            String::from_utf8_lossy(&seen).contains("first-marker"),
            "first connection saw {:?}",
            String::from_utf8_lossy(&seen)
        );
        let _ = socket.close(None);

        // Detach, then attach again with the same sign-in cookie. The child was never killed,
        // so the replay carries the first marker and the same `cat` answers again.
        let mut second = websocket(fixture.running.addr(), &cookie, None);
        let head = read_head(&mut second);
        assert!(head.starts_with("HTTP/1.1 101"), "{head}");
        let mut socket = WebSocket::from_raw_socket(second, Role::Client, None);
        let mut seen = Vec::new();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            match socket.read() {
                Ok(tungstenite::Message::Binary(data)) => {
                    seen.extend_from_slice(&data);
                    if String::from_utf8_lossy(&seen).contains("first-marker") {
                        break;
                    }
                }
                Ok(_) => {}
                Err(_) => break,
            }
        }
        assert!(
            String::from_utf8_lossy(&seen).contains("first-marker"),
            "reattach replayed {:?}",
            String::from_utf8_lossy(&seen)
        );
        socket
            .send(tungstenite::Message::Binary(
                b"second-marker\n".to_vec().into(),
            ))
            .expect("send");
        let mut seen = Vec::new();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            match socket.read() {
                Ok(tungstenite::Message::Binary(data)) => {
                    seen.extend_from_slice(&data);
                    if String::from_utf8_lossy(&seen).contains("second-marker") {
                        break;
                    }
                }
                Ok(_) => {}
                Err(_) => break,
            }
        }
        assert!(
            String::from_utf8_lossy(&seen).contains("second-marker"),
            "the same child answered {:?}",
            String::from_utf8_lossy(&seen)
        );
        let _ = socket.close(None);
    }

    fn user_id(fixture: &Fixture, name: &str) -> vikram_contracts::UserId {
        fixture
            .store
            .find_user_by_name(name)
            .expect("store")
            .unwrap_or_else(|| panic!("{name} exists"))
            .id
    }

    fn shows_login(response: &str) -> bool {
        response.contains("action=\"/auth\"")
    }

    #[test]
    fn a_role_change_applies_to_a_live_cookie() {
        let fixture = fixture_mode("cat", UsageMode::Team);
        add_user(&fixture.store, "alice", "user", "alice-password");
        let addr = fixture.running.addr();
        let alice = cookie_from(&login(addr, "alice", "alice-password"));

        // A user may sign in but not administer.
        assert!(get(addr, "/admin", Some(&alice)).starts_with("HTTP/1.1 403"));

        let id = user_id(&fixture, "alice");
        fixture.store.set_user_role(&id, "owner", 1).expect("role");
        // The store is authoritative, so the promotion lands on the next request rather than
        // when the cookie expires.
        let promoted = get(addr, "/admin", Some(&alice));
        assert!(promoted.starts_with("HTTP/1.1 200"), "{promoted}");

        fixture.store.set_user_role(&id, "user", 2).expect("role");
        let demoted = get(addr, "/admin", Some(&alice));
        assert!(demoted.starts_with("HTTP/1.1 403"), "{demoted}");
    }

    #[test]
    fn a_password_reset_ends_the_accounts_sessions() {
        let fixture = fixture_mode("cat", UsageMode::Team);
        add_user(&fixture.store, "alice", "user", "alice-password");
        let addr = fixture.running.addr();
        let alice = cookie_from(&login(addr, "alice", "alice-password"));
        assert!(!shows_login(&get(addr, "/", Some(&alice))));

        let owner = signed_in(addr);
        let id = user_id(&fixture, "alice");
        let response = post_admin(
            addr,
            "/admin/account",
            &owner,
            &format!("action=passwd&id={}&password=new-password", id.as_str()),
        );
        assert!(response.contains("ok=password"), "{response}");

        assert!(
            shows_login(&get(addr, "/", Some(&alice))),
            "a reset signs the old session out"
        );
    }

    #[test]
    fn a_removed_account_loses_its_terminal_without_a_console_visit() {
        let fixture = fixture_mode("cat", UsageMode::Team);
        add_user(&fixture.store, "alice", "user", "alice-password");
        let addr = fixture.running.addr();
        let alice = cookie_from(&login(addr, "alice", "alice-password"));
        assert!(!shows_login(&get(addr, "/", Some(&alice))));

        // The local CLI deletes the row in another process; no session map is touched.
        let id = user_id(&fixture, "alice");
        fixture.store.delete_user(&id).expect("remove");

        assert!(
            shows_login(&get(addr, "/", Some(&alice))),
            "a deleted account cannot keep a browser session"
        );
    }

    #[test]
    fn a_deleted_accounts_open_terminal_closes() {
        let fixture = fixture_mode("cat", UsageMode::Team);
        add_user(&fixture.store, "alice", "user", "alice-password");
        let addr = fixture.running.addr();
        let alice = cookie_from(&login(addr, "alice", "alice-password"));
        let mut socket = websocket(addr, &alice, None);
        socket
            .set_read_timeout(Some(Duration::from_secs(1)))
            .expect("timeout");

        let id = user_id(&fixture, "alice");
        fixture.store.delete_user(&id).expect("remove");

        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        let mut closed = false;
        let mut buffer = [0u8; 1024];
        while std::time::Instant::now() < deadline {
            match socket.read(&mut buffer) {
                Ok(0) => {
                    closed = true;
                    break;
                }
                Ok(_) => {}
                Err(error)
                    if error.kind() == std::io::ErrorKind::WouldBlock
                        || error.kind() == std::io::ErrorKind::TimedOut => {}
                Err(_) => {
                    closed = true;
                    break;
                }
            }
        }
        assert!(closed, "the terminal hangs up once the account is deleted");
    }

    #[test]
    fn a_foreign_origin_cannot_sign_a_browser_in() {
        let fixture = fixture("cat");
        let addr = fixture.running.addr();
        let body = "username=vikram&password=test-password";
        let response = raw(
            addr,
            &format!(
                "POST /auth HTTP/1.1\r\nHost: 127.0.0.1\r\nOrigin: http://evil.example\r\n\
                 Content-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\n\
                 Connection: close\r\n\r\n{body}",
                body.len()
            ),
        );
        assert!(response.starts_with("HTTP/1.1 403"), "{response}");
        assert!(
            !response.to_ascii_lowercase().contains("set-cookie"),
            "no cookie is minted for a foreign origin: {response}"
        );
    }

    #[test]
    fn the_signed_in_owner_cannot_demote_itself() {
        let fixture = fixture("cat");
        let addr = fixture.running.addr();
        let owner = signed_in(addr);
        let id = user_id(&fixture, "vikram");
        let response = post_admin(
            addr,
            "/admin/account",
            &owner,
            &format!("action=role&id={}&role=user", id.as_str()),
        );
        assert!(response.contains("err=self"), "{response}");
        let user = fixture.store.get_user(&id).expect("store").expect("user");
        assert_eq!(user.role, "owner", "the console still has an owner");
    }

    #[test]
    fn each_account_home_is_separate_and_private() {
        let directory = tempfile::tempdir().expect("tempdir");
        let operator = directory.path().join("operator-home");
        let accounts = directory.path().join("accounts");
        std::fs::create_dir_all(&operator).expect("operator home");
        std::fs::write(
            operator.join("config.json"),
            "{\"model\":\"m\",\"workspace_root\":\"/srv/shared\"}\n",
        )
        .expect("config");
        std::fs::write(operator.join(".env"), "OPENAI_API_KEY=operator-key\n").expect("env");

        let alice = account_home_in(&operator, &accounts, "alice").expect("alice home");
        let bob = account_home_in(&operator, &accounts, "bob").expect("bob home");

        assert_ne!(alice, bob, "two accounts never share a home");
        assert!(alice.join("workspace").is_dir());
        assert!(bob.join("workspace").is_dir());
        // Provider settings are copied into the account's own home, not borrowed from the
        // operator's: a later rotation on the operator side does not rewrite an account's file.
        assert!(alice.join("config.json").is_file());
        assert!(alice.join(".env").is_file());
        std::fs::write(operator.join("config.json"), "{\"model\":\"rotated\"}\n").expect("rotate");
        let kept = std::fs::read_to_string(alice.join("config.json")).expect("kept");
        assert!(
            kept.contains("\"m\""),
            "the copy is one-time, not a live link: {kept}"
        );
        // The operator's absolute workspace_root never reaches an account: the runtime prefers
        // that key over cwd, so leaving it would put every account in one shared tree.
        let copied: serde_json::Value = serde_json::from_str(&kept).expect("json");
        assert_eq!(copied["model"], serde_json::json!("m"));
        assert_eq!(
            copied["workspace_root"],
            serde_json::json!(alice.join("workspace").to_string_lossy())
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |path: &Path| {
                std::fs::metadata(path)
                    .expect("metadata")
                    .permissions()
                    .mode()
                    & 0o777
            };
            for home in [&alice, &bob] {
                assert_eq!(mode(home), 0o700, "the account home is private");
                assert_eq!(mode(&home.join("workspace")), 0o700);
                assert_eq!(mode(&home.join("config.json")), 0o600);
                assert_eq!(mode(&home.join(".env")), 0o600);
            }
            // An older build left the home readable; the next spawn repairs it.
            std::fs::set_permissions(&alice, std::fs::Permissions::from_mode(0o755))
                .expect("widen");
            account_home_in(&operator, &accounts, "alice").expect("repair");
            assert_eq!(mode(&alice), 0o700, "a stale mode is tightened again");
        }
    }

    #[test]
    fn an_account_id_that_is_not_a_path_segment_is_refused() {
        let directory = tempfile::tempdir().expect("tempdir");
        let operator = directory.path().join("operator");
        std::fs::create_dir_all(&operator).expect("operator");
        let accounts = directory.path().join("accounts");
        for bad in ["", "..", "../alice", "a/b", "a\\b"] {
            assert!(
                account_home_in(&operator, &accounts, bad).is_err(),
                "`{bad}` must not name a home"
            );
        }
        assert!(!directory.path().join("alice").exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_account_home_is_refused() {
        let directory = tempfile::tempdir().expect("tempdir");
        let operator = directory.path().join("operator");
        let accounts = directory.path().join("accounts");
        let elsewhere = directory.path().join("elsewhere");
        std::fs::create_dir_all(&operator).expect("operator");
        std::fs::create_dir_all(&accounts).expect("accounts");
        std::fs::create_dir_all(&elsewhere).expect("elsewhere");
        std::os::unix::fs::symlink(&elsewhere, accounts.join("alice")).expect("symlink");

        let error = account_home_in(&operator, &accounts, "alice").expect_err("refused");
        assert!(error.contains("not a real directory"), "{error}");
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_workspace_is_refused() {
        let directory = tempfile::tempdir().expect("tempdir");
        let operator = directory.path().join("operator");
        let accounts = directory.path().join("accounts");
        let elsewhere = directory.path().join("elsewhere");
        std::fs::create_dir_all(&operator).expect("operator");
        std::fs::create_dir_all(&accounts).expect("accounts");
        std::fs::create_dir_all(&elsewhere).expect("elsewhere");
        std::fs::create_dir_all(accounts.join("alice")).expect("alice");
        std::os::unix::fs::symlink(&elsewhere, accounts.join("alice").join("workspace"))
            .expect("symlink");

        let error = account_home_in(&operator, &accounts, "alice").expect_err("refused");
        assert!(error.contains("not a real directory"), "{error}");
    }
}
