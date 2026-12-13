//! The one MCP client: server discovery, persistent connections and tool invocation.
//!
//! Connected means a server answered `initialize`. Nothing here reports a server as connected
//! because it is configured, and one failing server never stops the others. The runtime owns
//! configuration; this crate owns the wire.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout};

/// Handshake and listing requests are small and should answer promptly.
const PROTOCOL_TIMEOUT: Duration = Duration::from_secs(5);
/// A resource file or prompt may be larger than a listing but is still a read.
const CONTENT_TIMEOUT: Duration = Duration::from_secs(30);
/// A tool call runs the server's own work; 5 seconds turned ordinary MCP tools
/// into false timeouts and left their late response in the stream.
const TOOL_CALL_TIMEOUT: Duration = Duration::from_secs(120);
/// A paginated listing may span pages, but never without bound: a broken or
/// hostile server must not keep the client reading cursors forever.
const MAX_LIST_PAGES: usize = 20;
/// The most entries one paginated listing may collect across all its pages.
const MAX_LIST_ITEMS: usize = 5000;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerSpec {
    pub name: String,
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Per-server override for `tools/call`, in seconds. `None` keeps
    /// [`TOOL_CALL_TIMEOUT`]; a value outside 1..=3600 is clamped.
    #[serde(default)]
    pub timeout_secs: Option<u64>,
}

/// What a server subprocess may inherit from the runtime. A server is third-party code: it gets
/// the environment it needs to start and to resolve TLS roots, and nothing that could carry the
/// operator's credentials. Anything else it needs, it declares in its own config.
pub const MCP_ENV_ALLOWLIST: &[&str] = &[
    "PATH",
    "HOME",
    "LANG",
    "LC_ALL",
    "TERM",
    "TMPDIR",
    "USER",
    "SHELL",
    "TZ",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
];

/// The environment a server is started with: [`MCP_ENV_ALLOWLIST`] from this process, then whatever
/// the server's own config declares. Never the runtime's whole environment, which holds provider
/// keys and agent sockets.
pub fn server_environment(server: &ServerSpec) -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();
    for name in MCP_ENV_ALLOWLIST {
        if let Ok(value) = std::env::var(name) {
            env.insert((*name).to_string(), value);
        }
    }
    for (name, value) in &server.env {
        env.insert(name.clone(), value.clone());
    }
    env
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerState {
    pub name: String,
    pub command: String,
    pub connected: bool,
    pub tools: usize,
    pub resources: usize,
    pub prompts: usize,
    pub error: Option<String>,
    /// The optional `instructions` string from the server's `initialize` result.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
}

/// The optional behavioural hints a server publishes for a tool in `tools/list`. Every field is
/// `Option` on purpose: an absent hint means "the server did not say", which is not the same as
/// "safe", and the caller has to classify it cautiously.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolAnnotations {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_only_hint: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub destructive_hint: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idempotent_hint: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolInfo {
    pub server: String,
    pub name: String,
    pub description: String,
    pub input_schema: Value,
    #[serde(default)]
    pub annotations: ToolAnnotations,
}

/// Read the optional `annotations` object of one `tools/list` entry.
pub fn parse_annotations(value: &Value) -> ToolAnnotations {
    let hint = |key: &str| value.get(key).and_then(Value::as_bool);
    ToolAnnotations {
        read_only_hint: hint("readOnlyHint"),
        destructive_hint: hint("destructiveHint"),
        idempotent_hint: hint("idempotentHint"),
    }
}

/// Turn a `tools/list` result into tool definitions, keeping whatever annotations the server
/// published. Entries without a usable name are dropped: a nameless tool cannot be called.
pub fn tools_from_result(server: &str, result: &Value) -> Vec<ToolInfo> {
    match result.get("tools").and_then(Value::as_array) {
        Some(entries) => tools_from_entries(server, entries),
        None => Vec::new(),
    }
}

fn tools_from_entries(server: &str, entries: &[Value]) -> Vec<ToolInfo> {
    entries
        .iter()
        .filter_map(|t| {
            let name = t.get("name").and_then(Value::as_str).unwrap_or("");
            if name.is_empty() {
                return None;
            }
            Some(ToolInfo {
                server: server.to_owned(),
                name: name.to_owned(),
                description: t
                    .get("description")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
                input_schema: t
                    .get("inputSchema")
                    .cloned()
                    .unwrap_or_else(|| json!({"type": "object"})),
                annotations: t
                    .get("annotations")
                    .map(parse_annotations)
                    .unwrap_or_default(),
            })
        })
        .collect()
}

/// Read the `nextCursor` of a `tools/list`, `resources/list` or `prompts/list`
/// result. An absent, non-string or empty cursor means "this was the last page".
/// A whole JSON-RPC response is accepted too, in which case its `result` is used.
pub fn next_cursor(value: &Value) -> Option<&str> {
    let result = value.get("result").unwrap_or(value);
    result
        .get("nextCursor")
        .and_then(Value::as_str)
        .filter(|cursor| !cursor.is_empty())
}

/// Read the optional `instructions` string from an `initialize` result. A whole
/// JSON-RPC response is accepted, as is the bare result object.
pub fn parse_instructions(value: &Value) -> Option<String> {
    let result = value.get("result").unwrap_or(value);
    result
        .get("instructions")
        .and_then(Value::as_str)
        .filter(|text| !text.trim().is_empty())
        .map(str::to_owned)
}

/// Schema keywords this client understands at the top level. A schema using
/// anything else is left entirely to the server: guessing at an unsupported
/// constraint would reject calls the server itself would have accepted.
const SUPPORTED_SCHEMA_KEYWORDS: &[&str] = &[
    "$schema",
    "additionalProperties",
    "default",
    "description",
    "examples",
    "properties",
    "required",
    "title",
    "type",
];

/// Keywords understood on one property schema. Anything richer (`$ref`,
/// `enum`, `oneOf`, `items`, ...) makes that property skip validation.
const SUPPORTED_PROPERTY_KEYWORDS: &[&str] = &[
    "$schema",
    "default",
    "description",
    "examples",
    "title",
    "type",
];

/// Check `arguments` against the subset of JSON Schema this client supports:
/// an object root, `required` names present, and the type of each top-level
/// property. Unsupported keywords make validation permissive rather than
/// wrong: the server remains the authority for anything richer.
pub fn validate_tool_arguments(
    schema: &Value,
    arguments: &Value,
) -> std::result::Result<(), String> {
    let Some(schema) = schema.as_object() else {
        return Ok(());
    };
    if schema.get("type").and_then(Value::as_str) != Some("object") {
        return Ok(());
    }
    if schema
        .keys()
        .any(|key| !SUPPORTED_SCHEMA_KEYWORDS.contains(&key.as_str()))
    {
        return Ok(());
    }
    let Some(arguments) = arguments.as_object() else {
        return Err("arguments must be an object".to_string());
    };

    if let Some(required) = schema.get("required").and_then(Value::as_array) {
        for field in required {
            if let Some(name) = field.as_str()
                && !arguments.contains_key(name)
            {
                return Err(format!("missing required argument `{name}`"));
            }
        }
    }

    if let Some(properties) = schema.get("properties").and_then(Value::as_object) {
        for (name, property_schema) in properties {
            let Some(value) = arguments.get(name) else {
                continue;
            };
            validate_property_type(name, property_schema, value)?;
        }
    }
    Ok(())
}

fn validate_property_type(
    path: &str,
    schema: &Value,
    value: &Value,
) -> std::result::Result<(), String> {
    let Some(schema) = schema.as_object() else {
        return Ok(());
    };
    if schema
        .keys()
        .any(|key| !SUPPORTED_PROPERTY_KEYWORDS.contains(&key.as_str()))
    {
        return Ok(());
    }
    let Some(expected) = schema.get("type").and_then(Value::as_str) else {
        return Ok(());
    };
    let matches = match expected {
        "string" => value.is_string(),
        "integer" => value.is_i64() || value.is_u64(),
        "number" => value.is_number(),
        "boolean" => value.is_boolean(),
        "array" => value.is_array(),
        "object" => value.is_object(),
        // An unknown type name is not ours to judge.
        _ => return Ok(()),
    };
    if matches {
        Ok(())
    } else {
        Err(format!(
            "argument `{path}` must be a {expected}, got {}",
            json_type_name(value)
        ))
    }
}

