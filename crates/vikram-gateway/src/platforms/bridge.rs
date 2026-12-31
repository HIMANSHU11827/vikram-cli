//! User-declared webhook platforms: a `platform.json` manifest turns any
//! HTTP-speaking chat surface into a gateway platform without a Rust adapter.
//!
//! A manifest lives at `<dir>/platform.json` under a discovery root the host
//! chooses (`$VIKRAM_HOME/platforms/<name>/` for user installs,
//! `.vikram/platforms/<name>/` for project-local ones). It declares:
//!
//! - `webhook.path` — the ingress route the platform's backend POSTs events to.
//! - `webhook.token_env` — optional env var holding the shared secret; when set,
//!   requests must present it (constant-time compare, fail closed when unset).
//! - `events` — dotted-path mappings from the JSON payload into `MessageEvent`
//!   fields. `chat_id` and `text` are required; the rest are optional.
//! - `send` — exactly one of `url` (POST `{"chat_id","text"}` JSON plus optional
//!   literal `headers`) or `command` (argv template; `{chat_id}`/`{text}` are
//!   substituted per element). A platform with no working send path still
//!   receives events; sends refuse honestly.
//!
//! The manifest is operator-installed code: `send.command` runs unsandboxed
//! with the gateway's privileges, which is the point — it is the operator's
//! own bridge, gated behind the registry's user/project opt-in.

use crate::event::{MessageEvent, Platform, SessionSource, platform_names};
use crate::platform::{ChatInfo, PlatformAdapter, SendResult};
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

/// File name a discovery root scans for inside each platform directory.
pub const MANIFEST_FILE: &str = "platform.json";

const SEND_TIMEOUT: Duration = Duration::from_secs(30);

/// Upper bound on a single `send.command` content argument; larger payloads are refused
/// before spawning the child process.
const MAX_COMMAND_CONTENT_BYTES: usize = 64 * 1024;

const RESERVED_PLATFORM_NAMES: &[&str] = &[
    platform_names::LOCAL,
    platform_names::WEBHOOK,
    platform_names::MSGRAPH_WEBHOOK,
    platform_names::API_SERVER,
    platform_names::RELAY,
];

