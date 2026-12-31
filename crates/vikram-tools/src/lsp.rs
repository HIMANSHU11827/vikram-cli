//! Lazy stdio Language Server Protocol (LSP) client and read-only code intelligence tools
//! (`lsp.diagnostics`, `lsp.definition`, `lsp.hover`, `lsp.references`).

use crate::fs::{lexical_normalize, resolve_workspace_path};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{
    AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader,
};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::Mutex;
use tracing::{debug, warn};
use vikram_loop::{Tool, ToolContext, ToolEffectClass, ToolError, ToolOutput};
use vikram_runtime::config::Config as RuntimeConfig;
use vikram_runtime::config_schema::LspConfig;
use vikram_runtime::lsp::{
    builtin_language_for_server_name, merge_initialization, resolve_lsp_config,
};
use vikram_sandbox::{Sandbox, SandboxProfile};

const LSP_REQUEST_TIMEOUT: Duration = Duration::from_secs(8);
const PUBLISH_DIAGNOSTICS_SETTLE_TIMEOUT: Duration = Duration::from_millis(400);
const MAX_LSP_MESSAGE_BYTES: usize = 32 * 1024 * 1024;

/// Detects `(language_id, default_command_and_args)` from a file extension.
///
/// Honors `LSP_SERVER_<LANG>` environment variable overrides when set.
pub fn detect_language_and_command(path: &Path) -> Result<(&'static str, Vec<String>), ToolError> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .ok_or_else(|| {
            ToolError::InvalidArguments(format!(
                "cannot detect language for `{}`: missing file extension",
                path.display()
            ))
        })?;

    let lang_id = match ext.as_str() {
        "rs" => "rust",
        "py" | "pyi" => "python",
        "ts" | "tsx" | "js" | "jsx" => "typescript",
        "go" => "go",
        "c" | "cpp" | "cc" | "h" | "hpp" => "cpp",
        _ => {
            return Err(ToolError::InvalidArguments(format!(
                "unsupported LSP file extension `.{ext}` for `{}`",
                path.display()
            )));
        }
    };

    let env_key = format!("LSP_SERVER_{}", lang_id.to_ascii_uppercase());
    if let Ok(raw_cmd) = std::env::var(&env_key) {
        let parts = split_command_line(&raw_cmd);
        if !parts.is_empty() {
            return Ok((lang_id, parts));
        }
    }

    Ok((lang_id, default_command_for_language(lang_id)))
}

fn default_command_for_language(lang_id: &str) -> Vec<String> {
    match lang_id {
        "rust" => vec!["rust-analyzer".to_owned()],
        "python" => {
            if binary_on_path("pyright-langserver") || !binary_on_path("pylsp") {
                vec!["pyright-langserver".to_owned(), "--stdio".to_owned()]
            } else {
                vec!["pylsp".to_owned()]
            }
        }
        "typescript" => vec![
            "typescript-language-server".to_owned(),
            "--stdio".to_owned(),
        ],
        "go" => vec!["gopls".to_owned()],
        "cpp" => vec!["clangd".to_owned()],
        _ => Vec::new(),
    }
}

fn split_command_line(raw: &str) -> Vec<String> {
    raw.split_whitespace().map(str::to_owned).collect()
}

fn builtin_language_for_tool_extension(ext: &str) -> Option<&'static str> {
    match ext {
        "rs" => Some("rust"),
        "py" | "pyi" => Some("python"),
        "ts" | "tsx" | "js" | "jsx" => Some("typescript"),
        "go" => Some("go"),
        "c" | "cpp" | "cc" | "h" | "hpp" => Some("cpp"),
        _ => None,
    }
}

#[derive(Debug, Clone)]
struct ResolvedServer {
    lang_id: String,
    command: Vec<String>,
    env: BTreeMap<String, String>,
    initialization: BTreeMap<String, Value>,
}

fn resolve_tool_server(
    path: &Path,
    config: Option<&LspConfig>,
    env: impl Fn(&str) -> Option<String>,
) -> Result<ResolvedServer, ToolError> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .ok_or_else(|| {
            ToolError::InvalidArguments(format!(
                "cannot detect language for `{}`: missing file extension",
                path.display()
            ))
        })?;

    let resolution = resolve_lsp_config(config, &ext);
    if resolution.disabled {
        return Err(ToolError::ExecutionFailed(
            resolution
                .disabled_reason
                .unwrap_or_else(|| format!("LSP is disabled by config for .{ext}")),
        ));
    }

    let lang_id = builtin_language_for_tool_extension(&ext)
        .map(str::to_owned)
        .or_else(|| {
            resolution
                .server_name
                .as_deref()
                .and_then(builtin_language_for_server_name)
                .map(str::to_owned)
        });

    if let Some(command) = &resolution.command {
        if command.is_empty() || command[0].trim().is_empty() {
            return Err(ToolError::ExecutionFailed(format!(
                "configured LSP server `{}` for .{ext} has an empty command",
                resolution.server_name.as_deref().unwrap_or("unnamed")
            )));
        }
        return Ok(ResolvedServer {
            lang_id: lang_id.unwrap_or_else(|| ext.clone()),
            command: command.clone(),
            env: resolution.env,
            initialization: resolution.initialization,
        });
    }

    let Some(lang_id) = lang_id else {
        if let Some(name) = resolution.server_name {
            return Err(ToolError::ExecutionFailed(format!(
                "configured LSP server `{name}` for .{ext} has no `command`"
            )));
        }
        return Err(ToolError::InvalidArguments(format!(
            "unsupported LSP file extension `.{ext}` for `{}`",
            path.display()
        )));
    };

    let env_key = format!("LSP_SERVER_{}", lang_id.to_ascii_uppercase());
    let command = env(&env_key)
        .map(|raw| split_command_line(&raw))
        .filter(|parts| !parts.is_empty())
        .unwrap_or_else(|| default_command_for_language(&lang_id));
    Ok(ResolvedServer {
        lang_id,
        command,
        env: resolution.env,
        initialization: resolution.initialization,
    })
}

fn binary_on_path(bin: &str) -> bool {
    let Some(path_var) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path_var).any(|dir| {
        let candidate = dir.join(bin);
        candidate.is_file()
    })
}

/// Writes a single JSON-RPC LSP message framed with `Content-Length: N\r\n\r\n`.
pub(crate) async fn write_lsp_message<W: AsyncWrite + Unpin>(
    writer: &mut W,
    msg: &Value,
) -> Result<(), ToolError> {
    let body = serde_json::to_vec(msg)
        .map_err(|e| ToolError::ExecutionFailed(format!("failed serializing LSP message: {e}")))?;
    let header = format!("Content-Length: {}\r\n\r\n", body.len());
    writer
        .write_all(header.as_bytes())
        .await
        .map_err(|e| ToolError::ExecutionFailed(format!("failed writing LSP header: {e}")))?;
    writer
        .write_all(&body)
        .await
        .map_err(|e| ToolError::ExecutionFailed(format!("failed writing LSP body: {e}")))?;
    writer
        .flush()
        .await
        .map_err(|e| ToolError::ExecutionFailed(format!("failed flushing LSP stream: {e}")))?;
    Ok(())
}

