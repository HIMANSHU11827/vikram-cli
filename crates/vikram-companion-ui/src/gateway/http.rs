//! Raw `std::net::TcpStream` HTTP/1.1 for the loopback gateway (no async runtime, no TLS).

use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::Duration;

use serde_json::Value;

use super::protocol::sanitize_snippet;

pub const IO_TIMEOUT: Duration = Duration::from_secs(3);
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
pub const MAX_RESPONSE_BYTES: usize = 64 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HttpTarget {
    pub host: String,
    pub port: u16,
    pub path: String,
    pub query: Option<String>,
}

impl HttpTarget {
    pub fn host_header(&self) -> String {
        host_header(&self.host, self.port)
    }

    pub fn request_target(&self) -> String {
        match &self.query {
            Some(q) if !q.is_empty() => format!("{}?{q}", self.path),
            _ => self.path.clone(),
        }
    }

    pub fn endpoint(&self) -> Endpoint {
        Endpoint {
            host: self.host.clone(),
            port: self.port,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Endpoint {
    pub host: String,
    pub port: u16,
}

impl Endpoint {
    pub fn from_url(raw: &str) -> Result<Self, String> {
        Ok(parse_http_url(raw)?.endpoint())
    }

    pub fn host_header(&self) -> String {
        host_header(&self.host, self.port)
    }
}

fn host_header(host: &str, port: u16) -> String {
    if host.contains(':') {
        format!("[{host}]:{port}")
    } else if port == 80 {
        host.to_owned()
    } else {
        format!("{host}:{port}")
    }
}

/// Strictly parses `http://host[:port][/path][?query]`. Userinfo, fragments, whitespace,
/// other schemes and invalid ports are rejected with a readable message.
pub fn parse_http_url(raw: &str) -> Result<HttpTarget, String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err("gateway URL is empty".to_owned());
    }
    if raw.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("gateway URL must not contain whitespace or control characters".to_owned());
    }
    let Some(rest) = raw.strip_prefix("http://") else {
        return Err(
            "gateway URL must start with http:// (plain HTTP on the loopback gateway)".to_owned(),
        );
    };
    if rest.is_empty() {
        return Err("gateway URL is missing a host".to_owned());
    }
    if rest.contains('#') {
        return Err("gateway URL must not contain a fragment".to_owned());
    }
    let auth_end = rest.find(['/', '?']).unwrap_or(rest.len());
    let (authority, tail) = rest.split_at(auth_end);
    if authority.is_empty() {
        return Err("gateway URL is missing a host".to_owned());
    }
    if authority.contains('@') {
        return Err("gateway URL must not contain userinfo".to_owned());
    }
    let (host, port) = if let Some(stripped) = authority.strip_prefix('[') {
        let Some((host, after)) = stripped.split_once(']') else {
            return Err("gateway URL has an unterminated IPv6 host".to_owned());
        };
        if host.is_empty()
            || !host
                .chars()
                .all(|c| c.is_ascii_hexdigit() || c == ':' || c == '.')
        {
            return Err("gateway URL has an invalid IPv6 host".to_owned());
        }
        let port = if after.is_empty() {
            80
        } else if let Some(port_str) = after.strip_prefix(':') {
            parse_port(port_str)?
        } else {
            return Err("gateway URL has an invalid authority".to_owned());
        };
        (host.to_owned(), port)
    } else {
        let (host, port) = match authority.rsplit_once(':') {
            Some((host, port_str)) => {
                if host.contains(':') {
                    return Err("gateway URL has an invalid host".to_owned());
                }
                (host, parse_port(port_str)?)
            }
            None => (authority, 80),
        };
        if host.is_empty()
            || !host
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_')
        {
            return Err("gateway URL has an invalid host".to_owned());
        }
        (host.to_owned(), port)
    };
    let (path, query) = if tail.is_empty() {
        ("/".to_owned(), None)
    } else if let Some(q) = tail.strip_prefix('?') {
        ("/".to_owned(), Some(q.to_owned()).filter(|q| !q.is_empty()))
    } else {
        let (path, query) = match tail.split_once('?') {
            Some((p, q)) => (p, Some(q.to_owned()).filter(|q| !q.is_empty())),
            None => (tail, None),
        };
        if !path.starts_with('/') {
            return Err("gateway URL path must start with '/'".to_owned());
        }
        (path.to_owned(), query)
    };
    Ok(HttpTarget {
        host,
        port,
        path,
        query,
    })
}