fn json_type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceInfo {
    pub server: String,
    pub uri: String,
    pub name: String,
    pub description: String,
    pub mime_type: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptInfo {
    pub server: String,
    pub name: String,
    pub description: String,
}

/// Reconnect bookkeeping for one server. A server whose child keeps dying must not be
/// respawned on every tool call: each attempt is a new process, and a crash-looping server
/// turned loose on the caller's cadence is a fork bomb with extra steps. `warm` distinguishes a
/// server that connected once this process (short backoff) from one that never has (long one).
#[derive(Clone, Copy)]
struct ReconnectState {
    failures: u32,
    not_before: Instant,
    warm: bool,
}

impl ReconnectState {
    /// Seconds to wait after `failures` consecutive failed reconnects. A warm server backs off
    /// 1s→10s; a cold one 2s→2048s — the same shape OpenCode's MCP resilience uses, so a server
    /// that is down costs a bounded number of spawns per hour instead of one per call.
    fn delay_secs(failures: u32, warm: bool) -> u64 {
        if warm {
            1u64.checked_shl(failures.saturating_sub(1).min(4))
                .unwrap_or(10)
                .min(10)
        } else {
            2u64.saturating_pow(failures.min(11)).min(2048)
        }
    }
}

#[derive(Default)]
pub struct McpRegistry {
    configured: Vec<ServerSpec>,
    states: Vec<ServerState>,
    connections: HashMap<String, Connection>,
    reconnects: HashMap<String, ReconnectState>,
    /// Servers the operator disconnected on purpose. An explicit `disconnect` is a decision, not
    /// a failure, so the lazy reconnect path leaves these alone until `connect` runs again.
    disabled: HashSet<String>,
}

struct Connection {
    child: Child,
    stdin: ChildStdin,
    lines: tokio::io::Lines<BufReader<ChildStdout>>,
    tools: Vec<ToolInfo>,
    resources: Vec<ResourceInfo>,
    prompts: Vec<PromptInfo>,
    next_id: u64,
    timeout_secs: Option<u64>,
    tools_dirty: bool,
}

/// The timeout for one `tools/call`, honouring a server's own override but
/// keeping it within a sane range so a bad config cannot hang or truncate a call.
fn call_timeout(spec: Option<u64>) -> Duration {
    match spec {
        Some(secs) => Duration::from_secs(secs.clamp(1, 3600)),
        None => TOOL_CALL_TIMEOUT,
    }
}

/// A JSON-RPC notification (no `id`) announcing that a server's tool list changed.
fn is_tools_changed_notification(value: &Value) -> bool {
    value.get("id").is_none()
        && value.get("method").and_then(Value::as_str) == Some("notifications/tools/list_changed")
}

/// Turn a `tools/call` result into observable output, surfacing a server-side
/// failure. MCP reports a failed tool as a normal result carrying
/// `"isError": true`; treating that as success would record a failure as one.
/// The most text bytes a tool result may put into the model's context. A server can return a whole
/// file or log; past this the result is cut at a UTF-8 boundary and the original size is named.
const MAX_TOOL_RESULT_BYTES: usize = 64 * 1024;

/// Cap a joined tool-result text at [`MAX_TOOL_RESULT_BYTES`], never in the middle of a character.
/// The marker is appended after the kept bytes, so it is always visible in full.
fn cap_tool_text(text: String) -> String {
    if text.len() <= MAX_TOOL_RESULT_BYTES {
        return text;
    }
    let original = text.len();
    let mut cut = MAX_TOOL_RESULT_BYTES;
    while cut > 0 && !text.is_char_boundary(cut) {
        cut -= 1;
    }
    let mut capped = text;
    capped.truncate(cut);
    capped.push_str(&format!(
        "\n\n[result cut at {MAX_TOOL_RESULT_BYTES} bytes; the original was {original} bytes]"
    ));
    capped
}

fn render_tool_result(result: &Value) -> std::result::Result<String, String> {
    let mut text = String::new();
    if let Some(content) = result.get("content").and_then(Value::as_array) {
        for c in content {
            if let Some(part) = c.get("text").and_then(Value::as_str) {
                if !text.is_empty() {
                    text.push('\n');
                }
                text.push_str(part);
            }
        }
    }
    let text = if text.is_empty() {
        result.to_string()
    } else {
        text
    };
    let text = cap_tool_text(text);
    if result.get("isError").and_then(Value::as_bool) == Some(true) {
        return Err(format!("tool reported an error: {text}"));
    }
    Ok(text)
}

/// A JSON-RPC response carries `id` plus `result`/`error` and never `method`.
/// A server-initiated request (sampling, elicitation, roots) has both `id` and
/// `method`, and its id can collide with an in-flight request's: matching on
/// `id` alone would feed that request back as our response.
fn is_response_for(value: &Value, id: u64) -> bool {
    value.get("method").is_none() && value.get("id").and_then(Value::as_u64) == Some(id)
}

/// Record a notification that would otherwise be skipped while waiting for a
/// response. No live refresh happens here; the runtime decides what to do.
fn note_notification(conn: &mut Connection, value: &Value) {
    if is_tools_changed_notification(value) {
        conn.tools_dirty = true;
    }
}

impl McpRegistry {
    pub fn load(servers: Vec<ServerSpec>) -> Self {
        let states = servers
            .iter()
            .map(|server| ServerState {
                name: server.name.clone(),
                command: server.command.clone(),
                connected: false,
                tools: 0,
                resources: 0,
                prompts: 0,
                error: None,
                instructions: None,
            })
            .collect();
        Self {
            configured: servers,
            states,
            connections: HashMap::new(),
            reconnects: HashMap::new(),
            disabled: HashSet::new(),
        }
    }

    pub fn configured_count(&self) -> usize {
        self.configured.len()
    }

    pub fn connected_count(&self) -> usize {
        self.states.iter().filter(|s| s.connected).count()
    }

    pub fn tools_count(&self) -> usize {
        self.states.iter().map(|s| s.tools).sum()
    }

    pub fn servers(&self) -> &[ServerState] {
        &self.states
    }

    /// The optional guidance the server published in its `initialize` result.
    pub fn server_instructions(&self, name: &str) -> Option<&str> {
        self.states
            .iter()
            .find(|state| state.name == name)
            .and_then(|state| state.instructions.as_deref())
    }

    pub fn tool_defs(&self) -> Vec<ToolInfo> {
        self.connections
            .values()
            .flat_map(|c| c.tools.iter().cloned())
            .collect()
    }

    pub fn server_tools(&self, name: &str) -> Option<Vec<ToolInfo>> {
        self.connections.get(name).map(|c| c.tools.clone())
    }

    /// Whether the server announced `notifications/tools/list_changed` since the
    /// last call, consuming the flag. The runtime then decides to re-list tools.
    pub fn take_tools_dirty(&mut self, server: &str) -> bool {
        self.connections
            .get_mut(server)
            .map(|c| std::mem::take(&mut c.tools_dirty))
            .unwrap_or(false)
    }

    pub fn resources_count(&self) -> usize {
        self.connections.values().map(|c| c.resources.len()).sum()
    }

    pub fn prompts_count(&self) -> usize {
        self.connections.values().map(|c| c.prompts.len()).sum()
    }

    pub fn all_resources(&self) -> Vec<ResourceInfo> {
        self.connections
            .values()
            .flat_map(|c| c.resources.iter().cloned())
            .collect()
    }

    pub fn all_prompts(&self) -> Vec<PromptInfo> {
        self.connections
            .values()
            .flat_map(|c| c.prompts.iter().cloned())
            .collect()
    }

    pub async fn read_resource(
        &mut self,
        server_name: &str,
        uri: &str,
    ) -> std::result::Result<String, String> {
        let conn = self
            .connections
            .get_mut(server_name)
            .ok_or_else(|| format!("server `{server_name}` not connected"))?;
        let id = conn.next_id;
        conn.next_id += 1;

        let request = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "resources/read",
            "params": {"uri": uri}
        });
        write_line(&mut conn.stdin, &request).await?;

        for _ in 0..50 {
            let line = read_line_for(&mut conn.lines, "resources/read", CONTENT_TIMEOUT).await?;
            let value: Value = match serde_json::from_str(&line) {
                Ok(v) => v,
                Err(_) => continue,
            };
            if !is_response_for(&value, id) {
                note_notification(conn, &value);
                continue;
            }
            if let Some(err) = value.get("error") {
                return Err(format!("resource read error: {err}"));
            }
            let result = value.get("result").cloned().unwrap_or(Value::Null);
            if let Some(contents) = result.get("contents").and_then(Value::as_array) {
                let mut out = String::new();
                for c in contents {
                    if let Some(text) = c.get("text").and_then(Value::as_str) {
                        if !out.is_empty() {
                            out.push('\n');
                        }
                        out.push_str(text);
                    }
                }
                if out.is_empty() {
                    out = result.to_string();
                }
                return Ok(out);
            }
            return Ok(result.to_string());
        }
        Err("no response to resources/read".into())
    }

    pub async fn get_prompt(
        &mut self,
        server_name: &str,
        prompt_name: &str,
        arguments: Value,
    ) -> std::result::Result<String, String> {
        let conn = self
            .connections
            .get_mut(server_name)
            .ok_or_else(|| format!("server `{server_name}` not connected"))?;
        let id = conn.next_id;
        conn.next_id += 1;

        let request = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "prompts/get",
            "params": {
                "name": prompt_name,
                "arguments": arguments,
            }
        });
        write_line(&mut conn.stdin, &request).await?;

        for _ in 0..50 {
            let line = read_line_for(&mut conn.lines, "prompts/get", CONTENT_TIMEOUT).await?;
            let value: Value = match serde_json::from_str(&line) {
                Ok(v) => v,
                Err(_) => continue,
            };
            if !is_response_for(&value, id) {
                note_notification(conn, &value);
                continue;
            }
            if let Some(err) = value.get("error") {
                return Err(format!("prompt get error: {err}"));
            }
            let result = value.get("result").cloned().unwrap_or(Value::Null);
            return Ok(result.to_string());
        }
        Err("no response to prompts/get".into())
    }

    pub fn take(&mut self) -> Self {
        Self {
            configured: std::mem::take(&mut self.configured),
            states: std::mem::take(&mut self.states),
            connections: std::mem::take(&mut self.connections),
            reconnects: std::mem::take(&mut self.reconnects),
            disabled: std::mem::take(&mut self.disabled),
        }
    }

    /// Like [`McpRegistry::take`] but leaves a metadata snapshot behind: the
    /// connections move to the caller for the duration of one call, while
    /// `servers()`, `configured_count()` and friends still answer from the
    /// registry that stays shared. Without this, every reader of the shared
    /// registry sees an empty one for as long as a `tools/call` runs.
    pub fn take_for_call(&mut self) -> Self {
        Self {
            configured: self.configured.clone(),
            states: self.states.clone(),
            connections: std::mem::take(&mut self.connections),
            reconnects: self.reconnects.clone(),
            disabled: self.disabled.clone(),
        }
    }

    pub async fn connect_all(mut self) -> (Self, std::result::Result<(), String>) {
        let servers = self.configured.clone();
        let mut states = Vec::with_capacity(servers.len());
        let mut failures: Vec<String> = Vec::new();
        for server in &servers {
            match establish(server).await {
                Ok((
                    child,
                    stdin,
                    lines,
                    tools,
                    resources,
                    prompts,
                    instructions,
                    timeout_secs,
                    next_id,
                )) => {
                    let count = tools.len();
                    let rcount = resources.len();
                    let pcount = prompts.len();
                    self.connections.insert(
                        server.name.clone(),
                        Connection {
                            child,
                            stdin,
                            lines,
                            tools,
                            resources,
                            prompts,
                            next_id,
                            timeout_secs,
                            tools_dirty: false,
                        },
                    );
                    self.note_connect_ok(&server.name);
                    states.push(ServerState {
                        name: server.name.clone(),
                        command: server.command.clone(),
                        connected: true,
                        tools: count,
                        resources: rcount,
                        prompts: pcount,
                        error: None,
                        instructions,
                    });
                }
                Err(err) => {
                    self.note_connect_failure(&server.name);
                    failures.push(format!("{}: {err}", server.name));
                    states.push(ServerState {
                        name: server.name.clone(),
                        command: server.command.clone(),
                        connected: false,
                        tools: 0,
                        resources: 0,
                        prompts: 0,
                        error: Some(err),
                        instructions: None,
                    });
                }
            }
        }
        self.states = states;
        let result = if failures.is_empty() {
            Ok(())
        } else {
            Err(format!(
                "{} of {} configured MCP servers failed to connect: {}",
                failures.len(),
                servers.len(),
                failures.join("; ")
            ))
        };
        (self, result)
    }

    /// A server answered `initialize`: any backoff it was serving is over, and from now on it
    /// counts as warm — it has proven it can run, so its next failure backs off briefly rather
    /// than at cold-start length.
    fn note_connect_ok(&mut self, name: &str) {
        self.reconnects.insert(
            name.to_owned(),
            ReconnectState {
                failures: 0,
                not_before: Instant::now(),
                warm: true,
            },
        );
    }

    /// A connect attempt failed. The wait doubles per consecutive failure and is capped by
    /// whether the server ever ran here: warm 10s, cold 2048s.
    fn note_connect_failure(&mut self, name: &str) {
        let prev = self.reconnects.get(name).copied();
        let warm = prev.is_some_and(|state| state.warm);
        let failures = prev.map_or(1, |state| state.failures.saturating_add(1));
        let delay = ReconnectState::delay_secs(failures, warm);
        self.reconnects.insert(
            name.to_owned(),
            ReconnectState {
                failures,
                not_before: Instant::now() + Duration::from_secs(delay),
                warm,
            },
        );
    }

    /// Seconds left before this server may be respawned, or `None` when it may go now.
    fn reconnect_wait(&self, name: &str) -> Option<u64> {
        let state = self.reconnects.get(name)?;
        let remaining = state.not_before.saturating_duration_since(Instant::now());
        (remaining > Duration::ZERO).then(|| remaining.as_secs().max(1))
    }

    pub async fn connect(&mut self, server: &ServerSpec) -> std::result::Result<usize, String> {
        // An explicit connect is the operator's answer to a `disconnect`: the server is wanted.
        self.disabled.remove(&server.name);
        if self.connections.contains_key(&server.name) {
            let _ = self.disconnect(&server.name).await;
        }
        // `disconnect` inside the guard above re-marks the server disabled; the connect that
        // follows is still the explicit ask, so clear it again before establishing.
        self.disabled.remove(&server.name);
        match establish(server).await {
            Ok((
                child,
                stdin,
                lines,
                tools,
                resources,
                prompts,
                instructions,
                timeout_secs,
                next_id,
            )) => {
                let count = tools.len();
                let rcount = resources.len();
                let pcount = prompts.len();
                self.connections.insert(
                    server.name.clone(),
                    Connection {
                        child,
                        stdin,
                        lines,
                        tools,
                        resources,
                        prompts,
                        next_id,
                        timeout_secs,
                        tools_dirty: false,
                    },
                );
                if let Some(state) = self.states.iter_mut().find(|s| s.name == server.name) {
                    state.command = server.command.clone();
                    state.connected = true;
                    state.tools = count;
                    state.resources = rcount;
                    state.prompts = pcount;
                    state.error = None;
                    state.instructions = instructions;
                } else {
                    self.states.push(ServerState {
                        name: server.name.clone(),
                        command: server.command.clone(),
                        connected: true,
                        tools: count,
                        resources: rcount,
                        prompts: pcount,
                        error: None,
                        instructions,
                    });
                }
                if !self.configured.iter().any(|s| s.name == server.name) {
                    self.configured.push(server.clone());
                }
                self.note_connect_ok(&server.name);
                Ok(count)
            }
            Err(err) => {
                self.note_connect_failure(&server.name);
                if let Some(state) = self.states.iter_mut().find(|s| s.name == server.name) {
                    state.connected = false;
                    state.tools = 0;
                    state.resources = 0;
                    state.prompts = 0;
                    state.error = Some(err.clone());
                    state.instructions = None;
                } else {
                    self.states.push(ServerState {
                        name: server.name.clone(),
                        command: server.command.clone(),
                        connected: false,
                        tools: 0,
                        resources: 0,
                        prompts: 0,
                        error: Some(err.clone()),
                        instructions: None,
                    });
                }
                Err(err)
            }
        }
    }

    pub async fn connect_by_name(&mut self, name: &str) -> std::result::Result<usize, String> {
        let server = self
            .configured
            .iter()
            .find(|s| s.name == name)
            .cloned()
            .ok_or_else(|| format!("server `{name}` not configured"))?;
        self.connect(&server).await
    }

    pub async fn disconnect(&mut self, name: &str) -> std::result::Result<(), String> {
        if let Some(mut conn) = self.connections.remove(name) {
            terminate(&mut conn.child).await?;
        }
        if let Some(state) = self.states.iter_mut().find(|s| s.name == name) {
            state.connected = false;
            state.tools = 0;
            state.resources = 0;
            state.prompts = 0;
            state.error = None;
            state.instructions = None;
        }
        self.disabled.insert(name.to_owned());
        Ok(())
    }

    /// Kill and reap every connected child, awaiting each one so no zombie or
    /// orphaned server process is left behind. Returns per-server failures, if any.
    pub async fn shutdown_all(mut self) -> Vec<String> {
        let mut failures = Vec::new();
        for (name, mut conn) in std::mem::take(&mut self.connections) {
            if let Err(err) = terminate(&mut conn.child).await {
                failures.push(format!("{name}: {err}"));
            }
        }
        failures
    }

    /// Re-initialize a connection whose child has exited, before any call is
    /// written. A call is never replayed: this runs only while the old process
    /// is known to be gone, so nothing done on the wire can be duplicated.
    async fn ensure_live(&mut self, server_name: &str) -> std::result::Result<(), String> {
        // No live connection: the server never connected, or its entry was dropped by a failed
        // reconnect. A configured server gets a lazy connect here — bounded by the same backoff
        // a respawn would serve — so a server that was down at startup can still come up later.
        // A server the operator disconnected is not retried: that was a decision, not a fault.
        if !self.connections.contains_key(server_name) {
            if self.disabled.contains(server_name) {
                return Err(format!("server `{server_name}` is not connected"));
            }
            let Some(spec) = self
                .configured
                .iter()
                .find(|spec| spec.name == server_name)
                .cloned()
            else {
                return Err(format!("server `{server_name}` not connected"));
            };
            if let Some(wait) = self.reconnect_wait(server_name) {
                return Err(format!(
                    "server `{server_name}` is backing off after repeated connect failures; \
                     try again in {wait}s"
                ));
            }
            return self.connect(&spec).await.map(|_| ());
        }
        let conn = self
            .connections
            .get_mut(server_name)
            .expect("presence checked above");
        let exited = match conn.child.try_wait() {
            Ok(status) => status.is_some(),
            // If the state of the child cannot be confirmed, treat it as gone
            // and reconnect rather than write into a stream that may be closed.
            Err(_) => true,
        };
        if !exited {
            return Ok(());
        }

        // The child is gone, but a server that keeps dying gets a bounded number of respawns:
        // without the wait, every tool call would fork a fresh process into the same crash.
        if let Some(wait) = self.reconnect_wait(server_name) {
            return Err(format!(
                "server `{server_name}` is backing off after repeated reconnect failures; \
                 try again in {wait}s"
            ));
        }

        self.connections.remove(server_name);
        let spec = self
            .configured
            .iter()
            .find(|spec| spec.name == server_name)
            .cloned()
            .ok_or_else(|| format!("server `{server_name}` exited and is no longer configured"))?;
        self.connect(&spec).await.map(|_| ())
    }

    /// Re-run `tools/list` on a live connection, typically after the server sent
    /// `notifications/tools/list_changed`. The connection's tool list and the reported count are
    /// both replaced; resources and prompts are left alone — their own notifications are not
    /// wired to a refresh path yet.
    pub async fn refresh_tools(&mut self, server_name: &str) -> std::result::Result<usize, String> {
        self.ensure_live(server_name).await?;
        let conn = self
            .connections
            .get_mut(server_name)
            .ok_or_else(|| format!("server `{server_name}` not connected"))?;
        let items = list_paginated(
            &mut conn.stdin,
            &mut conn.lines,
            &mut conn.next_id,
            &mut conn.tools_dirty,
            "tools/list",
            "tools",
        )
        .await?;
        let tools = tools_from_entries(server_name, &items);
        let count = tools.len();
        conn.tools = tools;
        if let Some(state) = self.states.iter_mut().find(|s| s.name == server_name) {
            state.tools = count;
        }
        Ok(count)
    }

    pub async fn call_tool(
        &mut self,
        server_name: &str,
        tool_name: &str,
        arguments: Value,
    ) -> std::result::Result<String, String> {
        self.ensure_live(server_name).await?;

        // The server announced `notifications/tools/list_changed` while we waited on earlier
        // responses. Refresh before validating so the call is checked against the list the
        // server publishes now, not the one it published at connect time. A failed refresh keeps
        // the last-known list: the call still goes out and the server itself has the final say.
        if self.take_tools_dirty(server_name) {
            let _ = self.refresh_tools(server_name).await;
        }

        // Validate before writing: a rejected call must not reach the server, and
        // a call that may have run must never be retried.
        if let Some(tool) = self
            .connections
            .get(server_name)
            .and_then(|conn| conn.tools.iter().find(|tool| tool.name == tool_name))
        {
            validate_tool_arguments(&tool.input_schema, &arguments)?;
        }

        let conn = self
            .connections
            .get_mut(server_name)
            .ok_or_else(|| format!("server `{server_name}` not connected"))?;
        let id = conn.next_id;
        conn.next_id += 1;

        let request = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/call",
            "params": {
                "name": tool_name,
                "arguments": arguments,
            }
        });
        write_line(&mut conn.stdin, &request).await?;

        let limit = call_timeout(conn.timeout_secs);
        for _ in 0..50 {
            let line = read_line_for(&mut conn.lines, "tools/call", limit).await?;
            let value: Value = match serde_json::from_str(&line) {
                Ok(v) => v,
                Err(_) => continue,
            };
            if !is_response_for(&value, id) {
                note_notification(conn, &value);
                continue;
            }
            if let Some(err) = value.get("error") {
                return Err(format!("tool call error: {err}"));
            }
            let result = value.get("result").cloned().unwrap_or(Value::Null);
            return render_tool_result(&result);
        }
        Err("no response to tools/call".into())
    }
}

