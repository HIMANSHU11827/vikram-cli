//! Connection modes: where this instance's runtime lives.
//!
//! Local is the default and opens no socket. Remote/peer point at another Vikram's
//! `link serve`. SSH runs a preflight over key-based SSH; it does not open a tunnel
//! by itself yet — the tunnel is `ssh -L` and is printed, not hidden.

use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::Duration;

use vikram_runtime::config::{Config, vikram_home};

pub fn status() -> Result<(), String> {
    let config = Config::load().map_err(|error| error.to_string())?;
    let connection = &config.connection;
    println!("mode:     {}", connection.mode);
    println!("name:     {}", connection.name);
    match connection.mode.as_str() {
        "remote" | "peer" => {
            println!("endpoint: {}", connection.remote_url);
            println!(
                "token:    ${} ({})",
                connection.token_env,
                if token(&connection.token_env).is_some() {
                    "set"
                } else {
                    "not set"
                }
            );
        }
        "ssh" => {
            println!("ssh:      {}", connection.ssh_host);
            println!("binary:   {}", connection.ssh_vikram);
            if !connection.ssh_identity.is_empty() {
                println!("identity: {}", connection.ssh_identity);
            }
        }
        _ => println!("endpoint: in-process (no port, no token)"),
    }
    println!(
        "config:   {}",
        vikram_runtime::config::config_path().display()
    );
    Ok(())
}

pub fn test() -> Result<(), String> {
    let config = Config::load().map_err(|error| error.to_string())?;
    let connection = &config.connection;
    match connection.mode.as_str() {
        "local" => {
            if config.model.trim().is_empty() {
                return Err("local: no model configured; run `vikram setup`".to_string());
            }
            if token(&config.api_key_env).is_none() {
                return Err(format!(
                    "local: ${} is not set and not in {}",
                    config.api_key_env,
                    vikram_home().join(".env").display()
                ));
            }
            println!("local: runtime ready (no network used)");
            Ok(())
        }
        "remote" | "peer" => {
            let url = &connection.remote_url;
            let (host, port, path) = parse_http_url(url)?;
            let timeout = Duration::from_millis(connection.timeout_ms.max(200));
            let health = http_get(&host, port, "/health", None, timeout)?;
            if health.0 != 200 {
                return Err(format!("remote: {url}/health returned HTTP {}", health.0));
            }
            let bearer = token(&connection.token_env)
                .ok_or_else(|| format!("remote: ${} is not set", connection.token_env))?;
            let sessions = http_get(
                &host,
                port,
                &format!("{path}/sessions"),
                Some(&bearer),
                timeout,
            )?;
            match sessions.0 {
                200 => {
                    println!(
                        "remote: healthy; sessions answered HTTP 200 ({} bytes)",
                        sessions.1.len()
                    );
                    Ok(())
                }
                401 => Err("remote: 401 — token missing, unknown, revoked or expired".to_string()),
                403 => Err("remote: 403 — token tier cannot read sessions".to_string()),
                code => Err(format!("remote: /sessions returned HTTP {code}")),
            }
        }
        "ssh" => {
            if connection.ssh_host.trim().is_empty() {
                return Err("ssh: no host configured".to_string());
            }
            let mut command = std::process::Command::new("ssh");
            command.args([
                "-o",
                "BatchMode=yes",
                "-o",
                &format!("ConnectTimeout={}", (connection.timeout_ms / 1000).max(1)),
            ]);
            if !connection.ssh_identity.is_empty() {
                command.args(["-i", &connection.ssh_identity]);
            }
            command
                .arg(&connection.ssh_host)
                .arg("--")
                .arg(&connection.ssh_vikram)
                .arg("--version");
            let output = command
                .output()
                .map_err(|error| format!("ssh: cannot run ssh: {error}"))?;
            if !output.status.success() {
                let stderr = String::from_utf8_lossy(&output.stderr);
                return Err(format!(
                    "ssh: preflight failed ({}): {}",
                    output.status,
                    stderr.lines().next().unwrap_or("no detail")
                ));
            }
            println!(
                "ssh: reachable — {}",
                String::from_utf8_lossy(&output.stdout).trim()
            );
            println!(
                "next: start `{} link serve` remotely, then tunnel with\n  ssh -N -L 7717:127.0.0.1:7717 {}",
                connection.ssh_vikram, connection.ssh_host
            );
            Ok(())
        }
        other => Err(format!(
            "unknown connection mode `{other}`; use local, remote, ssh or peer"
        )),
    }
}