/// Reads a single JSON-RPC LSP message framed with `Content-Length`.
pub(crate) async fn read_lsp_message<R: AsyncBufRead + Unpin>(
    reader: &mut R,
) -> Result<Value, ToolError> {
    let mut content_length: Option<usize> = None;
    let mut saw_header = false;

    loop {
        let mut line = String::new();
        let n = reader
            .read_line(&mut line)
            .await
            .map_err(|e| ToolError::ExecutionFailed(format!("failed reading LSP header: {e}")))?;
        if n == 0 {
            return Err(ToolError::ExecutionFailed(
                "LSP server closed stdout unexpectedly".to_owned(),
            ));
        }

        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            if saw_header {
                break;
            }
            continue;
        }
        saw_header = true;

        if let Some((name, value)) = trimmed.split_once(':')
            && name.trim().eq_ignore_ascii_case("content-length")
        {
            let parsed = value.trim().parse::<usize>().map_err(|e| {
                ToolError::ExecutionFailed(format!(
                    "invalid LSP Content-Length `{}`: {e}",
                    value.trim()
                ))
            })?;
            if parsed > MAX_LSP_MESSAGE_BYTES {
                return Err(ToolError::ExecutionFailed(format!(
                    "LSP Content-Length {parsed} exceeds {MAX_LSP_MESSAGE_BYTES} byte limit"
                )));
            }
            content_length = Some(parsed);
        }
    }

    let len = content_length.ok_or_else(|| {
        ToolError::ExecutionFailed("LSP message missing Content-Length header".to_owned())
    })?;
    let mut body = vec![0u8; len];
    reader
        .read_exact(&mut body)
        .await
        .map_err(|e| ToolError::ExecutionFailed(format!("failed reading LSP body: {e}")))?;

    serde_json::from_slice(&body)
        .map_err(|e| ToolError::ExecutionFailed(format!("invalid JSON from LSP server: {e}")))
}

struct LspClient {
    _child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: i64,
    opened_versions: HashMap<PathBuf, i32>,
    diagnostics: HashMap<String, Vec<Value>>,
    diag_generation: HashMap<String, u64>,
    generation_counter: u64,
}

impl LspClient {
    async fn spawn_and_initialize(
        workspace_canon: &Path,
        lang_id: &str,
        cmd: &[String],
        sandbox_profile: SandboxProfile,
        env: &BTreeMap<String, String>,
        initialization: &BTreeMap<String, Value>,
    ) -> Result<Self, ToolError> {
        let bin = cmd.first().ok_or_else(|| {
            ToolError::ExecutionFailed(format!("empty LSP server command for `{lang_id}`"))
        })?;
        let sandbox = Sandbox::detect_with_profile(
            sandbox_profile,
            sandbox_profile.wants_network(),
            Vec::new(),
        )
        .with_child_env(env.iter().map(|(key, value)| (key.clone(), value.clone())));
        let mut std_command = std::process::Command::new(bin);
        if cmd.len() > 1 {
            std_command.args(&cmd[1..]);
        }
        std_command.current_dir(workspace_canon);
        // A third-party language server is exactly the code the sandbox exists for: it parses
        // untrusted repositories and may shell out to build tooling of its own.
        sandbox
            .wrap_command_enforced(&mut std_command, workspace_canon)
            .map_err(|err| {
                ToolError::CapabilityDenied(format!(
                    "refusing to start the `{lang_id}` language server: confinement unavailable ({err})"
                ))
            })?;
        sandbox.apply_scrubbed_env(&mut std_command, workspace_canon);
        let mut command = Command::from(std_command);
        // After the wrap: `rewrap` rebuilds the `Command` and would drop these pipes.
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);

        let mut child = command.spawn().map_err(|err| {
            if err.kind() == std::io::ErrorKind::NotFound {
                ToolError::ExecutionFailed(format!(
                    "language server `{bin}` for `{lang_id}` was not found on PATH; install `{bin}` or set LSP_SERVER_{}",
                    lang_id.to_ascii_uppercase()
                ))
            } else {
                ToolError::ExecutionFailed(format!(
                    "failed starting language server `{bin}` for `{lang_id}`: {err}"
                ))
            }
        })?;

        let stdin = child.stdin.take().ok_or_else(|| {
            ToolError::ExecutionFailed("failed capturing LSP child stdin".to_owned())
        })?;
        let stdout = child.stdout.take().ok_or_else(|| {
            ToolError::ExecutionFailed("failed capturing LSP child stdout".to_owned())
        })?;

        let mut client = Self {
            _child: child,
            stdin,
            stdout: BufReader::new(stdout),
            next_id: 1,
            opened_versions: HashMap::new(),
            diagnostics: HashMap::new(),
            diag_generation: HashMap::new(),
            generation_counter: 0,
        };

        let root_uri = path_to_file_uri(workspace_canon);
        let ws_name = workspace_canon
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("workspace");

        let mut init_params = json!({
            "processId": std::process::id(),
            "rootUri": root_uri,
            "workspaceFolders": [
                {
                    "uri": root_uri,
                    "name": ws_name,
                }
            ],
            "capabilities": {
                "textDocument": {
                    "hover": { "contentFormat": ["markdown", "plaintext"] },
                    "definition": { "linkSupport": true },
                    "references": {},
                    "publishDiagnostics": { "relatedInformation": true },
                    "diagnostic": { "dynamicRegistration": false }
                }
            }
        });
        merge_initialization(&mut init_params, initialization);

