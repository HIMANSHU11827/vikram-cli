//! Rust SDK for Vikram Wasm plugin ABI v2.
//!
//! The crate has no dependencies, so a plugin built for
//! `wasm32-unknown-unknown` imports nothing from WASI. See
//! `docs/plugins/plugin-api-v2.md` for the ABI contract.
//!
//! ABI summary:
//! - imports: `vikram.log(ptr, len)`, `vikram.emit(ptr, len)`,
//!   `vikram.call(ptr, len) -> i64` (packed ptr/len JSON response)
//! - exports: `memory`, `alloc(len) -> i32`, `describe() -> i64` (packed
//!   ptr/len registrations JSON), `invoke(kind, ptr, len) -> i64` (packed
//!   ptr/len response JSON; kind 0 = event, 1 = tool).

#![allow(clippy::missing_safety_doc)]

/// Plugin ABI version implemented by this SDK.
pub const ABI_VERSION: u32 = 2;

/// Event invocation kind passed to `invoke`.
pub const INVOKE_EVENT: i32 = 0;
/// Tool invocation kind passed to `invoke`.
pub const INVOKE_TOOL: i32 = 1;

/// Maximum allocation served by the guest bump allocator (bytes).
#[cfg(target_arch = "wasm32")]
const HEAP_SIZE: usize = 256 * 1024;

#[cfg(target_arch = "wasm32")]
static mut HEAP: [u8; HEAP_SIZE] = [0; HEAP_SIZE];
#[cfg(target_arch = "wasm32")]
use core::sync::atomic::AtomicUsize;
#[cfg(target_arch = "wasm32")]
static HEAP_CURSOR: AtomicUsize = AtomicUsize::new(0);

/// Allocates `len` bytes in guest memory and returns the pointer. Host calls
/// this to place request and capability responses.
#[cfg(target_arch = "wasm32")]
#[unsafe(no_mangle)]
pub extern "C" fn alloc(len: i32) -> i32 {
    let len = (len.max(1) as usize + 7) & !7usize;
    let start = HEAP_CURSOR.fetch_add(len, core::sync::atomic::Ordering::SeqCst);
    if start + len > HEAP_SIZE {
        return -1;
    }
    // SAFETY: the bump cursor is unique per allocation and bounded by HEAP_SIZE.
    unsafe { core::ptr::addr_of_mut!(HEAP).cast::<u8>().add(start) as i32 }
}

#[cfg(target_arch = "wasm32")]
#[link(wasm_import_module = "vikram")]
extern "C" {
    fn log(ptr: *const u8, len: i32);
    fn emit(ptr: *const u8, len: i32);
    fn call(ptr: *const u8, len: i32) -> i64;
}

/// Packs a pointer and length into the ABI's `i64` return value.
pub fn pack_ptr_len(ptr: i32, len: i32) -> i64 {
    ((ptr as u32 as u64) << 32 | (len as u32 as u64)) as i64
}

/// Unpacks an `i64` return value into `(ptr, len)`.
pub fn unpack_ptr_len(packed: i64) -> (i32, i32) {
    let value = packed as u64;
    (
        (value >> 32) as u32 as i32,
        (value & 0xffff_ffff) as u32 as i32,
    )
}

#[cfg(target_arch = "wasm32")]
fn emit_json(json: &str) -> i64 {
    let bytes = json.as_bytes();
    let len = bytes.len() as i32;
    let ptr = alloc(len);
    if ptr < 0 {
        return 0;
    }
    unsafe {
        core::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr as usize as *mut u8, bytes.len());
    }
    pack_ptr_len(ptr, len)
}

/// Emits a diagnostic log line through `vikram.log`.
#[cfg(target_arch = "wasm32")]
pub fn log_message(message: &str) {
    unsafe { log(message.as_ptr(), message.len() as i32) }
}

#[cfg(not(target_arch = "wasm32"))]
pub fn log_message(_message: &str) {}

/// Emits an annotation string through `vikram.emit`.
#[cfg(target_arch = "wasm32")]
pub fn emit_message(message: &str) {
    unsafe { emit(message.as_ptr(), message.len() as i32) }
}

#[cfg(not(target_arch = "wasm32"))]
pub fn emit_message(_message: &str) {}

/// Sends a capability-call JSON request through `vikram.call` and returns the
/// response JSON, if any.
#[cfg(target_arch = "wasm32")]
pub fn call_capability(request_json: &str) -> Option<String> {
    let packed = unsafe { call(request_json.as_ptr(), request_json.len() as i32) };
    let (ptr, len) = unpack_ptr_len(packed);
    if ptr <= 0 || len <= 0 {
        return None;
    }
    let bytes = unsafe { core::slice::from_raw_parts(ptr as usize as *const u8, len as usize) };
    core::str::from_utf8(bytes).ok().map(str::to_owned)
}