/// The on-disk manifest (`platform.json`). Every section is optional except
/// `name`; validation happens in [`BridgeConfig::from_manifest`].
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct BridgeManifest {
    pub name: String,
    pub label: Option<String>,
    pub description: Option<String>,
    pub required_env: Vec<String>,
    pub webhook: WebhookSpec,
    pub events: EventMapping,
    pub send: Option<SendSpec>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct WebhookSpec {
    /// Ingress route, e.g. `/hooks/mychat`. Must start with `/`.
    pub path: String,
    /// Env var holding the shared secret the caller must present. Absent means
    /// the route accepts unauthenticated posts (manifest author's choice).
    pub token_env: Option<String>,
}

/// Dotted-path mappings into the webhook JSON payload. Only `chat_id` and
/// `text` are required; every other field is optional.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct EventMapping {
    pub chat_id: String,
    pub text: String,
    pub user_id: Option<String>,
    pub user_name: Option<String>,
    pub message_id: Option<String>,
    pub chat_name: Option<String>,
    pub chat_type: Option<String>,
    /// Optional dotted path to an array of media URLs to attach.
    pub media_urls: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct SendSpec {
    /// POST `{"chat_id": ..., "text": ...}` here. Optional literal `headers`.
    pub url: Option<String>,
    pub headers: BTreeMap<String, String>,
    /// argv template; `{chat_id}` and `{text}` substitute per element.
    pub command: Option<Vec<String>>,
}

/// A validated manifest, ready to parse events and send.
#[derive(Clone, Debug)]
pub struct BridgeConfig {
    pub name: String,
    pub label: String,
    pub description: Option<String>,
    pub required_env: Vec<String>,
    pub webhook_path: String,
    token_env: Option<String>,
    events: EventMapping,
    send: Option<SendSpec>,
    manifest_path: PathBuf,
}

impl BridgeConfig {
    pub fn from_manifest(manifest: BridgeManifest, manifest_path: PathBuf) -> Result<Self, String> {
        let name = manifest.name.trim().to_lowercase();
        if Platform::new(&name).is_none() {
            return Err(format!("invalid platform name '{}'", manifest.name));
        }
        if RESERVED_PLATFORM_NAMES.contains(&name.as_str()) {
            return Err(format!(
                "platform name '{}' is reserved for internal gateway use",
                name
            ));
        }
        if manifest.webhook.path.is_empty() || !manifest.webhook.path.starts_with('/') {
            return Err(format!(
                "platform '{name}': webhook.path must start with '/'"
            ));
        }
        if manifest.events.chat_id.trim().is_empty() || manifest.events.text.trim().is_empty() {
            return Err(format!(
                "platform '{name}': events.chat_id and events.text mappings are required"
            ));
        }
        let send = manifest.send.filter(|spec| {
            spec.url.is_some() || spec.command.as_ref().is_some_and(|cmd| !cmd.is_empty())
        });
        if let Some(spec) = &send
            && spec.url.is_some()
            && spec.command.as_ref().is_some_and(|cmd| !cmd.is_empty())
        {
            return Err(format!(
                "platform '{name}': send.url and send.command are mutually exclusive"
            ));
        }
        Ok(Self {
            label: manifest
                .label
                .filter(|l| !l.trim().is_empty())
                .unwrap_or_else(|| name.clone()),
            name,
            description: manifest.description,
            required_env: manifest.required_env,
            webhook_path: manifest.webhook.path,
            token_env: manifest.webhook.token_env,
            events: manifest.events,
            send,
            manifest_path,
        })
    }

    /// Load and validate `<dir>/platform.json`.
    pub fn load(dir: &Path) -> Result<Self, String> {
        let path = dir.join(MANIFEST_FILE);
        let raw = std::fs::read_to_string(&path)
            .map_err(|err| format!("could not read {}: {err}", path.display()))?;
        let manifest: BridgeManifest = serde_json::from_str(&raw)
            .map_err(|err| format!("could not parse {}: {err}", path.display()))?;
        Self::from_manifest(manifest, path)
    }

    pub fn manifest_path(&self) -> &Path {
        &self.manifest_path
    }

    /// Constant-time token check. No `token_env` configured accepts anything —
    /// the manifest author chose an open route. A configured-but-unset or empty
    /// env var fails closed.
    pub fn verify_token(&self, presented: Option<&str>) -> bool {
        let Some(env_name) = &self.token_env else {
            return true;
        };
        match std::env::var(env_name) {
            Ok(expected) => token_matches(&expected, presented),
            Err(_) => false,
        }
    }

    /// Parse one webhook body into events. The body may be a single JSON object
    /// or an array of them; anything else is a 400.
    pub fn parse_events(&self, body: &str) -> Result<Vec<MessageEvent>, String> {
        let value: Value =
            serde_json::from_str(body).map_err(|err| format!("body is not valid JSON: {err}"))?;
        let items: Vec<&Value> = match &value {
            Value::Array(items) => items.iter().collect(),
            Value::Object(_) => vec![&value],
            _ => return Err("body must be a JSON object or array of objects".to_string()),
        };
        let mut events = Vec::with_capacity(items.len());
        let mut first_error: Option<String> = None;
        let mut invalid = 0usize;
        for (index, item) in items.iter().enumerate() {
            match self.parse_one(item) {
                Ok(event) => events.push(event),
                Err(err) => {
                    let detail = format!("event {index}: {err}");
                    eprintln!(
                        "[gateway] platform '{}': skipping invalid webhook event: {detail}",
                        self.name
                    );
                    invalid += 1;
                    if first_error.is_none() {
                        first_error = Some(detail);
                    }
                }
            }
        }
        if !items.is_empty() && events.is_empty() {
            return Err(format!(
                "no valid events ({invalid} invalid): {}",
                first_error.unwrap_or_default()
            ));
        }
        Ok(events)
    }

    fn parse_one(&self, payload: &Value) -> Result<MessageEvent, String> {
        let chat_id = extract(payload, &self.events.chat_id)
            .ok_or_else(|| format!("missing chat_id at '{}'", self.events.chat_id))?;
        let text = extract(payload, &self.events.text)
            .ok_or_else(|| format!("missing text at '{}'", self.events.text))?;

        let platform = Platform::new(&self.name).unwrap_or_else(Platform::local);
        let mut source = SessionSource::new(platform, chat_id.clone());
        source.user_id = self
            .events
            .user_id
            .as_deref()
            .and_then(|p| extract(payload, p));
        source.user_name = self
            .events
            .user_name
            .as_deref()
            .and_then(|p| extract(payload, p));
        source.chat_name = self
            .events
            .chat_name
            .as_deref()
            .and_then(|p| extract(payload, p));
        if let Some(chat_type) = self
            .events
            .chat_type
            .as_deref()
            .and_then(|p| extract(payload, p))
        {
            source.chat_type = chat_type;
        }
        source.message_id = self
            .events
            .message_id
            .as_deref()
            .and_then(|p| extract(payload, p));

        let mut event = MessageEvent::new(text, source);
        event.user_id = event.source.user_id.clone();
        event.user_name = event.source.user_name.clone();
        event.message_id = event.source.message_id.clone();
        event.raw_message = Some(payload.clone());
        if let Some(path) = &self.events.media_urls
            && let Some(urls) = extract_array(payload, path)
        {
            event.media_urls = urls;
        }
        Ok(event)
    }
}

/// Dotted-path lookup into a JSON value (`"a.b.c"`). Scalars stringify;
/// objects/arrays yield None — a mapping must point at a leaf.
fn extract(payload: &Value, path: &str) -> Option<String> {
    let mut current = payload;
    for segment in path.split('.').filter(|s| !s.is_empty()) {
        current = current.get(segment)?;
    }
    match current {
        Value::String(text) => {
            let trimmed = text.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_string())
        }
        Value::Number(number) => Some(number.to_string()),
        Value::Bool(flag) => Some(flag.to_string()),
        _ => None,
    }
}