        let _ = client
            .send_request("initialize", init_params, LSP_REQUEST_TIMEOUT)
            .await?;
        client.send_notification("initialized", json!({})).await?;
        debug!(lang = lang_id, workspace = %workspace_canon.display(), "LSP client initialized");
        Ok(client)
    }

    async fn send_notification(&mut self, method: &str, params: Value) -> Result<(), ToolError> {
        let msg = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        });
        write_lsp_message(&mut self.stdin, &msg).await
    }

    async fn send_request(
        &mut self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, ToolError> {
        let id = self.next_id;
        self.next_id += 1;

        let req = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        write_lsp_message(&mut self.stdin, &req).await?;

        tokio::time::timeout(timeout, async {
            loop {
                let msg = read_lsp_message(&mut self.stdout).await?;
                if self.handle_incoming_message(&msg).await? {
                    continue;
                }
                if msg.get("id").and_then(Value::as_i64) == Some(id) {
                    if let Some(err) = msg.get("error").filter(|v| !v.is_null()) {
                        let code = err.get("code").and_then(Value::as_i64).unwrap_or_default();
                        let message = err
                            .get("message")
                            .and_then(Value::as_str)
                            .unwrap_or("unknown LSP error");
                        return Err(ToolError::ExecutionFailed(format!(
                            "LSP `{method}` failed ({code}): {message}"
                        )));
                    }
                    return Ok(msg.get("result").cloned().unwrap_or(Value::Null));
                }
            }
        })
        .await
        .map_err(|_| {
            ToolError::ExecutionFailed(format!(
                "LSP `{method}` timed out after {}s",
                timeout.as_secs()
            ))
        })?
    }

    /// Processes notifications and server-to-client requests. Returns `true` if handled.
    async fn handle_incoming_message(&mut self, msg: &Value) -> Result<bool, ToolError> {
        let Some(method) = msg.get("method").and_then(Value::as_str) else {
            return Ok(false);
        };

        // Server-to-client request: acknowledge so the server does not stall.
        if let Some(req_id) = msg.get("id").filter(|v| !v.is_null()) {
            let reply = json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "result": Value::Null,
            });
            write_lsp_message(&mut self.stdin, &reply).await?;
            return Ok(true);
        }

        if method == "textDocument/publishDiagnostics"
            && let Some(params) = msg.get("params")
            && let Some(uri) = params.get("uri").and_then(Value::as_str)
        {
            let items = params
                .get("diagnostics")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            self.generation_counter += 1;
            self.diagnostics.insert(uri.to_owned(), items);
            self.diag_generation
                .insert(uri.to_owned(), self.generation_counter);
        }
        Ok(true)
    }

    async fn sync_document(
        &mut self,
        file_path: &Path,
        lang_id: &str,
    ) -> Result<String, ToolError> {
        let text = tokio::fs::read_to_string(file_path).await.map_err(|e| {
            ToolError::ExecutionFailed(format!("failed reading `{}`: {e}", file_path.display()))
        })?;
        let uri = path_to_file_uri(file_path);

        if let Some(version) = self.opened_versions.get_mut(file_path) {
            *version += 1;
            let next_ver = *version;
            self.send_notification(
                "textDocument/didChange",
                json!({
                    "textDocument": {
                        "uri": uri,
                        "version": next_ver,
                    },
                    "contentChanges": [{ "text": text }],
                }),
            )
            .await?;
        } else {
            self.opened_versions.insert(file_path.to_path_buf(), 1);
            self.send_notification(
                "textDocument/didOpen",
                json!({
                    "textDocument": {
                        "uri": uri,
                        "languageId": lang_id,
                        "version": 1,
                        "text": text,
                    }
                }),
            )
            .await?;
        }

        Ok(uri)
    }

    async fn wait_for_publish_diagnostics(&mut self, uri: &str, min_gen: u64, timeout: Duration) {
        let _ = tokio::time::timeout(timeout, async {
            while self.diag_generation.get(uri).copied().unwrap_or(0) <= min_gen {
                let Ok(msg) = read_lsp_message(&mut self.stdout).await else {
                    break;
                };
                if self.handle_incoming_message(&msg).await.is_err() {
                    break;
                }
            }
        })
        .await;
    }
}

type LspClientKey = (PathBuf, String);
type SharedLspClient = Arc<Mutex<LspClient>>;

/// Manages lazy stdio LSP server processes keyed by `(workspace_root, language_id)`.
///
/// No `Default`: a manager that quietly ran unconfined is exactly the failure this type is
/// supposed to prevent, so the caller must name the profile it wants.
#[derive(Debug)]
pub struct LspManager {
    clients: Mutex<HashMap<LspClientKey, SharedLspClient>>,
    command_overrides: HashMap<String, Vec<String>>,
    sandbox_profile: SandboxProfile,
    #[cfg(test)]
    config_override: Option<Option<LspConfig>>,
}

impl std::fmt::Debug for LspClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LspClient")
            .field("next_id", &self.next_id)
            .field("opened_docs", &self.opened_versions.len())
            .finish()
    }
}

impl LspManager {
    pub fn new(sandbox_profile: SandboxProfile) -> Self {
        Self {
            clients: Mutex::new(HashMap::new()),
            command_overrides: HashMap::new(),
            sandbox_profile,
            #[cfg(test)]
            config_override: None,
        }
    }