async fn establish(
    server: &ServerSpec,
) -> std::result::Result<
    (
        Child,
        ChildStdin,
        tokio::io::Lines<BufReader<ChildStdout>>,
        Vec<ToolInfo>,
        Vec<ResourceInfo>,
        Vec<PromptInfo>,
        Option<String>,
        Option<u64>,
        u64,
    ),
    String,
> {
    let mut command = tokio::process::Command::new(&server.command);
    command
        .args(&server.args)
        // `env_clear` first: a server is third-party code and must not read the provider key the
        // runtime was started with. Only the allowlist and its own declared variables survive.
        .env_clear()
        .envs(server_environment(server))
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::inherit())
        .kill_on_drop(true);

    // stdin/stdout are piped for JSON-RPC; stderr is inherited so server-side
    // diagnostics stay visible without corrupting the protocol stream on stdout.
    let mut child = command
        .spawn()
        .map_err(|err| format!("spawn `{}`: {err}", server.command))?;

    let mut stdin = child.stdin.take().ok_or("no stdin")?;
    let stdout = child.stdout.take().ok_or("no stdout")?;
    let mut lines = BufReader::new(stdout).lines();

    let initialize = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2024-11-05",
            "capabilities": {},
            "clientInfo": {"name": "vikram", "version": env!("CARGO_PKG_VERSION")}
        }
    });

    // Notifications seen during the handshake and listings have no connection
    // to mark yet, so they land on a throwaway flag.
    let mut tools_dirty = false;
    write_line(&mut stdin, &initialize).await?;
    // The handshake is a request like any other: a server may emit notifications or requests
    // before its initialize response, and a rejection arriving after them must still fail the
    // connect rather than slip into the stream and be skipped by id mismatch.
    let init_result = match wait_for_result(&mut lines, 1, &mut tools_dirty, "initialize").await {
        Ok(result) => result,
        Err(err) => {
            let cleanup = terminate(&mut child).await;
            return Err(match cleanup {
                Ok(()) => err,
                Err(cleanup_err) => format!("{err} (also failed to stop child: {cleanup_err})"),
            });
        }
    };

    let instructions = parse_instructions(&init_result);

    write_line(
        &mut stdin,
        &json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
    )
    .await?;

    // Request ids are allocated across pages so each page is a distinct
    // JSON-RPC request. `tools/list` is required: a rejection or a broken
    // stream here fails the connection.
    let mut next_id: u64 = 2;
    let tool_items = match list_paginated(
        &mut stdin,
        &mut lines,
        &mut next_id,
        &mut tools_dirty,
        "tools/list",
        "tools",
    )
    .await
    {
        Ok(items) => items,
        Err(err) => {
            let cleanup = terminate(&mut child).await;
            return Err(match cleanup {
                Ok(()) => err,
                Err(cleanup_err) => {
                    format!("{err} (also failed to stop child: {cleanup_err})")
                }
            });
        }
    };
    let tools = tools_from_entries(&server.name, &tool_items);

    // `resources` and `prompts` are optional MCP capabilities: a server may
    // legitimately answer -32601 Method not found, and a timeout or closed
    // stream must not kill a connection whose initialize/tools/list already
    // succeeded. Failures here yield empty lists, not a dropped connection.
    let resource_items = list_paginated(
        &mut stdin,
        &mut lines,
        &mut next_id,
        &mut tools_dirty,
        "resources/list",
        "resources",
    )
    .await
    .unwrap_or_default();
    let mut resources = Vec::new();
    for r in resource_items {
        let uri = r
            .get("uri")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if uri.is_empty() {
            continue;
        }
        let name = r
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let description = r
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let mime_type = r.get("mimeType").and_then(Value::as_str).map(String::from);
        resources.push(ResourceInfo {
            server: server.name.clone(),
            uri,
            name,
            description,
            mime_type,
        });
    }

    let prompt_items = list_paginated(
        &mut stdin,
        &mut lines,
        &mut next_id,
        &mut tools_dirty,
        "prompts/list",
        "prompts",
    )
    .await
    .unwrap_or_default();
    let mut prompts = Vec::new();
    for p in prompt_items {
        let name = p
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if name.is_empty() {
            continue;
        }
        let description = p
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        prompts.push(PromptInfo {
            server: server.name.clone(),
            name,
            description,
        });
    }

    Ok((
        child,
        stdin,
        lines,
        tools,
        resources,
        prompts,
        instructions,
        server.timeout_secs,
        next_id,
    ))
}

