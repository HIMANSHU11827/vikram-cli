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
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{TryRecvError, sync_channel};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use vikram_store::Store;

use crate::password;

use portable_pty::{CommandBuilder, PtySize, native_pty_system};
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
    sessions: Mutex<HashMap<String, Session>>,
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
    let store = Store::open(&vikram_runtime::config::database_path())
        .map_err(|error| format!("cannot open the store: {error}"))?;
    start_with_store(options, store)
}

pub fn start_with_store(options: Options, store: Store) -> Result<Running, String> {
    validate(&options)?;
    if !store
        .has_web_accounts()
        .map_err(|error| format!("cannot read the user store: {error}"))?
    {
        return Err("no account can sign in yet. Create one locally:\n  \
             vikram users new alice --role owner\nThen run `vikram web` again."
            .to_owned());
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

    let state = Arc::new(State {
        options,
        tls,
        stop: Arc::new(AtomicBool::new(false)),
        store,
        sessions: Mutex::new(HashMap::new()),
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

fn session_for(request: &Request, state: &State) -> Option<Session> {
    let sid = cookie_value(request.header("cookie")?, COOKIE)?;
    let now = vikram_runtime::types::now_ms();
    let mut sessions = state
        .sessions
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    match sessions.get(sid) {
        Some(session) if session.expires_ms > now => Some(session.clone()),
        Some(_) => {
            sessions.remove(sid);
            None
        }
        None => None,
    }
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

fn bridge<S: WebStream>(
    mut socket: WebSocket<Prefixed<S>>,
    state: Arc<State>,
    cols: u16,
    rows: u16,
    session: Session,
) -> Result<(), String> {
    let pair = native_pty_system()
        .openpty(PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        })
        .map_err(|error| format!("cannot open a PTY: {error}"))?;
    let mut command = child_command(&state.options, &session)?;
    command.env("TERM", "xterm-256color");
    command.env("COLORTERM", "truecolor");
    command.env("VIKRAM_WEB", "1");
    command.env("VIKRAM_WEB_USER_ID", &session.user);
    command.env("VIKRAM_WEB_USER", &session.name);
    command.env("VIKRAM_WEB_ROLE", &session.role);
    let mut child = pair
        .slave
        .spawn_command(command)
        .map_err(|error| format!("cannot start the terminal process: {error}"))?;
    drop(pair.slave);

    let master = pair.master;
    let mut writer = master
        .take_writer()
        .map_err(|error| format!("cannot write to the PTY: {error}"))?;
    let mut reader = master
        .try_clone_reader()
        .map_err(|error| format!("cannot read from the PTY: {error}"))?;
    let (output, incoming) = sync_channel::<Vec<u8>>(64);
    let pump = thread::spawn(move || {
        let mut buffer = [0u8; 8192];
        loop {
            match reader.read(&mut buffer) {
                Ok(0) => break,
                Ok(read) => {
                    if output.send(buffer[..read].to_vec()).is_err() {
                        break;
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
    });

    let mut open = true;
    while open && !state.stop.load(Ordering::Relaxed) {
        let mut drained = false;
        loop {
            match incoming.try_recv() {
                Ok(chunk) => {
                    if socket
                        .send(tungstenite::Message::Binary(chunk.into()))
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
            Ok(tungstenite::Message::Binary(data)) => {
                if writer
                    .write_all(&data)
                    .and_then(|()| writer.flush())
                    .is_err()
                {
                    break;
                }
            }
            Ok(tungstenite::Message::Text(text)) => {
                if let Ok(control) = serde_json::from_str::<Control>(&text)
                    && control.kind == "resize"
                {
                    let cols = control.cols.unwrap_or(cols).clamp(20, 500);
                    let rows = control.rows.unwrap_or(rows).clamp(5, 300);
                    let _ = master.resize(PtySize {
                        rows,
                        cols,
                        pixel_width: 0,
                        pixel_height: 0,
                    });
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

    drop(writer);
    let _ = child.kill();
    let _ = socket.close(None);
    drop(master);
    let _ = pump.join();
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
        let running = start_with_store(options(command), store.clone()).expect("start");
        Fixture {
            running,
            store,
            _dir: directory,
        }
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
}