    /// Test helper: a fake language server runs under `Off`, because the tests assert on the
    /// protocol, not on confinement.
    #[cfg(test)]
    pub(crate) fn with_command_overrides(command_overrides: HashMap<String, Vec<String>>) -> Self {
        Self {
            clients: Mutex::new(HashMap::new()),
            command_overrides,
            sandbox_profile: SandboxProfile::Off,
            #[cfg(test)]
            config_override: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn with_config(mut self, config: Option<LspConfig>) -> Self {
        self.config_override = Some(config);
        self
    }

    fn load_lsp_config(&self, workspace: &Path) -> Result<Option<LspConfig>, ToolError> {
        #[cfg(test)]
        if let Some(config) = &self.config_override {
            return Ok(config.clone());
        }
        RuntimeConfig::load_in_workspace(workspace)
            .map(|config| config.lsp)
            .map_err(|err| {
                ToolError::ExecutionFailed(format!(
                    "failed to load LSP config for workspace `{}`: {err}",
                    workspace.display()
                ))
            })
    }

    fn resolve_command(
        &self,
        workspace_canon: &Path,
        path: &Path,
    ) -> Result<ResolvedServer, ToolError> {
        let config = self.load_lsp_config(workspace_canon)?;
        let mut resolved =
            resolve_tool_server(path, config.as_ref(), |key| std::env::var(key).ok())?;
        if let Some(override_cmd) = self.command_overrides.get(&resolved.lang_id) {
            resolved.command = override_cmd.clone();
        }
        Ok(resolved)
    }

    async fn get_or_start_client(
        &self,
        workspace_canon: &Path,
        resolved: &ResolvedServer,
    ) -> Result<Arc<Mutex<LspClient>>, ToolError> {
        let key = (workspace_canon.to_path_buf(), resolved.lang_id.clone());
        if let Some(existing) = self.clients.lock().await.get(&key).cloned() {
            return Ok(existing);
        }

        let client = LspClient::spawn_and_initialize(
            workspace_canon,
            &resolved.lang_id,
            &resolved.command,
            self.sandbox_profile,
            &resolved.env,
            &resolved.initialization,
        )
        .await?;
        let arc = Arc::new(Mutex::new(client));
        let mut guard = self.clients.lock().await;
        let entry = guard.entry(key).or_insert_with(|| Arc::clone(&arc));
        Ok(Arc::clone(entry))
    }

    async fn invalidate_client(&self, workspace_canon: &Path, lang_id: &str) {
        let key = (workspace_canon.to_path_buf(), lang_id.to_owned());
        if self.clients.lock().await.remove(&key).is_some() {
            warn!(
                lang = lang_id,
                workspace = %workspace_canon.display(),
                "evicted failed LSP client; will respawn lazily on next call"
            );
        }
    }

    async fn diagnostics(
        &self,
        workspace_canon: &Path,
        file_path: &Path,
    ) -> Result<Vec<Value>, ToolError> {
        let resolved = self.resolve_command(workspace_canon, file_path)?;
        let client_arc = self.get_or_start_client(workspace_canon, &resolved).await?;

        let result = {
            let mut client = client_arc.lock().await;
            let uri = client.sync_document(file_path, &resolved.lang_id).await?;
            let gen_before = client.diag_generation.get(&uri).copied().unwrap_or(0);

            match client
                .send_request(
                    "textDocument/diagnostic",
                    json!({ "textDocument": { "uri": uri } }),
                    LSP_REQUEST_TIMEOUT,
                )
                .await
            {
                Ok(res) => {
                    let pull_items = extract_pull_diagnostics(&res, &uri);
                    if !pull_items.is_empty() {
                        Ok(pull_items)
                    } else if let Some(pushed) = client.diagnostics.get(&uri)
                        && !pushed.is_empty()
                    {
                        Ok(pushed.clone())
                    } else {
                        Ok(pull_items)
                    }
                }
                Err(err) => {
                    // Many servers only emit push `textDocument/publishDiagnostics` instead of pull.
                    if client.diag_generation.get(&uri).copied().unwrap_or(0) <= gen_before {
                        client
                            .wait_for_publish_diagnostics(
                                &uri,
                                gen_before,
                                PUBLISH_DIAGNOSTICS_SETTLE_TIMEOUT,
                            )
                            .await;
                    }
                    if let Some(pushed) = client.diagnostics.get(&uri) {
                        Ok(pushed.clone())
                    } else if err.to_string().contains("timed out") {
                        Err(err)
                    } else {
                        Ok(Vec::new())
                    }
                }
            }
        };

        if result.is_err() {
            self.invalidate_client(workspace_canon, &resolved.lang_id)
                .await;
        }
        result
    }

    async fn position_request(
        &self,
        workspace_canon: &Path,
        file_path: &Path,
        method: &str,
        params_builder: impl FnOnce(String) -> Value,
    ) -> Result<Value, ToolError> {
        let resolved = self.resolve_command(workspace_canon, file_path)?;
        let client_arc = self.get_or_start_client(workspace_canon, &resolved).await?;

        let result = {
            let mut client = client_arc.lock().await;
            let uri = client.sync_document(file_path, &resolved.lang_id).await?;
            let params = params_builder(uri);
            client
                .send_request(method, params, LSP_REQUEST_TIMEOUT)
                .await
        };

        if result.is_err() {
            self.invalidate_client(workspace_canon, &resolved.lang_id)
                .await;
        }
        result
    }
}

fn extract_pull_diagnostics(res: &Value, uri: &str) -> Vec<Value> {
    if let Some(items) = res.get("items").and_then(Value::as_array) {
        return items.clone();
    }
    if let Some(related) = res.get("relatedDocuments").and_then(Value::as_object)
        && let Some(doc) = related.get(uri)
        && let Some(items) = doc.get("items").and_then(Value::as_array)
    {
        return items.clone();
    }
    Vec::new()
}

fn canonical_workspace(workspace_root: &Path) -> PathBuf {
    std::fs::canonicalize(workspace_root).unwrap_or_else(|_| lexical_normalize(workspace_root))
}

fn display_path(path: &Path, workspace_canon: &Path) -> String {
    let norm = lexical_normalize(path);
    norm.strip_prefix(workspace_canon)
        .unwrap_or(&norm)
        .to_string_lossy()
        .into_owned()
}

fn path_to_file_uri(path: &Path) -> String {
    let norm = lexical_normalize(path);
    let raw = norm.to_string_lossy();
    let mut encoded = String::with_capacity(raw.len() + 8);
    encoded.push_str("file://");
    if !raw.starts_with('/') {
        encoded.push('/');
    }
    for byte in raw.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' | b'/' => {
                encoded.push(*byte as char)
            }
            other => encoded.push_str(&format!("%{other:02X}")),
        }
    }
    encoded
}

fn file_uri_to_display(uri: &str, workspace_canon: &Path) -> String {
    let raw = uri
        .strip_prefix("file://localhost")
        .or_else(|| uri.strip_prefix("file://"))
        .unwrap_or(uri);

    let mut decoded_bytes = Vec::with_capacity(raw.len());
    let bytes = raw.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            decoded_bytes.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        decoded_bytes.push(bytes[i]);
        i += 1;
    }

    let path_str = String::from_utf8_lossy(&decoded_bytes);
    display_path(Path::new(path_str.as_ref()), workspace_canon)
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

async fn resolve_existing_file(
    input: &Value,
    workspace_root: &Path,
) -> Result<(PathBuf, PathBuf), ToolError> {
    let raw_path = input
        .get("path")
        .and_then(Value::as_str)
        .ok_or_else(|| ToolError::InvalidArguments("missing string field `path`".to_owned()))?;
    let resolved = resolve_workspace_path(raw_path, workspace_root)?;
    let meta = tokio::fs::metadata(&resolved)
        .await
        .map_err(|_| ToolError::InvalidArguments(format!("file `{raw_path}` does not exist")))?;
    if !meta.is_file() {
        return Err(ToolError::InvalidArguments(format!(
            "path `{raw_path}` is not a regular file"
        )));
    }
    Ok((canonical_workspace(workspace_root), resolved))
}

fn require_one_based_pos(input: &Value, field: &str) -> Result<u32, ToolError> {
    let raw = input.get(field).and_then(Value::as_u64).ok_or_else(|| {
        ToolError::InvalidArguments(format!(
            "missing positive integer field `{field}` (1-based)"
        ))
    })?;
    if raw == 0 {
        return Err(ToolError::InvalidArguments(format!(
            "`{field}` must be >= 1 (1-based)"
        )));
    }
    u32::try_from(raw - 1)
        .map_err(|_| ToolError::InvalidArguments(format!("`{field}` out of range")))
}

fn path_conflict_key(input: &Value) -> Option<String> {
    input.get("path").and_then(Value::as_str).map(|s| {
        lexical_normalize(Path::new(s))
            .to_string_lossy()
            .into_owned()
    })
}

fn severity_label(severity: Option<u64>) -> &'static str {
    match severity {
        Some(1) => "error",
        Some(2) => "warning",
        Some(3) => "info",
        Some(4) => "hint",
        _ => "diagnostic",
    }
}