/// Fetch one capability list, following `nextCursor` until it stops or one of
/// the page/item bounds is reached. Request ids are taken from `next_id`, so a
/// caller can keep the sequence unique across several listings.
async fn list_paginated(
    stdin: &mut ChildStdin,
    lines: &mut tokio::io::Lines<BufReader<ChildStdout>>,
    next_id: &mut u64,
    tools_dirty: &mut bool,
    method: &str,
    result_key: &str,
) -> std::result::Result<Vec<Value>, String> {
    let mut items = Vec::new();
    let mut cursor: Option<String> = None;
    for _ in 0..MAX_LIST_PAGES {
        let id = *next_id;
        *next_id += 1;
        let request = match &cursor {
            Some(cursor) => {
                json!({"jsonrpc": "2.0", "id": id, "method": method, "params": {"cursor": cursor}})
            }
            None => json!({"jsonrpc": "2.0", "id": id, "method": method}),
        };
        write_line(stdin, &request).await?;

        let result = wait_for_result(lines, id, tools_dirty, method).await?;
        if let Some(page) = result.get(result_key).and_then(Value::as_array) {
            items.extend(page.iter().cloned());
        }
        if items.len() >= MAX_LIST_ITEMS {
            items.truncate(MAX_LIST_ITEMS);
            break;
        }
        match next_cursor(&result) {
            Some(next) => cursor = Some(next.to_owned()),
            None => break,
        }
    }
    Ok(items)
}

/// Read the response to one request id, skipping unrelated lines and
/// notifications. A JSON-RPC error is returned as a failure so the caller can
/// decide whether that capability is optional.
async fn wait_for_result(
    lines: &mut tokio::io::Lines<BufReader<ChildStdout>>,
    id: u64,
    tools_dirty: &mut bool,
    method: &str,
) -> std::result::Result<Value, String> {
    for _ in 0..10 {
        let line = read_line(lines, method).await?;
        let value: Value = match serde_json::from_str(&line) {
            Ok(value) => value,
            Err(_) => continue,
        };
        if !is_response_for(&value, id) {
            if is_tools_changed_notification(&value) {
                *tools_dirty = true;
            }
            continue;
        }
        if let Some(err) = value.get("error") {
            return Err(format!("{method} rejected: {err}"));
        }
        return Ok(value.get("result").cloned().unwrap_or(Value::Null));
    }
    Err(format!("no response to {method}"))
}

