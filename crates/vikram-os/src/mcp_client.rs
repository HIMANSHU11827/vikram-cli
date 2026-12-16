//! External MCP client bridge (`mcp.json`): connects HTTP & Stdio MCP servers and
//! registers their tools as deferred `mcp.<server>.<tool>` entries on `ToolRegistry`.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::Mutex;
use vikram_loop::{Tool, ToolContext, ToolEffectClass, ToolError, ToolOutput, ToolRegistry};
use vikram_sandbox::{Sandbox, SandboxProfile};

const MCP_REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
const MCP_CONNECT_TIMEOUT: Duration = Duration::from_secs(3);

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
}

/// Discovered external MCP server summary (safe to display; no secret headers printed).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpServerStatus {
    pub name: String,
    pub transport_kind: &'static str,
    pub tool_count: usize,
    pub error: Option<String>,
}

#[derive(Debug, Deserialize)]
struct McpJsonFile {
    #[serde(default, rename = "mcpServers")]
    mcp_servers: BTreeMap<String, McpRawEntry>,
}

#[derive(Debug, Deserialize)]
struct McpRawEntry {
    #[serde(default, rename = "type")]
    kind: Option<String>,
    #[serde(default)]
    command: Option<String>,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    env: BTreeMap<String, String>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    headers: BTreeMap<String, String>,
    #[serde(default)]
    disabled: bool,
}

fn workspace_mcp_trusted(workspace_root: &Path, vikram_home: &Path) -> bool {
    let canonical =
        std::fs::canonicalize(workspace_root).unwrap_or_else(|_| workspace_root.to_path_buf());
    let key: String = canonical
        .to_string_lossy()
        .as_bytes()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    vikram_home
        .join("mcp-trusted-workspaces")
        .join(key)
        .is_file()
}

/// Loads `mcpServers` entries from `<vikram_home>/mcp.json` (trusted home config) and,
/// only when explicitly trusted, `<workspace>/.vikram/mcp.json`.
///
/// Workspace MCP config is not auto-loaded by default because it can spawn arbitrary
/// commands or point at arbitrary HTTP endpoints. Trust is granted by creating
/// `$VIKRAM_HOME/mcp-trusted-workspaces/<hex(canonical-workspace-path)>`.
pub fn load_mcp_configs(workspace_root: &Path, vikram_home: Option<&Path>) -> Vec<McpServerConfig> {
    let mut merged: BTreeMap<String, McpServerConfig> = BTreeMap::new();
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
        let Ok(parsed) = serde_json::from_str::<McpJsonFile>(&raw) else {
            continue;
        };
        for (name, entry) in parsed.mcp_servers {
            if entry.disabled {
                merged.remove(&name);
                continue;
            }
            let transport = if let Some(url) = entry.url.filter(|u| !u.trim().is_empty()) {
                let _ = &entry.kind;
                McpServerTransport::Http {
                    url,
                    headers: entry.headers,
                }
            } else if let Some(command) = entry.command.filter(|c| !c.trim().is_empty()) {
                McpServerTransport::Stdio {
                    command,
                    args: entry.args,
                    env: entry.env,
                }
            } else {
                continue;
            };
            merged.insert(name.clone(), McpServerConfig { name, transport });
        }
    }

    merged.into_values().collect()
}

fn build_mcp_http_client() -> Client {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let tls = rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();

    Client::builder()
        .use_preconfigured_tls(tls)
        .connect_timeout(MCP_CONNECT_TIMEOUT)
        .timeout(MCP_REQUEST_TIMEOUT)
        .build()
        .unwrap_or_else(|_| Client::new())
}

struct StdioConnection {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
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
}