fn parse_port(raw: &str) -> Result<u16, String> {
    if raw.is_empty() || !raw.chars().all(|c| c.is_ascii_digit()) {
        return Err("gateway URL has an invalid port".to_owned());
    }
    let port: u16 = raw
        .parse()
        .map_err(|_| "gateway URL port is out of range".to_owned())?;
    if port == 0 {
        return Err("gateway URL port must be between 1 and 65535".to_owned());
    }
    Ok(port)
}

fn validate_header_value(value: &str, what: &str) -> Result<(), String> {
    if value.contains(['\r', '\n']) || value.chars().any(|c| c.is_control()) {
        return Err(format!("{what} contains control characters"));
    }
    Ok(())
}

/// Builds an SSE `GET` request. `target` is the path + query from `parse_http_url`.
pub fn build_sse_request(
    endpoint: &Endpoint,
    target: &str,
    token: Option<&str>,
) -> Result<Vec<u8>, String> {
    validate_header_value(target, "request target")?;
    let mut req = format!(
        "GET {target} HTTP/1.1\r\nHost: {}\r\nAccept: text/event-stream\r\nCache-Control: no-cache\r\nConnection: keep-alive\r\n",
        endpoint.host_header()
    );
    if let Some(tok) = token.map(str::trim).filter(|t| !t.is_empty()) {
        validate_header_value(tok, "gateway token")?;
        req.push_str(&format!("Authorization: Bearer {tok}\r\n"));
    }
    req.push_str("\r\n");
    Ok(req.into_bytes())
}

/// Builds a JSON action request (`GET`/`POST`) with Host, Content-Length, Bearer and close.
pub fn build_action_request(
    endpoint: &Endpoint,
    method: &str,
    path: &str,
    token: Option<&str>,
    body: Option<&Value>,
) -> Result<Vec<u8>, String> {
    validate_header_value(method, "HTTP method")?;
    validate_header_value(path, "request path")?;
    let body_bytes = match body {
        Some(value) => Some(serde_json::to_vec(value).map_err(|e| format!("encode request: {e}"))?),
        None => None,
    };
    let mut head = format!(
        "{method} {path} HTTP/1.1\r\nHost: {}\r\nAccept: application/json\r\nContent-Type: application/json\r\n",
        endpoint.host_header()
    );
    if let Some(bytes) = &body_bytes {
        head.push_str(&format!("Content-Length: {}\r\n", bytes.len()));
    }
    head.push_str("Connection: close\r\n");
    if let Some(tok) = token.map(str::trim).filter(|t| !t.is_empty()) {
        validate_header_value(tok, "gateway token")?;
        head.push_str(&format!("Authorization: Bearer {tok}\r\n"));
    }
    head.push_str("\r\n");
    let mut out = head.into_bytes();
    if let Some(bytes) = body_bytes {
        out.extend_from_slice(&bytes);
    }
    Ok(out)
}

fn find_head_end(buf: &[u8]) -> Option<(usize, usize)> {
    if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
        return Some((pos, 4));
    }
    buf.windows(2)
        .position(|w| w == b"\n\n")
        .map(|pos| (pos, 2))
}

/// Position offset, status code and header pairs parsed from an HTTP response head.
pub type ResponseHead = (usize, u16, Vec<(String, String)>);

/// Parsed HTTP response head. Returns `Ok(None)` when the head is not complete yet.
pub fn parse_response_head(buf: &[u8]) -> Result<Option<ResponseHead>, String> {
    let Some((end, sep)) = find_head_end(buf) else {
        return Ok(None);
    };
    let head = String::from_utf8_lossy(&buf[..end]);
    let mut lines = head.split('\n').map(|l| l.trim_end_matches('\r'));
    let status_line = lines.next().unwrap_or("");
    let mut parts = status_line.split_whitespace();
    let version = parts.next().unwrap_or("");
    if !version.starts_with("HTTP/") {
        return Err(format!(
            "malformed HTTP status line: {}",
            sanitize_snippet(status_line)
        ));
    }
    let status: u16 = parts.next().and_then(|s| s.parse().ok()).ok_or_else(|| {
        format!(
            "malformed HTTP status line: {}",
            sanitize_snippet(status_line)
        )
    })?;
    let mut headers = Vec::new();
    for line in lines {
        if line.is_empty() {
            continue;
        }
        if let Some((name, value)) = line.split_once(':') {
            headers.push((name.trim().to_ascii_lowercase(), value.trim().to_owned()));
        }
    }
    Ok(Some((end + sep, status, headers)))
}