/// Resolve a secret from the environment, then `$VIKRAM_HOME/.env` (KEY=VALUE lines).
pub fn token(name: &str) -> Option<String> {
    if let Ok(value) = std::env::var(name) {
        if !value.trim().is_empty() {
            return Some(value);
        }
    }
    let text = std::fs::read_to_string(vikram_home().join(".env")).ok()?;
    text.lines().find_map(|line| {
        let line = line.trim();
        if line.starts_with('#') {
            return None;
        }
        let (key, value) = line.split_once('=')?;
        (key.trim() == name && !value.trim().is_empty()).then(|| value.trim().to_owned())
    })
}

/// `http://host:port/base` -> (host, port, base-path). HTTPS is refused honestly;
/// the supported remote is loopback or an SSH tunnel, both plain HTTP.
pub fn parse_http_url(url: &str) -> Result<(String, u16, String), String> {
    let rest = url.trim().trim_end_matches('/');
    let rest = rest
        .strip_prefix("http://")
        .ok_or_else(|| format!("`{url}` must be http:// (use an SSH tunnel for remote hosts)"))?;
    let (authority, path) = match rest.split_once('/') {
        Some((authority, path)) => (authority, format!("/{path}")),
        None => (rest, String::new()),
    };
    let (host, port) = match authority.rsplit_once(':') {
        Some((host, port)) => (
            host.to_string(),
            port.parse::<u16>()
                .map_err(|_| format!("bad port in `{url}`"))?,
        ),
        None => (authority.to_string(), 80),
    };
    if host.is_empty() {
        return Err(format!("`{url}` has no host"));
    }
    Ok((host, port, path))
}

fn http_get(
    host: &str,
    port: u16,
    path: &str,
    bearer: Option<&str>,
    timeout: Duration,
) -> Result<(u16, String), String> {
    http_request(host, port, "GET", path, bearer, None, timeout)
}

fn http_request(
    host: &str,
    port: u16,
    method: &str,
    path: &str,
    bearer: Option<&str>,
    body: Option<&str>,
    timeout: Duration,
) -> Result<(u16, String), String> {
    let address = (host, port)
        .to_socket_addrs()
        .map_err(|error| format!("cannot resolve {host}:{port}: {error}"))?
        .next()
        .ok_or_else(|| format!("{host}:{port} resolved to nothing"))?;
    let mut stream = TcpStream::connect_timeout(&address, timeout)
        .map_err(|error| format!("cannot reach {host}:{port}: {error}"))?;
    stream.set_read_timeout(Some(timeout)).ok();
    stream.set_write_timeout(Some(timeout)).ok();
    let mut request = format!("{method} {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n");
    if let Some(token) = bearer {
        request.push_str(&format!("Authorization: Bearer {token}\r\n"));
    }
    if let Some(body) = body {
        request.push_str("Content-Type: application/json\r\n");
        request.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    request.push_str("\r\n");
    if let Some(body) = body {
        request.push_str(body);
    }
    stream
        .write_all(request.as_bytes())
        .map_err(|error| format!("write failed: {error}"))?;
    let mut response = String::new();
    stream
        .take(256 * 1024)
        .read_to_string(&mut response)
        .map_err(|error| format!("read failed: {error}"))?;
    let status = response
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or_else(|| "malformed HTTP response".to_string())?;
    Ok((status, response))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn http_urls_parse_and_https_is_refused() {
        assert_eq!(
            parse_http_url("http://127.0.0.1:7717").unwrap(),
            ("127.0.0.1".into(), 7717, String::new())
        );
        assert_eq!(
            parse_http_url("http://example.test/api/").unwrap(),
            ("example.test".into(), 80, "/api".into())
        );
        assert!(parse_http_url("https://example.test").is_err());
    }

    #[test]
    fn a_real_local_health_probe_works() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 512];
                let _ = stream.read(&mut buf);
                let body = "{\"status\":\"ok\"}";
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        let (status, _) =
            http_get("127.0.0.1", port, "/health", None, Duration::from_secs(2)).expect("probe");
        assert_eq!(status, 200);
    }
}