/// Kill a child and await its exit so it is reaped rather than left as a zombie.
/// A kill error for an already-exited child is not a failure; a wait error is.
async fn terminate(child: &mut Child) -> std::result::Result<(), String> {
    match child.kill().await {
        Ok(()) => {}
        Err(err) => {
            // Child may already have exited on its own; only a still-running
            // child that refuses to die is an error.
            let status = child
                .try_wait()
                .map_err(|wait_err| format!("kill failed: {err}; wait check failed: {wait_err}"))?;
            if status.is_none() {
                let _ = child.wait().await;
                return Err(format!("kill failed: {err}"));
            }
        }
    }
    child
        .wait()
        .await
        .map(|_| ())
        .map_err(|err| format!("failed to reap child: {err}"))
}

async fn write_line(stdin: &mut ChildStdin, value: &Value) -> std::result::Result<(), String> {
    let mut line = value.to_string();
    line.push('\n');
    stdin
        .write_all(line.as_bytes())
        .await
        .map_err(|err| format!("write failed: {err}"))?;
    stdin
        .flush()
        .await
        .map_err(|err| format!("flush failed: {err}"))
}

async fn read_line(
    lines: &mut tokio::io::Lines<BufReader<ChildStdout>>,
    what: &str,
) -> std::result::Result<String, String> {
    read_line_for(lines, what, PROTOCOL_TIMEOUT).await
}

async fn read_line_for(
    lines: &mut tokio::io::Lines<BufReader<ChildStdout>>,
    what: &str,
    limit: Duration,
) -> std::result::Result<String, String> {
    match tokio::time::timeout(limit, lines.next_line()).await {
        Ok(Ok(Some(line))) => Ok(line),
        Ok(Ok(None)) => Err(format!("server closed before {what}")),
        Ok(Err(err)) => Err(format!("{what} read failed: {err}")),
        Err(_) => Err(format!("{what} timed out after {}s", limit.as_secs())),
    }
}

/// Parse a `tools/list` response line. Exposed for tests.
pub fn parse_tools_response(line: &str) -> Option<usize> {
    let value: Value = serde_json::from_str(line).ok()?;
    value
        .get("result")
        .and_then(|result| result.get("tools"))
        .and_then(Value::as_array)
        .map(Vec::len)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn server(name: &str) -> ServerSpec {
        ServerSpec {
            name: name.into(),
            command: "mcp-server".into(),
            args: Vec::new(),
            env: Default::default(),
            timeout_secs: None,
        }
    }

    #[test]
    fn a_server_environment_is_an_allowlist_plus_its_own_config() {
        let mut spec = server("fs");
        spec.env.insert("THEIR_OWN_KEY".into(), "declared".into());
        let env = server_environment(&spec);
        assert_eq!(
            env.get("THEIR_OWN_KEY").map(String::as_str),
            Some("declared"),
            "a server's own config is what it declared"
        );
        for name in env.keys() {
            assert!(
                MCP_ENV_ALLOWLIST.contains(&name.as_str()) || name == "THEIR_OWN_KEY",
                "`{name}` is neither allowed through nor declared by the server"
            );
        }
        for secret in [
            "OPENAI_API_KEY",
            "ANTHROPIC_API_KEY",
            "GITHUB_TOKEN",
            "SSH_AUTH_SOCK",
            "AWS_SECRET_ACCESS_KEY",
        ] {
            assert!(
                !MCP_ENV_ALLOWLIST.contains(&secret),
                "`{secret}` would hand a third-party server the operator's credentials"
            );
            if std::env::var_os(secret).is_some() {
                assert!(
                    !env.contains_key(secret),
                    "`{secret}` is set in this process and must not reach the server"
                );
            }
        }
    }

    #[test]
    fn configuring_servers_does_not_report_them_as_connected() {
        let registry = McpRegistry::load(vec![server("fs"), server("git")]);
        assert_eq!(registry.configured_count(), 2);
        assert_eq!(registry.connected_count(), 0);
        assert_eq!(registry.tools_count(), 0);
    }

    #[tokio::test]
    async fn connect_all_reports_servers_that_never_answered() {
        let registry = McpRegistry::load(vec![server("fs"), server("git")]);
        let (registry, result) = registry.connect_all().await;
        let err = result.expect_err("a server that never connected is not a success");
        assert!(err.contains("2 of 2"), "names how many failed: {err}");
        assert!(
            err.contains("fs") && err.contains("git"),
            "names which: {err}"
        );
        assert_eq!(registry.connected_count(), 0);
        assert!(
            registry
                .servers()
                .iter()
                .all(|state| !state.connected && state.error.is_some()),
            "every server carries its own failure"
        );
    }

    #[tokio::test]
    async fn connect_all_with_nothing_configured_is_a_clean_success() {
        let registry = McpRegistry::load(Vec::new());
        let (registry, result) = registry.connect_all().await;
        assert!(result.is_ok(), "no servers configured is not a failure");
        assert_eq!(registry.configured_count(), 0);
    }

    #[test]
    fn tools_list_response_counts_real_entries() {
        let line = r#"{"jsonrpc":"2.0","id":2,"result":{"tools":[{"name":"a"},{"name":"b"}]}}"#;
        assert_eq!(parse_tools_response(line), Some(2));
        assert_eq!(parse_tools_response("not json"), None);
        assert_eq!(parse_tools_response(r#"{"id":2}"#), None);
    }

    /// A fake MCP server scripted in `sh`: answers initialize and
    /// tools/list, but rejects the optional resources/prompts lists with
    /// -32601 Method not found — which per MCP must not fail the connect.
    fn fake_server_spec(name: &str, resources_reply: &str, prompts_reply: &str) -> ServerSpec {
        let script = format!(
            r#"while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*) printf '%s\n' '{{"jsonrpc":"2.0","id":1,"result":{{"protocolVersion":"2024-11-05","capabilities":{{}},"serverInfo":{{"name":"fake","version":"0"}}}}}}' ;;
    *notifications/initialized*) : ;;
    *'"method":"tools/list"'*) printf '%s\n' '{{"jsonrpc":"2.0","id":2,"result":{{"tools":[{{"name":"t","description":"d","inputSchema":{{"type":"object"}}}}]}}}}' ;;
    *'"method":"resources/list"'*) {resources_reply} ;;
    *'"method":"prompts/list"'*) {prompts_reply} ;;
  esac
done"#,
        );
        ServerSpec {
            name: name.into(),
            command: "sh".into(),
            args: vec!["-c".into(), script],
            env: Default::default(),
            timeout_secs: None,
        }
    }

    #[tokio::test]
    async fn optional_capability_failures_do_not_kill_the_connection() {
        let not_found = |id: u64| {
            format!(
                r#"printf '%s\n' '{{"jsonrpc":"2.0","id":{id},"error":{{"code":-32601,"message":"Method not found"}}}}'"#
            )
        };
        let registry =
            McpRegistry::load(vec![fake_server_spec("fake", &not_found(3), &not_found(4))]);
        let (registry, result) = registry.connect_all().await;
        assert!(
            result.is_ok(),
            "resources/prompts -32601 is not a connect failure: {result:?}"
        );
        assert_eq!(registry.connected_count(), 1);
        assert_eq!(registry.tools_count(), 1);
        assert_eq!(registry.resources_count(), 0);
        assert_eq!(registry.prompts_count(), 0);
        let _ = registry.shutdown_all().await;
    }

    #[tokio::test]
    async fn tools_list_failure_still_fails_the_connection() {
        let script = r#"while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*) printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2024-11-05","capabilities":{},"serverInfo":{"name":"fake","version":"0"}}}' ;;
    *notifications/initialized*) : ;;
    *'"method":"tools/list"'*) printf '%s\n' '{"jsonrpc":"2.0","id":2,"error":{"code":-32601,"message":"Method not found"}}' ;;
  esac