fn header_value<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(k, _)| k == name)
        .map(|(_, v)| v.as_str())
}

fn is_chunked(headers: &[(String, String)]) -> bool {
    header_value(headers, "transfer-encoding")
        .is_some_and(|v| v.to_ascii_lowercase().contains("chunked"))
}

fn content_length(headers: &[(String, String)]) -> Option<usize> {
    header_value(headers, "content-length").and_then(|v| v.trim().parse::<usize>().ok())
}

/// Decodes a chunked body. `Ok(None)` means more bytes are required.
pub fn decode_chunked(raw: &[u8]) -> Result<Option<Vec<u8>>, String> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    loop {
        let Some(rel) = raw[pos..].windows(2).position(|w| w == b"\r\n") else {
            return Ok(None);
        };
        let line = String::from_utf8_lossy(&raw[pos..pos + rel]);
        let size_part = line.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(size_part, 16)
            .map_err(|_| format!("malformed chunk size: {}", sanitize_snippet(size_part)))?;
        pos += rel + 2;
        if size == 0 {
            return Ok(Some(out));
        }
        if raw.len() < pos + size + 2 {
            return Ok(None);
        }
        out.extend_from_slice(&raw[pos..pos + size]);
        pos += size + 2;
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Response {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

/// Parses a complete (or close-delimited) HTTP response buffer.
pub fn parse_http_response(raw: &[u8]) -> Result<Response, String> {
    let Some((body_start, status, headers)) = parse_response_head(raw)? else {
        return Err("incomplete HTTP response headers".to_owned());
    };
    let rest = &raw[body_start..];
    let body = if is_chunked(&headers) {
        decode_chunked(rest)?.ok_or_else(|| "incomplete chunked HTTP response".to_owned())?
    } else if let Some(len) = content_length(&headers) {
        if rest.len() < len {
            return Err("truncated HTTP response body".to_owned());
        }
        rest[..len].to_vec()
    } else {
        rest.to_vec()
    };
    Ok(Response {
        status,
        headers,
        body,
    })
}

fn connect(endpoint: &Endpoint) -> Result<TcpStream, String> {
    let addrs: Vec<_> = (endpoint.host.as_str(), endpoint.port)
        .to_socket_addrs()
        .map_err(|e| format!("cannot resolve gateway host: {e}"))?
        .collect();
    if addrs.is_empty() {
        return Err("gateway host resolved to no addresses".to_owned());
    }
    let mut last = String::new();
    for addr in addrs {
        match TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT) {
            Ok(stream) => {
                let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
                let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
                return Ok(stream);
            }
            Err(e) => last = e.to_string(),
        }
    }
    Err(format!("cannot connect to gateway: {last}"))
}

fn response_complete(buf: &[u8]) -> Result<bool, String> {
    let Some((body_start, _, headers)) = parse_response_head(buf)? else {
        return Ok(false);
    };
    let rest = &buf[body_start..];
    if is_chunked(&headers) {
        return Ok(decode_chunked(rest)?.is_some());
    }
    if let Some(len) = content_length(&headers) {
        return Ok(rest.len() >= len);
    }
    Ok(false)
}

fn read_action_response(stream: &mut TcpStream) -> Result<Response, String> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                if buf.len() > MAX_RESPONSE_BYTES {
                    return Err("HTTP response too large".to_owned());
                }
                if response_complete(&buf)? {
                    break;
                }
            }
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock
                        | std::io::ErrorKind::TimedOut
                        | std::io::ErrorKind::Interrupted
                ) =>
            {
                if buf.is_empty() {
                    return Err("timed out waiting for gateway response".to_owned());
                }
                break;
            }
            Err(e) => return Err(format!("network error: {e}")),
        }
    }
    if buf.is_empty() {
        return Err("gateway closed the connection without a response".to_owned());
    }
    parse_http_response(&buf)
}