#[cfg(not(target_arch = "wasm32"))]
pub fn call_capability(_request_json: &str) -> Option<String> {
    None
}

pub fn read_request(ptr: i32, len: i32) -> String {
    if ptr <= 0 || len <= 0 {
        return String::new();
    }
    let bytes = unsafe { core::slice::from_raw_parts(ptr as usize as *const u8, len as usize) };
    String::from_utf8_lossy(bytes).into_owned()
}

/// The guest plugin implementation.
pub trait Plugin: Default + 'static {
    /// Returns the registration envelope JSON emitted from `describe`.
    fn describe(&self) -> String;
    /// Handles one request envelope and returns the response envelope JSON.
    fn invoke(&self, request: &str) -> String;
}

/// Generates the ABI v2 `describe` and `invoke` exports for a [`Plugin`].
///
/// On `wasm32-unknown-unknown` the exports return packed pointers to JSON in
/// guest memory. On other targets the exports are omitted so host tests can
/// still compile and unit-test a plugin crate.
#[macro_export]
macro_rules! export_plugin {
    ($ty:ty) => {
        #[cfg(target_arch = "wasm32")]
        #[unsafe(no_mangle)]
        pub extern "C" fn describe() -> i64 {
            let plugin = <$ty>::default();
            let envelope = $crate::Plugin::describe(&plugin);
            $crate::emit_guest_json(&envelope)
        }

        #[cfg(target_arch = "wasm32")]
        #[unsafe(no_mangle)]
        pub extern "C" fn invoke(kind: i32, ptr: i32, len: i32) -> i64 {
            let request = $crate::read_request(ptr, len);
            let plugin = <$ty>::default();
            let response = $crate::Plugin::invoke(&plugin, &request);
            let _ = kind;
            $crate::emit_guest_json(&response)
        }
    };
}

/// Allocates guest memory for `json` and returns the packed `(ptr, len)`.
#[doc(hidden)]
#[cfg(target_arch = "wasm32")]
pub fn emit_guest_json(json: &str) -> i64 {
    emit_json(json)
}

#[doc(hidden)]
#[cfg(not(target_arch = "wasm32"))]
pub fn emit_guest_json(_json: &str) -> i64 {
    0
}

/// Escapes a string as a JSON string body (without surrounding quotes).
pub fn escape_json(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 8);
    for ch in input.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

/// One tool registration.
#[derive(Debug, Clone, Default)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub input_schema: String,
    pub output_schema: Option<String>,
    pub effect: String,
    pub idempotent: bool,
}

impl ToolSpec {
    pub fn new(name: impl Into<String>, description: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            description: description.into(),
            input_schema: r#"{"type":"object","properties":{}}"#.to_owned(),
            output_schema: None,
            effect: "mutating".to_owned(),
            idempotent: false,
        }
    }
    pub fn input(mut self, schema: impl Into<String>) -> Self {
        self.input_schema = schema.into();
        self
    }
    pub fn output(mut self, schema: impl Into<String>) -> Self {
        self.output_schema = Some(schema.into());
        self
    }
    pub fn effect(mut self, effect: impl Into<String>) -> Self {
        self.effect = effect.into();
        self
    }
    pub fn idempotent(mut self, idempotent: bool) -> Self {
        self.idempotent = idempotent;
        self
    }
    pub fn to_json(&self) -> String {
        let output = match &self.output_schema {
            Some(schema) => format!(r#","output_schema":{schema}"#),
            None => String::new(),
        };
        format!(
            r#"{{"name":"{}","description":"{}","input_schema":{},"effect":"{}","idempotent":{}{}}}"#,
            escape_json(&self.name),
            escape_json(&self.description),
            self.input_schema,
            escape_json(&self.effect),
            self.idempotent,
            output
        )
    }
}

#[derive(Debug, Clone, Default)]
pub struct SkillSpec {
    pub name: String,
    pub description: String,
    pub path: Option<String>,
}

impl SkillSpec {
    pub fn new(name: impl Into<String>, description: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            description: description.into(),
            path: None,
        }
    }
    pub fn path(mut self, path: impl Into<String>) -> Self {
        self.path = Some(path.into());
        self
    }
    pub fn to_json(&self) -> String {
        let path = match &self.path {
            Some(path) => format!(r#","path":"{}""#, escape_json(path)),
            None => String::new(),
        };
        format!(
            r#"{{"name":"{}","description":"{}"{}}}"#,
            escape_json(&self.name),
            escape_json(&self.description),
            path
        )
    }
}

