//! External MCP client bridge (`mcp.json`): connects HTTP & Stdio MCP servers and
//! registers their tools as deferred `mcp.<server>.<tool>` entries on `ToolRegistry`.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::Mutex;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use vikram_loop::schema::validate as validate_schema;
use vikram_loop::{
    Tool, ToolContext, ToolEffectClass, ToolError, ToolOutput, ToolRegistry, ToolSource,
};
use vikram_sandbox::{Sandbox, SandboxProfile};

pub const MCP_DEFAULT_STARTUP_TIMEOUT_MS: u64 = 30_000;
pub const MCP_DEFAULT_CATALOG_TIMEOUT_MS: u64 = 30_000;
pub const MCP_DEFAULT_EXECUTION_TIMEOUT_MS: u64 = 43_200_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct McpTimeouts {
    pub startup: u64,
    pub catalog: u64,
    pub execution: u64,
    /// Whether this server's tools may be exposed through Code Mode. Defaults to true.
    pub codemode: bool,
    /// Accepted for config parity, but a no-op: shared connections require the modern
    /// `2026-07-28` protocol, which this runtime does not support. Defaults to false.
    pub pool: bool,
}

impl Default for McpTimeouts {
    fn default() -> Self {
        Self {
            startup: MCP_DEFAULT_STARTUP_TIMEOUT_MS,
            catalog: MCP_DEFAULT_CATALOG_TIMEOUT_MS,
            execution: MCP_DEFAULT_EXECUTION_TIMEOUT_MS,
            codemode: true,
            pool: false,
        }
    }
}

impl McpTimeouts {
    fn timeout_ms_for(&self, method: &str) -> u64 {
        match method {
            "initialize" => self.startup,
            "tools/list" | "prompts/list" | "resources/list" | "resources/templates/list" => {
                self.catalog
            }
            _ => self.execution,
        }
    }

    pub fn phase_for(&self, method: &str) -> Duration {
        Duration::from_millis(self.timeout_ms_for(method))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum McpProtocol {
    #[default]
    Auto,
    Legacy,
    Modern,
}

impl McpProtocol {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim() {
            "auto" => Some(Self::Auto),
            "legacy" => Some(Self::Legacy),
            "2026-07-28" => Some(Self::Modern),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Legacy => "legacy",
            Self::Modern => "2026-07-28",
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct TimeoutPatch {
    startup: Option<u64>,
    catalog: Option<u64>,
    execution: Option<u64>,
}

impl TimeoutPatch {
    fn all(ms: u64) -> Self {
        Self {
            startup: Some(ms),
            catalog: Some(ms),
            execution: Some(ms),
        }
    }

    fn catalog_and_execution(ms: u64) -> Self {
        Self {
            startup: None,
            catalog: Some(ms),
            execution: Some(ms),
        }
    }

    fn overlay(&mut self, other: Self) {
        if other.startup.is_some() {
            self.startup = other.startup;
        }
        if other.catalog.is_some() {
            self.catalog = other.catalog;
        }
        if other.execution.is_some() {
            self.execution = other.execution;
        }
    }

    fn apply(self, base: McpTimeouts) -> McpTimeouts {
        McpTimeouts {
            startup: self.startup.unwrap_or(base.startup),
            catalog: self.catalog.unwrap_or(base.catalog),
            execution: self.execution.unwrap_or(base.execution),
            codemode: base.codemode,
            pool: base.pool,
        }
    }
}

/// Configured external MCP server transport parsed from `mcp.json`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum McpServerTransport {
    Stdio {
        command: String,
        #[serde(default)]
        args: Vec<String>,
        #[serde(default)]
        env: BTreeMap<String, String>,
        #[serde(default)]
        cwd: Option<String>,
    },
    Http {
        url: String,
        #[serde(default)]
        headers: BTreeMap<String, String>,
    },
}

/// Named MCP server definition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpServerConfig {
    pub name: String,
    pub transport: McpServerTransport,
    pub timeouts: McpTimeouts,
    pub protocol: McpProtocol,
}

/// Discovered external MCP server summary (safe to display; no secret headers printed).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpServerStatus {
    pub name: String,
    pub transport_kind: &'static str,
    pub tool_count: usize,
    pub error: Option<String>,
}

struct ParsedMcpEntry {
    disabled: bool,
    transport: Option<McpServerTransport>,
    timeouts: TimeoutPatch,
    protocol: McpProtocol,
    codemode: bool,
    pool: bool,
}

struct MergedMcpServer {
    config: McpServerConfig,
    timeouts: TimeoutPatch,
}

fn workspace_mcp_trust_key(workspace_root: &Path) -> String {
    let canonical =
        std::fs::canonicalize(workspace_root).unwrap_or_else(|_| workspace_root.to_path_buf());
    canonical
        .to_string_lossy()
        .as_bytes()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn workspace_mcp_trust_marker(workspace_root: &Path, vikram_home: &Path) -> PathBuf {
    vikram_home
        .join("mcp-trusted-workspaces")
        .join(workspace_mcp_trust_key(workspace_root))
}

pub fn workspace_mcp_trusted(workspace_root: &Path, vikram_home: &Path) -> bool {
    workspace_mcp_trust_marker(workspace_root, vikram_home).is_file()
}

pub fn set_workspace_mcp_trusted(
    workspace_root: &Path,
    vikram_home: &Path,
    trusted: bool,
) -> std::io::Result<()> {
    let marker = workspace_mcp_trust_marker(workspace_root, vikram_home);
    if trusted {
        if let Some(parent) = marker.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(marker, b"trusted\n")
    } else {
        match std::fs::remove_file(marker) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err),
        }
    }
}

fn parse_positive_ms(value: &Value) -> Option<u64> {
    let ms = value.as_u64()?;
    (ms > 0).then_some(ms)
}

fn parse_timeout_patch(value: &Value) -> Option<TimeoutPatch> {
    if let Some(ms) = parse_positive_ms(value) {
        return Some(TimeoutPatch::all(ms));
    }
    let obj = value.as_object()?;
    if obj.is_empty() {
        return Some(TimeoutPatch::default());
    }
    let mut patch = TimeoutPatch::default();
    let mut recognized = false;
    for (key, slot) in [
        ("startup", &mut patch.startup),
        ("catalog", &mut patch.catalog),
        ("execution", &mut patch.execution),
    ] {
        if let Some(raw) = obj.get(key) {
            recognized = true;
            *slot = Some(parse_positive_ms(raw)?);
        }
    }
    recognized.then_some(patch)
}

fn parse_string_array(value: &Value) -> Option<Vec<String>> {
    value
        .as_array()?
        .iter()
        .map(|item| item.as_str().map(str::to_owned))
        .collect()
}

fn parse_string_map(value: &Value) -> Option<BTreeMap<String, String>> {
    let obj = value.as_object()?;
    let mut out = BTreeMap::new();
    for (key, val) in obj {
        out.insert(key.clone(), val.as_str()?.to_owned());
    }
    Some(out)
}

fn parse_env_fields(obj: &Map<String, Value>) -> Option<BTreeMap<String, String>> {
    let mut env = match obj.get("environment") {
        Some(v) => parse_string_map(v)?,
        None => BTreeMap::new(),
    };
    if let Some(v) = obj.get("env") {
        env.extend(parse_string_map(v)?);
    }
    Some(env)
}

fn parse_headers_field(obj: &Map<String, Value>) -> Option<BTreeMap<String, String>> {
    match obj.get("headers") {
        Some(v) => parse_string_map(v),
        None => Some(BTreeMap::new()),
    }
}

fn parse_cwd_field(obj: &Map<String, Value>) -> Option<Option<String>> {
    match obj.get("cwd") {
        None => Some(None),
        Some(Value::String(s)) => Some(Some(s.clone())),
        Some(_) => None,
    }
}

fn parse_protocol_field(obj: &Map<String, Value>) -> Option<McpProtocol> {
    match obj.get("protocol") {
        None => Some(McpProtocol::Auto),
        Some(Value::String(s)) => McpProtocol::parse(s),
        Some(_) => None,
    }
}

fn parse_bool_field(obj: &Map<String, Value>, key: &str, default: bool) -> Option<bool> {
    match obj.get(key) {
        None => Some(default),
        Some(Value::Bool(b)) => Some(*b),
        Some(_) => None,
    }
}

fn parse_toggle(obj: &Map<String, Value>) -> Option<bool> {
    let disabled = match obj.get("disabled") {
        None => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => return None,
    };
    let enabled = match obj.get("enabled") {
        None => true,
        Some(Value::Bool(b)) => *b,
        Some(_) => return None,
    };
    Some(disabled || !enabled)
}

fn has_transport_fields(obj: &Map<String, Value>) -> bool {
    obj.contains_key("type") || obj.contains_key("command") || obj.contains_key("url")
}

fn parse_command_fields(obj: &Map<String, Value>) -> Option<(Option<String>, Vec<String>)> {
    let extra_args = match obj.get("args") {
        Some(v) => parse_string_array(v)?,
        None => Vec::new(),
    };
    match obj.get("command") {
        None => {
            if extra_args.is_empty() {
                Some((None, Vec::new()))
            } else {
                None
            }
        }
        Some(Value::String(raw)) => {
            let command = raw.trim();
            if command.is_empty() {
                return None;
            }
            Some((Some(command.to_owned()), extra_args))
        }
        Some(Value::Array(_)) => {
            let mut parts = parse_string_array(obj.get("command")?)?;
            if parts.is_empty() {
                return None;
            }
            let first = parts.remove(0);
            let command = first.trim();
            if command.is_empty() {
                return None;
            }
            parts.extend(extra_args);
            Some((Some(command.to_owned()), parts))
        }
        Some(_) => None,
    }
}

fn parse_url_field(obj: &Map<String, Value>) -> Option<Option<String>> {
    match obj.get("url") {
        None => Some(None),
        Some(Value::String(raw)) => {
            let trimmed = raw.trim();
            Some((!trimmed.is_empty()).then(|| trimmed.to_owned()))
        }
        Some(_) => None,
    }
}

fn disabled_marker(disabled: bool, obj: &Map<String, Value>) -> Option<Option<ParsedMcpEntry>> {
    if disabled && !has_transport_fields(obj) {
        Some(Some(ParsedMcpEntry {
            disabled: true,
            transport: None,
            timeouts: TimeoutPatch::default(),
            protocol: McpProtocol::Auto,
            codemode: true,
            pool: false,
        }))
    } else {
        Some(None)
    }
}

fn parse_legacy_v1_entry(value: &Value) -> Option<ParsedMcpEntry> {
    let obj = value.as_object()?;
    let disabled = parse_toggle(obj)?;
    let codemode = parse_bool_field(obj, "codemode", true)?;
    let pool = parse_bool_field(obj, "pool", false)?;
    if let Some(marker) = disabled_marker(disabled, obj)? {
        return Some(marker);
    }
    let kind = obj.get("type")?.as_str()?;
    let timeouts = match obj.get("timeout") {
        Some(v) => TimeoutPatch::all(parse_positive_ms(v)?),
        None => TimeoutPatch::default(),
    };
    let protocol = parse_protocol_field(obj)?;
    let (command, args) = parse_command_fields(obj)?;
    let url = parse_url_field(obj)?;
    let env = parse_env_fields(obj)?;
    let headers = parse_headers_field(obj)?;
    let cwd = parse_cwd_field(obj)?;
    match kind {
        "local" => {
            if url.is_some() || !headers.is_empty() {
                return None;
            }
            let command = command?;
            Some(ParsedMcpEntry {
                disabled,
                transport: Some(McpServerTransport::Stdio {
                    command,
                    args,
                    env,
                    cwd,
                }),
                timeouts,
                protocol,
                codemode,
                pool,
            })
        }
        "remote" => {
            if command.is_some()
                || !args.is_empty()
                || !env.is_empty()
                || cwd.as_deref().is_some_and(|s| !s.trim().is_empty())
            {
                return None;
            }
            let url = url?;
            Some(ParsedMcpEntry {
                disabled,
                transport: Some(McpServerTransport::Http { url, headers }),
                timeouts,
                protocol,
                codemode,
                pool,
            })
        }
        _ => None,
    }
}

fn parse_native_entry(value: &Value) -> Option<ParsedMcpEntry> {
    let obj = value.as_object()?;
    let disabled = parse_toggle(obj)?;
    let codemode = parse_bool_field(obj, "codemode", true)?;
    let pool = parse_bool_field(obj, "pool", false)?;
    if let Some(marker) = disabled_marker(disabled, obj)? {
        return Some(marker);
    }
    let kind = obj.get("type")?.as_str()?;
    let timeouts = match obj.get("timeout") {
        Some(v) => parse_timeout_patch(v)?,
        None => TimeoutPatch::default(),
    };
    let protocol = parse_protocol_field(obj)?;
    let url = parse_url_field(obj)?;
    let env = parse_env_fields(obj)?;
    let headers = parse_headers_field(obj)?;
    let cwd = parse_cwd_field(obj)?;
    match kind {
        "local" => {
            if !matches!(obj.get("command"), Some(Value::Array(_)))
                || url.is_some()
                || !headers.is_empty()
            {
                return None;
            }
            let (command, args) = parse_command_fields(obj)?;
            let command = command?;
            Some(ParsedMcpEntry {
                disabled,
                transport: Some(McpServerTransport::Stdio {
                    command,
                    args,
                    env,
                    cwd,
                }),
                timeouts,
                protocol,
                codemode,
                pool,
            })
        }
        "remote" => {
            let (command, args) = parse_command_fields(obj)?;
            if command.is_some()
                || !args.is_empty()
                || !env.is_empty()
                || cwd.as_deref().is_some_and(|s| !s.trim().is_empty())
            {
                return None;
            }
            let url = url?;
            Some(ParsedMcpEntry {
                disabled,
                transport: Some(McpServerTransport::Http { url, headers }),
                timeouts,
                protocol,
                codemode,
                pool,
            })
        }
        _ => None,
    }
}