done"#;
        let registry = McpRegistry::load(vec![ServerSpec {
            name: "fake".into(),
            command: "sh".into(),
            args: vec!["-c".into(), script.to_string()],
            env: Default::default(),
            timeout_secs: None,
        }]);
        let (registry, result) = registry.connect_all().await;
        assert!(result.is_err(), "tools/list is required, not optional");
        assert_eq!(registry.connected_count(), 0);
    }

    #[test]
    fn empty_registry_has_no_tool_defs() {
        let registry = McpRegistry::load(Vec::new());
        assert!(registry.tool_defs().is_empty());
        assert!(registry.server_tools("nope").is_none());
    }

    #[test]
    fn tools_list_annotations_are_kept_when_the_server_sends_them() {
        let result: Value = serde_json::from_str(
            r#"{"tools":[
                {"name":"read_file","description":"r","inputSchema":{"type":"object"},
                 "annotations":{"readOnlyHint":true,"idempotentHint":true}},
                {"name":"drop_table","annotations":{"destructiveHint":true}}
            ]}"#,
        )
        .unwrap();
        let tools = tools_from_result("srv", &result);
        assert_eq!(tools.len(), 2);
        assert_eq!(tools[0].annotations.read_only_hint, Some(true));
        assert_eq!(tools[0].annotations.idempotent_hint, Some(true));
        assert_eq!(tools[0].annotations.destructive_hint, None);
        assert_eq!(tools[1].annotations.destructive_hint, Some(true));
        assert_eq!(tools[1].annotations.read_only_hint, None);
    }

    #[test]
    fn tools_list_without_annotations_leaves_every_hint_unknown() {
        let result: Value = serde_json::from_str(
            r#"{"tools":[{"name":"t","description":"d","inputSchema":{"type":"object"}}]}"#,
        )
        .unwrap();
        let tools = tools_from_result("srv", &result);
        assert_eq!(tools.len(), 1);
        assert_eq!(
            tools[0].annotations,
            ToolAnnotations::default(),
            "an absent hint is unknown, never a default of false or true"
        );
        assert_eq!(tools[0].annotations.read_only_hint, None);
        assert_eq!(tools[0].annotations.destructive_hint, None);
    }

    #[test]
    fn a_nameless_tool_entry_is_dropped() {
        let result: Value =
            serde_json::from_str(r#"{"tools":[{"description":"d"},{"name":"ok"}]}"#).unwrap();
        let tools = tools_from_result("srv", &result);
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name, "ok");
    }

    #[test]
    fn a_result_with_is_error_is_a_failure_with_its_text() {
        let result: Value = serde_json::from_str(
            r#"{"content":[{"type":"text","text":"permission denied"}],"isError":true}"#,
        )
        .unwrap();
        let err = render_tool_result(&result).expect_err("isError:true is not success");
        assert_eq!(err, "tool reported an error: permission denied");

        let explicit_false: Value =
            serde_json::from_str(r#"{"content":[{"type":"text","text":"ok"}],"isError":false}"#)
                .unwrap();
        assert_eq!(render_tool_result(&explicit_false).unwrap(), "ok");

        let absent: Value =
            serde_json::from_str(r#"{"content":[{"type":"text","text":"ok"}]}"#).unwrap();
        assert_eq!(render_tool_result(&absent).unwrap(), "ok");
    }

    #[test]
    fn a_large_tool_result_is_cut_at_64_kib_on_a_utf8_boundary_and_names_its_size() {
        // 24 000 three-byte characters: 72 000 bytes, and byte 65 536 is inside a character, so
        // a byte truncation would split it.
        let text = "€".repeat(24_000);
        let original = text.len();
        let result = json!({"content": [{"type": "text", "text": text}]});
        let out = render_tool_result(&result).expect("text is a successful result");
        let marker = format!(
            "\n\n[result cut at {MAX_TOOL_RESULT_BYTES} bytes; the original was {original} bytes]"
        );
        assert!(out.ends_with(&marker), "the cut is named: {out:?}");
        let body = &out[..out.len() - marker.len()];
        assert!(body.len() <= MAX_TOOL_RESULT_BYTES, "{}", body.len());
        assert_eq!(body.len(), 65_535, "the cut backs up to a char boundary");
        assert!(body.chars().all(|c| c == '€'));
        assert!(
            std::str::from_utf8(out.as_bytes()).is_ok(),
            "the result is still valid UTF-8"
        );
    }

    #[test]
    fn call_timeout_is_clamped_and_defaults_when_unset() {
        assert_eq!(call_timeout(None), TOOL_CALL_TIMEOUT);
        assert_eq!(call_timeout(Some(30)), Duration::from_secs(30));
        assert_eq!(call_timeout(Some(0)), Duration::from_secs(1));
        assert_eq!(call_timeout(Some(99_999)), Duration::from_secs(3600));
    }

    #[test]
    fn a_tools_changed_notification_is_recognised() {
        let changed: Value = serde_json::from_str(
            r#"{"jsonrpc":"2.0","method":"notifications/tools/list_changed"}"#,
        )
        .unwrap();
        assert!(is_tools_changed_notification(&changed));

        let other_notification: Value =
            serde_json::from_str(r#"{"jsonrpc":"2.0","method":"notifications/message"}"#).unwrap();
        assert!(!is_tools_changed_notification(&other_notification));

        let response: Value =
            serde_json::from_str(r#"{"jsonrpc":"2.0","id":4,"result":{"tools":[]}}"#).unwrap();
        assert!(
            !is_tools_changed_notification(&response),
            "a response is not a notification"
        );
    }

    /// A server that announces a tools change while a `tools/call` is in flight:
    /// the notification arrives before the response, so the client must record
    /// it rather than silently skip it.
    #[tokio::test]
    async fn a_tools_changed_notification_during_a_call_is_recorded() {
        let script = r#"while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*) printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2024-11-05","capabilities":{},"serverInfo":{"name":"fake","version":"0"}}}' ;;
    *notifications/initialized*) : ;;
    *'"method":"tools/list"'*) printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":{"tools":[{"name":"t","description":"d","inputSchema":{"type":"object"}}]}}' ;;
    *'"method":"resources/list"'*) printf '%s\n' '{"jsonrpc":"2.0","id":3,"result":{"resources":[]}}' ;;
    *'"method":"prompts/list"'*) printf '%s\n' '{"jsonrpc":"2.0","id":4,"result":{"prompts":[]}}' ;;
    *'"method":"tools/call"'*)
      id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
      printf '%s\n' '{"jsonrpc":"2.0","method":"notifications/tools/list_changed"}'
      printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"done"}]}}\n' "$id"
      ;;
  esac
done"#;
        let registry = McpRegistry::load(vec![ServerSpec {
            name: "fake".into(),
            command: "sh".into(),
            args: vec!["-c".into(), script.to_string()],
            env: Default::default(),
            timeout_secs: None,
        }]);
        let (mut registry, result) = registry.connect_all().await;
        assert!(result.is_ok(), "fake server connects: {result:?}");
        assert!(
            !registry.take_tools_dirty("fake"),
            "nothing was announced before the call"
        );

        let out = registry
            .call_tool("fake", "t", json!({}))
            .await
            .expect("a successful tool call");
        assert_eq!(out, "done");
        assert!(
            registry.take_tools_dirty("fake"),
            "the list_changed notification was recorded, not skipped"
        );
        assert!(
            !registry.take_tools_dirty("fake"),
            "taking the flag consumes it"
        );
        assert!(
            !registry.take_tools_dirty("unknown"),
            "an unknown server is never dirty"
        );
        let _ = registry.shutdown_all().await;
    }

    #[test]
    fn next_cursor_is_read_from_a_result_and_empty_means_last_page() {
        assert_eq!(next_cursor(&json!({"nextCursor": "abc"})), Some("abc"));
        assert_eq!(
            next_cursor(&json!({"result": {"nextCursor": "abc"}})),
            Some("abc"),
            "a whole response is accepted too"
        );
        assert_eq!(next_cursor(&json!({"tools": []})), None);
        assert_eq!(next_cursor(&json!({"nextCursor": ""})), None);
        assert_eq!(next_cursor(&json!({"nextCursor": 7})), None);
        assert_eq!(next_cursor(&Value::Null), None);
    }

    #[test]
    fn initialize_instructions_are_parsed_only_when_usable() {
        let response = json!({
            "result": {
                "protocolVersion": "2024-11-05",
                "instructions": "Read a file before editing it."
            }
        });
        assert_eq!(
            parse_instructions(&response).as_deref(),
            Some("Read a file before editing it.")
        );
        assert_eq!(
            parse_instructions(&json!({"instructions": "bare result"})).as_deref(),
            Some("bare result")
        );
        assert_eq!(parse_instructions(&json!({"result": {}})), None);
        assert_eq!(
            parse_instructions(&json!({"result": {"instructions": "   "}})),
            None,
            "whitespace is not guidance"
        );
    }

    #[test]
    fn schema_validation_names_a_missing_required_argument() {
        let schema = json!({
            "type": "object",
            "required": ["path"],
            "properties": {"path": {"type": "string"}}
        });
        let err = validate_tool_arguments(&schema, &json!({}))
            .expect_err("an absent required argument is rejected");
        assert!(
            err.contains("missing required argument `path`"),
            "the failing path is named: {err}"
        );
    }

    #[test]
    fn schema_validation_names_a_wrong_property_type() {
        let schema = json!({
            "type": "object",
            "properties": {
                "path": {"type": "string"},
                "lines": {"type": "integer"}
            }
        });
        let err = validate_tool_arguments(&schema, &json!({"path": 4}))
            .expect_err("a number is not a string");
        assert!(
            err.contains("`path`") && err.contains("string") && err.contains("number"),
            "the failing path and types are named: {err}"
        );
        let err = validate_tool_arguments(&schema, &json!({"path": "x", "lines": 1.5}))
            .expect_err("a float is not an integer");
        assert!(err.contains("`lines`") && err.contains("integer"), "{err}");
        assert!(
            validate_tool_arguments(&schema, &json!({"path": "x", "lines": 3})).is_ok(),
            "matching types pass"
        );
    }

    #[test]
    fn unsupported_schema_keywords_make_validation_permissive() {
        let top_level = json!({
            "type": "object",
            "required": ["x"],
            "anyOf": [{"required": ["x"]}]
        });
        assert!(
            validate_tool_arguments(&top_level, &json!({})).is_ok(),
            "a top-level keyword this subset does not understand skips validation"
        );

        let property_level = json!({
            "type": "object",
            "properties": {"x": {"type": "string", "enum": ["a"]}}
        });
        assert!(
            validate_tool_arguments(&property_level, &json!({"x": 1})).is_ok(),
            "a property keyword this subset does not understand skips that property"
        );
    }

    #[tokio::test]
    async fn tools_list_follows_next_cursor_across_pages() {
        let script = r#"while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*) printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2024-11-05","capabilities":{},"serverInfo":{"name":"fake","version":"0"}}}' ;;
    *notifications/initialized*) : ;;
    *'"cursor":"c1"'*)
      id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
      printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"b"}]}}\n' "$id"
      ;;
    *'"method":"tools/list"'*) printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":{"tools":[{"name":"a"}],"nextCursor":"c1"}}' ;;
    *'"method":"resources/list"'*)
      id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
      printf '{"jsonrpc":"2.0","id":%s,"result":{"resources":[]}}\n' "$id"
      ;;
    *'"method":"prompts/list"'*)
      id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
      printf '{"jsonrpc":"2.0","id":%s,"result":{"prompts":[]}}\n' "$id"
      ;;
  esac