fn format_diagnostics(items: &[Value], rel_path: &str) -> String {
    if items.is_empty() {
        return format!("no diagnostics for `{rel_path}`");
    }

    let mut lines = Vec::with_capacity(items.len());
    for diag in items {
        let start = diag.get("range").and_then(|r| r.get("start"));
        let line = start
            .and_then(|s| s.get("line"))
            .and_then(Value::as_u64)
            .unwrap_or(0)
            + 1;
        let col = start
            .and_then(|s| s.get("character"))
            .and_then(Value::as_u64)
            .unwrap_or(0)
            + 1;
        let sev = severity_label(diag.get("severity").and_then(Value::as_u64));
        let msg = diag
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("")
            .replace('\n', " ");
        lines.push(format!("{line}:{col} [{sev}] {msg}"));
    }
    lines.join("\n")
}

fn format_locations(result: &Value, workspace_canon: &Path, empty_msg: &str) -> String {
    let entries: Vec<&Value> = match result {
        Value::Null => Vec::new(),
        Value::Array(arr) => arr.iter().collect(),
        Value::Object(_) => vec![result],
        _ => Vec::new(),
    };

    let mut formatted = Vec::new();
    for item in entries {
        if let Some(target_uri) = item.get("targetUri").and_then(Value::as_str) {
            let range = item
                .get("targetSelectionRange")
                .or_else(|| item.get("targetRange"));
            let line = range
                .and_then(|r| r.get("start"))
                .and_then(|s| s.get("line"))
                .and_then(Value::as_u64)
                .unwrap_or(0)
                + 1;
            let col = range
                .and_then(|r| r.get("start"))
                .and_then(|s| s.get("character"))
                .and_then(Value::as_u64)
                .unwrap_or(0)
                + 1;
            let path = file_uri_to_display(target_uri, workspace_canon);
            formatted.push(format!("{path}:{line}:{col}"));
        } else if let Some(uri) = item.get("uri").and_then(Value::as_str) {
            let start = item.get("range").and_then(|r| r.get("start"));
            let line = start
                .and_then(|s| s.get("line"))
                .and_then(Value::as_u64)
                .unwrap_or(0)
                + 1;
            let col = start
                .and_then(|s| s.get("character"))
                .and_then(Value::as_u64)
                .unwrap_or(0)
                + 1;
            let path = file_uri_to_display(uri, workspace_canon);
            formatted.push(format!("{path}:{line}:{col}"));
        }
    }

    if formatted.is_empty() {
        empty_msg.to_owned()
    } else {
        formatted.join("\n")
    }
}

fn format_hover(result: &Value) -> String {
    if result.is_null() {
        return "no hover information".to_owned();
    }
    let Some(contents) = result.get("contents") else {
        return "no hover information".to_owned();
    };

    let rendered = format_hover_contents(contents);
    if rendered.trim().is_empty() {
        "no hover information".to_owned()
    } else {
        rendered
    }
}

fn format_hover_contents(contents: &Value) -> String {
    match contents {
        Value::String(s) => s.clone(),
        Value::Object(map) => {
            let value = map.get("value").and_then(Value::as_str).unwrap_or_default();
            if let Some(lang) = map.get("language").and_then(Value::as_str) {
                format!("```{lang}\n{value}\n```")
            } else {
                value.to_owned()
            }
        }
        Value::Array(arr) => arr
            .iter()
            .map(format_hover_contents)
            .filter(|s| !s.trim().is_empty())
            .collect::<Vec<_>>()
            .join("\n\n"),
        _ => String::new(),
    }
}

/// Queries compiler/LSP diagnostics for a workspace file (`lsp.diagnostics`).
#[derive(Debug, Clone)]
pub struct LspDiagnosticsTool {
    manager: Arc<LspManager>,
}

impl LspDiagnosticsTool {
    pub fn new(manager: Arc<LspManager>) -> Self {
        Self { manager }
    }
}

#[async_trait]
impl Tool for LspDiagnosticsTool {
    fn name(&self) -> &str {
        "lsp.diagnostics"
    }

    fn description(&self) -> &str {
        "Fetch language-server diagnostics (errors, warnings, hints) for a workspace file (Rust, Python, TypeScript, Go, and C++ only). Use after editing code to see real compiler errors as line:col entries; skip when the matching language server binary is not installed (servers start lazily in the sandbox and each request times out after 8s), and use verify.run for project-level build or test checks."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "Workspace file path" }
            },
            "required": ["path"]
        })
    }

    fn effect_class(&self, _input: &Value) -> ToolEffectClass {
        ToolEffectClass::PureRead
    }

    fn conflict_key(&self, input: &Value) -> Option<String> {
        path_conflict_key(input)
    }

    async fn execute(&self, input: Value, ctx: ToolContext) -> Result<ToolOutput, ToolError> {
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        let (ws_canon, file_path) = resolve_existing_file(&input, &ctx.workspace_root).await?;
        let items = self.manager.diagnostics(&ws_canon, &file_path).await?;
        let rel = display_path(&file_path, &ws_canon);
        Ok(ToolOutput::ok(format_diagnostics(&items, &rel)))
    }
}

/// Resolves symbol definition location via LSP (`lsp.definition`).
#[derive(Debug, Clone)]
pub struct LspDefinitionTool {
    manager: Arc<LspManager>,
}

impl LspDefinitionTool {
    pub fn new(manager: Arc<LspManager>) -> Self {
        Self { manager }
    }
}

#[async_trait]
impl Tool for LspDefinitionTool {
    fn name(&self) -> &str {
        "lsp.definition"
    }

    fn description(&self) -> &str {
        "Resolve go-to-definition location(s) for the symbol at a 1-based line and column via the file's language server. Use when you need the exact definition site, including across files; skip when code.outline or search.grep is enough, or when no language server is installed for that language."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "Workspace file path" },
                "line": { "type": "integer", "minimum": 1, "description": "1-based line number" },
                "column": { "type": "integer", "minimum": 1, "description": "1-based column number" }
            },
            "required": ["path", "line", "column"]
        })
    }

    fn effect_class(&self, _input: &Value) -> ToolEffectClass {
        ToolEffectClass::PureRead
    }

    fn conflict_key(&self, input: &Value) -> Option<String> {
        path_conflict_key(input)
    }

    async fn execute(&self, input: Value, ctx: ToolContext) -> Result<ToolOutput, ToolError> {
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        let (ws_canon, file_path) = resolve_existing_file(&input, &ctx.workspace_root).await?;
        let line = require_one_based_pos(&input, "line")?;
        let character = require_one_based_pos(&input, "column")?;

        let result = self
            .manager
            .position_request(&ws_canon, &file_path, "textDocument/definition", |uri| {
                json!({
                    "textDocument": { "uri": uri },
                    "position": { "line": line, "character": character }
                })
            })
            .await?;

        Ok(ToolOutput::ok(format_locations(
            &result,
            &ws_canon,
            "no definition found",
        )))
    }
}