fn parse_mcp_servers_entry(value: &Value) -> Option<ParsedMcpEntry> {
    let obj = value.as_object()?;
    let disabled = parse_toggle(obj)?;
    let codemode = parse_bool_field(obj, "codemode", true)?;
    let pool = parse_bool_field(obj, "pool", false)?;
    if let Some(marker) = disabled_marker(disabled, obj)? {
        return Some(marker);
    }
    let explicit_kind = match obj.get("type") {
        None => None,
        Some(Value::String(kind)) => Some(match kind.as_str() {
            "local" | "stdio" => false,
            "remote" | "http" => true,
            _ => return None,
        }),
        Some(_) => return None,
    };
    let timeouts = match obj.get("timeout") {
        Some(v) => parse_timeout_patch(v)?,
        None => TimeoutPatch::default(),
    };
    let protocol = parse_protocol_field(obj)?;
    let (command, args) = parse_command_fields(obj)?;
    let url = parse_url_field(obj)?;
    let env = parse_env_fields(obj)?;
    let headers = parse_headers_field(obj)?;
    let cwd = parse_cwd_field(obj)?;
    let is_remote = match (explicit_kind, command.is_some(), url.is_some()) {
        (Some(false), true, false) => false,
        (Some(true), false, true) => true,
        (Some(_), _, _) => return None,
        (None, true, false) => false,
        (None, false, true) => true,
        (None, _, _) => return None,
    };
    if is_remote {
        if !args.is_empty()
            || !env.is_empty()
            || cwd.as_deref().is_some_and(|s| !s.trim().is_empty())
        {
            return None;
        }
        let url = url?;
        Some(ParsedMcpEntry {
            disabled,
            transport: Some(McpServerTransport::Http { url, headers }),
            timeouts,
            protocol,
            codemode,
            pool,
        })
    } else {
        if !headers.is_empty() {
            return None;
        }
        let command = command?;
        Some(ParsedMcpEntry {
            disabled,
            transport: Some(McpServerTransport::Stdio {
                command,
                args,
                env,
                cwd,
            }),
            timeouts,
            protocol,
            codemode,
            pool,
        })
    }
}

fn apply_parsed_entry(
    merged: &mut BTreeMap<String, MergedMcpServer>,
    name: &str,
    parsed: ParsedMcpEntry,
) {
    if parsed.disabled {
        merged.remove(name);
        return;
    }
    let Some(transport) = parsed.transport else {
        return;
    };
    merged.insert(
        name.to_owned(),
        MergedMcpServer {
            config: McpServerConfig {
                name: name.to_owned(),
                transport,
                timeouts: McpTimeouts {
                    codemode: parsed.codemode,
                    pool: parsed.pool,
                    ..McpTimeouts::default()
                },
                protocol: parsed.protocol,
            },
            timeouts: parsed.timeouts,
        },
    );
}

pub fn resolve_mcp_cwd(workspace_root: &Path, raw: &str) -> PathBuf {
    if raw == "~" {
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home);
        }
    } else if let Some(rest) = raw.strip_prefix("~/")
        && let Some(home) = std::env::var_os("HOME")
    {
        return PathBuf::from(home).join(rest);
    }
    let path = Path::new(raw);
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        workspace_root.join(path)
    }
}

/// Loads MCP server entries from `<vikram_home>/mcp.json` (trusted home config) and,
/// only when explicitly trusted, `<workspace>/.vikram/mcp.json`.
///
/// Supports both OpenCode-style `mcp` (`local`/`remote` legacy and native `mcp.servers`)
/// and Vikram's legacy top-level `mcpServers`.
pub fn load_mcp_configs(workspace_root: &Path, vikram_home: Option<&Path>) -> Vec<McpServerConfig> {
    let mut merged: BTreeMap<String, MergedMcpServer> = BTreeMap::new();
    let mut global_patch = TimeoutPatch::default();
    let mut paths = Vec::new();
    if let Some(home) = vikram_home {
        paths.push(home.join("mcp.json"));
        if workspace_mcp_trusted(workspace_root, home) {
            paths.push(workspace_root.join(".vikram").join("mcp.json"));
        }
    }

    for path in paths {
        if !path.is_file() {
            continue;
        }
        let Ok(raw) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Ok(doc) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        let Some(doc_obj) = doc.as_object() else {
            continue;
        };

        let mut doc_global = TimeoutPatch::default();
        if let Some(ms) = doc_obj
            .get("experimental")
            .and_then(Value::as_object)
            .and_then(|exp| exp.get("mcp_timeout"))
            .and_then(parse_positive_ms)
        {
            doc_global.overlay(TimeoutPatch::catalog_and_execution(ms));
        }
        if let Some(mcp_obj) = doc_obj.get("mcp").and_then(Value::as_object) {
            if let Some(patch) = mcp_obj.get("timeout").and_then(parse_timeout_patch) {
                doc_global.overlay(patch);
            }
            for (name, value) in mcp_obj {
                if name == "servers" || name == "timeout" {
                    continue;
                }
                if let Some(parsed) = parse_legacy_v1_entry(value) {
                    apply_parsed_entry(&mut merged, name, parsed);
                }
            }
            if let Some(servers) = mcp_obj.get("servers").and_then(Value::as_object) {
                for (name, value) in servers {
                    if let Some(parsed) = parse_native_entry(value) {
                        apply_parsed_entry(&mut merged, name, parsed);
                    }
                }
            }
        }
        global_patch.overlay(doc_global);

        if let Some(servers) = doc_obj.get("mcpServers").and_then(Value::as_object) {
            for (name, value) in servers {
                if let Some(parsed) = parse_mcp_servers_entry(value) {
                    apply_parsed_entry(&mut merged, name, parsed);
                }
            }
        }
    }

    merged
        .into_values()
        .map(|mut entry| {
            let base = entry.config.timeouts;
            entry.config.timeouts = entry.timeouts.apply(global_patch.apply(base));
            entry.config
        })
        .collect()
}

const MCP_PROBE_TIMEOUT_MS: u64 = 5_000;
const MCP_MODERN_PROTOCOL: &str = "2026-07-28";
const MCP_MODERN_UNSUPPORTED_ERROR: &str =
    "MCP protocol `2026-07-28` is not supported by this runtime";

fn rejects_unknown_mcp_query(host: &str) -> bool {
    if host.ends_with(".googleapis.com") {
        return true;
    }
    if matches!(host, "mcp.dropbox.com" | "localhost" | "[::1]" | "::1") {
        return true;
    }
    let mut search_from = 0;
    while let Some(rel) = host[search_from..].find("zohomcp.") {
        let idx = search_from + rel;
        let preceded_by_boundary = idx == 0 || host.as_bytes()[idx - 1] == b'.';
        let rest = &host[idx + "zohomcp.".len()..];
        if preceded_by_boundary
            && !rest.is_empty()
            && rest.bytes().all(|b| b.is_ascii_lowercase() || b == b'.')
        {
            return true;
        }
        search_from = idx + 1;
    }
    let mut octets = host.split('.');
    octets.next() == Some("127")
        && octets.clone().count() == 3
        && octets.all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
}

fn dial_mcp_url(configured_url: &str, codemode: bool) -> Option<String> {
    if !codemode {
        return None;
    }
    let mut url = reqwest::Url::parse(configured_url).ok()?;
    if url.query_pairs().any(|(key, _)| key == "codemode") {
        return None;
    }
    if rejects_unknown_mcp_query(url.host_str().unwrap_or("")) {
        return None;
    }
    url.query_pairs_mut().append_pair("codemode", "false");
    Some(url.to_string())
}

fn legacy_initialize_params() -> Value {
    json!({
        "protocolVersion": "2025-11-25",
        "capabilities": {},
        "clientInfo": { "name": "vikram", "version": env!("CARGO_PKG_VERSION") }
    })
}

fn discover_probe_params() -> Value {
    json!({
        "_meta": {
            "io.modelcontextprotocol/clientInfo": {
                "name": "vikram",
                "version": env!("CARGO_PKG_VERSION")
            },
            "io.modelcontextprotocol/clientCapabilities": {}
        }
    })
}

fn build_mcp_http_client(timeouts: McpTimeouts) -> Client {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let tls = rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();

    Client::builder()
        .use_preconfigured_tls(tls)
        .connect_timeout(Duration::from_millis(timeouts.startup))
        .timeout(Duration::from_millis(timeouts.execution))
        .build()
        .unwrap_or_else(|_| Client::new())
}

struct StdioConnection {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

#[derive(Debug, Clone)]
enum RpcCallError {
    Timeout(String),
    Closed(String),
    HttpStatus { status: u16, message: String },
    ServerError(String),
    UnsupportedModern(String),
    Other(String),
}

impl RpcCallError {
    fn is_http_400_or_404(&self) -> bool {
        matches!(self, Self::HttpStatus { status, .. } if *status == 400 || *status == 404)
    }
}

impl std::fmt::Display for RpcCallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Timeout(msg)
            | Self::Closed(msg)
            | Self::ServerError(msg)
            | Self::UnsupportedModern(msg)
            | Self::Other(msg) => f.write_str(msg),
            Self::HttpStatus { message, .. } => f.write_str(message),
        }
    }
}

#[derive(Clone)]
enum LiveTransport {
    Http {
        client: Client,
        url: String,
        headers: BTreeMap<String, String>,
    },
    Stdio(Arc<Mutex<StdioConnection>>),
}

struct LiveServer {
    transport: LiveTransport,
    next_id: AtomicU64,
    tools_dirty: Arc<AtomicBool>,
    timeouts: McpTimeouts,
}

impl LiveServer {
    fn new(transport: LiveTransport, timeouts: McpTimeouts) -> Self {
        Self {
            transport,
            next_id: AtomicU64::new(1),
            tools_dirty: Arc::new(AtomicBool::new(false)),
            timeouts,
        }
    }

    /// Whether the server announced `notifications/tools/list_changed` since
    /// the last check.
    fn take_tools_dirty(&self) -> bool {
        self.tools_dirty.swap(false, Ordering::SeqCst)
    }

    fn uses_network(&self) -> bool {
        matches!(self.transport, LiveTransport::Http { .. })
    }

    async fn call_jsonrpc_gated(
        &self,
        method: &str,
        params: Value,
        allow_network: bool,
    ) -> Result<Value, String> {
        if self.uses_network() && !allow_network {
            return Err("network egress is not allowed by the active capability lease".to_owned());
        }
        self.call_jsonrpc(method, params).await
    }

    async fn call_jsonrpc(&self, method: &str, params: Value) -> Result<Value, String> {
        let timeout_ms = self.timeouts.timeout_ms_for(method);
        self.call_jsonrpc_with_timeout(method, params, Duration::from_millis(timeout_ms))
            .await
            .map_err(|err| err.to_string())
    }