fn extract_array(payload: &Value, path: &str) -> Option<Vec<String>> {
    let mut current = payload;
    for segment in path.split('.').filter(|s| !s.is_empty()) {
        current = current.get(segment)?;
    }
    let items = current.as_array()?;
    let urls: Vec<String> = items
        .iter()
        .filter_map(|item| item.as_str().map(str::to_string))
        .collect();
    (!urls.is_empty()).then_some(urls)
}

/// Pure token comparison: an empty expected secret or a missing presented
/// token always fails.
fn token_matches(expected: &str, presented: Option<&str>) -> bool {
    !expected.is_empty()
        && presented.is_some_and(|p| constant_time_eq(p.as_bytes(), expected.as_bytes()))
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    left.iter()
        .zip(right.iter())
        .fold(0u8, |acc, (a, b)| acc | (a ^ b))
        == 0
}

/// The adapter a bridge manifest loads into: sends through the declared `send`
/// spec; inbound events arrive via the webhook route, not this type.
pub struct WebhookBridgeAdapter {
    name: String,
    config: Arc<BridgeConfig>,
    client: reqwest::Client,
}

impl WebhookBridgeAdapter {
    pub fn new(config: BridgeConfig) -> Result<Self, String> {
        let name = config.name.clone();
        let config = Arc::new(config);
        let _ = rustls::crypto::ring::default_provider().install_default();
        let client = reqwest::Client::builder()
            .use_preconfigured_tls(crate::tls_config())
            .timeout(SEND_TIMEOUT)
            .build()
            .map_err(|err| format!("platform '{name}': http client: {err}"))?;
        Ok(Self {
            name,
            config,
            client,
        })
    }

    /// The validated config, for hosts that also need the route/mapping
    /// (the CLI registers the ingress route from the same file).
    pub fn config(&self) -> &BridgeConfig {
        &self.config
    }
}