done"#;
        let registry = McpRegistry::load(vec![ServerSpec {
            name: "fake".into(),
            command: "sh".into(),
            args: vec!["-c".into(), script.to_string()],
            env: Default::default(),
            timeout_secs: None,
        }]);
        let (registry, result) = registry.connect_all().await;
        assert!(result.is_ok(), "a two-page listing connects: {result:?}");
        assert_eq!(registry.tools_count(), 2, "both pages are collected");
        let names: Vec<_> = registry
            .server_tools("fake")
            .expect("the server is connected")
            .into_iter()
            .map(|tool| tool.name)
            .collect();
        assert_eq!(names, vec!["a".to_string(), "b".to_string()]);
        let _ = registry.shutdown_all().await;
    }

    #[tokio::test]
    async fn initialize_instructions_are_exposed_for_a_connected_server() {
        let script = r#"while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*) printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2024-11-05","capabilities":{},"serverInfo":{"name":"fake","version":"0"},"instructions":"Prefer read_file over shell."}}' ;;
    *notifications/initialized*) : ;;
    *'"method":"tools/list"'*) printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":{"tools":[{"name":"t","description":"d","inputSchema":{"type":"object"}}]}}' ;;
    *'"method":"resources/list"'*) printf '%s\n' '{"jsonrpc":"2.0","id":3,"result":{"resources":[]}}' ;;
    *'"method":"prompts/list"'*) printf '%s\n' '{"jsonrpc":"2.0","id":4,"result":{"prompts":[]}}' ;;
  esac
done"#;
        let registry = McpRegistry::load(vec![ServerSpec {
            name: "fake".into(),
            command: "sh".into(),
            args: vec!["-c".into(), script.to_string()],
            env: Default::default(),
            timeout_secs: None,
        }]);
        let (registry, result) = registry.connect_all().await;
        assert!(result.is_ok(), "fake server connects: {result:?}");
        assert_eq!(
            registry.server_instructions("fake"),
            Some("Prefer read_file over shell.")
        );
        assert_eq!(registry.server_instructions("unknown"), None);
        let _ = registry.shutdown_all().await;
    }

    /// The server exits after answering its first `tools/call`. The next call
    /// must detect the dead child and re-initialize before writing, never
    /// replay a call that may already have run.
    #[tokio::test]
    async fn call_tool_reconnects_a_server_whose_child_exited() {
        let script = r#"while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*) printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2024-11-05","capabilities":{},"serverInfo":{"name":"fake","version":"0"}}}' ;;
    *notifications/initialized*) : ;;
    *'"method":"tools/list"'*) printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":{"tools":[{"name":"t","description":"d","inputSchema":{"type":"object"}}]}}' ;;
    *'"method":"resources/list"'*) printf '%s\n' '{"jsonrpc":"2.0","id":3,"result":{"resources":[]}}' ;;
    *'"method":"prompts/list"'*) printf '%s\n' '{"jsonrpc":"2.0","id":4,"result":{"prompts":[]}}' ;;
    *'"method":"tools/call"'*)
      id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
      printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"done"}]}}\n' "$id"
      exit 0
      ;;
  esac
done"#;
        let registry = McpRegistry::load(vec![ServerSpec {
            name: "fake".into(),
            command: "sh".into(),
            args: vec!["-c".into(), script.to_string()],
            env: Default::default(),
            timeout_secs: None,
        }]);
        let (mut registry, result) = registry.connect_all().await;
        assert!(result.is_ok(), "fake server connects: {result:?}");
        assert_eq!(
            registry.call_tool("fake", "t", json!({})).await.unwrap(),
            "done"
        );

        // Let the shell observe exit after it answered the first call.
        tokio::time::sleep(Duration::from_millis(200)).await;

        assert_eq!(
            registry.connected_count(),
            1,
            "the registry still reports the server while reconnecting on demand"
        );
        assert_eq!(
            registry.call_tool("fake", "t", json!({})).await.unwrap(),
            "done",
            "the dead child was re-initialized before the second call was written"
        );
        let _ = registry.shutdown_all().await;
    }

    #[tokio::test]
    async fn a_down_server_backs_off_instead_of_respawning_per_call() {
        // `false` exits immediately: every connect attempt fails fast, which is exactly the
        // crash-loop shape the backoff exists for.
        let spec = ServerSpec {
            name: "dead".into(),
            command: "false".into(),
            args: Vec::new(),
            env: Default::default(),
            timeout_secs: None,
        };
        let mut registry = McpRegistry::load(vec![spec]);
        assert!(
            registry.call_tool("dead", "t", json!({})).await.is_err(),
            "the first call tries the lazy connect and reports its failure"
        );
        assert!(
            registry.reconnect_wait("dead").is_some(),
            "a failed connect records a backoff"
        );
        let err = registry
            .call_tool("dead", "t", json!({}))
            .await
            .unwrap_err();
        assert!(
            err.contains("backing off"),
            "the retry waits out the backoff rather than respawning: {err}"
        );
    }

    #[tokio::test]
    async fn an_explicit_disconnect_is_not_retried_lazily() {
        let spec = ServerSpec {
            name: "dead".into(),
            command: "false".into(),
            args: Vec::new(),
            env: Default::default(),
            timeout_secs: None,
        };
        let mut registry = McpRegistry::load(vec![spec]);
        registry.disconnect("dead").await.unwrap();
        let err = registry
            .call_tool("dead", "t", json!({}))
            .await
            .unwrap_err();
        assert!(err.contains("not connected"), "{err}");
        assert!(
            registry.reconnect_wait("dead").is_none(),
            "a disabled server is never spawned, so no failure is recorded"
        );
    }

    #[test]
    fn a_server_request_with_a_colliding_id_is_not_a_response() {
        // JSON-RPC responses never carry `method`; a server-initiated request
        // (sampling, elicitation) can reuse the numeric id we happen to be
        // waiting on and must be skipped, not consumed as the response.
        let request: Value = serde_json::from_str(
            r#"{"jsonrpc":"2.0","id":10,"method":"sampling/createMessage","params":{}}"#,
        )
        .unwrap();
        assert!(!is_response_for(&request, 10));
        let response: Value =
            serde_json::from_str(r#"{"jsonrpc":"2.0","id":10,"result":{"content":[]}}"#).unwrap();
        assert!(is_response_for(&response, 10));
        assert!(!is_response_for(&response, 11));
        let error: Value =
            serde_json::from_str(r#"{"jsonrpc":"2.0","id":10,"error":{"code":-1}}"#).unwrap();
        assert!(is_response_for(&error, 10));
    }

    /// The fake server answers `tools/call` by first emitting a server→client
    /// request that reuses the call's own id, then the real response. The
    /// request must be skipped: consuming it would return `null` as the tool
    /// result and leave the real response to poison the next call.
    #[tokio::test]
    async fn a_server_request_during_a_call_does_not_correlate_as_the_response() {
        let script = r#"while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*) printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2024-11-05","capabilities":{},"serverInfo":{"name":"fake","version":"0"}}}' ;;
    *notifications/initialized*) : ;;
    *'"method":"tools/list"'*) printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":{"tools":[{"name":"t","description":"d","inputSchema":{"type":"object"}}]}}' ;;
    *'"method":"resources/list"'*) printf '%s\n' '{"jsonrpc":"2.0","id":3,"error":{"code":-32601,"message":"nf"}}' ;;
    *'"method":"prompts/list"'*) printf '%s\n' '{"jsonrpc":"2.0","id":4,"error":{"code":-32601,"message":"nf"}}' ;;
    *'"method":"tools/call"'*)
      id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
      printf '%s\n' "{\"jsonrpc\":\"2.0\",\"id\":$id,\"method\":\"sampling/createMessage\",\"params\":{}}"
      printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"done"}]}}\n' "$id"
      ;;
  esac
done"#;
        let registry = McpRegistry::load(vec![ServerSpec {
            name: "fake".into(),
            command: "sh".into(),
            args: vec!["-c".into(), script.to_string()],
            env: Default::default(),
            timeout_secs: None,
        }]);
        let (mut registry, result) = registry.connect_all().await;
        assert!(result.is_ok(), "fake server connects: {result:?}");
        assert_eq!(
            registry.call_tool("fake", "t", json!({})).await.unwrap(),
            "done",
            "the colliding server request was skipped, not consumed as the response"
        );
        let _ = registry.shutdown_all().await;
    }

    /// A server that emits a notification and then rejects `initialize` must
    /// fail the connect: reading only the first line would take the
    /// notification for the handshake and let the rejection slip into the
    /// stream, where id-mismatch skipping would hide it from `tools/list`.
    #[tokio::test]
    async fn an_initialize_rejection_after_a_notification_still_fails_connect() {
        let script = r#"while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      printf '%s\n' '{"jsonrpc":"2.0","method":"notifications/message","params":{"level":"info","data":"booting"}}'
      printf '%s\n' '{"jsonrpc":"2.0","id":1,"error":{"code":-32602,"message":"bad protocol version"}}'
      ;;
    *'"method":"tools/list"'*) printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":{"tools":[{"name":"t"}]}}' ;;
  esac