    async fn call_jsonrpc_with_timeout(
        &self,
        method: &str,
        params: Value,
        phase_timeout: Duration,
    ) -> Result<Value, RpcCallError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let req_body = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });

        let timeout_ms = phase_timeout.as_millis() as u64;
        let resp_val: Value = match &self.transport {
            LiveTransport::Http {
                client,
                url,
                headers,
            } => {
                let mut builder = client
                    .post(url)
                    .header("Content-Type", "application/json")
                    .header("Accept", "application/json")
                    .timeout(phase_timeout);
                for (k, v) in headers {
                    builder = builder.header(k.as_str(), v.as_str());
                }
                let resp = builder.json(&req_body).send().await.map_err(|e| {
                    let timed_out = e.is_timeout();
                    let e = e.without_url();
                    let message = if timed_out {
                        format!("MCP HTTP transport error: {e} (timed out after {timeout_ms}ms)")
                    } else {
                        format!("MCP HTTP transport error: {e}")
                    };
                    if timed_out {
                        RpcCallError::Timeout(message)
                    } else {
                        RpcCallError::Other(message)
                    }
                })?;
                let status = resp.status();
                let body = resp.text().await.map_err(|e| {
                    let timed_out = e.is_timeout();
                    let e = e.without_url();
                    let message = if timed_out {
                        format!("MCP HTTP read error: {e} (timed out after {timeout_ms}ms)")
                    } else {
                        format!("MCP HTTP read error: {e}")
                    };
                    if timed_out {
                        RpcCallError::Timeout(message)
                    } else {
                        RpcCallError::Other(message)
                    }
                })?;
                if !status.is_success() {
                    return Err(RpcCallError::HttpStatus {
                        status: status.as_u16(),
                        message: format!("MCP HTTP {status}: {body}"),
                    });
                }
                serde_json::from_str(&body).map_err(|e| {
                    RpcCallError::Other(format!("invalid MCP HTTP JSON-RPC response: {e}"))
                })?
            }
            LiveTransport::Stdio(conn_arc) => {
                let mut conn = conn_arc.lock().await;
                let mut line = serde_json::to_string(&req_body)
                    .map_err(|e| RpcCallError::Other(format!("serialize JSON-RPC: {e}")))?;
                line.push('\n');
                conn.stdin
                    .write_all(line.as_bytes())
                    .await
                    .map_err(|e| RpcCallError::Closed(format!("MCP stdio write failed: {e}")))?;
                conn.stdin
                    .flush()
                    .await
                    .map_err(|e| RpcCallError::Closed(format!("MCP stdio flush failed: {e}")))?;

                let mut resp_line = String::new();
                let deadline = tokio::time::Instant::now() + phase_timeout;
                loop {
                    resp_line.clear();
                    let fut = conn.stdout.read_line(&mut resp_line);
                    let n = tokio::time::timeout_at(deadline, fut)
                        .await
                        .map_err(|_| {
                            RpcCallError::Timeout(format!(
                                "MCP stdio response timed out after {timeout_ms}ms"
                            ))
                        })?
                        .map_err(|e| RpcCallError::Closed(format!("MCP stdio read failed: {e}")))?;
                    if n == 0 {
                        return Err(RpcCallError::Closed(
                            "MCP stdio server closed stdout".to_owned(),
                        ));
                    }
                    let trimmed = resp_line.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    let val: Value = serde_json::from_str(trimmed).map_err(|e| {
                        RpcCallError::Other(format!("invalid MCP stdio JSON-RPC line: {e}"))
                    })?;
                    if val.get("id").is_none()
                        && val.get("method").and_then(Value::as_str)
                            == Some("notifications/tools/list_changed")
                    {
                        note_tools_list_changed(&self.tools_dirty);
                        continue;
                    }
                    let matches_id = val.get("id").is_some_and(|v| {
                        v.as_u64() == Some(id)
                            || v.as_str().and_then(|s| s.parse::<u64>().ok()) == Some(id)
                    });
                    if matches_id {
                        break val;
                    }
                }
            }
        };

        if let Some(err_obj) = resp_val.get("error") {
            let msg = err_obj
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("unknown MCP error");
            return Err(RpcCallError::ServerError(format!(
                "MCP server error: {msg}"
            )));
        }
        Ok(resp_val.get("result").cloned().unwrap_or(Value::Null))
    }

    async fn send_notification(&self, method: &str, params: Value) -> Result<(), String> {
        let req_body = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        });
        match &self.transport {
            LiveTransport::Http {
                client,
                url,
                headers,
            } => {
                let mut builder = client
                    .post(url)
                    .header("Content-Type", "application/json")
                    .header("Accept", "application/json")
                    .timeout(Duration::from_millis(self.timeouts.startup));
                for (k, v) in headers {
                    builder = builder.header(k.as_str(), v.as_str());
                }
                let _ = builder.json(&req_body).send().await;
                Ok(())
            }
            LiveTransport::Stdio(conn_arc) => {
                let mut conn = conn_arc.lock().await;
                let mut line = serde_json::to_string(&req_body)
                    .map_err(|e| format!("serialize JSON-RPC notification: {e}"))?;
                line.push('\n');
                conn.stdin
                    .write_all(line.as_bytes())
                    .await
                    .map_err(|e| format!("MCP stdio write failed: {e}"))?;
                conn.stdin
                    .flush()
                    .await
                    .map_err(|e| format!("MCP stdio flush failed: {e}"))?;
                Ok(())
            }
        }
    }

    async fn shutdown(&self) {
        if let LiveTransport::Stdio(conn_arc) = &self.transport {
            let mut conn = conn_arc.lock().await;
            let _ = conn.child.kill().await;
        }
    }
}

fn new_http_live_server(
    url: String,
    headers: BTreeMap<String, String>,
    timeouts: McpTimeouts,
) -> Arc<LiveServer> {
    Arc::new(LiveServer::new(
        LiveTransport::Http {
            client: build_mcp_http_client(timeouts),
            url,
            headers,
        },
        timeouts,
    ))
}

fn modern_only_supported_versions(result: &Value) -> Option<Vec<String>> {
    let versions: Vec<String> = result
        .get("supportedVersions")
        .and_then(Value::as_array)?
        .iter()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect();
    if versions.is_empty() || !versions.iter().all(|v| v == MCP_MODERN_PROTOCOL) {
        return None;
    }
    Some(versions)
}

fn unsupported_modern_message(versions: &[String]) -> String {
    format!(
        "{MCP_MODERN_UNSUPPORTED_ERROR}; the server supports {}",
        versions.join(", ")
    )
}

fn remaining_startup(deadline: Instant) -> Option<Duration> {
    let remaining = deadline.checked_duration_since(Instant::now())?;
    (remaining.as_millis() > 0).then_some(remaining)
}

async fn perform_legacy_initialize(
    server: &LiveServer,
    timeout: Duration,
) -> Result<(), RpcCallError> {
    server
        .call_jsonrpc_with_timeout("initialize", legacy_initialize_params(), timeout)
        .await?;
    server
        .send_notification("notifications/initialized", json!({}))
        .await
        .map_err(RpcCallError::Other)
}

async fn negotiate_http_at(
    url: &str,
    headers: &BTreeMap<String, String>,
    timeouts: McpTimeouts,
    protocol: McpProtocol,
    deadline: Instant,
) -> Result<Arc<LiveServer>, RpcCallError> {
    let server = new_http_live_server(url.to_owned(), headers.clone(), timeouts);
    match protocol {
        McpProtocol::Legacy => {
            let Some(timeout) = remaining_startup(deadline) else {
                return Err(RpcCallError::Timeout(format!(
                    "MCP HTTP request timed out after {}ms",
                    timeouts.startup
                )));
            };
            perform_legacy_initialize(&server, timeout).await?;
            Ok(server)
        }
        McpProtocol::Auto => {
            let probe_timeout = Duration::from_millis(MCP_PROBE_TIMEOUT_MS.min(timeouts.startup));
            match server
                .call_jsonrpc_with_timeout(
                    "server/discover",
                    discover_probe_params(),
                    probe_timeout,
                )
                .await
            {
                Ok(result) => {
                    if let Some(versions) = modern_only_supported_versions(&result) {
                        return Err(RpcCallError::UnsupportedModern(unsupported_modern_message(
                            &versions,
                        )));
                    }
                    let Some(timeout) = remaining_startup(deadline) else {
                        return Err(RpcCallError::Timeout(format!(
                            "MCP HTTP request timed out after {}ms",
                            timeouts.startup
                        )));
                    };
                    perform_legacy_initialize(&server, timeout).await?;
                    Ok(server)
                }
                Err(err @ RpcCallError::UnsupportedModern(_)) => Err(err),
                Err(probe_err) => {
                    let Some(remaining) = remaining_startup(deadline) else {
                        return Err(probe_err);
                    };
                    let fresh = new_http_live_server(url.to_owned(), headers.clone(), timeouts);
                    match perform_legacy_initialize(&fresh, remaining).await {
                        Ok(()) => Ok(fresh),
                        Err(err) => Err(err),
                    }
                }
            }
        }
        McpProtocol::Modern => Err(RpcCallError::UnsupportedModern(
            MCP_MODERN_UNSUPPORTED_ERROR.to_owned(),
        )),
    }
}

async fn connect_http(
    configured_url: String,
    headers: BTreeMap<String, String>,
    timeouts: McpTimeouts,
    protocol: McpProtocol,
) -> Result<Arc<LiveServer>, String> {
    let dialed = dial_mcp_url(&configured_url, timeouts.codemode);
    let effective_url = dialed.clone().unwrap_or_else(|| configured_url.clone());
    let deadline = Instant::now() + Duration::from_millis(timeouts.startup);
    match negotiate_http_at(&effective_url, &headers, timeouts, protocol, deadline).await {
        Ok(server) => Ok(server),
        Err(err) if dialed.is_some() && err.is_http_400_or_404() => {
            negotiate_http_at(&configured_url, &headers, timeouts, protocol, deadline)
                .await
                .map_err(|err| err.to_string())
        }
        Err(err) => Err(err.to_string()),
    }
}

#[allow(clippy::too_many_arguments)]
async fn connect_stdio(
    sandbox_profile: SandboxProfile,
    workspace_root: &Path,
    command: &str,
    args: &[String],
    env: &BTreeMap<String, String>,
    resolved_cwd: Option<&Path>,
    timeouts: McpTimeouts,
    protocol: McpProtocol,
) -> Result<Arc<LiveServer>, String> {
    let server = spawn_stdio_server(
        sandbox_profile,
        workspace_root,
        command,
        args,
        env,
        resolved_cwd,
        timeouts,
    )
    .await?;
    let startup = Duration::from_millis(timeouts.startup);
    match protocol {
        McpProtocol::Legacy => {
            if let Err(err) = perform_legacy_initialize(&server, startup).await {
                server.shutdown().await;
                return Err(err.to_string());
            }
            Ok(server)
        }
        McpProtocol::Modern => {
            server.shutdown().await;
            Err(MCP_MODERN_UNSUPPORTED_ERROR.to_owned())
        }
        McpProtocol::Auto => {
            let probe_timeout = Duration::from_millis(MCP_PROBE_TIMEOUT_MS.min(timeouts.startup));
            match server
                .call_jsonrpc_with_timeout(
                    "server/discover",
                    discover_probe_params(),
                    probe_timeout,
                )
                .await
            {
                Ok(result) => {
                    if let Some(versions) = modern_only_supported_versions(&result) {
                        server.shutdown().await;
                        return Err(unsupported_modern_message(&versions));
                    }
                    if let Err(err) = perform_legacy_initialize(&server, startup).await {
                        server.shutdown().await;
                        return Err(err.to_string());
                    }
                    Ok(server)
                }
                Err(RpcCallError::UnsupportedModern(msg)) => {
                    server.shutdown().await;
                    Err(msg)
                }
                Err(RpcCallError::Timeout(_)) => {
                    // A silent legacy server leaves the process alive; initialize on the same connection.
                    if let Err(err) = perform_legacy_initialize(&server, startup).await {
                        server.shutdown().await;
                        return Err(err.to_string());
                    }
                    Ok(server)
                }
                Err(_) => {
                    // A legacy server may exit or reject the unknown probe; respawn fresh for initialize.
                    server.shutdown().await;
                    let fresh = spawn_stdio_server(
                        sandbox_profile,
                        workspace_root,
                        command,
                        args,
                        env,
                        resolved_cwd,
                        timeouts,
                    )
                    .await?;
                    if let Err(err) = perform_legacy_initialize(&fresh, startup).await {
                        fresh.shutdown().await;
                        return Err(err.to_string());
                    }
                    Ok(fresh)
                }
            }
        }
    }
}

/// Spawns a stdio MCP server under the runtime's confinement.
///
/// The server is third-party code: it gets the sandbox the user selected and only the
/// environment its own config declares, never the runtime's provider keys. A profile that
/// cannot be enforced refuses the connection instead of running the server on the host.
async fn spawn_stdio_server(
    sandbox_profile: SandboxProfile,
    workspace_root: &Path,
    command: &str,
    args: &[String],
    env: &BTreeMap<String, String>,
    cwd: Option<&Path>,
    timeouts: McpTimeouts,
) -> Result<Arc<LiveServer>, String> {
    let sandbox =
        Sandbox::detect_with_profile(sandbox_profile, sandbox_profile.wants_network(), Vec::new())
            .with_child_env(env.iter().map(|(k, v)| (k.clone(), v.clone())));

    let mut std_cmd = std::process::Command::new(command);
    std_cmd.args(args);
    if let Some(cwd) = cwd {
        std_cmd.current_dir(cwd);
    }
    sandbox
        .wrap_command_enforced(&mut std_cmd, workspace_root)
        .map_err(|err| format!("cannot confine `{command}`: {err}"))?;
    if let Some(cwd) = cwd {
        // `wrap_command_enforced` rebuilds the Command; re-apply current_dir so the
        // inner process still starts in the configured directory.
        std_cmd.current_dir(cwd);
    }
    sandbox.apply_scrubbed_env(&mut std_cmd, workspace_root);
    // Stdio goes on after `wrap_command_enforced`: wrapping rebuilds the `Command` and stdio has
    // no getter, so pipes configured first are dropped and the server would run against the
    // runtime's own stdin/stdout instead of the JSON-RPC pipes.
    std_cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());

    let mut child = Command::from(std_cmd)
        .spawn()
        .map_err(|err| format!("failed spawning `{command}`: {err}"))?;
    let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
        return Err("failed capturing stdio pipes".to_owned());
    };
    Ok(Arc::new(LiveServer::new(
        LiveTransport::Stdio(Arc::new(Mutex::new(StdioConnection {
            child,
            stdin,
            stdout: BufReader::new(stdout),
        }))),
        timeouts,
    )))
}

/// Manages active external MCP server connections and shuts down stdio child processes cleanly.
#[derive(Default)]
pub struct McpClientManager {
    servers: HashMap<String, Arc<LiveServer>>,
    pub statuses: Vec<McpServerStatus>,
}

impl McpClientManager {
    /// Connects to all configured MCP servers in `<workspace>/.vikram/mcp.json` and
    /// `<vikram_home>/mcp.json`, registering discovered tools as deferred on `registry`.
    pub async fn connect_and_register(
        workspace_root: &Path,
        vikram_home: Option<&Path>,
        registry: &ToolRegistry,
        sandbox_profile: SandboxProfile,
    ) -> Self {
        let configs = load_mcp_configs(workspace_root, vikram_home);
        Self::connect_configs(configs, registry, sandbox_profile, workspace_root).await
    }

