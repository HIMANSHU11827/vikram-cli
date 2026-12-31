//! Typed OpenCode-compatible configuration surfaces layered on top of Vikram's
//! native `Config`. Fields here are additive: existing native fields keep their
//! names, defaults, and wire shape, and unknown keys are preserved in `extra`
//! maps instead of rejecting a user's config.

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Map, Value};
use std::collections::BTreeMap;

/// One ordered permission rule (`permission` array in OpenCode configs).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PermissionRule {
    pub action: String,
    pub resource: String,
    pub effect: PermissionEffect,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PermissionEffect {
    Allow,
    Deny,
    Ask,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ModelSelection {
    Short(String),
    Explicit {
        #[serde(rename = "providerID")]
        provider_id: String,
        model: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        variant: Option<String>,
        #[serde(flatten)]
        extra: BTreeMap<String, Value>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AgentMode {
    Subagent,
    Primary,
    All,
}

/// A named agent entry from the top-level `agents` map.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AgentConfig {
    pub model: Option<ModelSelection>,
    pub request: Option<Value>,
    pub system: Option<String>,
    pub description: Option<String>,
    pub mode: Option<AgentMode>,
    pub hidden: Option<bool>,
    pub color: Option<String>,
    pub steps: Option<u64>,
    pub disabled: Option<bool>,
    #[serde(alias = "permission")]
    pub permissions: Option<Vec<PermissionRule>>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

/// One named custom command from the top-level `commands` map.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct CommandConfig {
    pub template: String,
    pub description: Option<String>,
    pub agent: Option<String>,
    pub model: Option<ModelSelection>,
    pub subagent: Option<bool>,
    /// Deprecated OpenCode alias for `subagent`.
    pub subtask: Option<bool>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum FormatterConfig {
    Enabled(bool),
    Entries(BTreeMap<String, FormatterEntry>),
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct FormatterEntry {
    pub disabled: Option<bool>,
    pub command: Option<Vec<String>>,
    pub environment: Option<BTreeMap<String, String>>,
    pub extensions: Option<Vec<String>>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum LspConfig {
    Enabled(bool),
    Servers(BTreeMap<String, LspServerConfig>),
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LspServerConfig {
    pub command: Option<Vec<String>>,
    pub extensions: Option<Vec<String>>,
    pub disabled: Option<bool>,
    #[serde(alias = "environment")]
    pub env: Option<BTreeMap<String, String>>,
    pub initialization: Option<BTreeMap<String, Value>>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct WatcherConfig {
    pub ignore: Vec<String>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

impl WatcherConfig {
    pub fn is_empty(&self) -> bool {
        self.ignore.is_empty() && self.extra.is_empty()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct WorktreeConfig {
    pub directory: Option<String>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

impl WorktreeConfig {
    pub fn is_empty(&self) -> bool {
        self.directory.is_none() && self.extra.is_empty()
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum WebSearchSelection {
    Disabled(bool),
    Provider(WebSearchConfig),
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct WebSearchConfig {
    pub provider: String,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct CompactionConfig {
    pub auto: Option<bool>,
    pub background: Option<bool>,
    pub keep: Option<CompactionKeep>,
    pub buffer: Option<CompactionBuffer>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

impl CompactionConfig {
    pub fn is_empty(&self) -> bool {
        self.auto.is_none()
            && self.background.is_none()
            && self.keep.is_none()
            && self.buffer.is_none()
            && self.extra.is_empty()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct CompactionKeep {
    pub tokens: Option<u64>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

/// OpenCode compaction buffer: either a percentage string such as `"20%"`
/// (1%..99%) or a non-negative token count.
#[derive(Clone, Debug, PartialEq)]
pub enum CompactionBuffer {
    Percent(String),
    Tokens(u64),
}

impl Serialize for CompactionBuffer {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Percent(value) => serializer.serialize_str(value),
            Self::Tokens(value) => serializer.serialize_u64(*value),
        }
    }
}

impl<'de> Deserialize<'de> for CompactionBuffer {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Repr {
            Text(String),
            Number(u64),
        }
        match Repr::deserialize(deserializer)? {
            Repr::Text(value) if is_valid_percent(&value) => Ok(Self::Percent(value)),
            Repr::Text(value) => Err(serde::de::Error::custom(format!(
                "invalid compaction buffer `{value}` (expected `1%`..`99%` or a token count)"
            ))),
            Repr::Number(value) => Ok(Self::Tokens(value)),
        }
    }
}

fn is_valid_percent(value: &str) -> bool {
    let Some(body) = value.strip_suffix('%') else {
        return false;
    };
    let (whole, fraction) = match body.split_once('.') {
        Some((whole, fraction)) => (whole, Some(fraction)),
        None => (body, None),
    };
    if whole.is_empty() || whole.len() > 2 || whole.starts_with('0') {
        return false;
    }
    if !whole.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    if let Some(fraction) = fraction
        && (fraction.is_empty() || !fraction.bytes().all(|b| b.is_ascii_digit()))
    {
        return false;
    }
    true
}

/// Validate the JSON type of known top-level fields before deserializing.
///
/// Unknown keys are deliberately ignored (and preserved in `Config::extra`).
/// Each message names the offending field and the type that was found instead
/// of failing with an anonymous serde type error.
pub fn validate_known_fields(map: &Map<String, Value>) -> Result<(), String> {
    const STRING_FIELDS: &[&str] = &[
        "base_url",
        "provider",
        "fallback_model",
        "memory_provider",
        "api_key_env",
        "title_model",
        "mode",
        "companion",
        "companion_form",
        "usage_mode",
    ];
    const BOOL_FIELDS: &[&str] = &["ascii_fallback", "skill_proposal_gate", "companion_small"];
    const NUMBER_FIELDS: &[&str] = &[
        "max_steps",
        "stream_silence_secs",
        "learning_review_every",
        "memory_nudge_interval",
        "verification_nudge_limit",
        "verify_repair_limit",
    ];
    const OPTIONAL_NUMBER_FIELDS: &[&str] = &[
        "context_window",
        "max_output_tokens",
        "thinking_budget_tokens",
        "turn_deadline_secs",
        "session_cost_warn_usd",
    ];
    const OBJECT_FIELDS: &[&str] = &[
        "search",
        "context",
        "security",
        "theme",
        "layout",
        "connection",
        "evolution",
        "presence",
        "web",
        "tool_permissions",
        "pricing",
        "agents",
        "commands",
        "watcher",
        "worktree",
        "compaction",
    ];
    const ARRAY_FIELDS: &[&str] = &["fallback_endpoints", "instructions", "skills"];

    for (key, value) in map {
        let key_name = key.as_str();
        if STRING_FIELDS.contains(&key_name) {
            expect_kind(key_name, value, "a string", Value::is_string)?;
        } else if BOOL_FIELDS.contains(&key_name) {
            expect_kind(key_name, value, "a boolean", Value::is_boolean)?;
        } else if NUMBER_FIELDS.contains(&key_name) {
            expect_kind(key_name, value, "a number", Value::is_number)?;
        } else if OPTIONAL_NUMBER_FIELDS.contains(&key_name) {
            if !value.is_null() {
                expect_kind(key_name, value, "a number or null", Value::is_number)?;
            }
        } else if OBJECT_FIELDS.contains(&key_name) {
            expect_kind(key_name, value, "an object", Value::is_object)?;
        } else if ARRAY_FIELDS.contains(&key_name) {
            expect_kind(key_name, value, "an array", Value::is_array)?;
        } else if key_name == "model" {
            validate_model_field(value)?;
        } else if key_name == "providers" {
            if !value.is_array() && !value.is_object() {
                return Err(type_error(key_name, "an array or an object map", value));
            }
        } else if key_name == "permission" {
            let Some(rules) = value.as_array() else {
                return Err(type_error(key_name, "an array", value));
            };
            validate_permission_rule_entries(rules, "permission")?;
        } else if key_name == "permissions" {
            match value {
                Value::Array(rules) => validate_permission_rule_entries(rules, "permissions")?,
                Value::String(_) => {}
                other => {
                    return Err(format!(
                        "`permissions` must be an array of permission rules or a posture \
                         string, found {}",
                        value_kind(other)
                    ));
                }
            }
        } else if key_name == "permission_posture" {
            if !value.is_null() && !value.is_string() {
                return Err(type_error(key_name, "a string or null", value));
            }
        } else if key_name == "thinking" {
            // Runtime uses a bare boolean; the CLI settings layer stores the
            // reasoning mode name (for example `"high"`) under the same key.
            if !value.is_null() && !value.is_boolean() && !value.is_string() {
                return Err(type_error(key_name, "a boolean or string", value));
            }
        } else if key_name == "thinking_effort" {
            if !value.is_null() {
                expect_kind(key_name, value, "a string or null", Value::is_string)?;
            }
        } else if key_name == "workspace_root" {
            if !value.is_null() && !value.is_string() {
                return Err(type_error(key_name, "a string or null", value));
            }
        } else if key_name == "snapshots" {
            if !value.is_null() {
                expect_kind(key_name, value, "a boolean or null", Value::is_boolean)?;
            }
        } else if key_name == "formatter" || key_name == "lsp" {
            if !value.is_null() && !value.is_boolean() && !value.is_object() {
                return Err(type_error(key_name, "a boolean, object, or null", value));
            }
        } else if key_name == "websearch" {
            if value.is_boolean() {
                if value.as_bool() == Some(true) {
                    return Err(format!(
                        "`websearch` must be `false` or an object with a provider, found true"
                    ));
                }
            } else if let Some(object) = value.as_object() {
                match object.get("provider") {
                    Some(Value::String(provider)) if !provider.trim().is_empty() => {}
                    Some(other) => {
                        return Err(format!(
                            "`websearch.provider` must be a non-empty string, found {}",
                            value_kind(other)
                        ));
                    }
                    None => {
                        return Err(
                            "`websearch` object is missing required string field `provider`"
                                .to_owned(),
                        );
                    }
                }
            } else if !value.is_null() {
                return Err(type_error(key_name, "false or an object", value));
            }
        }
    }

    validate_string_array_field(map, "instructions")?;
    validate_string_array_field(map, "skills")?;
    validate_object_entries(map, "agents")?;
    validate_object_entries(map, "commands")?;
    validate_command_entries(map)?;
    validate_object_entries(map, "providers")?;
    validate_object_entries(map, "formatter")?;
    validate_object_entries(map, "lsp")?;
    Ok(())
}

/// OpenCode accepts `model` either as a short `provider/model[#variant]`
/// selection string or as `{ providerID, model, variant? }`.
fn validate_model_field(value: &Value) -> Result<(), String> {
    match value {
        Value::String(_) => Ok(()),
        Value::Object(object) => {
            for field in ["providerID", "model"] {
                match object.get(field) {
                    Some(Value::String(_)) => {}
                    Some(other) => {
                        return Err(format!(
                            "`model.{field}` must be a string, found {}",
                            value_kind(other)
                        ));
                    }
                    None => {
                        return Err(format!("`model.{field}` is required and must be a string"));
                    }
                }
            }
            if let Some(variant) = object.get("variant")
                && !variant.is_string()
            {
                return Err(format!(
                    "`model.variant` must be a string, found {}",
                    value_kind(variant)
                ));
            }
            Ok(())
        }
        other => Err(type_error("model", "a string or an object", other)),
    }
}

fn validate_command_entries(map: &Map<String, Value>) -> Result<(), String> {
    let Some(Value::Object(entries)) = map.get("commands") else {
        return Ok(());
    };
    for (name, entry) in entries {
        let Some(object) = entry.as_object() else {
            continue;
        };
        match object.get("template") {
            Some(Value::String(_)) => {}
            Some(other) => {
                return Err(format!(
                    "`commands.{name}.template` must be a string, found {}",
                    value_kind(other)
                ));
            }
            None => {
                return Err(format!(
                    "`commands.{name}` is missing required field `template`"
                ));
            }
        }
        for key in ["subagent", "subtask"] {
            if let Some(value) = object.get(key)
                && !value.is_boolean()
            {
                return Err(format!(
                    "`commands.{name}.{key}` must be a boolean, found {}",
                    value_kind(value)
                ));
            }
        }
    }
    Ok(())
}

fn validate_string_array_field(map: &Map<String, Value>, field: &str) -> Result<(), String> {
    let Some(Value::Array(items)) = map.get(field) else {
        return Ok(());
    };
    for (index, item) in items.iter().enumerate() {
        if !item.is_string() {
            return Err(format!(
                "`{field}[{index}]` must be a string, found {}",
                value_kind(item)
            ));
        }
    }
    Ok(())
}

fn validate_object_entries(map: &Map<String, Value>, field: &str) -> Result<(), String> {
    let Some(Value::Object(entries)) = map.get(field) else {
        return Ok(());
    };
    // Formatter and LSP entries are maps of name -> config object. `agents` is
    // also a map of name -> object.
    for (name, entry) in entries {
        if !entry.is_object() {
            return Err(format!(
                "`{field}.{name}` must be an object, found {}",
                value_kind(entry)
            ));
        }
    }
    Ok(())
}

fn validate_permission_rule_entries(rules: &[Value], field: &str) -> Result<(), String> {
    for (index, rule) in rules.iter().enumerate() {
        let Some(object) = rule.as_object() else {
            return Err(format!(
                "`{field}[{index}]` must be an object, found {}",
                value_kind(rule)
            ));
        };
        for required in ["action", "resource", "effect"] {
            match object.get(required) {
                Some(Value::String(_)) => {}
                Some(other) => {
                    return Err(format!(
                        "`{field}[{index}].{required}` must be a string, found {}",
                        value_kind(other)
                    ));
                }
                None => {
                    return Err(format!(
                        "`{field}[{index}].{required}` is missing and must be a string"
                    ));
                }
            }
        }
        if let Some(effect) = object.get("effect").and_then(Value::as_str)
            && !matches!(effect, "allow" | "deny" | "ask")
        {
            return Err(format!(
                "`{field}[{index}].effect` must be `allow`, `deny`, or `ask`, found `{effect}`"
            ));
        }
    }
    Ok(())
}

fn expect_kind(
    field: &str,
    value: &Value,
    expected: &str,
    predicate: fn(&Value) -> bool,
) -> Result<(), String> {
    if predicate(value) {
        Ok(())
    } else {
        Err(type_error(field, expected, value))
    }
}

fn type_error(field: &str, expected: &str, value: &Value) -> String {
    format!("`{field}` must be {expected}, found {}", value_kind(value))
}

fn value_kind(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "a boolean",
        Value::Number(_) => "a number",
        Value::String(_) => "a string",
        Value::Array(_) => "an array",
        Value::Object(_) => "an object",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn permission_rules_parse_and_reject_unknown_effect() {
        let parsed: Vec<PermissionRule> = serde_json::from_value(json!([
            {"action": "bash", "resource": "*", "effect": "allow"},
            {"action": "edit", "resource": "src/**", "effect": "ask", "note": "kept"}
        ]))
        .unwrap();
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].effect, PermissionEffect::Allow);
        assert_eq!(parsed[1].effect, PermissionEffect::Ask);
        assert_eq!(parsed[1].extra["note"], json!("kept"));

        let err = serde_json::from_value::<Vec<PermissionRule>>(
            json!([{"action": "bash", "resource": "*", "effect": "yolo"}]),
        )
        .unwrap_err();
        assert!(err.to_string().contains("yolo"), "{err}");
    }

    #[test]
    fn agent_map_parses_short_and_explicit_model_forms() {
        let agents: BTreeMap<String, AgentConfig> = serde_json::from_value(json!({
            "build": {
                "model": "anthropic/claude-sonnet",
                "mode": "primary",
                "steps": 20,
                "permissions": [{"action": "edit", "resource": "*", "effect": "allow"}],
                "custom": 1
            },
            "review": {
                "model": {"providerID": "openai", "model": "gpt-4o", "variant": "high"},
                "hidden": true
            }
        }))
        .unwrap();
        assert_eq!(
            agents["build"].model,
            Some(ModelSelection::Short("anthropic/claude-sonnet".into()))
        );
        assert_eq!(agents["build"].mode, Some(AgentMode::Primary));
        assert_eq!(agents["build"].extra["custom"], json!(1));
        assert!(matches!(
            agents["review"].model,
            Some(ModelSelection::Explicit { .. })
        ));
    }

    #[test]
    fn compaction_buffer_accepts_percentages_and_tokens() {
        let pct: CompactionConfig = serde_json::from_value(json!({"buffer": "20%"})).unwrap();
        assert_eq!(pct.buffer, Some(CompactionBuffer::Percent("20%".into())));
        let tokens: CompactionConfig =
            serde_json::from_value(json!({"buffer": 12000, "keep": {"tokens": 4000}})).unwrap();
        assert_eq!(tokens.buffer, Some(CompactionBuffer::Tokens(12000)));
        assert_eq!(tokens.keep.unwrap().tokens, Some(4000));
        for bad in ["0%", "100%", "20", "%", "20.5x%"] {
            assert!(
                serde_json::from_value::<CompactionConfig>(json!({"buffer": bad})).is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn formatter_lsp_watcher_worktree_websearch_shapes_parse() {
        let formatter: FormatterConfig = serde_json::from_value(json!({
            "prettier": {"command": ["prettier", "--write"], "extensions": [".ts"]}
        }))
        .unwrap();
        assert!(matches!(formatter, FormatterConfig::Entries(_)));
        let lsp: LspConfig = serde_json::from_value(json!({
            "rust": {"command": ["rust-analyzer"], "disabled": false}
        }))
        .unwrap();
        assert!(matches!(lsp, LspConfig::Servers(_)));
        let watcher: WatcherConfig =
            serde_json::from_value(json!({"ignore": ["node_modules"]})).unwrap();
        assert_eq!(watcher.ignore, vec!["node_modules"]);
        let worktree: WorktreeConfig =
            serde_json::from_value(json!({"directory": "../worktrees"})).unwrap();
        assert_eq!(worktree.directory.as_deref(), Some("../worktrees"));
        let websearch: WebSearchSelection =
            serde_json::from_value(json!({"provider": "exa"})).unwrap();
        assert!(matches!(websearch, WebSearchSelection::Provider(_)));
        assert_eq!(
            serde_json::from_value::<WebSearchSelection>(json!(false)).unwrap(),
            WebSearchSelection::Disabled(false)
        );
        let missing_provider = json!({"websearch": {}}).as_object().unwrap().clone();
        let err = validate_known_fields(&missing_provider).unwrap_err();
        assert!(
            err.contains("`websearch` object is missing required string field `provider`"),
            "{err}"
        );
        let empty_provider = json!({"websearch": {"provider": "  "}})
            .as_object()
            .unwrap()
            .clone();
        let err = validate_known_fields(&empty_provider).unwrap_err();
        assert!(err.contains("`websearch.provider`"), "{err}");
    }

    #[test]
    fn validation_names_the_bad_field_and_actual_type() {
        let map = json!({"snapshots": "yes"}).as_object().unwrap().clone();
        let err = validate_known_fields(&map).unwrap_err();
        assert!(err.contains("`snapshots`"), "{err}");
        assert!(err.contains("a string"), "{err}");

        let map = json!({"instructions": ["a", 2]})
            .as_object()
            .unwrap()
            .clone();
        let err = validate_known_fields(&map).unwrap_err();
        assert!(err.contains("`instructions[1]`"), "{err}");

        let ok = json!({"unknown_future": {"anything": true}})
            .as_object()
            .unwrap()
            .clone();
        validate_known_fields(&ok).unwrap();
    }

    #[test]
    fn permissions_and_permission_posture_shapes_validate() {
        let ok = json!({
            "permissions": "auto",
            "permission_posture": "plan",
            "permission": [{"action": "bash", "resource": "*", "effect": "allow"}]
        })
        .as_object()
        .unwrap()
        .clone();
        validate_known_fields(&ok).unwrap();

        let ok_native = json!({
            "permissions": [
                {"action": "bash", "resource": "git *", "effect": "deny"},
                {"action": "edit", "resource": "src/**", "effect": "ask"}
            ]
        })
        .as_object()
        .unwrap()
        .clone();
        validate_known_fields(&ok_native).unwrap();

        for (name, value, needle) in [
            ("array-field", json!(42), "permissions"),
            ("object-field", json!({"a": 1}), "permissions"),
            ("bool-field", json!(true), "permissions"),
        ] {
            let bad = json!({"permissions": value}).as_object().unwrap().clone();
            let err = validate_known_fields(&bad).unwrap_err();
            assert!(err.contains("permissions"), "{name}: {err}");
            assert!(err.contains(needle), "{name}: {err}");
        }

        let bad_rule = json!({"permissions": [{"action": "bash", "effect": "allow"}]})
            .as_object()
            .unwrap()
            .clone();
        let err = validate_known_fields(&bad_rule).unwrap_err();
        assert!(err.contains("permissions[0].resource"), "{err}");

        let bad_legacy = json!({"permission": {"action": "bash"}})
            .as_object()
            .unwrap()
            .clone();
        let err = validate_known_fields(&bad_legacy).unwrap_err();
        assert!(err.contains("`permission`"), "{err}");

        let bad_posture = json!({"permission_posture": 3})
            .as_object()
            .unwrap()
            .clone();
        let err = validate_known_fields(&bad_posture).unwrap_err();
        assert!(err.contains("permission_posture"), "{err}");
    }

    #[test]
    fn model_and_providers_compat_shapes_validate() {
        for ok in [
            json!({"model": "openai/gpt-4o"}),
            json!({"model": {"providerID": "anthropic", "model": "claude-sonnet", "variant": "high"}}),
            json!({"providers": []}),
            json!({"providers": {"anthropic": {"name": "Anthropic", "settings": {"baseURL": "https://x"}}}}),
        ] {
            validate_known_fields(ok.as_object().unwrap()).unwrap();
        }

        let bad_model = json!({"model": {"model": "claude"}})
            .as_object()
            .unwrap()
            .clone();
        let err = validate_known_fields(&bad_model).unwrap_err();
        assert!(err.contains("model.providerID"), "{err}");

        let bad_variant = json!({"model": {"providerID": "a", "model": "b", "variant": 1}})
            .as_object()
            .unwrap()
            .clone();
        let err = validate_known_fields(&bad_variant).unwrap_err();
        assert!(err.contains("model.variant"), "{err}");

        let bad_model_scalar = json!({"model": 7}).as_object().unwrap().clone();
        let err = validate_known_fields(&bad_model_scalar).unwrap_err();
        assert!(err.contains("`model`"), "{err}");

        let bad_provider = json!({"providers": {"openai": "nope"}})
            .as_object()
            .unwrap()
            .clone();
        let err = validate_known_fields(&bad_provider).unwrap_err();
        assert!(err.contains("providers.openai"), "{err}");

        let bad_providers_scalar = json!({"providers": "nope"}).as_object().unwrap().clone();
        let err = validate_known_fields(&bad_providers_scalar).unwrap_err();
        assert!(err.contains("`providers`"), "{err}");
    }
}