/// Fetches hover documentation/type signature via LSP (`lsp.hover`).
#[derive(Debug, Clone)]
pub struct LspHoverTool {
    manager: Arc<LspManager>,
}

impl LspHoverTool {
    pub fn new(manager: Arc<LspManager>) -> Self {
        Self { manager }
    }
}

#[async_trait]
impl Tool for LspHoverTool {
    fn name(&self) -> &str {
        "lsp.hover"
    }

    fn description(&self) -> &str {
        "Fetch hover type signature and documentation for the symbol at a 1-based line and column from the file's language server. Use to learn a symbol's type or doc comment without jumping to its definition; skip when you can just read the source with fs.read or the language server is unavailable."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "Workspace file path" },
                "line": { "type": "integer", "minimum": 1, "description": "1-based line number" },
                "column": { "type": "integer", "minimum": 1, "description": "1-based column number" }
            },
            "required": ["path", "line", "column"]
        })
    }

    fn effect_class(&self, _input: &Value) -> ToolEffectClass {
        ToolEffectClass::PureRead
    }

    fn conflict_key(&self, input: &Value) -> Option<String> {
        path_conflict_key(input)
    }

    async fn execute(&self, input: Value, ctx: ToolContext) -> Result<ToolOutput, ToolError> {
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        let (ws_canon, file_path) = resolve_existing_file(&input, &ctx.workspace_root).await?;
        let line = require_one_based_pos(&input, "line")?;
        let character = require_one_based_pos(&input, "column")?;

        let result = self
            .manager
            .position_request(&ws_canon, &file_path, "textDocument/hover", |uri| {
                json!({
                    "textDocument": { "uri": uri },
                    "position": { "line": line, "character": character }
                })
            })
            .await?;

        Ok(ToolOutput::ok(format_hover(&result)))
    }
}

/// Finds all symbol references via LSP (`lsp.references`).
#[derive(Debug, Clone)]
pub struct LspReferencesTool {
    manager: Arc<LspManager>,
}

impl LspReferencesTool {
    pub fn new(manager: Arc<LspManager>) -> Self {
        Self { manager }
    }
}

#[async_trait]
impl Tool for LspReferencesTool {
    fn name(&self) -> &str {
        "lsp.references"
    }