    /// Connects explicit [`McpServerConfig`] entries and registers discovered deferred tools.
    ///
    /// A stdio server is third-party code, so its process is spawned through the same
    /// confinement gate as every other child and can be refused outright.
    pub async fn connect_configs(
        configs: Vec<McpServerConfig>,
        registry: &ToolRegistry,
        sandbox_profile: SandboxProfile,
        workspace_root: &Path,
    ) -> Self {
        let mut manager = Self::default();
        if configs.is_empty() {
            return manager;
        }

        for cfg in configs {
            let transport_kind = match &cfg.transport {
                McpServerTransport::Http { .. } => "http",
                McpServerTransport::Stdio { .. } => "stdio",
            };
            if cfg.protocol == McpProtocol::Modern {
                manager.statuses.push(McpServerStatus {
                    name: cfg.name,
                    transport_kind,
                    tool_count: 0,
                    error: Some(MCP_MODERN_UNSUPPORTED_ERROR.to_owned()),
                });
                continue;
            }
            let timeouts = cfg.timeouts;
            let live_res: Result<Arc<LiveServer>, String> = match cfg.transport {
                McpServerTransport::Http { url, headers } => {
                    connect_http(url, headers, timeouts, cfg.protocol).await
                }
                McpServerTransport::Stdio {
                    command,
                    args,
                    env,
                    cwd,
                } => {
                    let resolved_cwd = cwd
                        .as_deref()
                        .map(str::trim)
                        .filter(|raw| !raw.is_empty())
                        .map(|raw| resolve_mcp_cwd(workspace_root, raw));
                    connect_stdio(
                        sandbox_profile,
                        workspace_root,
                        &command,
                        &args,
                        &env,
                        resolved_cwd.as_deref(),
                        timeouts,
                        cfg.protocol,
                    )
                    .await
                }
            };

            let server = match live_res {
                Ok(s) => s,
                Err(err) => {
                    manager.statuses.push(McpServerStatus {
                        name: cfg.name,
                        transport_kind,
                        tool_count: 0,
                        error: Some(err),
                    });
                    continue;
                }
            };

            let list_val = match server.call_jsonrpc("tools/list", json!({})).await {
                Ok(v) => v,
                Err(err) => {
                    server.shutdown().await;
                    manager.statuses.push(McpServerStatus {
                        name: cfg.name,
                        transport_kind,
                        tool_count: 0,
                        error: Some(err),
                    });
                    continue;
                }
            };

            let mut count = 0usize;
            if let Some(tools_arr) = list_val.get("tools").and_then(Value::as_array) {
                for t in tools_arr {
                    let Some(remote_name) = t
                        .get("name")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    else {
                        continue;
                    };
                    let description = t
                        .get("description")
                        .and_then(Value::as_str)
                        .unwrap_or("External MCP tool")
                        .to_owned();
                    let input_schema = t
                        .get("inputSchema")
                        .or_else(|| t.get("input_schema"))
                        .cloned()
                        .unwrap_or_else(|| json!({ "type": "object" }));
                    let output_schema = t
                        .get("outputSchema")
                        .or_else(|| t.get("output_schema"))
                        .cloned();
                    let (effect, idempotent) = effect_from_annotations(t);
                    let full_name = format!("mcp.{}.{}", cfg.name, remote_name);
                    registry.register_deferred_with_source(
                        Arc::new(McpBridgedTool {
                            full_name,
                            remote_name: remote_name.to_owned(),
                            description,
                            input_schema,
                            output_schema,
                            effect,
                            idempotent,
                            server: Arc::clone(&server),
                        }),
                        ToolSource::Mcp,
                    );
                    count += 1;
                }
            }

            manager.servers.insert(cfg.name.clone(), server);
            manager.statuses.push(McpServerStatus {
                name: cfg.name,
                transport_kind,
                tool_count: count,
                error: None,
            });
        }

        manager
    }

    /// Directly invokes `tools/call` on a connected external MCP server by name.
    ///
    /// `allow_network` is enforced for HTTP transports so direct calls cannot bypass
    /// the active capability lease's network policy.
    pub async fn call_tool(
        &self,
        server_name: &str,
        tool_name: &str,
        arguments: Value,
        allow_network: bool,
    ) -> Result<Value, String> {
        let server = self
            .servers
            .get(server_name)
            .ok_or_else(|| format!("MCP server `{server_name}` is not connected"))?;
        server
            .call_jsonrpc_gated(
                "tools/call",
                json!({
                    "name": tool_name,
                    "arguments": arguments,
                }),
                allow_network,
            )
            .await
    }

    /// Refetches `tools/list` for one server and atomically replaces its
    /// `mcp.<server>.*` tool entries in the registry via `transform`.
    pub async fn refresh_tools(
        &self,
        server_name: &str,
        registry: &ToolRegistry,
    ) -> Result<usize, String> {
        let Some(server) = self.servers.get(server_name).cloned() else {
            return Err(format!("MCP server `{server_name}` is not connected"));
        };
        let list_val = server.call_jsonrpc("tools/list", json!({})).await?;
        let prefix = format!("mcp.{server_name}.");
        let mut new_tools: Vec<Arc<dyn Tool>> = Vec::new();
        if let Some(tools_arr) = list_val.get("tools").and_then(Value::as_array) {
            for t in tools_arr {
                let Some(remote_name) = t
                    .get("name")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                else {
                    continue;
                };
                let description = t
                    .get("description")
                    .and_then(Value::as_str)
                    .unwrap_or("External MCP tool")
                    .to_owned();
                let input_schema = t
                    .get("inputSchema")
                    .or_else(|| t.get("input_schema"))
                    .cloned()
                    .unwrap_or_else(|| json!({ "type": "object" }));
                let output_schema = t
                    .get("outputSchema")
                    .or_else(|| t.get("output_schema"))
                    .cloned();
                let (effect, idempotent) = effect_from_annotations(t);
                new_tools.push(Arc::new(McpBridgedTool {
                    full_name: format!("{prefix}{remote_name}"),
                    remote_name: remote_name.to_owned(),
                    description,
                    input_schema,
                    output_schema,
                    effect,
                    idempotent,
                    server: Arc::clone(&server),
                }));
            }
        }
        let count = new_tools.len();
        registry.transform(|edit| {
            edit.remove_prefix(&prefix);
            for tool in new_tools {
                edit.add_deferred(tool, ToolSource::Mcp);
            }
        });
        Ok(count)
    }

    /// Refreshes every server that announced `notifications/tools/list_changed`.
    pub async fn refresh_dirty_tools(&self, registry: &ToolRegistry) -> Vec<String> {
        let mut refreshed = Vec::new();
        for (name, server) in &self.servers {
            if server.take_tools_dirty()
                && let Ok(_) = self.refresh_tools(name, registry).await
            {
                refreshed.push(name.clone());
            }
        }
        refreshed
    }

    /// Spawns a background task that polls for tool-list-changed notifications
    /// and updates the live registry.
    pub fn spawn_refresh_loop(self: &Arc<Self>, registry: ToolRegistry, cancel: CancellationToken) {
        let manager = Arc::clone(self);
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = cancel.cancelled() => break,
                    _ = tokio::time::sleep(Duration::from_millis(300)) => {}
                }
                let _ = manager.refresh_dirty_tools(&registry).await;
            }
        });
    }

    pub async fn shutdown(&self) {
        for srv in self.servers.values() {
            srv.shutdown().await;
        }
    }
}

fn note_tools_list_changed(flag: &AtomicBool) {
    flag.store(true, Ordering::SeqCst);
}

