//! The one MCP client: server discovery, persistent connections and tool invocation.
//!
//! Connected means a server answered `initialize`. Nothing here reports a server as connected
//! because it is configured, and one failing server never stops the others. The runtime owns
//! configuration; this crate owns the wire.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerSpec {
    pub name: String,
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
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
    let Some(entries) = result.get("tools").and_then(Value::as_array) else {
        return Vec::new();
    };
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

#[derive(Default)]
pub struct McpRegistry {
    configured: Vec<ServerSpec>,
    states: Vec<ServerState>,
    connections: HashMap<String, Connection>,
}

struct Connection {
    child: Child,
    stdin: ChildStdin,
    lines: tokio::io::Lines<BufReader<ChildStdout>>,
    tools: Vec<ToolInfo>,
    resources: Vec<ResourceInfo>,
    prompts: Vec<PromptInfo>,
    next_id: u64,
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
            })
            .collect();
        Self {
            configured: servers,
            states,
            connections: HashMap::new(),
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

    pub fn tool_defs(&self) -> Vec<ToolInfo> {
        self.connections
            .values()
            .flat_map(|c| c.tools.iter().cloned())
            .collect()
    }

    pub fn server_tools(&self, name: &str) -> Option<Vec<ToolInfo>> {
        self.connections.get(name).map(|c| c.tools.clone())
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
            let line = read_line(&mut conn.lines, "resources/read").await?;
            let value: Value = match serde_json::from_str(&line) {
                Ok(v) => v,
                Err(_) => continue,
            };
            if value.get("id").and_then(Value::as_u64) != Some(id) {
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
            let line = read_line(&mut conn.lines, "prompts/get").await?;
            let value: Value = match serde_json::from_str(&line) {
                Ok(v) => v,
                Err(_) => continue,
            };
            if value.get("id").and_then(Value::as_u64) != Some(id) {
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
        }
    }

    pub async fn connect_all(mut self) -> (Self, std::result::Result<(), String>) {
        let servers = self.configured.clone();
        let mut states = Vec::with_capacity(servers.len());
        let mut failures: Vec<String> = Vec::new();
        for server in &servers {
            match establish(server).await {
                Ok((child, stdin, lines, tools, resources, prompts)) => {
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
                            next_id: 10,
                        },
                    );
                    states.push(ServerState {
                        name: server.name.clone(),
                        command: server.command.clone(),
                        connected: true,
                        tools: count,
                        resources: rcount,
                        prompts: pcount,
                        error: None,
                    });
                }
                Err(err) => {
                    failures.push(format!("{}: {err}", server.name));
                    states.push(ServerState {
                        name: server.name.clone(),
                        command: server.command.clone(),
                        connected: false,
                        tools: 0,
                        resources: 0,
                        prompts: 0,
                        error: Some(err),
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

    pub async fn connect(&mut self, server: &ServerSpec) -> std::result::Result<usize, String> {
        if self.connections.contains_key(&server.name) {
            let _ = self.disconnect(&server.name).await;
        }
        match establish(server).await {
            Ok((child, stdin, lines, tools, resources, prompts)) => {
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
                        next_id: 10,
                    },
                );
                if let Some(state) = self.states.iter_mut().find(|s| s.name == server.name) {
                    state.command = server.command.clone();
                    state.connected = true;
                    state.tools = count;
                    state.resources = rcount;
                    state.prompts = pcount;
                    state.error = None;
                } else {
                    self.states.push(ServerState {
                        name: server.name.clone(),
                        command: server.command.clone(),
                        connected: true,
                        tools: count,
                        resources: rcount,
                        prompts: pcount,
                        error: None,
                    });
                }
                if !self.configured.iter().any(|s| s.name == server.name) {
                    self.configured.push(server.clone());
                }
                Ok(count)
            }
            Err(err) => {
                if let Some(state) = self.states.iter_mut().find(|s| s.name == server.name) {
                    state.connected = false;
                    state.tools = 0;
                    state.error = Some(err.clone());
                } else {
                    self.states.push(ServerState {
                        name: server.name.clone(),
                        command: server.command.clone(),
                        connected: false,
                        tools: 0,
                        resources: 0,
                        prompts: 0,
                        error: Some(err.clone()),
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
            state.error = None;
        }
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

    pub async fn call_tool(
        &mut self,
        server_name: &str,
        tool_name: &str,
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
            "method": "tools/call",
            "params": {
                "name": tool_name,
                "arguments": arguments,
            }
        });
        write_line(&mut conn.stdin, &request).await?;

        for _ in 0..50 {
            let line = read_line(&mut conn.lines, "tools/call").await?;
            let value: Value = match serde_json::from_str(&line) {
                Ok(v) => v,
                Err(_) => continue,
            };
            if value.get("id").and_then(Value::as_u64) != Some(id) {
                continue;
            }
            if let Some(err) = value.get("error") {
                return Err(format!("tool call error: {err}"));
            }
            let result = value.get("result").cloned().unwrap_or(Value::Null);
            if let Some(content) = result.get("content").and_then(Value::as_array) {
                let mut out = String::new();
                for c in content {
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

    write_line(&mut stdin, &initialize).await?;
    let init_line = read_line(&mut lines, "initialize").await?;
    let init_value: Value = serde_json::from_str(&init_line)
        .map_err(|err| format!("initialize response was not JSON: {err}"))?;
    if init_value.get("error").is_some() {
        // Best-effort cleanup of the just-spawned child; report both failures if any.
        let cleanup = terminate(&mut child).await;
        let rejected = format!("initialize rejected: {}", init_value["error"]);
        return Err(match cleanup {
            Ok(()) => rejected,
            Err(err) => format!("{rejected} (also failed to stop child: {err})"),
        });
    }

    write_line(
        &mut stdin,
        &json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
    )
    .await?;
    write_line(
        &mut stdin,
        &json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
    )
    .await?;

    let mut tools = Vec::new();
    for _ in 0..10 {
        let line = read_line(&mut lines, "tools/list").await?;
        let value: Value = match serde_json::from_str(&line) {
            Ok(value) => value,
            Err(_) => continue,
        };
        if value.get("id").and_then(Value::as_u64) == Some(2) {
            if let Some(err) = value.get("error") {
                let cleanup = terminate(&mut child).await;
                let rejected = format!("tools/list rejected: {err}");
                return Err(match cleanup {
                    Ok(()) => rejected,
                    Err(err) => format!("{rejected} (also failed to stop child: {err})"),
                });
            }
            if let Some(result) = value.get("result") {
                tools = tools_from_result(&server.name, result);
            }
            break;
        }
    }

    // `resources` and `prompts` are optional MCP capabilities: a server may
    // legitimately answer -32601 Method not found, and a timeout or closed
    // stream must not kill a connection whose initialize/tools/list already
    // succeeded. Failures here yield empty lists, not a dropped connection.
    let resource_items =
        optional_items(&mut stdin, &mut lines, 3, "resources/list", "resources").await;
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

    let prompt_items = optional_items(&mut stdin, &mut lines, 4, "prompts/list", "prompts").await;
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

    Ok((child, stdin, lines, tools, resources, prompts))
}

/// Fetch one optional capability list (`resources/list`, `prompts/list`).
///
/// Any failure — write error, timeout, closed stream, a JSON-RPC error such
/// as -32601 Method not found, or no matching response within the retry
/// budget — yields an empty item list rather than failing the connection.
async fn optional_items(
    stdin: &mut ChildStdin,
    lines: &mut tokio::io::Lines<BufReader<ChildStdout>>,
    id: u64,
    method: &str,
    result_key: &str,
) -> Vec<Value> {
    let request = json!({"jsonrpc": "2.0", "id": id, "method": method});
    if write_line(stdin, &request).await.is_err() {
        return Vec::new();
    }
    for _ in 0..10 {
        let Ok(line) = read_line(lines, method).await else {
            return Vec::new();
        };
        let Ok(value) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if value.get("id").and_then(Value::as_u64) != Some(id) {
            continue;
        }
        if value.get("error").is_some() {
            return Vec::new();
        }
        return value
            .get("result")
            .and_then(|r| r.get(result_key))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
    }
    Vec::new()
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
    match tokio::time::timeout(Duration::from_secs(5), lines.next_line()).await {
        Ok(Ok(Some(line))) => Ok(line),
        Ok(Ok(None)) => Err(format!("server closed before {what}")),
        Ok(Err(err)) => Err(format!("{what} read failed: {err}")),
        Err(_) => Err(format!("{what} timed out")),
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
}