/// Save a connection mode. Validation is structural; reachability is `vikram connection --test`.
pub fn configure(
    mode: &str,
    url: Option<String>,
    token_env: Option<String>,
    ssh_host: Option<String>,
    ssh_identity: Option<String>,
) -> Result<(), String> {
    let mut config = Config::load().map_err(|error| error.to_string())?;
    if !matches!(mode, "local" | "remote" | "ssh" | "peer") {
        return Err(format!(
            "unknown mode `{mode}`; use local, remote, ssh or peer (cloud is not offered)"
        ));
    }
    if let Some(url) = &url {
        parse_http_url(url)?;
    }
    match mode {
        "remote" | "peer" if url.is_none() => {
            return Err(format!("--mode {mode} needs --url http://host:port"));
        }
        "ssh" if ssh_host.as_deref().unwrap_or("").trim().is_empty() => {
            return Err("--mode ssh needs --ssh-host user@host[:port]".to_string());
        }
        _ => {}
    }
    config.connection.mode = mode.to_owned();
    if let Some(url) = url {
        config.connection.remote_url = url;
    }
    if let Some(name) = token_env {
        if !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') || name.is_empty() {
            return Err("--token-env must be an environment variable name".to_string());
        }
        config.connection.token_env = name;
    }
    if let Some(host) = ssh_host {
        config.connection.ssh_host = host;
    }
    if let Some(identity) = ssh_identity {
        config.connection.ssh_identity = identity;
    }
    config.save().map_err(|error| error.to_string())?;
    println!("connection mode: {mode}");
    println!("next: vikram connection --test");
    Ok(())
}

fn remote_target() -> Result<(String, u16, String, String, Duration), String> {
    let config = Config::load().map_err(|error| error.to_string())?;
    let connection = &config.connection;
    if !matches!(connection.mode.as_str(), "remote" | "peer") {
        return Err("this instance is not in remote/peer mode".to_string());
    }
    let (host, port, base) = parse_http_url(&connection.remote_url)?;
    let token = token(&connection.token_env)
        .ok_or_else(|| format!("${} is not set", connection.token_env))?;
    Ok((
        host,
        port,
        base,
        token,
        Duration::from_millis(connection.timeout_ms.max(200)),
    ))
}

/// List the remote instance's sessions.
pub fn remote_sessions() -> Result<(), String> {
    let (host, port, base, token, timeout) = remote_target()?;
    let (status, body) = http_get(
        &host,
        port,
        &format!("{base}/sessions"),
        Some(&token),
        timeout,
    )?;
    if status != 200 {
        return Err(format!("remote sessions: HTTP {status}: {body}"));
    }
    println!("{body}");
    Ok(())
}

/// Submit one turn to a remote session.
pub fn remote_submit(session: &str, text: &str) -> Result<(), String> {
    if text.trim().is_empty() {
        return Err("--text cannot be empty".to_string());
    }
    let (host, port, base, token, timeout) = remote_target()?;
    let body = serde_json::json!({"text": text}).to_string();
    let (status, response) = http_request(
        &host,
        port,
        "POST",
        &format!("{base}/sessions/{session}/submit"),
        Some(&token),
        Some(&body),
        timeout,
    )?;
    if !(200..300).contains(&status) {
        return Err(format!("remote submit: HTTP {status}: {response}"));
    }
    println!("{response}");
    Ok(())
}