    fn description(&self) -> &str {
        "Find all references to the symbol at a 1-based line and column, including its declaration, via the file's language server. Use before renaming or changing a symbol to see every call site; skip for cheap per-file hit counts (code.references) or plain text matches (search.grep), especially when no language server is installed."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "Workspace file path" },
                "line": { "type": "integer", "minimum": 1, "description": "1-based line number" },
                "column": { "type": "integer", "minimum": 1, "description": "1-based column number" }
            },
            "required": ["path", "line", "column"]
        })
    }

    fn effect_class(&self, _input: &Value) -> ToolEffectClass {
        ToolEffectClass::PureRead
    }

    fn conflict_key(&self, input: &Value) -> Option<String> {
        path_conflict_key(input)
    }

    async fn execute(&self, input: Value, ctx: ToolContext) -> Result<ToolOutput, ToolError> {
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        let (ws_canon, file_path) = resolve_existing_file(&input, &ctx.workspace_root).await?;
        let line = require_one_based_pos(&input, "line")?;
        let character = require_one_based_pos(&input, "column")?;

        let result = self
            .manager
            .position_request(&ws_canon, &file_path, "textDocument/references", |uri| {
                json!({
                    "textDocument": { "uri": uri },
                    "position": { "line": line, "character": character },
                    "context": { "includeDeclaration": true }
                })
            })
            .await?;

        Ok(ToolOutput::ok(format_locations(
            &result,
            &ws_canon,
            "no references found",
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;
    use tokio_util::sync::CancellationToken;
    use vikram_kernel::{CapabilityLease, KernelStore};
    use vikram_loop::{FileStampTracker, PathLockTable};

    async fn make_ctx(ws: &TempDir) -> ToolContext {
        let store = KernelStore::open_in_memory().await.unwrap();
        let lease =
            CapabilityLease::new_root(0, u64::MAX, None, vec![ws.path().to_path_buf()], false, 2);
        ToolContext {
            session_id: "test-lsp".to_owned(),
            step_seq: 1,
            workspace_root: ws.path().to_path_buf(),
            cancel: CancellationToken::new(),
            store,
            locks: Arc::new(PathLockTable::new()),
            stamps: Arc::new(FileStampTracker::new()),
            lease,
            pre_approved: false,
        }
    }

    #[tokio::test]
    async fn lsp_frame_round_trip() {
        let payload = json!({
            "jsonrpc": "2.0",
            "id": 42,
            "method": "textDocument/hover",
            "params": { "text": "héllo 世界" }
        });

        let mut buf = Vec::new();
        write_lsp_message(&mut buf, &payload).await.unwrap();

        let mut reader = BufReader::new(&buf[..]);
        let decoded = read_lsp_message(&mut reader).await.unwrap();
        assert_eq!(decoded, payload);
    }

    #[test]
    fn detects_supported_extensions_and_rejects_unknown() {
        assert_eq!(
            detect_language_and_command(Path::new("src/main.rs"))
                .unwrap()
                .0,
            "rust"
        );
        assert_eq!(
            detect_language_and_command(Path::new("app.py")).unwrap().0,
            "python"
        );
        assert_eq!(
            detect_language_and_command(Path::new("types.pyi"))
                .unwrap()
                .0,
            "python"
        );
        assert_eq!(
            detect_language_and_command(Path::new("index.tsx"))
                .unwrap()
                .0,
            "typescript"
        );
        assert_eq!(
            detect_language_and_command(Path::new("main.go")).unwrap().0,
            "go"
        );
        assert_eq!(
            detect_language_and_command(Path::new("engine.cpp"))
                .unwrap()
                .0,
            "cpp"
        );
        assert!(detect_language_and_command(Path::new("README.md")).is_err());
        assert!(detect_language_and_command(Path::new("Makefile")).is_err());
    }

    #[tokio::test]
    async fn rejects_path_traversal_and_protected_env() {
        let ws = TempDir::new().unwrap();
        std::fs::write(ws.path().join(".env"), "SECRET=1\n").unwrap();
        let ctx = make_ctx(&ws).await;
        let mgr = Arc::new(LspManager::new(SandboxProfile::Off));

        let diag = LspDiagnosticsTool::new(Arc::clone(&mgr));
        let def = LspDefinitionTool::new(Arc::clone(&mgr));

        let traversal = diag
            .execute(json!({ "path": "../escape.rs" }), ctx.clone())
            .await
            .unwrap_err();
        assert!(matches!(traversal, ToolError::CapabilityDenied(_)));

        let env_err = def
            .execute(json!({ "path": ".env", "line": 1, "column": 1 }), ctx)
            .await
            .unwrap_err();
        assert!(matches!(env_err, ToolError::CapabilityDenied(_)));
    }

    /// A minimal JSON-RPC language server: enough to prove the transport survives confinement.
    const MOCK_LSP_SERVER: &str = r#"import json, sys

def read_msg():
    content_length = None
    while True:
        line = sys.stdin.buffer.readline()
        if not line:
            return None
        s = line.decode("utf-8", errors="replace").strip()
        if s == "":
            if content_length is not None:
                break
            continue
        if ":" in s:
            k, v = s.split(":", 1)
            if k.strip().lower() == "content-length":
                content_length = int(v.strip())
    body = sys.stdin.buffer.read(content_length)
    return json.loads(body.decode("utf-8"))

def write_msg(obj):
    data = json.dumps(obj).encode("utf-8")
    sys.stdout.buffer.write(f"Content-Length: {len(data)}\r\n\r\n".encode("ascii"))
    sys.stdout.buffer.write(data)
    sys.stdout.buffer.flush()

last_uri = None
while True:
    msg = read_msg()
    if msg is None:
        break
    method = msg.get("method")
    msg_id = msg.get("id")
    if method == "initialize":
        write_msg({"jsonrpc": "2.0", "id": msg_id, "result": {"capabilities": {}}})
    elif method == "textDocument/didOpen":
        last_uri = msg["params"]["textDocument"]["uri"]
        write_msg({
            "jsonrpc": "2.0",
            "method": "textDocument/publishDiagnostics",
            "params": {
                "uri": last_uri,
                "diagnostics": [{
                    "range": {"start": {"line": 1, "character": 4}, "end": {"line": 1, "character": 6}},
                    "severity": 2,
                    "message": "mock warning on 42"
                }]
            }
        })
    elif method == "textDocument/diagnostic":
        write_msg({
            "jsonrpc": "2.0",
            "id": msg_id,
            "error": {"code": -32601, "message": "Method not found"}
        })
    elif method == "textDocument/definition":
        uri = msg["params"]["textDocument"]["uri"]
        write_msg({
            "jsonrpc": "2.0",
            "id": msg_id,
            "result": [{
                "uri": uri,
                "range": {"start": {"line": 0, "character": 7}, "end": {"line": 0, "character": 12}}
            }]
        })
    elif method == "textDocument/hover":
        write_msg({
            "jsonrpc": "2.0",
            "id": msg_id,
            "result": {"contents": {"kind": "markdown", "value": "```rust\npub fn greet() -> i32\n```"}}
        })
    elif method == "textDocument/references":
        uri = msg["params"]["textDocument"]["uri"]
        write_msg({
            "jsonrpc": "2.0",
            "id": msg_id,
            "result": [{
                "uri": uri,
                "range": {"start": {"line": 0, "character": 7}, "end": {"line": 0, "character": 12}}
            }]
        })
"#;

    #[tokio::test]
    async fn mock_python_lsp_server_end_to_end() {
        if !binary_on_path("python3") {
            return;
        }

        let ws = TempDir::new().unwrap();
        std::fs::create_dir_all(ws.path().join("src")).unwrap();
        std::fs::write(
            ws.path().join("src/lib.rs"),
            "pub fn greet() -> i32 {\n    42\n}\n",
        )
        .unwrap();

        let mock_script = ws.path().join("mock_lsp.py");
        std::fs::write(&mock_script, MOCK_LSP_SERVER).unwrap();

        let mut overrides = HashMap::new();
        overrides.insert(
            "rust".to_owned(),
            vec![
                "python3".to_owned(),
                mock_script.to_string_lossy().into_owned(),
            ],
        );
        let mgr = Arc::new(LspManager::with_command_overrides(overrides));
        let ctx = make_ctx(&ws).await;

        let diag_tool = LspDiagnosticsTool::new(Arc::clone(&mgr));
        let def_tool = LspDefinitionTool::new(Arc::clone(&mgr));
        let hover_tool = LspHoverTool::new(Arc::clone(&mgr));
        let refs_tool = LspReferencesTool::new(Arc::clone(&mgr));

        let diag_out = diag_tool
            .execute(json!({ "path": "src/lib.rs" }), ctx.clone())
            .await
            .unwrap();
        assert!(diag_out.text.contains("2:5 [warning] mock warning on 42"));

        let def_out = def_tool
            .execute(
                json!({ "path": "src/lib.rs", "line": 1, "column": 8 }),
                ctx.clone(),
            )
            .await
            .unwrap();
        assert_eq!(def_out.text, "src/lib.rs:1:8");

        let hover_out = hover_tool
            .execute(
                json!({ "path": "src/lib.rs", "line": 1, "column": 8 }),
                ctx.clone(),
            )
            .await
            .unwrap();
        assert!(hover_out.text.contains("pub fn greet() -> i32"));

        let refs_out = refs_tool
            .execute(json!({ "path": "src/lib.rs", "line": 1, "column": 8 }), ctx)
            .await
            .unwrap();
        assert_eq!(refs_out.text, "src/lib.rs:1:8");
    }

    fn lsp_config(value: Value) -> LspConfig {
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn config_extension_claims_are_normalized_and_beat_env_overrides() {
        let config = lsp_config(json!({
            "lua": {
                "command": ["custom-lua", "--stdio"],
                "extensions": [".LUA"],
                "env": {"LUA_FLAG": "on"},
                "initialization": {"initializationOptions": {"setting": 1}}
            }
        }));
        let resolved = resolve_tool_server(Path::new("/w/init.lua"), Some(&config), |key| {
            (key == "LSP_SERVER_LUA").then(|| "env-lua".to_string())
        })
        .unwrap();
        assert_eq!(resolved.lang_id, "lua");
        assert_eq!(resolved.command, vec!["custom-lua", "--stdio"]);
        assert_eq!(resolved.env.get("LUA_FLAG").map(String::as_str), Some("on"));
        assert_eq!(
            resolved.initialization["initializationOptions"]["setting"],
            json!(1)
        );

        let rust_config = lsp_config(json!({
            "rust": {
                "command": ["config-ra", "--stdio"],
                "env": {"RUST_LOG": "debug"}
            }
        }));
        let rust = resolve_tool_server(Path::new("/w/src/main.rs"), Some(&rust_config), |key| {
            (key == "LSP_SERVER_RUST").then(|| "env-ra --x".to_string())
        })
        .unwrap();
        assert_eq!(rust.lang_id, "rust");
        assert_eq!(rust.command, vec!["config-ra", "--stdio"]);
        assert_eq!(rust.env.get("RUST_LOG").map(String::as_str), Some("debug"));
    }

    #[test]
    fn env_override_remains_the_fallback_for_unmatched_builtins() {
        let config = lsp_config(json!({
            "lua": {"command": ["lua-ls"], "extensions": ["lua"]}
        }));
        let resolved = resolve_tool_server(Path::new("/w/src/main.rs"), Some(&config), |key| {
            (key == "LSP_SERVER_RUST").then(|| "env-ra --stdio".to_string())
        })
        .unwrap();
        assert_eq!(resolved.lang_id, "rust");
        assert_eq!(resolved.command, vec!["env-ra", "--stdio"]);
    }

    #[test]
    fn disabled_builtin_and_custom_servers_fail_closed_even_with_env_override() {
        let config = lsp_config(json!({
            "rust": {"disabled": true},
            "other": {"disabled": true, "extensions": ["lua"]}
        }));
        let env = |key: &str| (key == "LSP_SERVER_RUST").then(|| "env-ra".to_string());
        let rust = resolve_tool_server(Path::new("/w/src/main.rs"), Some(&config), env)
            .unwrap_err()
            .to_string();
        assert!(rust.contains("disabled by config"), "{rust}");
        let lua = resolve_tool_server(Path::new("/w/init.lua"), Some(&config), env)
            .unwrap_err()
            .to_string();
        assert!(lua.contains("disabled by config"), "{lua}");
    }

    #[test]
    fn configured_server_without_command_fails_closed() {
        let config = lsp_config(json!({
            "custom": {"extensions": ["lua"], "env": {"A": "B"}}
        }));
        let err = resolve_tool_server(Path::new("/w/init.lua"), Some(&config), |_| None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("custom"), "{err}");
        assert!(err.contains("no `command`"), "{err}");
    }

    #[tokio::test]
    async fn lsp_disabled_by_config_fails_all_tools_without_spawning() {
        let ws = TempDir::new().unwrap();
        std::fs::create_dir_all(ws.path().join("src")).unwrap();
        std::fs::write(ws.path().join("src/lib.rs"), "pub fn greet() {}\n").unwrap();
        let ctx = make_ctx(&ws).await;
        let mgr = Arc::new(
            LspManager::new(SandboxProfile::Off).with_config(Some(lsp_config(json!(false)))),
        );

        let diag = LspDiagnosticsTool::new(Arc::clone(&mgr))
            .execute(json!({ "path": "src/lib.rs" }), ctx.clone())
            .await
            .unwrap_err();
        assert!(diag.to_string().contains("disabled by config"), "{diag}");
        let hover = LspHoverTool::new(mgr)
            .execute(json!({ "path": "src/lib.rs", "line": 1, "column": 1 }), ctx)
            .await
            .unwrap_err();
        assert!(hover.to_string().contains("disabled by config"), "{hover}");
    }

    #[tokio::test]
    async fn disabled_builtin_server_is_rejected_by_the_tool() {
        let ws = TempDir::new().unwrap();
        std::fs::create_dir_all(ws.path().join("src")).unwrap();
        std::fs::write(ws.path().join("src/lib.rs"), "pub fn greet() {}\n").unwrap();
        let ctx = make_ctx(&ws).await;
        let config = lsp_config(json!({"rust": {"disabled": true}}));
        let mgr = Arc::new(LspManager::new(SandboxProfile::Off).with_config(Some(config)));
        let err = LspDiagnosticsTool::new(mgr)
            .execute(json!({ "path": "src/lib.rs" }), ctx)
            .await
            .unwrap_err();
        let message = err.to_string();
        assert!(message.contains("disabled by config"), "{message}");
        assert!(message.contains("rust"), "{message}");
    }

    const CONFIG_MOCK_LSP_SERVER: &str = r#"import json, os, sys

def read_msg():
    content_length = None
    while True:
        line = sys.stdin.buffer.readline()
        if not line:
            return None
        s = line.decode("utf-8", errors="replace").strip()
        if s == "":
            if content_length is not None:
                break
            continue
        if ":" in s:
            k, v = s.split(":", 1)
            if k.strip().lower() == "content-length":
                content_length = int(v.strip())
    body = sys.stdin.buffer.read(content_length)
    return json.loads(body.decode("utf-8"))

def write_msg(obj):
    data = json.dumps(obj).encode("utf-8")
    sys.stdout.buffer.write(f"Content-Length: {len(data)}\r\n\r\n".encode("ascii"))
    sys.stdout.buffer.write(data)
    sys.stdout.buffer.flush()

init_params = {}
while True:
    msg = read_msg()
    if msg is None:
        break
    method = msg.get("method")
    msg_id = msg.get("id")
    if method == "initialize":
        init_params = msg.get("params") or {}
        write_msg({"jsonrpc": "2.0", "id": msg_id, "result": {"capabilities": {}}})
    elif method == "textDocument/hover":
        payload = {
            "env": os.environ.get("MOCK_LSP_FLAG"),
            "initializationOptions": init_params.get("initializationOptions"),
            "rootExtra": init_params.get("rootExtra"),
            "hoverCapability": ((init_params.get("capabilities") or {}).get("textDocument") or {}).get("hover"),
        }
        write_msg({
            "jsonrpc": "2.0",
            "id": msg_id,
            "result": {"contents": {"kind": "plaintext", "value": json.dumps(payload, sort_keys=True)}},
        })
"#;

    #[tokio::test]
    async fn config_env_and_initialization_reach_the_spawned_server() {
        if !binary_on_path("python3") {
            return;
        }
        let ws = TempDir::new().unwrap();
        std::fs::create_dir_all(ws.path().join("src")).unwrap();
        std::fs::write(ws.path().join("src/script.lua"), "local x = 1\n").unwrap();
        let mock_script = ws.path().join("mock_config_lsp.py");
        std::fs::write(&mock_script, CONFIG_MOCK_LSP_SERVER).unwrap();

        let config = lsp_config(json!({
            "custom-lua": {
                "command": ["python3", mock_script.to_string_lossy()],
                "extensions": ["LUA"],
                "env": {"MOCK_LSP_FLAG": "declared-value"},
                "initialization": {
                    "initializationOptions": {"setting": 7},
                    "rootExtra": "merged"
                }
            }
        }));
        let mgr = Arc::new(LspManager::new(SandboxProfile::Off).with_config(Some(config)));
        let ctx = make_ctx(&ws).await;
        let hover = LspHoverTool::new(mgr)
            .execute(
                json!({ "path": "src/script.lua", "line": 1, "column": 1 }),
                ctx,
            )
            .await
            .unwrap();
        let parsed: Value = serde_json::from_str(&hover.text).unwrap();
        assert_eq!(parsed["env"], json!("declared-value"));
        assert_eq!(parsed["initializationOptions"]["setting"], json!(7));
        assert_eq!(parsed["rootExtra"], json!("merged"));
        assert!(parsed["hoverCapability"].is_object(), "{parsed}");
    }
}