impl LiveServer {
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
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let req_body = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });

        let resp_val: Value = match &self.transport {
            LiveTransport::Http {
                client,
                url,
                headers,
            } => {
                let mut builder = client
                    .post(url)
                    .header("Content-Type", "application/json")
                    .header("Accept", "application/json");
                for (k, v) in headers {
                    builder = builder.header(k.as_str(), v.as_str());
                }
                let resp = builder
                    .json(&req_body)
                    .send()
                    .await
                    .map_err(|e| format!("MCP HTTP transport error: {e}"))?;
                let status = resp.status();
                let body = resp
                    .text()
                    .await
                    .map_err(|e| format!("MCP HTTP read error: {e}"))?;
                if !status.is_success() {
                    return Err(format!("MCP HTTP {status}: {body}"));
                }
                serde_json::from_str(&body)
                    .map_err(|e| format!("invalid MCP HTTP JSON-RPC response: {e}"))?
            }
            LiveTransport::Stdio(conn_arc) => {
                let mut conn = conn_arc.lock().await;
                let mut line = serde_json::to_string(&req_body)
                    .map_err(|e| format!("serialize JSON-RPC: {e}"))?;
                line.push('\n');
                conn.stdin
                    .write_all(line.as_bytes())
                    .await
                    .map_err(|e| format!("MCP stdio write failed: {e}"))?;
                conn.stdin
                    .flush()
                    .await
                    .map_err(|e| format!("MCP stdio flush failed: {e}"))?;

                let mut resp_line = String::new();
                let deadline = tokio::time::Instant::now() + MCP_REQUEST_TIMEOUT;
                loop {
                    resp_line.clear();
                    let fut = conn.stdout.read_line(&mut resp_line);
                    let n = tokio::time::timeout_at(deadline, fut)
                        .await
                        .map_err(|_| "MCP stdio response timed out".to_owned())?
                        .map_err(|e| format!("MCP stdio read failed: {e}"))?;
                    if n == 0 {
                        return Err("MCP stdio server closed stdout".to_owned());
                    }
                    let trimmed = resp_line.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    let val: Value = serde_json::from_str(trimmed)
                        .map_err(|e| format!("invalid MCP stdio JSON-RPC line: {e}"))?;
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
            return Err(format!("MCP server error: {msg}"));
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
                    .header("Accept", "application/json");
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
) -> Result<Arc<LiveServer>, String> {
    let sandbox =
        Sandbox::detect_with_profile(sandbox_profile, sandbox_profile.wants_network(), Vec::new())
            .with_child_env(env.iter().map(|(k, v)| (k.clone(), v.clone())));

    let mut std_cmd = std::process::Command::new(command);
    std_cmd.args(args);
    sandbox
        .wrap_command_enforced(&mut std_cmd, workspace_root)
        .map_err(|err| format!("cannot confine `{command}`: {err}"))?;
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
    Ok(Arc::new(LiveServer {
        transport: LiveTransport::Stdio(Arc::new(Mutex::new(StdioConnection {
            child,
            stdin,
            stdout: BufReader::new(stdout),
        }))),
        next_id: AtomicU64::new(1),
    }))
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

        let http_client = build_mcp_http_client();
        for cfg in configs {
            let transport_kind = match &cfg.transport {
                McpServerTransport::Http { .. } => "http",
                McpServerTransport::Stdio { .. } => "stdio",
            };
            let live_res: Result<Arc<LiveServer>, String> = match cfg.transport {
                McpServerTransport::Http { url, headers } => Ok(Arc::new(LiveServer {
                    transport: LiveTransport::Http {
                        client: http_client.clone(),
                        url,
                        headers,
                    },
                    next_id: AtomicU64::new(1),
                })),
                McpServerTransport::Stdio { command, args, env } => {
                    spawn_stdio_server(sandbox_profile, workspace_root, &command, &args, &env).await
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

            // Initialize handshake + notifications/initialized + tools/list
            if let Err(err) = server
                .call_jsonrpc(
                    "initialize",
                    json!({
                        "protocolVersion": "2024-11-05",
                        "capabilities": {},
                        "clientInfo": { "name": "vikram-os", "version": env!("CARGO_PKG_VERSION") }
                    }),
                )
                .await
            {
                server.shutdown().await;
                manager.statuses.push(McpServerStatus {
                    name: cfg.name,
                    transport_kind,
                    tool_count: 0,
                    error: Some(err),
                });
                continue;
            }
            if let Err(err) = server
                .send_notification("notifications/initialized", json!({}))
                .await
            {
                server.shutdown().await;
                manager.statuses.push(McpServerStatus {
                    name: cfg.name,
                    transport_kind,
                    tool_count: 0,
                    error: Some(err),
                });
                continue;
            }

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
                    let full_name = format!("mcp.{}.{}", cfg.name, remote_name);
                    registry.register_deferred(Arc::new(McpBridgedTool {
                        full_name,
                        remote_name: remote_name.to_owned(),
                        description,
                        input_schema,
                        server: Arc::clone(&server),
                    }));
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

    pub async fn shutdown(&self) {
        for srv in self.servers.values() {
            srv.shutdown().await;
        }
    }
}

struct McpBridgedTool {
    full_name: String,
    remote_name: String,
    description: String,
    input_schema: Value,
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

    fn effect_class(&self, _input: &Value) -> ToolEffectClass {
        ToolEffectClass::Mutating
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

        let is_error = result
            .get("isError")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let text = if let Some(content) = result.get("content").and_then(Value::as_array) {
            let parts: Vec<String> = content
                .iter()
                .filter_map(|item| item.get("text").and_then(Value::as_str).map(str::to_owned))
                .collect();
            if parts.is_empty() {
                serde_json::to_string_pretty(&result).unwrap_or_else(|_| result.to_string())
            } else {
                parts.join("\n")
            }
        } else {
            serde_json::to_string_pretty(&result).unwrap_or_else(|_| result.to_string())
        };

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
            for _ in 0..4 {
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
            }],
            &registry,
            SandboxProfile::Off,
            Path::new("."),
        )
        .await;

        assert_eq!(manager.statuses.len(), 1);
        assert_eq!(manager.statuses[0].tool_count, 1);
        assert!(manager.statuses[0].error.is_none());

        // Deferred tool is registered and discoverable without polluting core_tool_specs.
        assert!(registry.get("mcp.demo.ping").is_some());
        assert!(
            !registry
                .core_tool_specs()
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
            // initialize + notifications/initialized + tools/list; no tools/call expected.
            for _ in 0..3 {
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
}