#[derive(Debug, Clone, Default)]
pub struct CommandSpec {
    pub name: String,
    pub description: String,
}

impl CommandSpec {
    pub fn new(name: impl Into<String>, description: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            description: description.into(),
        }
    }
    pub fn to_json(&self) -> String {
        format!(
            r#"{{"name":"{}","description":"{}"}}"#,
            escape_json(&self.name),
            escape_json(&self.description)
        )
    }
}

#[derive(Debug, Clone, Default)]
pub struct AgentSpec {
    pub name: String,
    pub description: String,
    pub model: Option<String>,
}

impl AgentSpec {
    pub fn new(name: impl Into<String>, description: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            description: description.into(),
            model: None,
        }
    }
    pub fn model(mut self, model: impl Into<String>) -> Self {
        self.model = Some(model.into());
        self
    }
    pub fn to_json(&self) -> String {
        let model = match &self.model {
            Some(model) => format!(r#","model":"{}""#, escape_json(model)),
            None => String::new(),
        };
        format!(
            r#"{{"name":"{}","description":"{}"{}}}"#,
            escape_json(&self.name),
            escape_json(&self.description),
            model
        )
    }
}

#[derive(Debug, Clone, Default)]
pub struct ConfigSpec {
    pub key: String,
    pub description: String,
    pub default: Option<String>,
}

impl ConfigSpec {
    pub fn new(key: impl Into<String>, description: impl Into<String>) -> Self {
        Self {
            key: key.into(),
            description: description.into(),
            default: None,
        }
    }
    pub fn default_value(mut self, value_json: impl Into<String>) -> Self {
        self.default = Some(value_json.into());
        self
    }
    pub fn to_json(&self) -> String {
        let default = match &self.default {
            Some(value) => format!(r#","default":{value}"#),
            None => String::new(),
        };
        format!(
            r#"{{"key":"{}","description":"{}"{}}}"#,
            escape_json(&self.key),
            escape_json(&self.description),
            default
        )
    }
}

/// Collects the full registration envelope emitted by `describe`.
#[derive(Debug, Clone, Default)]
pub struct Registrations {
    pub tools: Vec<ToolSpec>,
    pub skills: Vec<SkillSpec>,
    pub commands: Vec<CommandSpec>,
    pub agents: Vec<AgentSpec>,
    pub config: Vec<ConfigSpec>,
    pub events: Vec<String>,
}

impl Registrations {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn with_tool(mut self, tool: ToolSpec) -> Self {
        self.tools.push(tool);
        self
    }
    pub fn with_skill(mut self, skill: SkillSpec) -> Self {
        self.skills.push(skill);
        self
    }
    pub fn with_command(mut self, command: CommandSpec) -> Self {
        self.commands.push(command);
        self
    }
    pub fn with_agent(mut self, agent: AgentSpec) -> Self {
        self.agents.push(agent);
        self
    }
    pub fn with_config(mut self, config: ConfigSpec) -> Self {
        self.config.push(config);
        self
    }
    pub fn with_event(mut self, event: impl Into<String>) -> Self {
        self.events.push(event.into());
        self
    }
    pub fn json(&self) -> String {
        let tools: Vec<String> = self.tools.iter().map(ToolSpec::to_json).collect();
        let skills: Vec<String> = self.skills.iter().map(SkillSpec::to_json).collect();
        let commands: Vec<String> = self.commands.iter().map(CommandSpec::to_json).collect();
        let agents: Vec<String> = self.agents.iter().map(AgentSpec::to_json).collect();
        let config: Vec<String> = self.config.iter().map(ConfigSpec::to_json).collect();
        let events: Vec<String> = self
            .events
            .iter()
            .map(|e| format!("\"{}\"", escape_json(e)))
            .collect();
        format!(
            r#"{{"tools":[{}],"skills":[{}],"commands":[{}],"agents":[{}],"config":[{}],"events":[{}]}}"#,
            tools.join(","),
            skills.join(","),
            commands.join(","),
            agents.join(","),
            config.join(","),
            events.join(",")
        )
    }
}

/// Builds a tool response envelope.
pub fn tool_response(text: &str, is_error: bool, edited_paths: &[&str]) -> String {
    let paths: Vec<String> = edited_paths
        .iter()
        .map(|p| format!("\"{}\"", escape_json(p)))
        .collect();
    format!(
        r#"{{"text":"{}","is_error":{},"edited_paths":[{}]}}"#,
        escape_json(text),
        is_error,
        paths.join(",")
    )
}

pub fn tool_ok(text: &str) -> String {
    tool_response(text, false, &[])
}

pub fn tool_error(message: &str) -> String {
    tool_response(message, true, &[])
}

/// Builds an event decision envelope.
pub fn event_decision(decision: &str, reason: &str, logs: &[&str]) -> String {
    let logs: Vec<String> = logs
        .iter()
        .map(|l| format!("\"{}\"", escape_json(l)))
        .collect();
    format!(
        r#"{{"decision":"{}","reason":"{}","logs":[{}]}}"#,
        escape_json(decision),
        escape_json(reason),
        logs.join(",")
    )
}

/// Extracts the raw JSON value of `key` from a flat JSON object (string,
/// object, array or primitive). Tiny helper so plugins need no serde dependency.
pub fn extract_json_value(json: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\"");
    let start = json.find(&needle)?;
    let after = &json[start + needle.len()..];
    let colon = after.find(':')?;
    let rest = after[colon + 1..].trim_start();
    if rest.is_empty() {
        return None;
    }
    match rest.as_bytes()[0] {
        b'"' => {
            let mut out = String::new();
            let mut chars = rest[1..].chars();
            while let Some(c) = chars.next() {
                match c {
                    '\\' => match chars.next() {
                        Some('n') => out.push('\n'),
                        Some('t') => out.push('\t'),
                        Some('r') => out.push('\r'),
                        Some(other) => out.push(other),
                        None => break,
                    },
                    '"' => return Some(out),
                    c => out.push(c),
                }
            }
            None
        }
        b'{' | b'[' => {
            let open = rest.as_bytes()[0];
            let close = if open == b'{' { b'}' } else { b']' };
            let mut depth = 0usize;
            let mut in_string = false;
            let mut escaped = false;
            for (idx, b) in rest.bytes().enumerate() {
                if in_string {
                    if escaped {
                        escaped = false;
                    } else if b == b'\\' {
                        escaped = true;
                    } else if b == b'"' {
                        in_string = false;
                    }
                    continue;
                }
                match b {
                    b'"' => in_string = true,
                    b if b == open => depth += 1,
                    b if b == close => {
                        depth -= 1;
                        if depth == 0 {
                            return Some(rest[..=idx].to_owned());
                        }
                    }
                    _ => {}
                }
            }
            None
        }
        _ => {
            let end = rest
                .find(|c: char| c == ',' || c == '}' || c.is_whitespace())
                .unwrap_or(rest.len());
            Some(rest[..end].to_owned())
        }
    }
}