#[async_trait]
impl PlatformAdapter for WebhookBridgeAdapter {
    async fn connect(&mut self, _is_reconnect: bool) -> bool {
        // Webhook-driven: there is no transport to establish.
        true
    }

    async fn disconnect(&mut self) {}

    async fn send(
        &self,
        chat_id: &str,
        content: &str,
        _reply_to: Option<&str>,
        _metadata: Option<Value>,
    ) -> SendResult {
        let Some(spec) = &self.config.send else {
            return SendResult::failed(
                format!("platform '{}' has no send path configured", self.name),
                Some("bad_format"),
            );
        };
        if let Some(url) = &spec.url {
            return self.send_http(url, &spec.headers, chat_id, content).await;
        }
        if let Some(argv) = &spec.command {
            return self.send_command(argv, chat_id, content).await;
        }
        SendResult::failed(
            format!("platform '{}' has no send path configured", self.name),
            Some("bad_format"),
        )
    }

    async fn get_chat_info(&self, chat_id: &str) -> ChatInfo {
        ChatInfo {
            name: chat_id.to_string(),
            chat_type: "unknown".to_string(),
        }
    }

    /// Webhook sessions have no human at a prompt to resume.
    fn interactive_resume(&self) -> bool {
        false
    }
}

impl WebhookBridgeAdapter {
    async fn send_http(
        &self,
        url: &str,
        headers: &BTreeMap<String, String>,
        chat_id: &str,
        content: &str,
    ) -> SendResult {
        let mut request = self.client.post(url).json(&serde_json::json!({
            "chat_id": chat_id,
            "text": content,
        }));
        for (key, value) in headers {
            request = request.header(key.as_str(), value.as_str());
        }
        match request.send().await {
            Ok(response) => {
                let status = response.status();
                if status.is_success() {
                    SendResult::ok("")
                } else {
                    let retry_after = response
                        .headers()
                        .get(reqwest::header::RETRY_AFTER)
                        .and_then(|value| value.to_str().ok())
                        .map(str::to_string);
                    http_failure_result(self.name.as_str(), status.as_u16(), retry_after.as_deref())
                }
            }
            Err(err) => SendResult::failed(
                format!("platform '{}' send failed: {err}", self.name),
                Some("network"),
            ),
        }
    }

    async fn send_command(&self, argv: &[String], chat_id: &str, content: &str) -> SendResult {
        if content.len() > MAX_COMMAND_CONTENT_BYTES {
            return SendResult::failed(
                format!(
                    "platform '{}' send command content exceeds {MAX_COMMAND_CONTENT_BYTES} bytes",
                    self.name
                ),
                Some("bad_format"),
            );
        }
        if chat_id.contains('\0') || content.contains('\0') {
            return SendResult::failed(
                format!(
                    "platform '{}' send command input contains a NUL byte",
                    self.name
                ),
                Some("bad_format"),
            );
        }
        // A substitution placed at the start of an argument must not begin with '-': the
        // child process would parse it as an option. Values embedded after a literal prefix
        // (e.g. `--text={text}`) stay in the option's value and are not rejected here.
        for arg in argv {
            let chat_in_flag_position = arg.starts_with("{chat_id}") && chat_id.starts_with('-');
            let text_in_flag_position = arg.starts_with("{text}") && content.starts_with('-');
            if chat_in_flag_position || text_in_flag_position {
                return SendResult::failed(
                    format!(
                        "platform '{}' send command refused a value starting with '-' in option position",
                        self.name
                    ),
                    Some("bad_format"),
                );
            }
        }
        let rendered: Vec<String> = argv
            .iter()
            .map(|arg| arg.replace("{chat_id}", chat_id).replace("{text}", content))
            .collect();
        let Some((program, args)) = rendered.split_first() else {
            return SendResult::failed(
                format!("platform '{}' send.command is empty", self.name),
                Some("bad_format"),
            );
        };
        let output = match tokio::process::Command::new(program)
            .args(args)
            .output()
            .await
        {
            Ok(output) => output,
            Err(err) => {
                return SendResult::failed(
                    format!("platform '{}' send command failed to run: {err}", self.name),
                    Some("io"),
                );
            }
        };
        if output.status.success() {
            SendResult::ok("")
        } else {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let detail = stderr.trim();
            SendResult::failed(
                format!(
                    "platform '{}' send command exited {}{}",
                    self.name,
                    output.status,
                    if detail.is_empty() {
                        String::new()
                    } else {
                        format!(": {detail}")
                    }
                ),
                Some("io"),
            )
        }
    }
}