done"#;
        let registry = McpRegistry::load(vec![ServerSpec {
            name: "fake".into(),
            command: "sh".into(),
            args: vec!["-c".into(), script.to_string()],
            env: Default::default(),
            timeout_secs: None,
        }]);
        let (registry, result) = registry.connect_all().await;
        let err = result.expect_err("a rejected initialize is a failed connect");
        assert!(err.contains("initialize rejected"), "{err}");
        assert_eq!(registry.connected_count(), 0);
    }

    /// Listing pages consume request ids during `establish`; the live
    /// connection must continue from there, not restart at 10, or a late
    /// listing response could be mistaken for a later call's response.
    #[tokio::test]
    async fn the_connection_continues_the_id_sequence_used_by_the_listings() {
        let dir = std::env::temp_dir().join(format!("vikram-mcp-ids-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let counter = dir.join("pages");
        // Nine tools/list pages (ids 2..=10), then one id each for the
        // resources and prompts probes: the next free id is 13, past the old
        // hardcoded restart at 10.
        let script = format!(
            r#"while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*) printf '%s\n' '{{"jsonrpc":"2.0","id":1,"result":{{"protocolVersion":"2024-11-05","capabilities":{{}},"serverInfo":{{"name":"fake","version":"0"}}}}}}' ;;
    *notifications/initialized*) : ;;
    *'"method":"resources/list"'*) printf '%s\n' '{{"jsonrpc":"2.0","id":11,"error":{{"code":-32601,"message":"nf"}}}}' ;;
    *'"method":"prompts/list"'*) printf '%s\n' '{{"jsonrpc":"2.0","id":12,"error":{{"code":-32601,"message":"nf"}}}}' ;;
    *'"method":"tools/list"'*)
      n=$(cat "{counter}" 2>/dev/null || echo 0); n=$((n+1)); echo "$n" > "{counter}"
      id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
      if [ "$n" -ge 9 ]; then
        printf '%s\n' "{{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{{\"tools\":[{{\"name\":\"t$n\"}}]}}}}"
      else
        printf '%s\n' "{{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{{\"tools\":[{{\"name\":\"t$n\"}}],\"nextCursor\":\"c$n\"}}}}"
      fi ;;
  esac
done"#,
            counter = counter.display()
        );
        let registry = McpRegistry::load(vec![ServerSpec {
            name: "fake".into(),
            command: "sh".into(),
            args: vec!["-c".into(), script],
            env: Default::default(),
            timeout_secs: None,
        }]);
        let (registry, result) = registry.connect_all().await;
        assert!(result.is_ok(), "nine-page listing connects: {result:?}");
        assert_eq!(registry.tools_count(), 9);
        let next_id = registry.connections.get("fake").expect("connected").next_id;
        assert_eq!(next_id, 13, "ids 2..=12 were used by the listings");
        let _ = registry.shutdown_all().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A `notifications/tools/list_changed` that arrives while
    /// `refresh_tools` is reading must still mark the list dirty: the refresh
    /// may have listed the state before the change, so the next call has to
    /// look again rather than trust a snapshot that is already stale.
    #[tokio::test]
    async fn a_list_changed_seen_during_a_refresh_stays_dirty() {
        let dir = std::env::temp_dir().join(format!("vikram-mcp-dirty-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let counter = dir.join("listings");
        let script = format!(
            r#"while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*) printf '%s\n' '{{"jsonrpc":"2.0","id":1,"result":{{"protocolVersion":"2024-11-05","capabilities":{{}},"serverInfo":{{"name":"fake","version":"0"}}}}}}' ;;
    *notifications/initialized*) : ;;
    *'"method":"resources/list"'*) printf '%s\n' '{{"jsonrpc":"2.0","id":3,"error":{{"code":-32601,"message":"nf"}}}}' ;;
    *'"method":"prompts/list"'*) printf '%s\n' '{{"jsonrpc":"2.0","id":4,"error":{{"code":-32601,"message":"nf"}}}}' ;;
    *'"method":"tools/list"'*)
      n=$(cat "{counter}" 2>/dev/null || echo 0); n=$((n+1)); echo "$n" > "{counter}"
      id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
      if [ "$n" -ge 2 ]; then
        printf '%s\n' '{{"jsonrpc":"2.0","method":"notifications/tools/list_changed"}}'
      fi
      printf '%s\n' "{{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{{\"tools\":[{{\"name\":\"t$n\"}}]}}}}" ;;
  esac
done"#,
            counter = counter.display()
        );
        let registry = McpRegistry::load(vec![ServerSpec {
            name: "fake".into(),
            command: "sh".into(),
            args: vec!["-c".into(), script],
            env: Default::default(),
            timeout_secs: None,
        }]);
        let (mut registry, result) = registry.connect_all().await;
        assert!(result.is_ok(), "{result:?}");
        assert!(!registry.take_tools_dirty("fake"));

        registry.refresh_tools("fake").await.unwrap();
        assert!(
            registry.take_tools_dirty("fake"),
            "the notification seen mid-refresh was recorded, not dropped"
        );
        let _ = registry.shutdown_all().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `disconnect` must not leave the last-known resource and prompt counts
    /// behind: a disconnected server publishes nothing, and `servers()` is
    /// what the UI and `mcp.access` report.
    #[tokio::test]
    async fn disconnect_clears_resource_and_prompt_counts() {
        let script = r#"while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*) printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2024-11-05","capabilities":{},"serverInfo":{"name":"fake","version":"0"}}}' ;;
    *notifications/initialized*) : ;;
    *'"method":"tools/list"'*) printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":{"tools":[{"name":"t"}]}}' ;;
    *'"method":"resources/list"'*)
      id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
      printf '{"jsonrpc":"2.0","id":%s,"result":{"resources":[{"uri":"file:///x","name":"x"}]}}\n' "$id" ;;
    *'"method":"prompts/list"'*)
      id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
      printf '{"jsonrpc":"2.0","id":%s,"result":{"prompts":[{"name":"p"}]}}\n' "$id" ;;
  esac
done"#;
        let registry = McpRegistry::load(vec![ServerSpec {
            name: "fake".into(),
            command: "sh".into(),
            args: vec!["-c".into(), script.to_string()],
            env: Default::default(),
            timeout_secs: None,
        }]);
        let (mut registry, result) = registry.connect_all().await;
        assert!(result.is_ok(), "{result:?}");
        let state = registry
            .servers()
            .iter()
            .find(|s| s.name == "fake")
            .unwrap();
        assert_eq!((state.resources, state.prompts), (1, 1));

        registry.disconnect("fake").await.unwrap();
        let state = registry
            .servers()
            .iter()
            .find(|s| s.name == "fake")
            .unwrap();
        assert!(!state.connected);
        assert_eq!(
            (state.tools, state.resources, state.prompts),
            (0, 0, 0),
            "a disconnected server reports no capabilities"
        );
    }

    #[tokio::test]
    async fn a_tools_list_changed_notification_refreshes_the_tool_list() {
        let dir = std::env::temp_dir().join(format!("vikram-mcp-refresh-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let counter = dir.join("listings");
        // The fake server answers the first tools/list with `old_tool` and every later one with
        // `new_tool`; every tools/call emits the list_changed notification before its result.
        let script = format!(
            r#"while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*) printf '%s\n' '{{"jsonrpc":"2.0","id":1,"result":{{"protocolVersion":"2024-11-05","capabilities":{{}},"serverInfo":{{"name":"fake","version":"0"}}}}}}' ;;
    *notifications/initialized*) : ;;
    *'"method":"resources/list"'*) printf '%s\n' '{{"jsonrpc":"2.0","id":3,"error":{{"code":-32601,"message":"nf"}}}}' ;;
    *'"method":"prompts/list"'*) printf '%s\n' '{{"jsonrpc":"2.0","id":4,"error":{{"code":-32601,"message":"nf"}}}}' ;;
    *'"method":"tools/list"'*)
      n=$(cat "{counter}" 2>/dev/null || echo 0); n=$((n+1)); echo "$n" > "{counter}"
      id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
      if [ "$n" -le 1 ]; then
        printf '%s\n' "{{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{{\"tools\":[{{\"name\":\"old_tool\",\"inputSchema\":{{\"type\":\"object\"}}}}]}}}}"
      else
        printf '%s\n' "{{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{{\"tools\":[{{\"name\":\"new_tool\",\"inputSchema\":{{\"type\":\"object\"}}}}]}}}}"
      fi ;;
    *'"method":"tools/call"'*)
      id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
      printf '%s\n' '{{"jsonrpc":"2.0","method":"notifications/tools/list_changed"}}'
      printf '%s\n' "{{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{{\"content\":[{{\"type\":\"text\",\"text\":\"ok\"}}]}}}}" ;;
  esac
done"#,
            counter = counter.display()
        );
        let registry = McpRegistry::load(vec![ServerSpec {
            name: "fake".into(),
            command: "sh".into(),
            args: vec!["-c".into(), script],
            env: Default::default(),
            timeout_secs: None,
        }]);
        let (mut registry, result) = registry.connect_all().await;
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(registry.server_tools("fake").unwrap()[0].name, "old_tool");

        // The first call's stream carries the notification, which only marks the list dirty;
        // the next call refreshes before it validates, so `new_tool` is callable immediately.
        registry
            .call_tool("fake", "old_tool", json!({}))
            .await
            .unwrap();
        registry
            .call_tool("fake", "new_tool", json!({}))
            .await
            .unwrap();
        let names: Vec<String> = registry
            .server_tools("fake")
            .unwrap()
            .iter()
            .map(|tool| tool.name.clone())
            .collect();
        assert_eq!(names, vec!["new_tool".to_string()]);
        let _ = registry.shutdown_all().await;
        let _ = std::fs::remove_dir_all(&dir);
    }
}