/// Extracts a JSON string field from a request envelope.
pub fn extract_string_field(json: &str, key: &str) -> Option<String> {
    extract_json_value(json, key)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registration_json_matches_abi_shape() {
        let json = Registrations::new()
            .with_tool(
                ToolSpec::new("hello", "Say hello")
                    .input(r#"{"type":"object","properties":{"name":{"type":"string"}}}"#)
                    .effect("pure_read")
                    .idempotent(true),
            )
            .with_skill(SkillSpec::new("sample", "A skill"))
            .with_command(CommandSpec::new("sample", "A command"))
            .with_config(ConfigSpec::new("greeting", "Greeting").default_value(r#""hi""#))
            .with_event("pre_tool")
            .json();
        assert!(json.contains("\"effect\":\"pure_read\""));
        assert!(json.contains("\"idempotent\":true"));
        assert!(json.contains("\"events\":[\"pre_tool\"]"));
    }

    #[test]
    fn packs_unpacks_and_extracts_nested_values() {
        let packed = pack_ptr_len(42, 7);
        assert_eq!(unpack_ptr_len(packed), (42, 7));
        let req = r#"{"tool":"hello","input":{"name":"Ada","n":2}}"#;
        assert_eq!(extract_json_value(req, "tool").as_deref(), Some("hello"));
        let input = extract_json_value(req, "input").unwrap();
        assert_eq!(extract_json_value(&input, "name").as_deref(), Some("Ada"));
        assert_eq!(extract_json_value(&input, "n").as_deref(), Some("2"));
    }

    #[test]
    fn response_envelopes_escape_content() {
        assert!(tool_ok("a\"b").contains("a\\\"b"));
        assert!(tool_error("bad").contains("\"is_error\":true"));
        assert!(event_decision("deny", "no", &["x"]).contains("\"decision\":\"deny\""));
    }
}