/// Map a non-2xx HTTP status onto the shared send-error taxonomy, honoring a numeric
/// `Retry-After` header on retryable outcomes.
fn http_failure_result(platform: &str, status: u16, retry_after: Option<&str>) -> SendResult {
    let (kind, retryable) = match status {
        429 => ("rate_limited", true),
        401 | 403 => ("forbidden", false),
        404 => ("not_found", false),
        400 => ("bad_format", false),
        500..=599 => ("transient", true),
        _ => ("http_error", false),
    };
    let result = SendResult::failed(
        format!("platform '{platform}' send returned HTTP {status}"),
        Some(kind),
    );
    if retryable {
        let delay = retry_after
            .and_then(|value| value.trim().parse::<f64>().ok())
            .filter(|seconds| seconds.is_finite() && *seconds >= 0.0);
        result.retryable(delay)
    } else {
        result
    }
}

/// Scan `root` for `<root>/<name>/platform.json`, returning validated configs
/// sorted by name. Invalid manifests are skipped with a warning on stderr —
/// a broken user platform must not keep the gateway from starting.
pub fn discover(root: &Path) -> Vec<BridgeConfig> {
    let mut found = Vec::new();
    let entries = match std::fs::read_dir(root) {
        Ok(entries) => entries,
        Err(_) => return found,
    };
    for entry in entries.flatten() {
        let dir = entry.path();
        if !dir.is_dir() || !dir.join(MANIFEST_FILE).is_file() {
            continue;
        }
        match BridgeConfig::load(&dir) {
            Ok(config) => found.push(config),
            Err(err) => eprintln!("[gateway] skipping {}: {err}", dir.display()),
        }
    }
    found.sort_by(|a, b| a.name.cmp(&b.name));
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manifest_json() -> String {
        r#"{
            "name": "MyChat",
            "label": "My Chat",
            "required_env": ["MYCHAT_TOKEN"],
            "webhook": {"path": "/hooks/mychat", "token_env": "MYCHAT_HOOK_TOKEN"},
            "events": {
                "chat_id": "conversation.id",
                "text": "message.text",
                "user_id": "user.id",
                "user_name": "user.display",
                "message_id": "message.id",
                "chat_type": "conversation.kind"
            },
            "send": {"command": ["mycli", "send", "--to", "{chat_id}", "--text", "{text}"]}
        }"#
        .to_string()
    }

    fn config() -> BridgeConfig {
        let manifest: BridgeManifest = serde_json::from_str(&manifest_json()).unwrap();
        BridgeConfig::from_manifest(manifest, PathBuf::from("/tmp/mychat/platform.json")).unwrap()
    }

    #[test]
    fn manifest_validates_and_normalizes_name() {
        let config = config();
        assert_eq!(config.name, "mychat");
        assert_eq!(config.label, "My Chat");
        assert_eq!(config.webhook_path, "/hooks/mychat");
        assert_eq!(config.required_env, vec!["MYCHAT_TOKEN"]);
    }

    #[test]
    fn manifest_rejects_bad_name_and_missing_mappings() {
        let mut manifest: BridgeManifest = serde_json::from_str(&manifest_json()).unwrap();
        manifest.name = "".to_string();
        assert!(BridgeConfig::from_manifest(manifest, PathBuf::new()).is_err());

        let mut manifest: BridgeManifest = serde_json::from_str(&manifest_json()).unwrap();
        manifest.events.text = " ".to_string();
        assert!(BridgeConfig::from_manifest(manifest, PathBuf::new()).is_err());

        let mut manifest: BridgeManifest = serde_json::from_str(&manifest_json()).unwrap();
        manifest.webhook.path = "hooks/x".to_string();
        assert!(BridgeConfig::from_manifest(manifest, PathBuf::new()).is_err());
    }

    #[test]
    fn manifest_rejects_reserved_internal_platform_names() {
        for name in [
            "local",
            "LOCAL",
            " local ",
            "webhook",
            "WEBHOOK",
            "msgraph_webhook",
            "api_server",
            "relay",
        ] {
            let mut manifest: BridgeManifest = serde_json::from_str(&manifest_json()).unwrap();
            manifest.name = name.to_string();
            let err = BridgeConfig::from_manifest(manifest, PathBuf::new()).unwrap_err();
            assert!(
                err.contains("reserved"),
                "expected reserved-name error for '{name}', got: {err}"
            );
        }
    }

    #[test]
    fn manifest_rejects_ambiguous_send_specs() {
        let mut manifest: BridgeManifest = serde_json::from_str(&manifest_json()).unwrap();
        manifest.send = Some(SendSpec {
            url: Some("https://example.com/send".to_string()),
            headers: BTreeMap::new(),
            command: Some(vec!["cli".to_string()]),
        });
        assert!(BridgeConfig::from_manifest(manifest, PathBuf::new()).is_err());
    }

    #[test]
    fn parse_events_maps_payload_fields() {
        let config = config();
        let body = r#"{
            "conversation": {"id": "c-1", "kind": "channel"},
            "message": {"id": "m-9", "text": "hello there"},
            "user": {"id": "u-7", "display": "Ada"}
        }"#;
        let events = config.parse_events(body).unwrap();
        assert_eq!(events.len(), 1);
        let event = &events[0];
        assert_eq!(event.text, "hello there");
        assert_eq!(event.source.chat_id, "c-1");
        assert_eq!(event.source.platform.as_str(), "mychat");
        assert_eq!(event.source.user_id.as_deref(), Some("u-7"));
        assert_eq!(event.source.user_name.as_deref(), Some("Ada"));
        assert_eq!(event.source.chat_type, "channel");
        assert_eq!(event.message_id.as_deref(), Some("m-9"));
    }

    #[test]
    fn parse_events_accepts_arrays_and_rejects_scalars() {
        let config = config();
        let body = r#"[
            {"conversation": {"id": "c-1"}, "message": {"text": "one"}},
            {"conversation": {"id": "c-2"}, "message": {"text": "two"}}
        ]"#;
        assert_eq!(config.parse_events(body).unwrap().len(), 2);
        assert!(config.parse_events("\"just a string\"").is_err());
        assert!(config.parse_events("not json").is_err());
    }

    #[test]
    fn parse_events_reports_missing_required_fields() {
        let config = config();
        let err = config
            .parse_events(r#"{"conversation": {"id": "c-1"}}"#)
            .unwrap_err();
        assert!(err.contains("missing text"), "{err}");
    }

    #[test]
    fn token_match_fails_closed() {
        assert!(token_matches("s3cret", Some("s3cret")));
        assert!(!token_matches("s3cret", Some("wrong")));
        assert!(!token_matches("s3cret", None));
        assert!(!token_matches("", Some("")));
        assert!(!token_matches("", None));
    }

    #[test]
    fn no_token_env_accepts_anything() {
        let mut manifest: BridgeManifest = serde_json::from_str(&manifest_json()).unwrap();
        manifest.webhook.token_env = None;
        let config = BridgeConfig::from_manifest(manifest, PathBuf::new()).unwrap();
        assert!(config.verify_token(None));
        assert!(config.verify_token(Some("anything")));
    }

    #[test]
    fn discover_finds_valid_and_skips_invalid_manifests() {
        let tmp = tempfile::tempdir().unwrap();
        let good = tmp.path().join("goodchat");
        std::fs::create_dir_all(&good).unwrap();
        std::fs::write(good.join(MANIFEST_FILE), manifest_json()).unwrap();
        let bad = tmp.path().join("badchat");
        std::fs::create_dir_all(&bad).unwrap();
        std::fs::write(bad.join(MANIFEST_FILE), "{not json").unwrap();
        let stray = tmp.path().join("stray");
        std::fs::create_dir_all(&stray).unwrap();

        let found = discover(tmp.path());
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].name, "mychat");
        assert_eq!(found[0].manifest_path(), good.join(MANIFEST_FILE).as_path());
    }

    #[test]
    fn load_reads_a_manifest_from_disk() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join(MANIFEST_FILE), manifest_json()).unwrap();
        let config = BridgeConfig::load(tmp.path()).unwrap();
        assert_eq!(config.name, "mychat");
        assert!(BridgeConfig::load(&tmp.path().join("missing")).is_err());
    }

    #[tokio::test]
    async fn send_command_substitutes_template_and_reports_failure() {
        let mut manifest: BridgeManifest = serde_json::from_str(&manifest_json()).unwrap();
        manifest.send = Some(SendSpec {
            url: None,
            headers: BTreeMap::new(),
            command: Some(vec![
                "sh".to_string(),
                "-c".to_string(),
                "echo \"$1|$2\"".to_string(),
                "sh".to_string(),
                "{chat_id}".to_string(),
                "{text}".to_string(),
            ]),
        });
        // `sh -c 'script' name arg1 arg2` — the placeholders land as positional params.
        let config = BridgeConfig::from_manifest(manifest, PathBuf::new()).unwrap();
        let adapter = WebhookBridgeAdapter::new(config).unwrap();
        let result = adapter.send("chat-1", "hello world", None, None).await;
        assert!(result.success, "{:?}", result.error);
    }

    #[tokio::test]
    async fn send_without_spec_refuses_honestly() {
        let mut manifest: BridgeManifest = serde_json::from_str(&manifest_json()).unwrap();
        manifest.send = None;
        let config = BridgeConfig::from_manifest(manifest, PathBuf::new()).unwrap();
        let adapter = WebhookBridgeAdapter::new(config).unwrap();
        let result = adapter.send("chat-1", "hi", None, None).await;
        assert!(!result.success);
        assert!(result.error.unwrap().contains("no send path"));
    }

    #[test]
    fn http_statuses_map_to_send_error_taxonomy() {
        for (status, kind, retryable) in [
            (400u16, "bad_format", false),
            (401, "forbidden", false),
            (403, "forbidden", false),
            (404, "not_found", false),
            (418, "http_error", false),
            (302, "http_error", false),
            (429, "rate_limited", true),
            (500, "transient", true),
            (503, "transient", true),
        ] {
            let result = http_failure_result("mychat", status, None);
            assert!(!result.success);
            assert_eq!(result.error_kind.as_deref(), Some(kind), "status {status}");
            assert_eq!(result.retryable, retryable, "status {status}");
            assert_eq!(result.retry_after, None, "status {status}");
        }

        let limited = http_failure_result("mychat", 429, Some(" 12.5 "));
        assert_eq!(limited.retry_after, Some(12.5));
        assert!(limited.retryable);
        let bad_header = http_failure_result("mychat", 429, Some("Wed, 21 Oct 2015 07:28:00 GMT"));
        assert_eq!(bad_header.retry_after, None);
        assert!(bad_header.retryable);
        let negative = http_failure_result("mychat", 429, Some("-1"));
        assert_eq!(negative.retry_after, None);
    }

    async fn spawn_http_once(response: &'static str) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 8192];
            let _ = stream.read(&mut buf).await;
            let _ = stream.write_all(response.as_bytes()).await;
            let _ = stream.shutdown().await;
        });
        format!("http://{addr}/send")
    }

    fn url_config(url: &str) -> BridgeConfig {
        let mut manifest: BridgeManifest = serde_json::from_str(&manifest_json()).unwrap();
        manifest.send = Some(SendSpec {
            url: Some(url.to_string()),
            headers: BTreeMap::new(),
            command: None,
        });
        BridgeConfig::from_manifest(manifest, PathBuf::new()).unwrap()
    }

    #[tokio::test]
    async fn send_http_accepts_2xx_and_honors_retry_after_on_429() {
        let url =
            spawn_http_once("HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
                .await;
        let adapter = WebhookBridgeAdapter::new(url_config(&url)).unwrap();
        assert!(adapter.send("chat-1", "hi", None, None).await.success);

        let url = spawn_http_once(
            "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 7\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        )
        .await;
        let adapter = WebhookBridgeAdapter::new(url_config(&url)).unwrap();
        let result = adapter.send("chat-1", "hi", None, None).await;
        assert!(!result.success);
        assert_eq!(result.error_kind.as_deref(), Some("rate_limited"));
        assert!(result.retryable);
        assert_eq!(result.retry_after, Some(7.0));
    }

    #[test]
    fn parse_events_skips_invalid_entries_but_errors_when_all_are_invalid() {
        let config = config();
        let body = r#"[
            {"conversation": {"id": "c-1"}, "message": {"text": "one"}},
            {"conversation": {"id": "c-2"}},
            {"conversation": {"id": "c-3"}, "message": {"text": "three"}}
        ]"#;
        let events = config.parse_events(body).unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].source.chat_id, "c-1");
        assert_eq!(events[0].text, "one");
        assert_eq!(events[1].source.chat_id, "c-3");
        assert_eq!(events[1].text, "three");

        let all_bad = r#"[
            {"conversation": {"id": "c-1"}},
            {"message": {"text": "missing chat"}}
        ]"#;
        let err = config.parse_events(all_bad).unwrap_err();
        assert!(err.contains("no valid events"), "{err}");
        assert!(
            err.contains("missing text") || err.contains("missing chat_id"),
            "{err}"
        );
        assert!(config.parse_events("[]").unwrap().is_empty());
    }

    fn command_config(argv: Vec<&str>) -> BridgeConfig {
        let mut manifest: BridgeManifest = serde_json::from_str(&manifest_json()).unwrap();
        manifest.send = Some(SendSpec {
            url: None,
            headers: BTreeMap::new(),
            command: Some(argv.into_iter().map(str::to_string).collect()),
        });
        BridgeConfig::from_manifest(manifest, PathBuf::new()).unwrap()
    }

    #[tokio::test]
    async fn send_command_rejects_option_injection_and_bad_inputs() {
        let adapter = WebhookBridgeAdapter::new(command_config(vec!["echo", "{text}"])).unwrap();
        let result = adapter.send("chat-1", "-rf /", None, None).await;
        assert!(!result.success);
        assert_eq!(result.error_kind.as_deref(), Some("bad_format"));
        assert!(result.error.unwrap().contains("option position"));

        let adapter = WebhookBridgeAdapter::new(command_config(vec!["echo", "{chat_id}"])).unwrap();
        let result = adapter.send("-channel", "hi", None, None).await;
        assert!(!result.success);
        assert_eq!(result.error_kind.as_deref(), Some("bad_format"));

        let adapter = WebhookBridgeAdapter::new(command_config(vec!["echo", "{text}"])).unwrap();
        let result = adapter.send("chat-1", "bad\0text", None, None).await;
        assert!(!result.success);
        assert_eq!(result.error_kind.as_deref(), Some("bad_format"));

        let oversized = "x".repeat(MAX_COMMAND_CONTENT_BYTES + 1);
        let result = adapter.send("chat-1", &oversized, None, None).await;
        assert!(!result.success);
        assert_eq!(result.error_kind.as_deref(), Some("bad_format"));
        assert!(result.error.unwrap().contains("exceeds"));
    }

    #[tokio::test]
    async fn send_command_allows_dash_value_after_literal_option_prefix() {
        let adapter = WebhookBridgeAdapter::new(command_config(vec![
            "sh",
            "-c",
            "test \"$1\" = \"--text=-hello\"",
            "sh",
            "--text={text}",
        ]))
        .unwrap();
        let result = adapter.send("chat-1", "-hello", None, None).await;
        assert!(result.success, "{:?}", result.error);
    }
}