/// Executes a JSON action against the gateway and returns the parsed JSON body.
pub fn http_action(
    endpoint: &Endpoint,
    token: Option<&str>,
    method: &str,
    path: &str,
    body: Option<&Value>,
) -> Result<Value, String> {
    let req = build_action_request(endpoint, method, path, token, body)?;
    let mut stream = connect(endpoint)?;
    stream
        .write_all(&req)
        .map_err(|e| format!("failed to send request: {e}"))?;
    let _ = stream.flush();
    let resp = read_action_response(&mut stream)?;
    let text = String::from_utf8_lossy(&resp.body);
    if (200..300).contains(&resp.status) {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            Ok(Value::Null)
        } else {
            serde_json::from_str(trimmed).map_err(|e| format!("Gateway returned invalid JSON: {e}"))
        }
    } else {
        Err(format!("HTTP {}: {}", resp.status, sanitize_snippet(&text)))
    }
}

/// Opens the SSE TCP connection and writes the request; caller handles the response head.
pub fn open_sse_stream(
    endpoint: &Endpoint,
    request: &[u8],
    read_timeout: Duration,
) -> Result<TcpStream, String> {
    let addrs: Vec<_> = (endpoint.host.as_str(), endpoint.port)
        .to_socket_addrs()
        .map_err(|e| format!("cannot resolve gateway host: {e}"))?
        .collect();
    if addrs.is_empty() {
        return Err("gateway host resolved to no addresses".to_owned());
    }
    let mut last = String::new();
    for addr in addrs {
        match TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT) {
            Ok(mut stream) => {
                let _ = stream.set_read_timeout(Some(read_timeout));
                let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
                stream
                    .write_all(request)
                    .map_err(|e| format!("failed to send SSE request: {e}"))?;
                let _ = stream.flush();
                return Ok(stream);
            }
            Err(e) => last = e.to_string(),
        }
    }
    Err(format!("cannot connect to gateway: {last}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_valid_http_urls() {
        let t = parse_http_url("http://127.0.0.1:4096/v2/events?session_id=companion").unwrap();
        assert_eq!(t.host, "127.0.0.1");
        assert_eq!(t.port, 4096);
        assert_eq!(t.path, "/v2/events");
        assert_eq!(t.query.as_deref(), Some("session_id=companion"));
        assert_eq!(t.request_target(), "/v2/events?session_id=companion");
        assert_eq!(t.host_header(), "127.0.0.1:4096");

        let d = parse_http_url("http://localhost").unwrap();
        assert_eq!(
            (d.port, d.path.as_str(), d.query.as_deref()),
            (80, "/", None)
        );
        assert_eq!(d.host_header(), "localhost");

        let v6 = parse_http_url("http://[::1]:4096/v2/events").unwrap();
        assert_eq!(v6.host, "::1");
        assert_eq!(v6.port, 4096);
        assert_eq!(v6.host_header(), "[::1]:4096");

        let q = parse_http_url("http://127.0.0.1:4096?a=1").unwrap();
        assert_eq!((q.path.as_str(), q.query.as_deref()), ("/", Some("a=1")));
    }

    #[test]
    fn rejects_invalid_http_urls() {
        for bad in [
            "",
            "https://127.0.0.1:4096/v2/events",
            "ftp://127.0.0.1/v2/events",
            "127.0.0.1:4096/v2/events",
            "http://",
            "http:///v2/events",
            "http://user:pass@127.0.0.1:4096/v2/events",
            "http://127.0.0.1:0/v2/events",
            "http://127.0.0.1:99999/v2/events",
            "http://127.0.0.1:abc/v2/events",
            "http://127.0.0.1:4096/v2/events#frag",
            "http://127.0.0.1:4096/v2 events",
            "http://[::1/v2/events",
            "http://bad host:4096/v2/events",
        ] {
            assert!(parse_http_url(bad).is_err(), "should reject {bad:?}");
        }
    }

    #[test]
    fn sse_request_has_required_headers_and_optional_bearer() {
        let ep =
            Endpoint::from_url("http://127.0.0.1:4096/v2/events?session_id=companion").unwrap();
        let req = build_sse_request(&ep, "/v2/events?session_id=companion", Some("tok")).unwrap();
        let text = String::from_utf8(req).unwrap();
        assert!(text.starts_with("GET /v2/events?session_id=companion HTTP/1.1\r\n"));
        assert!(text.contains("Host: 127.0.0.1:4096\r\n"));
        assert!(text.contains("Accept: text/event-stream\r\n"));
        assert!(text.contains("Cache-Control: no-cache\r\n"));
        assert!(text.contains("Connection: keep-alive\r\n"));
        assert!(text.contains("Authorization: Bearer tok\r\n"));
        assert!(text.ends_with("\r\n\r\n"));

        let no_tok = build_sse_request(&ep, "/v2/events", None).unwrap();
        assert!(!String::from_utf8(no_tok).unwrap().contains("Authorization"));
        assert!(build_sse_request(&ep, "/v2/events", Some("bad\r\ntoken")).is_err());
    }

    #[test]
    fn action_request_has_content_type_length_and_host() {
        let ep = Endpoint::from_url("http://127.0.0.1:4096/v2/events").unwrap();
        let body = json!({"permission": "ask"});
        let raw = build_action_request(&ep, "POST", "/v2/permissions", Some("secret"), Some(&body))
            .unwrap();
        let text = String::from_utf8(raw.clone()).unwrap();
        assert!(text.starts_with("POST /v2/permissions HTTP/1.1\r\n"));
        assert!(text.contains("Host: 127.0.0.1:4096\r\n"));
        assert!(text.contains("Content-Type: application/json\r\n"));
        let expected_body = serde_json::to_vec(&body).unwrap();
        assert!(text.contains(&format!("Content-Length: {}\r\n", expected_body.len())));
        assert!(text.contains("Authorization: Bearer secret\r\n"));
        assert!(text.contains("Connection: close\r\n"));
        assert!(text.ends_with("\r\n\r\n") || raw.ends_with(&expected_body));
        assert!(raw.ends_with(&expected_body));

        let get = build_action_request(&ep, "GET", "/v2/permissions", None, None).unwrap();
        let get_text = String::from_utf8(get).unwrap();
        assert!(get_text.starts_with("GET /v2/permissions HTTP/1.1\r\n"));
        assert!(!get_text.contains("Content-Length"));
        assert!(!get_text.contains("Authorization"));
        assert!(get_text.contains("Content-Type: application/json\r\n"));
    }

    #[test]
    fn parses_content_length_response_and_reports_snippet() {
        let raw = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 11\r\n\r\n{\"ok\":true}";
        let resp = parse_http_response(raw).unwrap();
        assert_eq!(resp.status, 200);
        assert_eq!(resp.body, b"{\"ok\":true}");

        let err = b"HTTP/1.1 403 Forbidden\r\nContent-Length: 22\r\n\r\n\"token is not valid\"  ";
        let resp = parse_http_response(err).unwrap();
        assert_eq!(resp.status, 403);
        assert_eq!(
            format!(
                "HTTP {}: {}",
                resp.status,
                sanitize_snippet(&String::from_utf8_lossy(&resp.body))
            ),
            "HTTP 403: 'token is not valid'"
        );
    }

    #[test]
    fn decodes_chunked_responses() {
        let raw = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n4\r\nWiki\r\n5;ext=1\r\npedia\r\n0\r\n\r\n";
        let resp = parse_http_response(raw).unwrap();
        assert_eq!(resp.status, 200);
        assert_eq!(resp.body, b"Wikipedia");
        assert_eq!(decode_chunked(b"4\r\nWi").unwrap(), None);
        assert!(decode_chunked(b"zz\r\n").is_err());
        assert!(
            parse_http_response(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n4\r\nWi")
                .is_err()
        );
    }

    #[test]
    fn rejects_malformed_status_and_truncated_bodies() {
        assert!(parse_http_response(b"garbage\r\n\r\n").is_err());
        assert!(
            parse_http_response(b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\nshort").is_err()
        );
        assert!(parse_http_response(b"HTTP/1.1 200 OK\r\n").is_err());
    }
}