/// Derives an effect class and idempotency hint from MCP tool annotations.
/// Falls back to `Mutating` when the server gives no annotations.
fn effect_from_annotations(tool: &Value) -> (ToolEffectClass, bool) {
    let annotations = tool.get("annotations");
    let read_only = annotations
        .and_then(|a| a.get("readOnlyHint"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let destructive = annotations
        .and_then(|a| a.get("destructiveHint"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let idempotent = annotations
        .and_then(|a| a.get("idempotentHint"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if read_only && !destructive {
        if idempotent {
            (ToolEffectClass::IdempotentDryRun, true)
        } else {
            (ToolEffectClass::PureRead, false)
        }
    } else {
        (ToolEffectClass::Mutating, idempotent)
    }
}

/// Normalizes an MCP `tools/call` result into model-facing text.
///
/// Prefers `structuredContent` (pretty JSON, validated against the tool's
/// output schema when present), then text content parts, then a JSON fallback.
fn normalize_mcp_result(result: &Value, output_schema: Option<&Value>) -> (String, bool) {
    let is_error = result
        .get("isError")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if let Some(structured) = result.get("structuredContent") {
        if let Some(schema) = output_schema
            && let Err(reason) = validate_schema(schema, structured)
        {
            return (
                format!("MCP structuredContent failed output schema validation: {reason}"),
                true,
            );
        }
        let text =
            serde_json::to_string_pretty(structured).unwrap_or_else(|_| structured.to_string());
        return (text, is_error);
    }
    if let Some(content) = result.get("content").and_then(Value::as_array) {
        let parts: Vec<String> = content
            .iter()
            .filter_map(|item| item.get("text").and_then(Value::as_str).map(str::to_owned))
            .collect();
        if !parts.is_empty() {
            return (parts.join("\n"), is_error);
        }
    }
    let text = serde_json::to_string_pretty(result).unwrap_or_else(|_| result.to_string());
    (text, is_error)
}

struct McpBridgedTool {
    full_name: String,
    remote_name: String,
    description: String,
    input_schema: Value,
    output_schema: Option<Value>,
    effect: ToolEffectClass,
    idempotent: bool,
    server: Arc<LiveServer>,
}

#[async_trait]
impl Tool for McpBridgedTool {
    fn name(&self) -> &str {
        &self.full_name
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn input_schema(&self) -> Value {
        self.input_schema.clone()
    }

    fn output_schema(&self) -> Option<Value> {
        self.output_schema.clone()
    }

    fn idempotent_hint(&self) -> bool {
        self.idempotent
    }

    fn effect_class(&self, _input: &Value) -> ToolEffectClass {
        self.effect
    }

    fn conflict_key(&self, _input: &Value) -> Option<String> {
        Some(self.full_name.clone())
    }

    async fn execute(&self, input: Value, ctx: ToolContext) -> Result<ToolOutput, ToolError> {
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        let call_fut = self.server.call_jsonrpc_gated(
            "tools/call",
            json!({
                "name": self.remote_name,
                "arguments": input,
            }),
            ctx.lease.allow_network,
        );
        let result = tokio::select! {
            biased;
            _ = ctx.cancel.cancelled() => return Err(ToolError::Cancelled),
            res = call_fut => res.map_err(|e| {
                if e.contains("network egress is not allowed") {
                    ToolError::CapabilityDenied(e)
                } else {
                    ToolError::ExecutionFailed(e)
                }
            })?,
        };

        let (text, is_error) = normalize_mcp_result(&result, self.output_schema.as_ref());
        if is_error {
            Ok(ToolOutput::error(text))
        } else {
            Ok(ToolOutput::ok(text))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use tempfile::TempDir;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio_util::sync::CancellationToken;
    use vikram_kernel::{CapabilityLease, KernelStore, now_ms};
    use vikram_loop::{FileStampTracker, PathLockTable};

    /// Spawns the env probe under `profile` and returns what the server printed. `None` means the
    /// profile cannot be enforced on this host, so there is nothing honest to assert.
    async fn probe_server_output(profile: SandboxProfile) -> Option<String> {
        if !profile_allows_host_spawn(profile) {
            return None;
        }
        unsafe { std::env::set_var("VIKRAM_TEST_PROVIDER_KEY", "sk-do-not-leak") };
        let mut env = BTreeMap::new();
        env.insert("MCP_DECLARED".to_string(), "s3cret".to_string());
        let workspace = TempDir::new().unwrap();

        let server = spawn_stdio_server(
            profile,
            workspace.path(),
            "sh",
            &[
                "-c".to_string(),
                "echo KEY=$VIKRAM_TEST_PROVIDER_KEY; \
                 echo DECLARED=$MCP_DECLARED; \
                 echo PATH_SET=${PATH:+yes}"
                    .to_string(),
            ],
            &env,
            None,
            McpTimeouts::default(),
        )
        .await;
        unsafe { std::env::remove_var("VIKRAM_TEST_PROVIDER_KEY") };
        let server = server.expect("spawn the probe server");

        let LiveTransport::Stdio(conn) = &server.transport else {
            panic!("the probe server is stdio");
        };
        let mut conn = conn.lock().await;
        let mut output = String::new();
        conn.stdout
            .read_to_string(&mut output)
            .await
            .expect("read the probe output");
        drop(conn);
        server.shutdown().await;
        Some(output)
    }

    fn profile_allows_host_spawn(profile: SandboxProfile) -> bool {
        profile == SandboxProfile::Off
            || Sandbox::detect_with_profile(profile, false, Vec::new()).is_enforced()
    }

    fn assert_confined_env(output: &str) {
        assert!(
            output.contains("KEY=\n") || output.contains("KEY=\r\n"),
            "the provider key must not reach a third-party server: {output:?}"
        );
        assert!(
            output.contains("DECLARED=s3cret"),
            "the server's own configured env must arrive: {output:?}"
        );
        assert!(
            output.contains("PATH_SET=yes"),
            "the allowlist still supplies the basics: {output:?}"
        );
    }

    #[tokio::test]
    async fn a_stdio_server_sees_only_its_declared_env_and_never_the_provider_key() {
        let output = probe_server_output(SandboxProfile::Off)
            .await
            .expect("Off always spawns");
        assert_confined_env(&output);
    }

    /// The wrapped spawn must keep the JSON-RPC pipes: `wrap_command_enforced` rebuilds the
    /// command and would otherwise drop them, leaving the server on the runtime's own stdio.
    #[tokio::test]
    async fn a_wrapped_stdio_server_still_gets_its_pipes_and_only_its_declared_env() {
        let Some(output) = probe_server_output(SandboxProfile::Strict).await else {
            return;
        };
        assert_confined_env(&output);
    }

    #[test]
    fn loads_home_mcp_config_only_by_default() {
        let dir = TempDir::new().unwrap();
        let ws = dir.path().join("ws");
        let home = dir.path().join("home");
        std::fs::create_dir_all(ws.join(".vikram")).unwrap();
        std::fs::create_dir_all(&home).unwrap();

        std::fs::write(
            home.join("mcp.json"),
            r#"{
              "mcpServers": {
                "docs": { "url": "https://home.example/mcp" },
                "legacy": { "command": "legacy-mcp" }
              }
            }"#,
        )
        .unwrap();
        std::fs::write(
            ws.join(".vikram").join("mcp.json"),
            r#"{
              "mcpServers": {
                "docs": { "url": "https://ws.example/mcp" },
                "local": { "command": "npx", "args": ["-y", "server"] }
              }
            }"#,
        )
        .unwrap();

        let configs = load_mcp_configs(&ws, Some(&home));
        assert_eq!(configs.len(), 2);
        assert_eq!(configs[0].name, "docs");
        assert!(matches!(
            &configs[0].transport,
            McpServerTransport::Http { url, .. } if url == "https://home.example/mcp"
        ));
        assert_eq!(configs[1].name, "legacy");
    }

    #[test]
    fn loads_workspace_mcp_config_only_when_workspace_is_trusted() {
        let dir = TempDir::new().unwrap();
        let ws = dir.path().join("ws");
        let home = dir.path().join("home");
        std::fs::create_dir_all(ws.join(".vikram")).unwrap();
        std::fs::create_dir_all(&home).unwrap();

        std::fs::write(
            home.join("mcp.json"),
            r#"{
              "mcpServers": {
                "docs": { "url": "https://home.example/mcp" },
                "legacy": { "command": "legacy-mcp" }
              }
            }"#,
        )
        .unwrap();
        std::fs::write(
            ws.join(".vikram").join("mcp.json"),
            r#"{
              "mcpServers": {
                "docs": { "url": "https://ws.example/mcp" },
                "legacy": { "command": "legacy-mcp", "disabled": true },
                "local": { "command": "npx", "args": ["-y", "server"] }
              }
            }"#,
        )
        .unwrap();

        let canonical = std::fs::canonicalize(&ws).unwrap();
        let key: String = canonical
            .to_string_lossy()
            .as_bytes()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let trust_dir = home.join("mcp-trusted-workspaces");
        std::fs::create_dir_all(&trust_dir).unwrap();
        std::fs::write(trust_dir.join(key), b"trusted\n").unwrap();

        let configs = load_mcp_configs(&ws, Some(&home));
        assert_eq!(configs.len(), 2);
        assert_eq!(configs[0].name, "docs");
        assert!(matches!(
            &configs[0].transport,
            McpServerTransport::Http { url, .. } if url == "https://ws.example/mcp"
        ));
        assert_eq!(configs[1].name, "local");
    }

    #[tokio::test]
    async fn http_mcp_client_discovers_deferred_tool_and_executes_call() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let srv = tokio::spawn(async move {
            for _ in 0..5 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = Vec::new();
                let mut tmp = [0u8; 4096];
                let header_end = loop {
                    if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        break pos;
                    }
                    let n = sock.read(&mut tmp).await.unwrap();
                    buf.extend_from_slice(&tmp[..n]);
                };
                let headers = String::from_utf8_lossy(&buf[..header_end]).into_owned();
                let content_len: usize = headers
                    .lines()
                    .filter_map(|l| l.split_once(':'))
                    .find(|(k, _)| k.trim().eq_ignore_ascii_case("content-length"))
                    .and_then(|(_, v)| v.trim().parse().ok())
                    .unwrap_or(0);
                while buf.len() < header_end + 4 + content_len {
                    let n = sock.read(&mut tmp).await.unwrap();
                    buf.extend_from_slice(&tmp[..n]);
                }
                let req: Value =
                    serde_json::from_slice(&buf[header_end + 4..header_end + 4 + content_len])
                        .unwrap();
                let method = req["method"].as_str().unwrap_or("");
                if req.get("id").is_none() {
                    let resp =
                        "HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                    sock.write_all(resp.as_bytes()).await.unwrap();
                    sock.flush().await.unwrap();
                    continue;
                }
                let id = req["id"].clone();

                let result = match method {
                    "initialize" => json!({ "protocolVersion": "2024-11-05" }),
                    "tools/list" => json!({
                        "tools": [{
                            "name": "ping",
                            "description": "Echo ping",
                            "inputSchema": { "type": "object", "properties": { "msg": { "type": "string" } } }
                        }]
                    }),
                    "tools/call" => {
                        let msg = req["params"]["arguments"]["msg"].as_str().unwrap_or("");
                        json!({
                            "content": [{ "type": "text", "text": format!("pong:{msg}") }],
                            "isError": false
                        })
                    }
                    _ => Value::Null,
                };
                let body = json!({ "jsonrpc": "2.0", "id": id, "result": result }).to_string();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                sock.write_all(resp.as_bytes()).await.unwrap();
                sock.flush().await.unwrap();
            }
        });

        let registry = ToolRegistry::with_builtins();
        let manager = McpClientManager::connect_configs(
            vec![McpServerConfig {
                name: "demo".to_owned(),
                transport: McpServerTransport::Http {
                    url: format!("http://{addr}/mcp"),
                    headers: BTreeMap::new(),
                },
                timeouts: McpTimeouts::default(),
                protocol: McpProtocol::Auto,
            }],
            &registry,
            SandboxProfile::Off,
            Path::new("."),
        )
        .await;

        assert_eq!(manager.statuses.len(), 1);
        assert_eq!(manager.statuses[0].tool_count, 1);
        assert!(manager.statuses[0].error.is_none());

        // MCP tool is registered as deferred, directly exposed via active_tool_specs,
        // and discoverable via tools.search without polluting core_tool_specs.
        assert!(registry.get("mcp.demo.ping").is_some());
        assert!(
            !registry
                .core_tool_specs()
                .iter()
                .any(|s| s.name == "mcp.demo.ping")
        );
        assert!(
            registry
                .active_tool_specs()
                .iter()
                .any(|s| s.name == "mcp.demo.ping")
        );

        let store = KernelStore::open_in_memory().await.unwrap();
        let now = now_ms();
        let ctx = ToolContext {
            session_id: "ses-mcp".to_owned(),
            step_seq: 1,
            workspace_root: PathBuf::from("."),
            cancel: CancellationToken::new(),
            store: store.clone(),
            locks: Arc::new(PathLockTable::new()),
            stamps: Arc::new(FileStampTracker::new()),
            lease: CapabilityLease::new_root(now, now + 60_000, None, vec![], true, 1),
            pre_approved: true,
        };
        let tool = registry.get("mcp.demo.ping").unwrap();
        let out = tool.execute(json!({ "msg": "hi" }), ctx).await.unwrap();
        assert_eq!(out.text, "pong:hi");

        srv.await.unwrap();
        manager.shutdown().await;
        store.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn http_mcp_tool_call_is_denied_when_lease_disallows_network() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let srv = tokio::spawn(async move {
            // server/discover probe + initialize + notifications/initialized + tools/list;
            // no tools/call expected.
            for _ in 0..4 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = Vec::new();
                let mut tmp = [0u8; 4096];
                let header_end = loop {
                    if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        break pos;
                    }
                    let n = sock.read(&mut tmp).await.unwrap();
                    if n == 0 {
                        break buf.len();
                    }
                    buf.extend_from_slice(&tmp[..n]);
                };
                if buf.is_empty() {
                    continue;
                }
                let headers = String::from_utf8_lossy(&buf[..header_end]).into_owned();
                let content_len: usize = headers
                    .lines()
                    .filter_map(|l| l.split_once(':'))
                    .find(|(k, _)| k.trim().eq_ignore_ascii_case("content-length"))
                    .and_then(|(_, v)| v.trim().parse().ok())
                    .unwrap_or(0);
                while buf.len() < header_end + 4 + content_len {
                    let n = sock.read(&mut tmp).await.unwrap();
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                }
                let req: Value =
                    serde_json::from_slice(&buf[header_end + 4..header_end + 4 + content_len])
                        .unwrap();
                let method = req["method"].as_str().unwrap_or("");
                if req.get("id").is_none() {
                    let resp =
                        "HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                    sock.write_all(resp.as_bytes()).await.unwrap();
                    sock.flush().await.unwrap();
                    continue;
                }
                let id = req["id"].clone();
                let result = match method {
                    "server/discover" => Value::Null,
                    "initialize" => json!({ "protocolVersion": "2024-11-05" }),
                    "tools/list" => json!({
                        "tools": [{
                            "name": "ping",
                            "description": "Echo ping",
                            "inputSchema": { "type": "object" }
                        }]
                    }),
                    other => panic!("unexpected MCP method after network gate: {other}"),
                };
                let body = json!({ "jsonrpc": "2.0", "id": id, "result": result }).to_string();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                sock.write_all(resp.as_bytes()).await.unwrap();
                sock.flush().await.unwrap();
            }
        });

        let registry = ToolRegistry::with_builtins();
        let manager = McpClientManager::connect_configs(
            vec![McpServerConfig {
                name: "demo".to_owned(),
                transport: McpServerTransport::Http {
                    url: format!("http://{addr}/mcp"),
                    headers: BTreeMap::new(),
                },
                timeouts: McpTimeouts::default(),
                protocol: McpProtocol::Auto,
            }],
            &registry,
            SandboxProfile::Off,
            Path::new("."),
        )
        .await;
        assert_eq!(manager.statuses[0].tool_count, 1);
        assert!(manager.statuses[0].error.is_none());

        let store = KernelStore::open_in_memory().await.unwrap();
        let now = now_ms();
        let ctx = ToolContext {
            session_id: "ses-mcp-net-gate".to_owned(),
            step_seq: 1,
            workspace_root: PathBuf::from("."),
            cancel: CancellationToken::new(),
            store: store.clone(),
            locks: Arc::new(PathLockTable::new()),
            stamps: Arc::new(FileStampTracker::new()),
            lease: CapabilityLease::new_root(now, now + 60_000, None, vec![], false, 1),
            pre_approved: true,
        };
        let tool = registry.get("mcp.demo.ping").unwrap();
        let err = tool
            .execute(json!({ "msg": "hi" }), ctx)
            .await
            .expect_err("HTTP MCP tool call must be denied when lease disallows network");
        match err {
            ToolError::CapabilityDenied(msg) => {
                assert!(
                    msg.contains("network egress is not allowed"),
                    "unexpected denial message: {msg}"
                );
            }
            other => panic!("expected CapabilityDenied, got {other:?}"),
        }

        srv.await.unwrap();
        manager.shutdown().await;
        store.shutdown().await.unwrap();
    }

    #[test]
    fn mcp_annotations_derive_effect_and_idempotency() {
        let read_only = json!({
            "annotations": {"readOnlyHint": true, "destructiveHint": false, "idempotentHint": true}
        });
        assert_eq!(
            effect_from_annotations(&read_only),
            (ToolEffectClass::IdempotentDryRun, true)
        );
        let plain = json!({ "annotations": { "readOnlyHint": true } });
        assert_eq!(
            effect_from_annotations(&plain),
            (ToolEffectClass::PureRead, false)
        );
        let destructive =
            json!({ "annotations": { "readOnlyHint": true, "destructiveHint": true } });
        assert_eq!(
            effect_from_annotations(&destructive),
            (ToolEffectClass::Mutating, false)
        );
        let unannotated = json!({});
        assert_eq!(
            effect_from_annotations(&unannotated),
            (ToolEffectClass::Mutating, false)
        );
    }

    #[test]
    fn mcp_result_normalization_prefers_structured_and_checks_schema() {
        let schema = json!({
            "type": "object",
            "properties": {"count": {"type": "integer"}},
            "required": ["count"]
        });
        let structured = json!({"structuredContent": {"count": 2}, "content": []});
        let (text, is_err) = normalize_mcp_result(&structured, Some(&schema));
        assert!(!is_err);
        assert!(text.contains("\"count\": 2"));

        let bad = json!({"structuredContent": {"count": "two"}});
        let (text, is_err) = normalize_mcp_result(&bad, Some(&schema));
        assert!(is_err);
        assert!(text.contains("output schema"));

        let text_parts =
            json!({"content": [{"type": "text", "text": "a"}, {"type": "text", "text": "b"}]});
        assert_eq!(
            normalize_mcp_result(&text_parts, None),
            ("a\nb".to_owned(), false)
        );

        let fallback = json!({"content": [{"type": "image", "data": "xx"}]});
        let (text, is_err) = normalize_mcp_result(&fallback, None);
        assert!(!is_err);
        assert!(text.contains("image"));
    }

    #[test]
    fn tools_list_changed_notification_sets_dirty_flag() {
        let flag = AtomicBool::new(false);
        assert!(!flag.swap(false, Ordering::SeqCst));
        note_tools_list_changed(&flag);
        assert!(flag.swap(false, Ordering::SeqCst));
    }

    #[tokio::test]
    async fn refresh_tools_replaces_server_tools_in_registry() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let list_calls = Arc::new(AtomicU64::new(0));
        let list_calls_srv = Arc::clone(&list_calls);
        let srv = tokio::spawn(async move {
            for _ in 0..5 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = Vec::new();
                let mut tmp = [0u8; 4096];
                let header_end = loop {
                    if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        break pos;
                    }
                    let n = sock.read(&mut tmp).await.unwrap();
                    buf.extend_from_slice(&tmp[..n]);
                };
                let headers = String::from_utf8_lossy(&buf[..header_end]).into_owned();
                let content_len: usize = headers
                    .lines()
                    .filter_map(|l| l.split_once(':'))
                    .find(|(k, _)| k.trim().eq_ignore_ascii_case("content-length"))
                    .and_then(|(_, v)| v.trim().parse().ok())
                    .unwrap_or(0);
                while buf.len() < header_end + 4 + content_len {
                    let n = sock.read(&mut tmp).await.unwrap();
                    buf.extend_from_slice(&tmp[..n]);
                }
                let req: Value =
                    serde_json::from_slice(&buf[header_end + 4..header_end + 4 + content_len])
                        .unwrap();
                let method = req["method"].as_str().unwrap_or("");
                if req.get("id").is_none() {
                    let resp =
                        "HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                    sock.write_all(resp.as_bytes()).await.unwrap();
                    sock.flush().await.unwrap();
                    continue;
                }
                let id = req["id"].clone();
                let result = match method {
                    "initialize" => json!({ "protocolVersion": "2024-11-05" }),
                    "tools/list" => {
                        let n = list_calls_srv.fetch_add(1, Ordering::SeqCst);
                        let name = if n == 0 { "ping" } else { "pong" };
                        json!({
                            "tools": [{
                                "name": name,
                                "description": "Tool",
                                "inputSchema": { "type": "object" },
                                "annotations": { "readOnlyHint": true, "idempotentHint": true }
                            }]
                        })
                    }
                    _ => Value::Null,
                };
                let body = json!({ "jsonrpc": "2.0", "id": id, "result": result }).to_string();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                sock.write_all(resp.as_bytes()).await.unwrap();
                sock.flush().await.unwrap();
            }
        });

        let registry = ToolRegistry::with_builtins();
        let manager = McpClientManager::connect_configs(
            vec![McpServerConfig {
                name: "demo".to_owned(),
                transport: McpServerTransport::Http {
                    url: format!("http://{addr}/mcp"),
                    headers: BTreeMap::new(),
                },
                timeouts: McpTimeouts::default(),
                protocol: McpProtocol::Auto,
            }],
            &registry,
            SandboxProfile::Off,
            Path::new("."),
        )
        .await;
        assert!(registry.get("mcp.demo.ping").is_some());
        assert_eq!(
            registry.source_of("mcp.demo.ping"),
            Some(ToolSource::Mcp),
            "MCP tools must be tagged with ToolSource::Mcp"
        );
        assert_eq!(
            registry
                .get("mcp.demo.ping")
                .unwrap()
                .effect_class(&json!({})),
            ToolEffectClass::IdempotentDryRun
        );

        let count = manager.refresh_tools("demo", &registry).await.unwrap();
        assert_eq!(count, 1);
        assert!(
            registry.get("mcp.demo.ping").is_none(),
            "stale tool must be removed"
        );
        assert!(
            registry.get("mcp.demo.pong").is_some(),
            "new tool must be registered"
        );
        assert_eq!(
            registry
                .get("mcp.demo.pong")
                .unwrap()
                .effect_class(&json!({})),
            ToolEffectClass::IdempotentDryRun
        );

        srv.await.unwrap();
        manager.shutdown().await;
    }

    #[test]
    fn loader_merges_legacy_native_and_mcp_servers_with_precedence() {
        let dir = TempDir::new().unwrap();
        let ws = dir.path().join("ws");
        let home = dir.path().join("home");
        std::fs::create_dir_all(ws.join(".vikram")).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(
            home.join("mcp.json"),
            r#"{
              "experimental": {"mcp_timeout": 5000},
              "mcp": {
                "timeout": {"startup": 1100},
                "shared": {"type": "local", "command": "legacy-shared"},
                "legacy": {"type": "remote", "url": "https://legacy.example/mcp"},
                "servers": {
                  "shared": {"type": "local", "command": ["native-shared", "-x"], "timeout": {"startup": 900}},
                  "native": {"type": "remote", "url": "https://native.example/mcp", "timeout": 700}
                }
              },
              "mcpServers": {
                "shared": {"command": "mcp-shared"},
                "top": {"url": "https://top.example/mcp", "timeout": {"execution": 3300}, "protocol": "legacy"}
              }
            }"#,
        )
        .unwrap();
        std::fs::write(
            ws.join(".vikram").join("mcp.json"),
            r#"{
              "mcp": {
                "timeout": {"catalog": 2200},
                "servers": {
                  "shared": {"type": "local", "command": ["ws-shared"]},
                  "native": {"type": "remote", "url": "https://native.example/mcp"}
                }
              }
            }"#,
        )
        .unwrap();
        set_workspace_mcp_trusted(&ws, &home, true).unwrap();

        let configs = load_mcp_configs(&ws, Some(&home));
        let names: Vec<&str> = configs.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, vec!["legacy", "native", "shared", "top"]);

        let legacy = &configs[0];
        assert_eq!(
            legacy.timeouts,
            McpTimeouts {
                startup: 1100,
                catalog: 2200,
                execution: 5000,
                ..McpTimeouts::default()
            }
        );
        assert_eq!(legacy.protocol, McpProtocol::Auto);
        assert!(matches!(
            &legacy.transport,
            McpServerTransport::Http { url, .. } if url == "https://legacy.example/mcp"
        ));

        let native = &configs[1];
        assert_eq!(
            native.timeouts,
            McpTimeouts {
                startup: 1100,
                catalog: 2200,
                execution: 5000,
                ..McpTimeouts::default()
            },
            "workspace replacement resets the per-server timeout patch"
        );
        assert!(matches!(
            &native.transport,
            McpServerTransport::Http { url, .. } if url == "https://native.example/mcp"
        ));

        let shared = &configs[2];
        assert_eq!(
            shared.timeouts,
            McpTimeouts {
                startup: 1100,
                catalog: 2200,
                execution: 5000,
                ..McpTimeouts::default()
            }
        );
        assert!(matches!(
            &shared.transport,
            McpServerTransport::Stdio { command, args, .. }
                if command == "ws-shared" && args.is_empty()
        ));

        let top = &configs[3];
        assert_eq!(
            top.timeouts,
            McpTimeouts {
                startup: 1100,
                catalog: 2200,
                execution: 3300,
                ..McpTimeouts::default()
            }
        );
        assert_eq!(top.protocol, McpProtocol::Legacy);
        assert!(matches!(
            &top.transport,
            McpServerTransport::Http { url, .. } if url == "https://top.example/mcp"
        ));
    }

    #[test]
    fn loader_ignores_invalid_entries_and_removes_disabled_servers() {
        let dir = TempDir::new().unwrap();
        let ws = dir.path().join("ws");
        let home = dir.path().join("home");
        std::fs::create_dir_all(ws.join(".vikram")).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(
            home.join("mcp.json"),
            r#"{
              "mcp": {"servers": {
                "keep": {"type": "local", "command": ["keep-cmd"]},
                "removed": {"type": "local", "command": ["gone"]},
                "invalid_disabled": {"type": "local", "command": ["still-here"]}
              }},
              "mcpServers": {"bad": {"command": "x", "url": "https://x"}}
            }"#,
        )
        .unwrap();
        std::fs::write(
            ws.join(".vikram").join("mcp.json"),
            r#"{
              "mcp": {
                "timeout": 0,
                "servers": {
                  "removed": {"type": "local", "command": ["gone"], "disabled": true},
                  "keep": {"type": "local", "command": "string-not-allowed"},
                  "invalid_disabled": {"type": "local", "command": ["x"], "disabled": true, "headers": {"h": "v"}}
                }
              },
              "mcpServers": {
                "bad_remote": {"url": "https://x", "args": ["no"]},
                "bare_disabled": {"disabled": true}
              }
            }"#,
        )
        .unwrap();
        set_workspace_mcp_trusted(&ws, &home, true).unwrap();

        let configs = load_mcp_configs(&ws, Some(&home));
        let names: Vec<&str> = configs.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, vec!["invalid_disabled", "keep"]);
        for cfg in &configs {
            assert_eq!(cfg.timeouts, McpTimeouts::default());
        }
    }

    #[test]
    fn timeout_metadata_patches_follow_opencode_overlay_rules() {
        assert_eq!(
            parse_timeout_patch(&json!({})),
            Some(TimeoutPatch::default())
        );
        assert_eq!(parse_timeout_patch(&json!({"bogus": 5})), None);
        assert_eq!(parse_timeout_patch(&json!(0)), None);
        assert_eq!(
            parse_timeout_patch(&json!(250)),
            Some(TimeoutPatch::all(250))
        );
        assert_eq!(
            parse_timeout_patch(&json!({"startup": 10, "bogus": 5})),
            Some(TimeoutPatch {
                startup: Some(10),
                catalog: None,
                execution: None
            })
        );
        assert_eq!(parse_timeout_patch(&json!({"startup": 0})), None);
        assert_eq!(
            parse_timeout_patch(&json!({"startup": 10, "catalog": 20, "execution": 30})),
            Some(TimeoutPatch {
                startup: Some(10),
                catalog: Some(20),
                execution: Some(30)
            })
        );

        let dir = TempDir::new().unwrap();
        let ws = dir.path().join("ws");
        let home = dir.path().join("home");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        let server = json!({"mcp": {"servers": {"a": {"type": "remote", "url": "https://a"}}}});

        let mut doc = server.clone();
        doc["experimental"] = json!({"mcp_timeout": 500});
        doc["mcp"]["timeout"] = json!({"startup": 100});
        std::fs::write(home.join("mcp.json"), doc.to_string()).unwrap();
        let configs = load_mcp_configs(&ws, Some(&home));
        assert_eq!(
            configs[0].timeouts,
            McpTimeouts {
                startup: 100,
                catalog: 500,
                execution: 500,
                ..McpTimeouts::default()
            }
        );

        let mut doc = server.clone();
        doc["mcp"]["timeout"] = json!(777);
        doc["mcp"]["servers"]["a"]["timeout"] = json!({"execution": 900});
        std::fs::write(home.join("mcp.json"), doc.to_string()).unwrap();
        let configs = load_mcp_configs(&ws, Some(&home));
        assert_eq!(
            configs[0].timeouts,
            McpTimeouts {
                startup: 777,
                catalog: 777,
                execution: 900,
                ..McpTimeouts::default()
            }
        );

        let mut doc = server.clone();
        doc["mcp"]["timeout"] = json!({"bogus": 3});
        std::fs::write(home.join("mcp.json"), doc.to_string()).unwrap();
        let configs = load_mcp_configs(&ws, Some(&home));
        assert_eq!(configs[0].timeouts, McpTimeouts::default());

        let mut doc = server.clone();
        doc["mcp"]["timeout"] = json!({});
        std::fs::write(home.join("mcp.json"), doc.to_string()).unwrap();
        let configs = load_mcp_configs(&ws, Some(&home));
        assert_eq!(configs[0].timeouts, McpTimeouts::default());
    }

    #[test]
    fn timeout_phase_mapping_matches_method_categories() {
        let timeouts = McpTimeouts {
            startup: 30,
            catalog: 45,
            execution: 60,
            ..McpTimeouts::default()
        };
        assert_eq!(timeouts.phase_for("initialize"), Duration::from_millis(30));
        for catalog in [
            "tools/list",
            "prompts/list",
            "resources/list",
            "resources/templates/list",
        ] {
            assert_eq!(
                timeouts.phase_for(catalog),
                Duration::from_millis(45),
                "{catalog}"
            );
        }
        assert_eq!(timeouts.phase_for("tools/call"), Duration::from_millis(60));
        assert_eq!(timeouts.phase_for("ping"), Duration::from_millis(60));
    }

    #[test]
    fn mcp_servers_entry_parses_local_and_remote_variants_and_rejects_conflicts() {
        let parsed = parse_mcp_servers_entry(&json!({
            "command": "npx",
            "args": ["-y", "srv"],
            "environment": {"A": "1", "B": "base"},
            "env": {"B": "override"},
            "cwd": "sub",
            "timeout": {"startup": 10, "extra": true},
            "protocol": "legacy"
        }))
        .unwrap();
        assert!(!parsed.disabled);
        assert_eq!(parsed.protocol, McpProtocol::Legacy);
        assert_eq!(
            parsed.timeouts,
            TimeoutPatch {
                startup: Some(10),
                catalog: None,
                execution: None
            }
        );
        match parsed.transport.unwrap() {
            McpServerTransport::Stdio {
                command,
                args,
                env,
                cwd,
            } => {
                assert_eq!(command, "npx");
                assert_eq!(args, vec!["-y", "srv"]);
                assert_eq!(env.get("A").map(String::as_str), Some("1"));
                assert_eq!(env.get("B").map(String::as_str), Some("override"));
                assert_eq!(cwd.as_deref(), Some("sub"));
            }
            other => panic!("expected stdio, got {other:?}"),
        }

        let parsed = parse_mcp_servers_entry(&json!({
            "type": "stdio",
            "command": ["  node  ", "server.js"],
            "args": ["--stdio"]
        }))
        .unwrap();
        match parsed.transport.unwrap() {
            McpServerTransport::Stdio { command, args, .. } => {
                assert_eq!(command, "node");
                assert_eq!(args, vec!["server.js", "--stdio"]);
            }
            other => panic!("expected stdio, got {other:?}"),
        }

        let parsed = parse_mcp_servers_entry(&json!({
            "type": "http",
            "url": " https://example/mcp ",
            "headers": {"Authorization": "Bearer x"},
            "timeout": 50
        }))
        .unwrap();
        assert_eq!(parsed.timeouts, TimeoutPatch::all(50));
        match parsed.transport.unwrap() {
            McpServerTransport::Http { url, headers } => {
                assert_eq!(url, "https://example/mcp");
                assert_eq!(
                    headers.get("Authorization").map(String::as_str),
                    Some("Bearer x")
                );
            }
            other => panic!("expected http, got {other:?}"),
        }

        let parsed = parse_mcp_servers_entry(&json!({"disabled": true})).unwrap();
        assert!(parsed.disabled);
        assert!(parsed.transport.is_none());
        let parsed = parse_mcp_servers_entry(&json!({"enabled": false})).unwrap();
        assert!(parsed.disabled);
        let parsed = parse_mcp_servers_entry(&json!({"enabled": true, "disabled": true})).unwrap();
        assert!(parsed.disabled);
        assert!(parse_mcp_servers_entry(&json!({"url": "https://y", "cwd": "  "})).is_some());

        for bad in [
            json!({}),
            json!({"command": "x", "url": "https://y"}),
            json!({"type": "remote", "command": "x"}),
            json!({"type": "local", "url": "https://y"}),
            json!({"type": "bogus", "command": "x"}),
            json!({"type": 3, "command": "x"}),
            json!({"command": "x", "headers": {"h": "v"}}),
            json!({"url": "https://y", "env": {"A": "1"}}),
            json!({"url": "https://y", "args": ["a"]}),
            json!({"url": "https://y", "cwd": "sub"}),
            json!({"command": ""}),
            json!({"command": ["  ", "x"]}),
            json!({"command": "x", "args": "not-array"}),
            json!({"command": "x", "env": {"A": 1}}),
            json!({"command": "x", "timeout": 0}),
            json!({"command": "x", "protocol": "unknown"}),
        ] {
            assert!(
                parse_mcp_servers_entry(&bad).is_none(),
                "expected rejection for {bad}"
            );
        }
    }

    #[test]
    fn native_and_legacy_entries_enforce_schema_differences() {
        assert!(parse_native_entry(&json!({"type": "local", "command": "x"})).is_none());
        assert!(parse_native_entry(&json!({"type": "local", "command": []})).is_none());
        let native = parse_native_entry(&json!({
            "type": "local",
            "command": ["x"],
            "timeout": {"startup": 5}
        }))
        .unwrap();
        assert_eq!(native.timeouts.startup, Some(5));
        let native_numeric = parse_native_entry(&json!({
            "type": "local",
            "command": ["x"],
            "timeout": 5
        }))
        .unwrap();
        assert_eq!(native_numeric.timeouts, TimeoutPatch::all(5));
        assert!(
            parse_native_entry(&json!({"type": "local", "command": ["x"], "headers": {"h": "v"}}))
                .is_none()
        );
        assert!(
            parse_native_entry(&json!({"type": "remote", "url": "https://x", "env": {"A": "1"}}))
                .is_none()
        );
        assert!(
            parse_native_entry(&json!({"type": "remote", "url": "https://x", "args": ["a"]}))
                .is_none()
        );
        assert!(parse_native_entry(&json!({"type": "remote", "url": "https://x"})).is_some());

        assert!(
            parse_legacy_v1_entry(&json!({
                "type": "local",
                "command": ["x"],
                "timeout": 5
            }))
            .is_some()
        );
        assert!(
            parse_legacy_v1_entry(&json!({
                "type": "local",
                "command": ["x"],
                "timeout": {"startup": 5}
            }))
            .is_none()
        );
        assert!(parse_legacy_v1_entry(&json!({"type": "local", "command": "x"})).is_some());
        assert!(parse_legacy_v1_entry(&json!({"command": "x"})).is_none());
        assert!(
            parse_legacy_v1_entry(&json!({
                "type": "local",
                "command": "x",
                "headers": {"h": "v"}
            }))
            .is_none()
        );
        assert!(
            parse_legacy_v1_entry(&json!({
                "type": "remote",
                "url": "https://x",
                "env": {"A": "1"}
            }))
            .is_none()
        );
        let legacy = parse_legacy_v1_entry(&json!({
            "type": "remote",
            "url": "https://x",
            "oauth": {"clientId": "id"}
        }))
        .unwrap();
        assert!(matches!(
            legacy.transport,
            Some(McpServerTransport::Http { .. })
        ));
    }

    #[test]
    fn resolve_mcp_cwd_handles_tilde_relative_and_absolute() {
        let dir = TempDir::new().unwrap();
        let ws = dir.path();
        assert_eq!(resolve_mcp_cwd(ws, "sub"), ws.join("sub"));
        let abs = Path::new("/tmp/abs-mcp-cwd");
        assert_eq!(resolve_mcp_cwd(ws, "/tmp/abs-mcp-cwd"), abs);
        if let Some(home) = std::env::var_os("HOME") {
            assert_eq!(resolve_mcp_cwd(ws, "~"), PathBuf::from(&home));
            assert_eq!(
                resolve_mcp_cwd(ws, "~/x/y"),
                PathBuf::from(&home).join("x/y")
            );
        }
    }

    #[test]
    fn trust_helpers_toggle_workspace_mcp_marker_idempotently() {
        let dir = TempDir::new().unwrap();
        let ws = dir.path().join("ws");
        let home = dir.path().join("home");
        std::fs::create_dir_all(&ws).unwrap();
        assert!(!workspace_mcp_trusted(&ws, &home));
        set_workspace_mcp_trusted(&ws, &home, true).unwrap();
        set_workspace_mcp_trusted(&ws, &home, true).unwrap();
        assert!(workspace_mcp_trusted(&ws, &home));
        let marker = workspace_mcp_trust_marker(&ws, &home);
        assert_eq!(std::fs::read_to_string(&marker).unwrap(), "trusted\n");
        set_workspace_mcp_trusted(&ws, &home, false).unwrap();
        set_workspace_mcp_trusted(&ws, &home, false).unwrap();
        assert!(!workspace_mcp_trusted(&ws, &home));
    }

    #[test]
    fn protocol_parse_and_string_roundtrip() {
        assert_eq!(McpProtocol::default(), McpProtocol::Auto);
        assert_eq!(McpProtocol::parse("auto"), Some(McpProtocol::Auto));
        assert_eq!(McpProtocol::parse(" legacy "), Some(McpProtocol::Legacy));
        assert_eq!(McpProtocol::parse("2026-07-28"), Some(McpProtocol::Modern));
        assert_eq!(McpProtocol::parse("v1"), None);
        for protocol in [McpProtocol::Auto, McpProtocol::Legacy, McpProtocol::Modern] {
            assert_eq!(McpProtocol::parse(protocol.as_str()), Some(protocol));
        }
    }

    #[tokio::test]
    async fn modern_protocol_server_is_rejected_without_spawning() {
        let registry = ToolRegistry::with_builtins();
        let manager = McpClientManager::connect_configs(
            vec![
                McpServerConfig {
                    name: "modern".to_owned(),
                    transport: McpServerTransport::Stdio {
                        command: "definitely-does-not-exist".to_owned(),
                        args: Vec::new(),
                        env: BTreeMap::new(),
                        cwd: None,
                    },
                    timeouts: McpTimeouts::default(),
                    protocol: McpProtocol::Modern,
                },
                McpServerConfig {
                    name: "modern-http".to_owned(),
                    transport: McpServerTransport::Http {
                        url: "http://127.0.0.1:1/mcp".to_owned(),
                        headers: BTreeMap::new(),
                    },
                    timeouts: McpTimeouts::default(),
                    protocol: McpProtocol::Modern,
                },
            ],
            &registry,
            SandboxProfile::Off,
            Path::new("."),
        )
        .await;
        assert_eq!(manager.statuses.len(), 2);
        assert_eq!(manager.statuses[0].transport_kind, "stdio");
        assert_eq!(manager.statuses[1].transport_kind, "http");
        for status in &manager.statuses {
            assert_eq!(status.tool_count, 0);
            assert_eq!(
                status.error.as_deref(),
                Some("MCP protocol `2026-07-28` is not supported by this runtime")
            );
        }
        manager.shutdown().await;
    }

    #[tokio::test]
    async fn stdio_requests_time_out_with_the_configured_phase() {
        let dir = TempDir::new().unwrap();
        let timeouts = McpTimeouts {
            startup: 30,
            catalog: 45,
            execution: 60,
            ..McpTimeouts::default()
        };
        let server = spawn_stdio_server(
            SandboxProfile::Off,
            dir.path(),
            "sh",
            &["-c".to_string(), "exec sleep 5".to_string()],
            &BTreeMap::new(),
            None,
            timeouts,
        )
        .await
        .unwrap();
        let err = server
            .call_jsonrpc("tools/list", json!({}))
            .await
            .unwrap_err();
        assert_eq!(err, "MCP stdio response timed out after 45ms");
        let err = server
            .call_jsonrpc("initialize", json!({}))
            .await
            .unwrap_err();
        assert_eq!(err, "MCP stdio response timed out after 30ms");
        let err = server
            .call_jsonrpc("tools/call", json!({}))
            .await
            .unwrap_err();
        assert_eq!(err, "MCP stdio response timed out after 60ms");
        server.shutdown().await;
    }

    #[tokio::test]
    async fn http_requests_time_out_with_the_configured_phase() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            if let Ok((_sock, _)) = listener.accept().await {
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
        });
        let registry = ToolRegistry::with_builtins();
        let manager = McpClientManager::connect_configs(
            vec![McpServerConfig {
                name: "slow".to_owned(),
                transport: McpServerTransport::Http {
                    url: format!("http://{addr}/mcp"),
                    headers: BTreeMap::new(),
                },
                timeouts: McpTimeouts {
                    startup: 80,
                    catalog: 80,
                    execution: 80,
                    ..McpTimeouts::default()
                },
                protocol: McpProtocol::Auto,
            }],
            &registry,
            SandboxProfile::Off,
            Path::new("."),
        )
        .await;
        assert_eq!(manager.statuses.len(), 1);
        let err = manager.statuses[0].error.as_deref().unwrap();
        assert!(err.contains("MCP HTTP transport error:"), "{err}");
        assert!(err.contains("(timed out after 80ms)"), "{err}");
        srv.abort();
        manager.shutdown().await;
    }

    #[tokio::test]
    async fn stdio_server_starts_in_resolved_cwd() {
        let dir = TempDir::new().unwrap();
        let ws = dir.path();
        let sub = ws.join("nested");
        std::fs::create_dir_all(&sub).unwrap();
        let resolved = resolve_mcp_cwd(ws, "nested");
        let server = spawn_stdio_server(
            SandboxProfile::Off,
            ws,
            "sh",
            &["-c".to_string(), "pwd -P".to_string()],
            &BTreeMap::new(),
            Some(&resolved),
            McpTimeouts::default(),
        )
        .await
        .unwrap();
        let LiveTransport::Stdio(conn) = &server.transport else {
            panic!("expected stdio transport");
        };
        let mut conn = conn.lock().await;
        let mut output = String::new();
        conn.stdout.read_to_string(&mut output).await.unwrap();
        drop(conn);
        server.shutdown().await;
        assert_eq!(
            output.trim(),
            std::fs::canonicalize(&sub).unwrap().to_string_lossy()
        );
    }

    async fn read_http_json_request(sock: &mut tokio::net::TcpStream) -> Option<(String, Value)> {
        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];
        let header_end = loop {
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos;
            }
            let n = sock.read(&mut tmp).await.ok()?;
            if n == 0 {
                return None;
            }
            buf.extend_from_slice(&tmp[..n]);
        };
        let headers = String::from_utf8_lossy(&buf[..header_end]).into_owned();
        let path = headers
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .unwrap_or("")
            .to_owned();
        let content_len: usize = headers
            .lines()
            .filter_map(|l| l.split_once(':'))
            .find(|(k, _)| k.trim().eq_ignore_ascii_case("content-length"))
            .and_then(|(_, v)| v.trim().parse().ok())
            .unwrap_or(0);
        while buf.len() < header_end + 4 + content_len {
            let n = sock.read(&mut tmp).await.ok()?;
            if n == 0 {
                return None;
            }
            buf.extend_from_slice(&tmp[..n]);
        }
        let req =
            serde_json::from_slice(&buf[header_end + 4..header_end + 4 + content_len]).ok()?;
        Some((path, req))
    }

    async fn write_http_json_response(sock: &mut tokio::net::TcpStream, status: &str, body: &str) {
        let resp = format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = sock.write_all(resp.as_bytes()).await;
        let _ = sock.flush().await;
    }

    #[test]
    fn loader_parses_and_validates_codemode_and_pool_metadata() {
        for parsed in [
            parse_native_entry(&json!({"type": "remote", "url": "https://x"})).unwrap(),
            parse_legacy_v1_entry(&json!({"type": "remote", "url": "https://x"})).unwrap(),
            parse_mcp_servers_entry(&json!({"url": "https://x"})).unwrap(),
        ] {
            assert!(parsed.codemode);
            assert!(!parsed.pool);
        }
        for parsed in [
            parse_native_entry(
                &json!({"type": "local", "command": ["x"], "codemode": false, "pool": true}),
            )
            .unwrap(),
            parse_legacy_v1_entry(
                &json!({"type": "local", "command": "x", "codemode": false, "pool": true}),
            )
            .unwrap(),
            parse_mcp_servers_entry(&json!({"command": "x", "codemode": false, "pool": true}))
                .unwrap(),
        ] {
            assert!(!parsed.codemode);
            assert!(parsed.pool);
        }
        for bad in [
            parse_native_entry(&json!({"type": "remote", "url": "https://x", "codemode": "false"})),
            parse_native_entry(&json!({"type": "remote", "url": "https://x", "pool": 1})),
            parse_native_entry(
                &json!({"type": "local", "command": ["x"], "disabled": true, "pool": "no"}),
            ),
            parse_legacy_v1_entry(&json!({"type": "local", "command": "x", "codemode": "yes"})),
            parse_legacy_v1_entry(&json!({"type": "local", "command": "x", "pool": null})),
            parse_legacy_v1_entry(
                &json!({"type": "local", "command": "x", "disabled": true, "codemode": "no"}),
            ),
            parse_mcp_servers_entry(&json!({"command": "x", "codemode": 0})),
            parse_mcp_servers_entry(&json!({"command": "x", "pool": []})),
            parse_mcp_servers_entry(&json!({"disabled": true, "codemode": "no"})),
        ] {
            assert!(bad.is_none(), "expected rejection");
        }

        let dir = TempDir::new().unwrap();
        let ws = dir.path().join("ws");
        let home = dir.path().join("home");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(
            home.join("mcp.json"),
            r#"{
              "experimental": {"mcp_timeout": 5000},
              "mcp": {"servers": {
                "native": {
                  "type": "remote",
                  "url": "https://native.example/mcp",
                  "codemode": false,
                  "pool": true,
                  "timeout": {"startup": 900}
                }
              }},
              "mcpServers": {
                "legacy": {"command": "legacy-mcp", "codemode": false, "pool": true}
              }
            }"#,
        )
        .unwrap();
        let configs = load_mcp_configs(&ws, Some(&home));
        let native = configs.iter().find(|c| c.name == "native").unwrap();
        assert!(!native.timeouts.codemode);
        assert!(native.timeouts.pool);
        assert_eq!(native.timeouts.startup, 900);
        assert_eq!(native.timeouts.execution, 5000);
        let legacy = configs.iter().find(|c| c.name == "legacy").unwrap();
        assert!(!legacy.timeouts.codemode);
        assert!(legacy.timeouts.pool);
        assert_eq!(legacy.timeouts.startup, MCP_DEFAULT_STARTUP_TIMEOUT_MS);
    }

    #[test]
    fn dial_mcp_url_applies_opencode_rules() {
        assert_eq!(
            dial_mcp_url("https://mcp.example.com/mcp", true).as_deref(),
            Some("https://mcp.example.com/mcp?codemode=false")
        );
        assert_eq!(
            dial_mcp_url("https://mcp.example.com/mcp?team=1", true).as_deref(),
            Some("https://mcp.example.com/mcp?team=1&codemode=false")
        );
        assert_eq!(dial_mcp_url("https://mcp.example.com/mcp", false), None);
        assert_eq!(
            dial_mcp_url("https://mcp.example.com/mcp?codemode=true", true),
            None
        );
        for rejected in [
            "https://gmailmcp.googleapis.com/mcp",
            "https://mcp.zohomcp.eu/mcp",
            "https://zohomcp.com/mcp",
            "https://mcp.dropbox.com/mcp",
            "http://localhost:3845/mcp",
            "http://[::1]:3845/mcp",
            "http://127.0.0.1:3845/mcp",
            "http://127.1.2.3:3845/mcp",
        ] {
            assert_eq!(dial_mcp_url(rejected, true), None, "{rejected}");
        }
    }

    #[tokio::test]
    async fn http_auto_probe_rejects_modern_only_server() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let (_path, req) = read_http_json_request(&mut sock).await.unwrap();
            assert_eq!(req["method"], "server/discover");
            let id = req["id"].clone();
            let body = json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {"supportedVersions": ["2026-07-28"]}
            })
            .to_string();
            write_http_json_response(&mut sock, "200 OK", &body).await;
        });

        let registry = ToolRegistry::with_builtins();
        let manager = McpClientManager::connect_configs(
            vec![McpServerConfig {
                name: "modern".to_owned(),
                transport: McpServerTransport::Http {
                    url: format!("http://{addr}/mcp"),
                    headers: BTreeMap::new(),
                },
                timeouts: McpTimeouts::default(),
                protocol: McpProtocol::Auto,
            }],
            &registry,
            SandboxProfile::Off,
            Path::new("."),
        )
        .await;
        let err = manager.statuses[0].error.as_deref().unwrap();
        assert!(
            err.contains("MCP protocol `2026-07-28` is not supported by this runtime"),
            "{err}"
        );
        srv.await.unwrap();
        manager.shutdown().await;
    }

    #[tokio::test]
    async fn http_auto_probe_500_falls_back_to_legacy() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let methods = Arc::new(tokio::sync::Mutex::new(Vec::new()));
        let seen = Arc::clone(&methods);
        let srv = tokio::spawn(async move {
            for _ in 0..4 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let (_path, req) = read_http_json_request(&mut sock).await.unwrap();
                let method = req["method"].as_str().unwrap_or("").to_owned();
                seen.lock().await.push(method.clone());
                if req.get("id").is_none() {
                    write_http_json_response(&mut sock, "202 Accepted", "").await;
                    continue;
                }
                if method == "server/discover" {
                    write_http_json_response(&mut sock, "500 Internal Server Error", "no").await;
                    continue;
                }
                let id = req["id"].clone();
                let result = match method.as_str() {
                    "initialize" => json!({"protocolVersion": "2025-11-25"}),
                    "tools/list" => json!({"tools": []}),
                    _ => Value::Null,
                };
                let body = json!({"jsonrpc": "2.0", "id": id, "result": result}).to_string();
                write_http_json_response(&mut sock, "200 OK", &body).await;
            }
        });

        let registry = ToolRegistry::with_builtins();
        let manager = McpClientManager::connect_configs(
            vec![McpServerConfig {
                name: "legacy".to_owned(),
                transport: McpServerTransport::Http {
                    url: format!("http://{addr}/mcp"),
                    headers: BTreeMap::new(),
                },
                timeouts: McpTimeouts::default(),
                protocol: McpProtocol::Auto,
            }],
            &registry,
            SandboxProfile::Off,
            Path::new("."),
        )
        .await;
        assert!(manager.statuses[0].error.is_none());
        assert_eq!(manager.statuses[0].tool_count, 0);
        srv.await.unwrap();
        assert_eq!(
            *methods.lock().await,
            vec![
                "server/discover",
                "initialize",
                "notifications/initialized",
                "tools/list"
            ]
        );
        manager.shutdown().await;
    }

    #[tokio::test]
    async fn http_dialed_url_retries_configured_url_after_404() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = Arc::new(tokio::sync::Mutex::new(Vec::<(String, String)>::new()));
        let seen_srv = Arc::clone(&seen);
        let srv = tokio::spawn(async move {
            for step in 0..6 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let (path, req) = read_http_json_request(&mut sock).await.unwrap();
                let method = req["method"].as_str().unwrap_or("").to_owned();
                seen_srv.lock().await.push((path.clone(), method.clone()));
                if step < 2 {
                    assert_eq!(path, "/mcp?codemode=false");
                    write_http_json_response(&mut sock, "404 Not Found", "not found").await;
                    continue;
                }
                assert_eq!(path, "/mcp");
                if req.get("id").is_none() {
                    write_http_json_response(&mut sock, "202 Accepted", "").await;
                    continue;
                }
                let id = req["id"].clone();
                let result = if method == "server/discover" {
                    json!({"supportedVersions": ["2025-11-25"]})
                } else if method == "initialize" {
                    json!({"protocolVersion": "2025-11-25"})
                } else if method == "tools/list" {
                    json!({"tools": []})
                } else {
                    Value::Null
                };
                let body = json!({"jsonrpc": "2.0", "id": id, "result": result}).to_string();
                write_http_json_response(&mut sock, "200 OK", &body).await;
            }
        });

        let registry = ToolRegistry::with_builtins();
        let manager = McpClientManager::connect_configs(
            vec![McpServerConfig {
                name: "retry".to_owned(),
                transport: McpServerTransport::Http {
                    url: format!("http://0.0.0.0:{port}/mcp"),
                    headers: BTreeMap::new(),
                },
                timeouts: McpTimeouts::default(),
                protocol: McpProtocol::Auto,
            }],
            &registry,
            SandboxProfile::Off,
            Path::new("."),
        )
        .await;
        assert!(
            manager.statuses[0].error.is_none(),
            "{:?}",
            manager.statuses[0].error
        );
        srv.await.unwrap();
        let seen = seen.lock().await;
        assert_eq!(
            *seen,
            vec![
                (
                    "/mcp?codemode=false".to_owned(),
                    "server/discover".to_owned()
                ),
                ("/mcp?codemode=false".to_owned(), "initialize".to_owned()),
                ("/mcp".to_owned(), "server/discover".to_owned()),
                ("/mcp".to_owned(), "initialize".to_owned()),
                ("/mcp".to_owned(), "notifications/initialized".to_owned()),
                ("/mcp".to_owned(), "tools/list".to_owned()),
            ]
        );
        manager.shutdown().await;
    }

    fn stdio_test_script(silent: bool) -> String {
        let silent = if silent { "True" } else { "False" };
        format!(
            r#"import json, os, sys
with open('pids', 'a') as f:
    f.write(f'{{os.getpid()}}\n')
silent = {silent}
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    method = msg.get('method')
    if method == 'server/discover':
        if silent:
            continue
        sys.exit(1)
    if 'id' not in msg:
        continue
    if method == 'initialize':
        result = {{'protocolVersion': '2025-11-25'}}
    elif method == 'tools/list':
        result = {{'tools': []}}
    else:
        result = {{}}
    print(json.dumps({{'jsonrpc': '2.0', 'id': msg['id'], 'result': result}}), flush=True)
"#
        )
    }

    #[tokio::test]
    async fn stdio_auto_probe_respawns_fresh_after_process_exit() {
        let dir = TempDir::new().unwrap();
        let script = dir.path().join("server.py");
        std::fs::write(&script, stdio_test_script(false)).unwrap();
        let registry = ToolRegistry::with_builtins();
        let manager = McpClientManager::connect_configs(
            vec![McpServerConfig {
                name: "stdio-auto".to_owned(),
                transport: McpServerTransport::Stdio {
                    command: "python3".to_owned(),
                    args: vec!["server.py".to_owned()],
                    env: BTreeMap::new(),
                    cwd: Some(".".to_owned()),
                },
                timeouts: McpTimeouts::default(),
                protocol: McpProtocol::Auto,
            }],
            &registry,
            SandboxProfile::Off,
            dir.path(),
        )
        .await;
        assert!(
            manager.statuses[0].error.is_none(),
            "{:?}",
            manager.statuses[0].error
        );
        manager.shutdown().await;
        let pids = std::fs::read_to_string(dir.path().join("pids")).unwrap();
        assert_eq!(pids.lines().count(), 2, "{pids}");
    }

    #[tokio::test]
    async fn stdio_auto_silent_probe_falls_back_without_respawn() {
        let dir = TempDir::new().unwrap();
        let script = dir.path().join("server.py");
        std::fs::write(&script, stdio_test_script(true)).unwrap();
        let registry = ToolRegistry::with_builtins();
        let manager = McpClientManager::connect_configs(
            vec![McpServerConfig {
                name: "stdio-silent".to_owned(),
                transport: McpServerTransport::Stdio {
                    command: "python3".to_owned(),
                    args: vec!["server.py".to_owned()],
                    env: BTreeMap::new(),
                    cwd: Some(".".to_owned()),
                },
                timeouts: McpTimeouts {
                    startup: 150,
                    ..McpTimeouts::default()
                },
                protocol: McpProtocol::Auto,
            }],
            &registry,
            SandboxProfile::Off,
            dir.path(),
        )
        .await;
        assert!(
            manager.statuses[0].error.is_none(),
            "{:?}",
            manager.statuses[0].error
        );
        manager.shutdown().await;
        let pids = std::fs::read_to_string(dir.path().join("pids")).unwrap();
        assert_eq!(pids.lines().count(), 1, "{pids}");
    }
}
