//! Custom agent definition discovery, frontmatter parsing, and registry support.
//!
//! This module mirrors OpenCode's markdown agent configuration layout and field
//! semantics without adding external dependencies. It is intentionally limited
//! to the discovery/parsing/registry layer so CLI/TUI/config wiring can consume
//! it later.
//!
//! # Discovery roots and precedence
//!
//! Roots are scanned lowest precedence to highest precedence:
//!
//! 1. OpenCode user config: `<opencode_config_home>` (defaults to
//!    `$XDG_CONFIG_HOME/opencode` or `~/.config/opencode`)
//! 2. Vikram user config: `$VIKRAM_HOME` (defaults to `~/.vikram`)
//! 3. OpenCode project config: `<workspace>/.opencode`
//! 4. Vikram project config: `<workspace>/.vikram`
//!
//! Inside each root, markdown files are discovered under `agent/`, `agents/`,
//! `mode/`, and `modes/` recursively (`**/*.md`), in that order. Later roots and
//! later subdirectories override earlier entries with the same agent name.
//! Files discovered under `mode/` or `modes/` are forced to
//! [`AgentMode::Primary`], matching OpenCode's legacy directory behavior.
//!
//! Nested markdown paths become slash-separated names (`agents/team/helper.md`
//! becomes `team/helper`), sanitized in the same way as custom slash commands.
//! Frontmatter `name` overrides the path-derived name and must be a valid agent
//! name. Non-markdown files, malformed markdown, invalid names, and unreadable
//! files are skipped during discovery; use the `*_report*` APIs to inspect the
//! issues.
//!
//! # Config-defined agents
//!
//! [`parse_config_agents`] and [`AgentRegistry::from_config_value`] accept a
//! JSON config object with an `agents` map (current OpenCode shape) as well as
//! legacy `agent` and `mode` maps. Merge order within one config value is
//! `agent`, then `mode`, then `agents` (later wins), matching OpenCode's legacy
//! migration. Config-defined entries are parsed with the same field aliases as
//! markdown frontmatter.
//!
//! [`discover_agent_registry_with_roots`] applies the optional config value as
//! the highest-precedence overlay after markdown discovery; a `disabled: true`
//! entry in a higher layer suppresses the same-named lower-layer agent.
//!
//! # Frontmatter support
//!
//! The dependency-free YAML subset parser supports block mappings and
//! sequences, nested mappings (model, tools, permission, options), flow maps
//! and arrays, quoted and plain scalars, comments, booleans, numbers, block
//! scalars (`|`/`>`), and ignores unknown keys while preserving them in
//! [`CustomAgent::options`]. The markdown body becomes the agent prompt unless
//! empty, in which case frontmatter `system`/`prompt` is used.

use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::path::{Component, Path, PathBuf};

use serde_json::{Map as JsonMap, Number as JsonNumber, Value};

const AGENT_SUBDIRS: [&str; 4] = ["agent", "agents", "mode", "modes"];

/// Errors produced while parsing an agent definition or validating its name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentError {
    /// The agent name is empty or contains invalid characters/segments.
    InvalidName(String),
    /// The markdown document is empty or whitespace-only.
    EmptyDocument,
    /// A frontmatter block opened with `---` was not closed.
    UnterminatedFrontmatter,
    /// The YAML-ish frontmatter could not be parsed.
    InvalidFrontmatter { line: usize, message: String },
    /// A known field had an invalid or unsupported value.
    InvalidField { field: String, message: String },
    /// The config JSON shape was invalid.
    InvalidConfig(String),
}

impl fmt::Display for AgentError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidName(msg) => write!(f, "invalid agent name: {msg}"),
            Self::EmptyDocument => write!(f, "agent markdown document is empty"),
            Self::UnterminatedFrontmatter => {
                write!(f, "unterminated frontmatter: missing closing `---`")
            }
            Self::InvalidFrontmatter { line, message } => {
                write!(f, "invalid frontmatter at line {line}: {message}")
            }
            Self::InvalidField { field, message } => {
                write!(f, "invalid agent field `{field}`: {message}")
            }
            Self::InvalidConfig(msg) => write!(f, "invalid agent config: {msg}"),
        }
    }
}

impl std::error::Error for AgentError {}

/// Execution/visibility mode of a custom agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AgentMode {
    /// Selectable as the primary agent.
    #[default]
    Primary,
    /// Delegated subagent.
    Subagent,
    /// Available as both primary and subagent.
    All,
}

impl AgentMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Primary => "primary",
            Self::Subagent => "subagent",
            Self::All => "all",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "primary" => Some(Self::Primary),
            "subagent" => Some(Self::Subagent),
            "all" => Some(Self::All),
            _ => None,
        }
    }

    /// Whether this mode can be selected as a primary agent.
    pub fn is_primary(self) -> bool {
        matches!(self, Self::Primary | Self::All)
    }

    /// Whether this mode can be invoked as a subagent.
    pub fn is_subagent(self) -> bool {
        matches!(self, Self::Subagent | Self::All)
    }
}

impl fmt::Display for AgentMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for AgentMode {
    type Err = AgentError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| AgentError::InvalidField {
            field: "mode".to_owned(),
            message: format!("expected primary, subagent, or all; got `{s}`"),
        })
    }
}
/// Normalized model reference for an agent.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct AgentModel {
    pub provider: String,
    pub model: String,
    pub variant: Option<String>,
}

impl AgentModel {
    /// Builds a validated model reference from explicit parts.
    pub fn from_parts(provider: &str, model: &str, variant: Option<&str>) -> Option<Self> {
        if provider.is_empty()
            || model.is_empty()
            || provider.contains('/')
            || provider.contains('#')
            || model.contains('#')
        {
            return None;
        }
        let variant = match variant {
            Some(v) if v.is_empty() || v.contains('#') => return None,
            Some(v) => Some(v.to_owned()),
            None => None,
        };
        Some(Self {
            provider: provider.to_owned(),
            model: model.to_owned(),
            variant,
        })
    }

    /// Parses `provider/model` or `provider/model#variant`.
    pub fn parse_short(raw: &str) -> Option<Self> {
        let raw = raw.trim();
        if raw.is_empty() {
            return None;
        }
        let (base, variant) = match raw.split_once('#') {
            Some((base, variant)) => {
                if variant.is_empty() || variant.contains('#') || base.contains('#') {
                    return None;
                }
                (base, Some(variant))
            }
            None => (raw, None),
        };
        let (provider, model) = base.split_once('/')?;
        Self::from_parts(provider, model, variant)
    }

    /// Formats the reference as `provider/model#variant`.
    pub fn as_short(&self) -> String {
        self.to_string()
    }
}

impl fmt::Display for AgentModel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.provider, self.model)?;
        if let Some(variant) = &self.variant {
            write!(f, "#{variant}")?;
        }
        Ok(())
    }
}

/// A discovered or config-defined custom agent.
#[derive(Debug, Clone, PartialEq)]
pub struct CustomAgent {
    pub name: String,
    pub description: Option<String>,
    pub mode: AgentMode,
    pub model: Option<AgentModel>,
    pub temperature: Option<f64>,
    pub top_p: Option<f64>,
    /// Effective system prompt (markdown body, or `system`/`prompt` frontmatter).
    pub prompt: Option<String>,
    /// Legacy `tools` toggles (`tool` or `*` -> enabled), unknown keys preserved.
    pub tools: BTreeMap<String, bool>,
    /// Raw `permission`/`permissions` structure preserved as JSON.
    pub permission: Option<Value>,
    pub hidden: bool,
    pub disabled: bool,
    /// Maximum agentic iterations (`steps` or legacy `maxSteps`).
    pub steps: Option<u64>,
    pub color: Option<String>,
    /// Source markdown path; `None` for config-defined agents.
    pub source: Option<PathBuf>,
    /// Explicit `options` plus unknown frontmatter/config fields.
    pub options: BTreeMap<String, Value>,
}

/// Discovery issue category.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentIssueKind {
    InvalidName,
    ParseError,
    IoError,
    DuplicateName,
}

/// A non-fatal issue encountered during discovery or validation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentDiscoveryIssue {
    pub kind: AgentIssueKind,
    pub name: Option<String>,
    pub source: Option<PathBuf>,
    pub message: String,
}

/// Result of scanning agent roots, including skipped files and shadowing.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AgentDiscoveryReport {
    pub agents: Vec<CustomAgent>,
    pub issues: Vec<AgentDiscoveryIssue>,
}

/// Validates an explicit agent name (`segment[/segment...]`).
///
/// Each segment may contain ASCII alphanumerics, `-`, `_`, or `:`.
pub fn validate_agent_name(name: &str) -> Result<(), AgentError> {
    if name.is_empty() {
        return Err(AgentError::InvalidName(
            "agent name must not be empty".to_owned(),
        ));
    }
    for segment in name.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return Err(AgentError::InvalidName(format!(
                "agent name `{name}` has an empty or invalid path segment"
            )));
        }
        if !segment
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | ':'))
        {
            return Err(AgentError::InvalidName(format!(
                "agent name `{name}` contains unsupported characters"
            )));
        }
    }
    Ok(())
}

/// Returns whether [`validate_agent_name`] accepts `name`.
pub fn is_valid_agent_name(name: &str) -> bool {
    validate_agent_name(name).is_ok()
}

fn sanitize_agent_segment(stem: &str) -> Option<String> {
    let trimmed = stem.trim();
    let mut name = String::with_capacity(trimmed.len());
    for ch in trimmed.chars() {
        let lower = ch.to_ascii_lowercase();
        if lower.is_ascii_alphanumeric() || matches!(lower, '-' | '_' | ':') {
            name.push(lower);
        } else if lower.is_whitespace() && !name.ends_with('-') && !name.is_empty() {
            name.push('-');
        }
    }
    let clean = name.trim_matches('-').to_owned();
    if clean.is_empty() { None } else { Some(clean) }
}

fn sanitize_relative_agent_name(raw: &str) -> Option<String> {
    let mut segments = Vec::new();
    for part in raw.split('/') {
        segments.push(sanitize_agent_segment(part)?);
    }
    if segments.is_empty() {
        None
    } else {
        Some(segments.join("/"))
    }
}
#[derive(Debug, Clone, PartialEq)]
enum YamlValue {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    String(String),
    Seq(Vec<YamlValue>),
    Map(Vec<(String, YamlValue)>),
}

impl YamlValue {
    fn into_json(self) -> Result<Value, AgentError> {
        match self {
            Self::Null => Ok(Value::Null),
            Self::Bool(value) => Ok(Value::Bool(value)),
            Self::Int(value) => Ok(Value::Number(JsonNumber::from(value))),
            Self::Float(value) => JsonNumber::from_f64(value)
                .map(Value::Number)
                .ok_or_else(|| AgentError::InvalidField {
                    field: "frontmatter".to_owned(),
                    message: "non-finite number is not supported".to_owned(),
                }),
            Self::String(value) => Ok(Value::String(value)),
            Self::Seq(items) => {
                let mut out = Vec::with_capacity(items.len());
                for item in items {
                    out.push(item.into_json()?);
                }
                Ok(Value::Array(out))
            }
            Self::Map(entries) => {
                let mut map = JsonMap::new();
                for (key, value) in entries {
                    map.insert(key, value.into_json()?);
                }
                Ok(Value::Object(map))
            }
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct RawLine<'a> {
    raw: &'a str,
    indent: usize,
    line_no: usize,
}

fn make_lines(front: &str, start_line: usize) -> Vec<RawLine<'_>> {
    front
        .lines()
        .enumerate()
        .map(|(idx, raw)| {
            let mut indent = 0usize;
            for ch in raw.chars() {
                match ch {
                    ' ' => indent += 1,
                    '\t' => indent += 2,
                    _ => break,
                }
            }
            RawLine {
                raw,
                indent,
                line_no: start_line + idx,
            }
        })
        .collect()
}

fn strip_leading_ws(raw: &str) -> &str {
    raw.trim_start_matches([' ', '\t'])
}

fn strip_yaml_comment(raw: &str) -> &str {
    let mut quote: Option<char> = None;
    let mut chars = raw.char_indices().peekable();
    while let Some((idx, ch)) = chars.next() {
        match quote {
            Some('"') => {
                if ch == '\\' {
                    chars.next();
                } else if ch == '"' {
                    quote = None;
                }
            }
            Some('\'') => {
                if ch == '\'' {
                    if matches!(chars.peek(), Some((_, '\''))) {
                        chars.next();
                    } else {
                        quote = None;
                    }
                }
            }
            Some(_) => {}
            None => {
                if ch == '"' || ch == '\'' {
                    quote = Some(ch);
                } else if ch == '#'
                    && (idx == 0
                        || raw[..idx]
                            .chars()
                            .next_back()
                            .is_some_and(char::is_whitespace))
                {
                    return &raw[..idx];
                }
            }
        }
    }
    raw
}

fn line_body(raw: &str) -> &str {
    strip_yaml_comment(strip_leading_ws(raw)).trim()
}

fn yaml_err(line: usize, message: impl Into<String>) -> AgentError {
    AgentError::InvalidFrontmatter {
        line,
        message: message.into(),
    }
}

enum FlowScan {
    Complete,
    Trailing,
    Open,
    Invalid,
}

fn scan_flow_line(text: &str) -> FlowScan {
    let chars: Vec<char> = text.chars().collect();
    let mut stack: Vec<char> = Vec::new();
    let mut quote: Option<char> = None;
    let mut i = 0usize;
    while i < chars.len() {
        let ch = chars[i];
        match quote {
            Some('"') => {
                if ch == '\\' {
                    i += 2;
                    continue;
                }
                if ch == '"' {
                    quote = None;
                }
            }
            Some('\'') => {
                if ch == '\'' {
                    if chars.get(i + 1) == Some(&'\'') {
                        i += 2;
                        continue;
                    }
                    quote = None;
                }
            }
            Some(_) => {}
            None => {
                if ch == '"' || ch == '\'' {
                    quote = Some(ch);
                } else if ch == '[' {
                    stack.push(']');
                } else if ch == '{' {
                    stack.push('}');
                } else if ch == ']' || ch == '}' {
                    match stack.pop() {
                        Some(expected) if expected == ch => {
                            if stack.is_empty() {
                                let rest: String = chars[i + 1..].iter().collect();
                                return if rest.trim().is_empty() {
                                    FlowScan::Complete
                                } else {
                                    FlowScan::Trailing
                                };
                            }
                        }
                        _ => return FlowScan::Invalid,
                    }
                }
            }
        }
        i += 1;
    }
    if quote.is_some() {
        FlowScan::Invalid
    } else {
        FlowScan::Open
    }
}

struct FlowParser {
    chars: Vec<char>,
    pos: usize,
}

impl FlowParser {
    fn new(text: &str) -> Self {
        Self {
            chars: text.chars().collect(),
            pos: 0,
        }
    }

    fn parse_all(text: &str) -> Result<YamlValue, String> {
        let mut parser = Self::new(text);
        let value = parser.parse_value()?;
        parser.skip_ws();
        if parser.pos != parser.chars.len() {
            return Err("unexpected trailing characters in flow collection".to_owned());
        }
        Ok(value)
    }

    fn skip_ws(&mut self) {
        while self.peek().is_some_and(char::is_whitespace) {
            self.pos += 1;
        }
    }

    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }

    fn parse_value(&mut self) -> Result<YamlValue, String> {
        self.skip_ws();
        match self.peek() {
            Some('{') => self.parse_map(),
            Some('[') => self.parse_seq(),
            Some('"') | Some('\'') => Ok(YamlValue::String(self.parse_quoted()?)),
            Some(_) => {
                let start = self.pos;
                while let Some(ch) = self.peek() {
                    if matches!(ch, ',' | ']' | '}') {
                        break;
                    }
                    self.pos += 1;
                }
                let raw: String = self.chars[start..self.pos].iter().collect();
                parse_scalar(raw.trim(), 0).map_err(|err| err.to_string())
            }
            None => Err("unexpected end of flow collection".to_owned()),
        }
    }

    fn parse_map(&mut self) -> Result<YamlValue, String> {
        self.pos += 1;
        let mut entries = Vec::new();
        loop {
            self.skip_ws();
            if self.peek() == Some('}') {
                self.pos += 1;
                break;
            }
            if self.peek().is_none() {
                return Err("unterminated flow map".to_owned());
            }
            let key = match self.peek() {
                Some('"') | Some('\'') => self.parse_quoted()?,
                Some(_) => {
                    let start = self.pos;
                    while let Some(ch) = self.peek() {
                        if matches!(ch, ':' | ',' | '}') {
                            break;
                        }
                        self.pos += 1;
                    }
                    self.chars[start..self.pos]
                        .iter()
                        .collect::<String>()
                        .trim()
                        .to_owned()
                }
                None => return Err("unterminated flow map".to_owned()),
            };
            if key.is_empty() {
                return Err("empty key in flow map".to_owned());
            }
            self.skip_ws();
            if self.peek() != Some(':') {
                return Err(format!("expected `:` after flow map key `{key}`"));
            }
            self.pos += 1;
            let value = self.parse_value()?;
            entries.push((key, value));
            self.skip_ws();
            match self.peek() {
                Some(',') => {
                    self.pos += 1;
                }
                Some('}') => {
                    self.pos += 1;
                    break;
                }
                Some(ch) => {
                    return Err(format!("expected `,` or `}}` in flow map, found `{ch}`"));
                }
                None => return Err("unterminated flow map".to_owned()),
            }
        }
        Ok(YamlValue::Map(entries))
    }

    fn parse_seq(&mut self) -> Result<YamlValue, String> {
        self.pos += 1;
        let mut items = Vec::new();
        loop {
            self.skip_ws();
            if self.peek() == Some(']') {
                self.pos += 1;
                break;
            }
            if self.peek().is_none() {
                return Err("unterminated flow sequence".to_owned());
            }
            items.push(self.parse_value()?);
            self.skip_ws();
            match self.peek() {
                Some(',') => {
                    self.pos += 1;
                }
                Some(']') => {
                    self.pos += 1;
                    break;
                }
                Some(ch) => {
                    return Err(format!(
                        "expected `,` or `]` in flow sequence, found `{ch}`"
                    ));
                }
                None => return Err("unterminated flow sequence".to_owned()),
            }
        }
        Ok(YamlValue::Seq(items))
    }

    fn parse_quoted(&mut self) -> Result<String, String> {
        let quote = match self.peek() {
            Some('"') | Some('\'') => self.chars[self.pos],
            _ => return Err("expected quoted string".to_owned()),
        };
        self.pos += 1;
        let mut out = String::new();
        while let Some(ch) = self.peek() {
            self.pos += 1;
            if quote == '\'' {
                if ch == '\'' {
                    if self.peek() == Some('\'') {
                        self.pos += 1;
                        out.push('\'');
                    } else {
                        return Ok(out);
                    }
                } else {
                    out.push(ch);
                }
            } else if ch == '\\' {
                let Some(esc) = self.peek() else {
                    return Err("unterminated escape in quoted string".to_owned());
                };
                self.pos += 1;
                match esc {
                    '"' => out.push('"'),
                    '\\' => out.push('\\'),
                    '/' => out.push('/'),
                    'n' => out.push('\n'),
                    't' => out.push('\t'),
                    'r' => out.push('\r'),
                    'b' => out.push('\u{0008}'),
                    'f' => out.push('\u{000C}'),
                    'u' => {
                        let hex: String = self.chars.iter().skip(self.pos).take(4).collect();
                        if hex.len() != 4 || !hex.chars().all(|h| h.is_ascii_hexdigit()) {
                            return Err("invalid \\u escape".to_owned());
                        }
                        let code = u32::from_str_radix(&hex, 16)
                            .map_err(|_| "invalid \\u escape".to_owned())?;
                        let Some(ch) = char::from_u32(code) else {
                            return Err("invalid unicode escape".to_owned());
                        };
                        out.push(ch);
                        self.pos += 4;
                    }
                    other => out.push(other),
                }
            } else if ch == '"' {
                return Ok(out);
            } else {
                out.push(ch);
            }
        }
        Err("unterminated quoted string".to_owned())
    }
}
fn parse_scalar(raw: &str, line_no: usize) -> Result<YamlValue, AgentError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(YamlValue::Null);
    }
    let first = trimmed.chars().next().unwrap_or('\0');
    if first == '"' || first == '\'' {
        let mut parser = FlowParser::new(trimmed);
        let value = parser
            .parse_quoted()
            .map_err(|msg| yaml_err(line_no, msg))?;
        parser.skip_ws();
        if parser.pos != parser.chars.len() {
            return Err(yaml_err(
                line_no,
                "unexpected trailing characters after quoted string",
            ));
        }
        return Ok(YamlValue::String(value));
    }
    match trimmed {
        "~" | "null" | "Null" | "NULL" => Ok(YamlValue::Null),
        "true" | "True" | "TRUE" => Ok(YamlValue::Bool(true)),
        "false" | "False" | "FALSE" => Ok(YamlValue::Bool(false)),
        _ => {
            if let Ok(number) = trimmed.parse::<i64>() {
                return Ok(YamlValue::Int(number));
            }
            if (trimmed.contains('.') || trimmed.contains('e') || trimmed.contains('E'))
                && !trimmed.chars().any(char::is_whitespace)
                && let Ok(number) = trimmed.parse::<f64>()
                && number.is_finite()
            {
                return Ok(YamlValue::Float(number));
            }
            Ok(YamlValue::String(trimmed.to_owned()))
        }
    }
}

fn parse_flow(text: &str) -> Result<YamlValue, AgentError> {
    FlowParser::parse_all(text).map_err(|msg| yaml_err(0, msg))
}

fn parse_key(raw: &str, line_no: usize) -> Result<String, AgentError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(yaml_err(line_no, "empty mapping key"));
    }
    if matches!(trimmed.chars().next(), Some('"') | Some('\'')) {
        let mut parser = FlowParser::new(trimmed);
        let key = parser
            .parse_quoted()
            .map_err(|msg| yaml_err(line_no, msg))?;
        parser.skip_ws();
        if parser.pos != parser.chars.len() {
            return Err(yaml_err(
                line_no,
                "unexpected trailing characters in mapping key",
            ));
        }
        Ok(key)
    } else {
        Ok(trimmed.to_owned())
    }
}

fn split_key_value(line: &str) -> Option<(&str, &str)> {
    let chars: Vec<(usize, char)> = line.char_indices().collect();
    let mut quote: Option<char> = None;
    let mut i = 0usize;
    while i < chars.len() {
        let (idx, ch) = chars[i];
        match quote {
            Some('"') => {
                if ch == '\\' {
                    i += 2;
                    continue;
                }
                if ch == '"' {
                    quote = None;
                }
            }
            Some('\'') => {
                if ch == '\'' {
                    if chars.get(i + 1).is_some_and(|(_, next)| *next == '\'') {
                        i += 2;
                        continue;
                    }
                    quote = None;
                }
            }
            Some(_) => {}
            None => {
                if ch == '"' || ch == '\'' {
                    quote = Some(ch);
                } else if ch == ':' {
                    return Some((line[..idx].trim(), line[idx + 1..].trim()));
                }
            }
        }
        i += 1;
    }
    None
}

fn strip_indent_chars(raw: &str, mut cols: usize) -> String {
    let mut byte = 0usize;
    for (idx, ch) in raw.char_indices() {
        if cols == 0 {
            break;
        }
        if ch == ' ' {
            cols -= 1;
            byte = idx + ch.len_utf8();
        } else if ch == '\t' {
            cols = cols.saturating_sub(2);
            byte = idx + ch.len_utf8();
        } else {
            break;
        }
    }
    raw[byte..].to_owned()
}

fn next_content(lines: &[RawLine<'_>], mut idx: usize) -> Option<usize> {
    while idx < lines.len() {
        if !line_body(lines[idx].raw).is_empty() {
            return Some(idx);
        }
        idx += 1;
    }
    None
}

fn item_content_indent(raw: &str) -> usize {
    let mut cols = 0usize;
    let mut seen_dash = false;
    for ch in raw.chars() {
        if !seen_dash {
            match ch {
                ' ' => cols += 1,
                '\t' => cols += 2,
                '-' => {
                    seen_dash = true;
                    cols += 1;
                }
                _ => break,
            }
        } else {
            match ch {
                ' ' => cols += 1,
                '\t' => cols += 2,
                _ => break,
            }
        }
    }
    cols
}
struct YamlParser<'a> {
    lines: &'a [RawLine<'a>],
    idx: usize,
}

impl<'a> YamlParser<'a> {
    fn parse_document(&mut self) -> Result<Vec<(String, YamlValue)>, AgentError> {
        let Some(i) = next_content(self.lines, self.idx) else {
            return Ok(Vec::new());
        };
        self.idx = i;
        let line = self.lines[i];
        let body = line_body(line.raw).to_owned();
        if body == "-" || body.starts_with("- ") {
            return Err(yaml_err(
                line.line_no,
                "expected a mapping at the top level of frontmatter",
            ));
        }
        let map = self.parse_mapping(line.indent)?;
        if let Some(extra) = next_content(self.lines, self.idx) {
            return Err(yaml_err(
                self.lines[extra].line_no,
                "unexpected content after frontmatter mapping",
            ));
        }
        Ok(map)
    }

    fn parse_mapping(&mut self, indent: usize) -> Result<Vec<(String, YamlValue)>, AgentError> {
        let mut out = Vec::new();
        loop {
            let Some(i) = next_content(self.lines, self.idx) else {
                break;
            };
            let line = self.lines[i];
            if line.indent < indent {
                break;
            }
            if line.indent > indent {
                return Err(yaml_err(line.line_no, "unexpected indentation"));
            }
            let body = line_body(line.raw).to_owned();
            if body == "-" || body.starts_with("- ") {
                return Err(yaml_err(
                    line.line_no,
                    "unexpected sequence item inside mapping",
                ));
            }
            let Some((key_raw, value_raw)) = split_key_value(&body) else {
                return Err(yaml_err(line.line_no, "expected `key: value`"));
            };
            let key = parse_key(key_raw, line.line_no)?;
            let value_raw = value_raw.to_owned();
            self.idx = i + 1;
            let value = self.parse_value_after_key(&value_raw, line.indent, line.line_no)?;
            out.push((key, value));
        }
        Ok(out)
    }

    fn parse_value_after_key(
        &mut self,
        value_raw: &str,
        key_indent: usize,
        line_no: usize,
    ) -> Result<YamlValue, AgentError> {
        if value_raw.is_empty() {
            let Some(j) = next_content(self.lines, self.idx) else {
                return Ok(YamlValue::Null);
            };
            let next = self.lines[j];
            let next_body = line_body(next.raw).to_owned();
            if next.indent > key_indent {
                self.idx = j;
                return if next_body == "-" || next_body.starts_with("- ") {
                    self.parse_sequence(next.indent)
                } else {
                    Ok(YamlValue::Map(self.parse_mapping(next.indent)?))
                };
            }
            if next.indent == key_indent && (next_body == "-" || next_body.starts_with("- ")) {
                self.idx = j;
                return self.parse_sequence(key_indent);
            }
            return Ok(YamlValue::Null);
        }

        let first = value_raw.chars().next().unwrap_or('\0');
        if first == '|' || first == '>' {
            return self.parse_block_scalar(value_raw, key_indent, line_no);
        }
        if first == '{' || first == '[' {
            match scan_flow_line(value_raw) {
                FlowScan::Complete => {
                    return parse_flow(value_raw).map_err(|err| match err {
                        AgentError::InvalidFrontmatter { message, .. } => {
                            yaml_err(line_no, message)
                        }
                        other => other,
                    });
                }
                FlowScan::Trailing => {}
                FlowScan::Open => {
                    return Err(yaml_err(line_no, "unterminated flow collection"));
                }
                FlowScan::Invalid => {
                    return Err(yaml_err(line_no, "malformed flow collection"));
                }
            }
        }
        parse_scalar(value_raw, line_no)
    }
    fn parse_block_scalar(
        &mut self,
        header: &str,
        key_indent: usize,
        line_no: usize,
    ) -> Result<YamlValue, AgentError> {
        let header = header.trim();
        let mut chars = header.chars();
        let style = chars.next().unwrap_or('|');
        let mut keep_trailing = false;
        for ch in chars {
            match ch {
                '-' => {}
                '+' => keep_trailing = true,
                c if c.is_ascii_digit() => {}
                c if c.is_whitespace() => {}
                _ => return Err(yaml_err(line_no, "invalid block scalar header")),
            }
        }
        let mut collected: Vec<(String, bool)> = Vec::new();
        let mut cursor = self.idx;
        let mut base_indent: Option<usize> = None;
        while cursor < self.lines.len() {
            let line = self.lines[cursor];
            let is_blank = line.raw.trim().is_empty();
            if !is_blank && line.indent <= key_indent {
                break;
            }
            if is_blank {
                collected.push((String::new(), true));
            } else {
                let base = *base_indent.get_or_insert(line.indent);
                let text = strip_indent_chars(line.raw, base.min(line.indent));
                collected.push((text, false));
            }
            cursor += 1;
        }
        self.idx = cursor;
        if !keep_trailing {
            while collected.last().is_some_and(|(_, blank)| *blank) {
                collected.pop();
            }
        }
        let content = if style == '>' {
            let mut out = String::new();
            for (idx, (text, blank)) in collected.iter().enumerate() {
                if *blank {
                    out.push('\n');
                } else {
                    if idx > 0 && !out.is_empty() && !out.ends_with('\n') {
                        out.push(' ');
                    }
                    out.push_str(text.trim_end());
                }
            }
            out
        } else {
            collected
                .iter()
                .map(|(text, _)| text.as_str())
                .collect::<Vec<_>>()
                .join("\n")
        };
        Ok(YamlValue::String(content))
    }

    fn parse_sequence(&mut self, indent: usize) -> Result<YamlValue, AgentError> {
        let mut items = Vec::new();
        loop {
            let Some(i) = next_content(self.lines, self.idx) else {
                break;
            };
            let line = self.lines[i];
            if line.indent < indent {
                break;
            }
            if line.indent > indent {
                return Err(yaml_err(line.line_no, "unexpected indentation in sequence"));
            }
            let body = line_body(line.raw).to_owned();
            if !(body == "-" || body.starts_with("- ")) {
                break;
            }
            let rest = body[1..].trim_start().to_owned();
            let content_indent = item_content_indent(line.raw);
            self.idx = i + 1;
            if rest.is_empty() {
                let Some(j) = next_content(self.lines, self.idx) else {
                    items.push(YamlValue::Null);
                    continue;
                };
                let next = self.lines[j];
                if next.indent > indent {
                    let next_body = line_body(next.raw).to_owned();
                    self.idx = j;
                    let value = if next_body == "-" || next_body.starts_with("- ") {
                        self.parse_sequence(next.indent)?
                    } else {
                        YamlValue::Map(self.parse_mapping(next.indent)?)
                    };
                    items.push(value);
                } else {
                    items.push(YamlValue::Null);
                }
                continue;
            }
            if !rest.starts_with('{') && !rest.starts_with('[') {
                if let Some((key_raw, value_raw)) = split_key_value(&rest) {
                    let key = parse_key(key_raw, line.line_no)?;
                    let value_raw = value_raw.to_owned();
                    let first_value =
                        self.parse_value_after_key(&value_raw, content_indent, line.line_no)?;
                    let mut entries = vec![(key, first_value)];
                    loop {
                        let Some(j) = next_content(self.lines, self.idx) else {
                            break;
                        };
                        let next = self.lines[j];
                        if next.indent <= indent {
                            break;
                        }
                        if next.indent != content_indent {
                            return Err(yaml_err(
                                next.line_no,
                                "unexpected indentation in sequence mapping item",
                            ));
                        }
                        self.idx = j;
                        let extra = self.parse_mapping(content_indent)?;
                        entries.extend(extra);
                        break;
                    }
                    items.push(YamlValue::Map(entries));
                    continue;
                }
            }
            let value = self.parse_inline_item_value(&rest, indent, line.line_no)?;
            items.push(value);
        }
        Ok(YamlValue::Seq(items))
    }
    fn parse_inline_item_value(
        &mut self,
        rest: &str,
        seq_indent: usize,
        line_no: usize,
    ) -> Result<YamlValue, AgentError> {
        let first = rest.chars().next().unwrap_or('\0');
        if first == '|' || first == '>' {
            return self.parse_block_scalar(rest, seq_indent, line_no);
        }
        if first == '{' || first == '[' {
            match scan_flow_line(rest) {
                FlowScan::Complete => {
                    return parse_flow(rest).map_err(|err| match err {
                        AgentError::InvalidFrontmatter { message, .. } => {
                            yaml_err(line_no, message)
                        }
                        other => other,
                    });
                }
                FlowScan::Trailing => {}
                FlowScan::Open => {
                    return Err(yaml_err(line_no, "unterminated flow collection"));
                }
                FlowScan::Invalid => {
                    return Err(yaml_err(line_no, "malformed flow collection"));
                }
            }
        }
        parse_scalar(rest, line_no)
    }
}

fn parse_yaml_frontmatter(
    front: &str,
    start_line: usize,
) -> Result<Vec<(String, YamlValue)>, AgentError> {
    let lines = make_lines(front, start_line);
    let mut parser = YamlParser {
        lines: &lines,
        idx: 0,
    };
    parser.parse_document()
}
fn split_markdown(raw: &str) -> Result<(String, String), AgentError> {
    let raw = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    if raw.trim().is_empty() {
        return Err(AgentError::EmptyDocument);
    }
    let lines: Vec<&str> = raw.lines().collect();
    let first = lines.first().map(|line| line.trim()).unwrap_or("");
    if first == "---" {
        let Some(relative_end) = lines[1..]
            .iter()
            .position(|line| matches!(line.trim(), "---" | "..."))
        else {
            return Err(AgentError::UnterminatedFrontmatter);
        };
        let end = 1 + relative_end;
        let front = lines[1..end].join("\n");
        let body = lines[end + 1..].join("\n");
        Ok((front, body))
    } else {
        Ok((String::new(), raw.to_owned()))
    }
}

/// Parses a markdown agent document using `fallback_name` when frontmatter has no `name`.
pub fn parse_custom_agent(
    fallback_name: &str,
    raw: &str,
    source: Option<PathBuf>,
) -> Result<CustomAgent, AgentError> {
    parse_custom_agent_with_mode(fallback_name, raw, source, None)
}

fn parse_custom_agent_with_mode(
    fallback_name: &str,
    raw: &str,
    source: Option<PathBuf>,
    forced_mode: Option<AgentMode>,
) -> Result<CustomAgent, AgentError> {
    let (front, body) = split_markdown(raw)?;
    let entries = if front.trim().is_empty() {
        Vec::new()
    } else {
        parse_yaml_frontmatter(&front, 2)?
    };
    let mut fields = Vec::with_capacity(entries.len());
    for (key, value) in entries {
        fields.push((key, value.into_json()?));
    }
    build_custom_agent(
        Some(fallback_name),
        &fields,
        forced_mode,
        source,
        Some(body.as_str()),
    )
}

fn is_known_agent_key(key: &str) -> bool {
    matches!(
        key,
        "name"
            | "description"
            | "mode"
            | "model"
            | "variant"
            | "temperature"
            | "top_p"
            | "prompt"
            | "system"
            | "tools"
            | "permission"
            | "permissions"
            | "hidden"
            | "disable"
            | "disabled"
            | "steps"
            | "maxSteps"
            | "max_steps"
            | "color"
            | "options"
    )
}

fn invalid_field(field: &str, message: impl Into<String>) -> AgentError {
    AgentError::InvalidField {
        field: field.to_owned(),
        message: message.into(),
    }
}

fn field_string(value: &Value, field: &str) -> Result<String, AgentError> {
    value
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| invalid_field(field, "expected a string"))
}

fn parse_bool_value(value: &Value, field: &str) -> Result<bool, AgentError> {
    value
        .as_bool()
        .ok_or_else(|| invalid_field(field, "expected a boolean"))
}

fn parse_finite_number(value: &Value, field: &str) -> Result<f64, AgentError> {
    value
        .as_f64()
        .filter(|number| number.is_finite())
        .ok_or_else(|| invalid_field(field, "expected a finite number"))
}

fn parse_positive_int(value: &Value, field: &str) -> Result<u64, AgentError> {
    value
        .as_u64()
        .filter(|number| *number > 0)
        .ok_or_else(|| invalid_field(field, "expected a positive integer"))
}

fn parse_mode_value(value: &Value, field: &str) -> Result<AgentMode, AgentError> {
    let raw = value
        .as_str()
        .ok_or_else(|| invalid_field(field, "expected a string"))?;
    AgentMode::parse(raw).ok_or_else(|| {
        invalid_field(
            field,
            format!("expected primary, subagent, or all; got `{raw}`"),
        )
    })
}

fn parse_model_value(value: &Value, field: &str) -> Result<AgentModel, AgentError> {
    if let Some(raw) = value.as_str() {
        return AgentModel::parse_short(raw)
            .ok_or_else(|| invalid_field(field, format!("invalid model reference `{raw}`")));
    }
    let Some(object) = value.as_object() else {
        return Err(invalid_field(field, "expected a string or mapping"));
    };
    let provider = object
        .get("providerID")
        .or_else(|| object.get("provider"))
        .ok_or_else(|| invalid_field(field, "missing `provider`/`providerID`"))?
        .as_str()
        .ok_or_else(|| invalid_field(field, "`provider` must be a string"))?;
    let model = object
        .get("model")
        .or_else(|| object.get("modelID"))
        .ok_or_else(|| invalid_field(field, "missing `model`/`modelID`"))?
        .as_str()
        .ok_or_else(|| invalid_field(field, "`model` must be a string"))?;
    let variant = match object.get("variant") {
        None | Some(Value::Null) => None,
        Some(Value::String(value)) => Some(value.as_str()),
        Some(_) => return Err(invalid_field(field, "`variant` must be a string")),
    };
    AgentModel::from_parts(provider, model, variant)
        .ok_or_else(|| invalid_field(field, "invalid provider/model/variant"))
}
fn parse_tools_value(value: &Value) -> Result<BTreeMap<String, bool>, AgentError> {
    let object = value
        .as_object()
        .ok_or_else(|| invalid_field("tools", "expected a mapping of tool names to booleans"))?;
    let mut tools = BTreeMap::new();
    for (name, enabled) in object {
        let enabled = enabled.as_bool().ok_or_else(|| {
            invalid_field("tools", format!("tool `{name}` must map to a boolean"))
        })?;
        tools.insert(name.clone(), enabled);
    }
    Ok(tools)
}

fn is_permission_action(action: &str) -> bool {
    matches!(action, "allow" | "deny" | "ask")
}

fn parse_legacy_permission(value: &Value, field: &str) -> Result<Value, AgentError> {
    match value {
        Value::String(action) => {
            if !is_permission_action(action) {
                return Err(invalid_field(
                    field,
                    format!("expected allow, deny, or ask; got `{action}`"),
                ));
            }
            Ok(value.clone())
        }
        Value::Object(rules) => {
            for (tool, rule) in rules {
                match rule {
                    Value::String(action) => {
                        if !is_permission_action(action) {
                            return Err(invalid_field(
                                field,
                                format!("permission `{tool}` has invalid action `{action}`"),
                            ));
                        }
                    }
                    Value::Object(patterns) => {
                        for (pattern, action) in patterns {
                            let Some(action) = action.as_str() else {
                                return Err(invalid_field(
                                    field,
                                    format!(
                                        "permission `{tool}` pattern `{pattern}` must be a string"
                                    ),
                                ));
                            };
                            if !is_permission_action(action) {
                                return Err(invalid_field(
                                    field,
                                    format!(
                                        "permission `{tool}` pattern `{pattern}` has invalid action `{action}`"
                                    ),
                                ));
                            }
                        }
                    }
                    _ => {
                        return Err(invalid_field(
                            field,
                            format!("permission `{tool}` must be an action or pattern mapping"),
                        ));
                    }
                }
            }
            Ok(value.clone())
        }
        _ => Err(invalid_field(
            field,
            "expected an action string or permission mapping",
        )),
    }
}

fn parse_native_permissions(value: &Value, field: &str) -> Result<Value, AgentError> {
    let Some(rules) = value.as_array() else {
        return Err(invalid_field(
            field,
            "expected an array of permission rules",
        ));
    };
    for (index, rule) in rules.iter().enumerate() {
        let Some(object) = rule.as_object() else {
            return Err(invalid_field(
                field,
                format!("permission rule {index} must be a mapping"),
            ));
        };
        for key in ["action", "resource", "effect"] {
            if !object.get(key).is_some_and(Value::is_string) {
                return Err(invalid_field(
                    field,
                    format!("permission rule {index} requires string `{key}`"),
                ));
            }
        }
        if let Some(effect) = object.get("effect").and_then(Value::as_str)
            && !is_permission_action(effect)
        {
            return Err(invalid_field(
                field,
                format!("permission rule {index} has invalid effect `{effect}`"),
            ));
        }
    }
    Ok(value.clone())
}

fn resolve_prompt(body: Option<&str>, frontmatter: Option<String>) -> Option<String> {
    if let Some(body) = body {
        let trimmed = body.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_owned());
        }
    }
    frontmatter.and_then(|prompt| {
        let trimmed = prompt.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_owned())
        }
    })
}
fn build_custom_agent(
    fallback_name: Option<&str>,
    fields: &[(String, Value)],
    forced_mode: Option<AgentMode>,
    source: Option<PathBuf>,
    body_prompt: Option<&str>,
) -> Result<CustomAgent, AgentError> {
    let mut explicit_name: Option<String> = None;
    let mut description = None;
    let mut mode = AgentMode::Primary;
    let mut model: Option<AgentModel> = None;
    let mut legacy_variant: Option<String> = None;
    let mut temperature = None;
    let mut top_p = None;
    let mut legacy_prompt: Option<String> = None;
    let mut native_system: Option<String> = None;
    let mut tools = BTreeMap::new();
    let mut legacy_permission: Option<Value> = None;
    let mut native_permissions: Option<Value> = None;
    let mut hidden = false;
    let mut disable_flag: Option<bool> = None;
    let mut disabled_flag: Option<bool> = None;
    let mut steps: Option<u64> = None;
    let mut max_steps: Option<u64> = None;
    let mut color: Option<String> = None;
    let mut options: BTreeMap<String, Value> = BTreeMap::new();

    for (key, value) in fields {
        match key.as_str() {
            "name" => {
                let name = field_string(value, key)?;
                validate_agent_name(&name)?;
                explicit_name = Some(name);
            }
            "description" => description = Some(field_string(value, key)?),
            "mode" => {
                let parsed = parse_mode_value(value, key)?;
                if forced_mode.is_none() {
                    mode = parsed;
                }
            }
            "model" => model = Some(parse_model_value(value, key)?),
            "variant" => legacy_variant = Some(field_string(value, key)?),
            "temperature" => temperature = Some(parse_finite_number(value, key)?),
            "top_p" => top_p = Some(parse_finite_number(value, key)?),
            "prompt" => legacy_prompt = Some(field_string(value, key)?),
            "system" => native_system = Some(field_string(value, key)?),
            "tools" => tools = parse_tools_value(value)?,
            "permission" => legacy_permission = Some(parse_legacy_permission(value, key)?),
            "permissions" => native_permissions = Some(parse_native_permissions(value, key)?),
            "hidden" => hidden = parse_bool_value(value, key)?,
            "disable" => disable_flag = Some(parse_bool_value(value, key)?),
            "disabled" => disabled_flag = Some(parse_bool_value(value, key)?),
            "steps" => steps = Some(parse_positive_int(value, key)?),
            "maxSteps" | "max_steps" => max_steps = Some(parse_positive_int(value, key)?),
            "color" => {
                let value = field_string(value, key)?;
                let trimmed = value.trim();
                if !trimmed.is_empty() {
                    color = Some(trimmed.to_owned());
                }
            }
            "options" => {
                let Some(object) = value.as_object() else {
                    return Err(invalid_field("options", "expected a mapping"));
                };
                for (option_key, option_value) in object {
                    options.insert(option_key.clone(), option_value.clone());
                }
            }
            _ => {}
        }
    }

    if let Some(model) = model.as_mut()
        && model.variant.is_none()
        && let Some(variant) = legacy_variant.as_deref()
        && !variant.is_empty()
        && !variant.contains('#')
    {
        model.variant = Some(variant.to_owned());
    }

    for (key, value) in fields {
        if !is_known_agent_key(key) {
            options.insert(key.clone(), value.clone());
        }
    }

    let name = if let Some(name) = explicit_name {
        name
    } else if let Some(fallback) = fallback_name {
        validate_agent_name(fallback)?;
        fallback.to_owned()
    } else {
        return Err(AgentError::InvalidName("missing agent name".to_owned()));
    };

    let prompt = resolve_prompt(body_prompt, native_system.or(legacy_prompt));
    let permission = native_permissions.or(legacy_permission);
    let disabled = disabled_flag.or(disable_flag).unwrap_or(false);
    let steps = steps.or(max_steps);

    Ok(CustomAgent {
        name,
        description,
        mode: forced_mode.unwrap_or(mode),
        model,
        temperature,
        top_p,
        prompt,
        tools,
        permission,
        hidden,
        disabled,
        steps,
        color,
        source,
        options,
    })
}
/// Default OpenCode user config directory (`$XDG_CONFIG_HOME/opencode` or `~/.config/opencode`).
pub fn default_opencode_config_dir() -> Option<PathBuf> {
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME")
        && !xdg.is_empty()
    {
        return Some(PathBuf::from(xdg).join("opencode"));
    }
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))?;
    if home.is_empty() {
        return None;
    }
    Some(PathBuf::from(home).join(".config").join("opencode"))
}

fn collect_markdown_files(dir: &Path, visited: &mut HashSet<PathBuf>, files: &mut Vec<PathBuf>) {
    let Ok(canonical) = std::fs::canonicalize(dir) else {
        return;
    };
    if !visited.insert(canonical) {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries.flatten().map(|entry| entry.path()).collect();
    paths.sort();
    for path in paths {
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if name == "node_modules" || name == ".git" {
            continue;
        }
        let Ok(metadata) = std::fs::metadata(&path) else {
            continue;
        };
        if metadata.is_dir() {
            collect_markdown_files(&path, visited, files);
        } else if metadata.is_file()
            && path
                .extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| ext.eq_ignore_ascii_case("md"))
        {
            if name.starts_with('.') {
                continue;
            }
            files.push(path);
        }
    }
}

fn path_derived_agent_name(subdir_root: &Path, file: &Path) -> Option<String> {
    let relative = file.strip_prefix(subdir_root).ok()?;
    let mut components: Vec<String> = relative
        .components()
        .filter_map(|component| match component {
            Component::Normal(part) => part.to_str().map(str::to_owned),
            _ => None,
        })
        .collect();
    let last = components.last_mut()?;
    if !last.to_ascii_lowercase().ends_with(".md") {
        return None;
    }
    last.truncate(last.len().saturating_sub(3));
    sanitize_relative_agent_name(&components.join("/"))
}

fn scan_config_root(
    config_dir: &Path,
    report: &mut AgentDiscoveryReport,
    by_name: &mut BTreeMap<String, CustomAgent>,
) {
    for subdir in AGENT_SUBDIRS {
        let root = config_dir.join(subdir);
        if !root.is_dir() {
            continue;
        }
        let mut files = Vec::new();
        let mut visited = HashSet::new();
        collect_markdown_files(&root, &mut visited, &mut files);
        files.sort();
        let forced_mode = if subdir == "mode" || subdir == "modes" {
            Some(AgentMode::Primary)
        } else {
            None
        };
        for path in files {
            let Some(path_name) = path_derived_agent_name(&root, &path) else {
                continue;
            };
            let raw = match std::fs::read_to_string(&path) {
                Ok(raw) => raw,
                Err(err) => {
                    report.issues.push(AgentDiscoveryIssue {
                        kind: AgentIssueKind::IoError,
                        name: Some(path_name),
                        source: Some(path),
                        message: err.to_string(),
                    });
                    continue;
                }
            };
            match parse_custom_agent_with_mode(&path_name, &raw, Some(path.clone()), forced_mode) {
                Ok(agent) => {
                    let issue_kind = AgentIssueKind::DuplicateName;
                    let previous = by_name
                        .get(&agent.name)
                        .and_then(|prev| prev.source.clone());
                    if let Some(previous) = previous {
                        let previous_label = previous.display().to_string();
                        report.issues.push(AgentDiscoveryIssue {
                            kind: issue_kind,
                            name: Some(agent.name.clone()),
                            source: Some(path.clone()),
                            message: format!(
                                "agent `{}` from {} overrides {}",
                                agent.name,
                                path.display(),
                                previous_label
                            ),
                        });
                    }
                    by_name.insert(agent.name.clone(), agent);
                }
                Err(err) => {
                    let kind = if matches!(err, AgentError::InvalidName(_)) {
                        AgentIssueKind::InvalidName
                    } else {
                        AgentIssueKind::ParseError
                    };
                    report.issues.push(AgentDiscoveryIssue {
                        kind,
                        name: Some(path_name),
                        source: Some(path),
                        message: err.to_string(),
                    });
                }
            }
        }
    }
}
/// Discovers custom agents from project/user Vikram roots and compatible OpenCode roots.
///
/// Uses `$VIKRAM_HOME` (or `~/.vikram`) and the host OpenCode config directory
/// (`$XDG_CONFIG_HOME/opencode` or `~/.config/opencode`).
pub fn discover_custom_agents(workspace: &Path) -> Vec<CustomAgent> {
    discover_custom_agents_report(workspace).agents
}

/// Discovers custom agents using an explicit Vikram home for tests/hermetic callers.
///
/// Passing an explicit home does not read the host OpenCode user config directory;
/// use [`discover_custom_agents_with_roots`] to supply both explicitly.
pub fn discover_custom_agents_with_home(
    workspace: &Path,
    vikram_home: Option<&Path>,
) -> Vec<CustomAgent> {
    discover_custom_agents_report_with_home(workspace, vikram_home).agents
}

/// Discovers custom agents from explicit roots.
///
/// Project root precedence is Vikram `.vikram` over OpenCode `.opencode`; user
/// precedence is Vikram `vikram_home` over OpenCode `opencode_config_home`.
pub fn discover_custom_agents_with_roots(
    workspace: &Path,
    vikram_home: Option<&Path>,
    opencode_config_home: Option<&Path>,
) -> Vec<CustomAgent> {
    discover_custom_agents_report_with_roots(workspace, vikram_home, opencode_config_home).agents
}

/// Same as [`discover_custom_agents`] but also returns skipped/shadowed issues.
pub fn discover_custom_agents_report(workspace: &Path) -> AgentDiscoveryReport {
    let vikram_home = vikram_providers::vikram_home_dir();
    let opencode_home = default_opencode_config_dir();
    discover_custom_agents_report_with_roots(
        workspace,
        vikram_home.as_deref(),
        opencode_home.as_deref(),
    )
}
/// Same as [`discover_custom_agents_with_home`] but also returns issues.
pub fn discover_custom_agents_report_with_home(
    workspace: &Path,
    vikram_home: Option<&Path>,
) -> AgentDiscoveryReport {
    discover_custom_agents_report_with_roots(workspace, vikram_home, None)
}

/// Same as [`discover_custom_agents_with_roots`] but also returns issues.
pub fn discover_custom_agents_report_with_roots(
    workspace: &Path,
    vikram_home: Option<&Path>,
    opencode_config_home: Option<&Path>,
) -> AgentDiscoveryReport {
    let mut report = AgentDiscoveryReport::default();
    let mut by_name: BTreeMap<String, CustomAgent> = BTreeMap::new();

    if let Some(home) = opencode_config_home {
        scan_config_root(home, &mut report, &mut by_name);
    }
    if let Some(home) = vikram_home {
        scan_config_root(home, &mut report, &mut by_name);
    }
    scan_config_root(&workspace.join(".opencode"), &mut report, &mut by_name);
    scan_config_root(&workspace.join(".vikram"), &mut report, &mut by_name);

    report.agents = by_name.into_values().collect();
    report
}
/// Parses config-defined agents from a JSON config object.
///
/// Supports the current `agents` map plus legacy `agent` and `mode` maps, merged
/// in that order (later wins). Returned agents include disabled entries so a
/// caller can use them to suppress lower-precedence definitions.
pub fn parse_config_agents(config: &Value) -> Result<Vec<CustomAgent>, AgentError> {
    let Some(root) = config.as_object() else {
        return Err(AgentError::InvalidConfig(
            "config root must be an object".to_owned(),
        ));
    };
    let mut by_name: BTreeMap<String, CustomAgent> = BTreeMap::new();
    for (section, forced_mode) in [
        ("agent", None),
        ("mode", Some(AgentMode::Primary)),
        ("agents", None),
    ] {
        let Some(section_value) = root.get(section) else {
            continue;
        };
        let Some(map) = section_value.as_object() else {
            return Err(AgentError::InvalidConfig(format!(
                "`{section}` must be an object"
            )));
        };
        for (name, agent_value) in map {
            validate_agent_name(name)?;
            let Some(object) = agent_value.as_object() else {
                return Err(AgentError::InvalidConfig(format!(
                    "agent `{name}` must be an object"
                )));
            };
            let fields: Vec<(String, Value)> = object
                .iter()
                .filter(|(key, _)| key.as_str() != "name")
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect();
            let agent = build_custom_agent(Some(name), &fields, forced_mode, None, None)?;
            by_name.insert(agent.name.clone(), agent);
        }
    }
    Ok(by_name.into_values().collect())
}

/// Deduplicated collection of custom agents keyed by name.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AgentRegistry {
    pub agents: BTreeMap<String, CustomAgent>,
}

impl AgentRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Builds a registry from agents in precedence order (later wins).
    ///
    /// Disabled entries remove/suppress the same-named entry instead of being stored.
    pub fn from_agents<I>(agents: I) -> Self
    where
        I: IntoIterator<Item = CustomAgent>,
    {
        let mut registry = Self::new();
        for agent in agents {
            let _ = registry.insert(agent);
        }
        registry
    }

    /// Builds a registry from a JSON config value's `agents` map.
    pub fn from_config_value(config: &Value) -> Result<Self, AgentError> {
        let agents = parse_config_agents(config)?;
        let mut registry = Self::new();
        for agent in agents {
            registry.insert(agent)?;
        }
        Ok(registry)
    }

    /// Validates and inserts one agent. Disabled agents remove an existing entry.
    pub fn insert(&mut self, agent: CustomAgent) -> Result<(), AgentError> {
        validate_agent_name(&agent.name)?;
        if agent.disabled {
            self.agents.remove(&agent.name);
        } else {
            self.agents.insert(agent.name.clone(), agent);
        }
        Ok(())
    }

    /// Merges config-defined agents on top of this registry (config wins).
    pub fn merge_config_value(&mut self, config: &Value) -> Result<(), AgentError> {
        for agent in parse_config_agents(config)? {
            self.insert(agent)?;
        }
        Ok(())
    }

    /// Looks up an active agent by exact name.
    pub fn get(&self, name: &str) -> Option<&CustomAgent> {
        self.agents.get(name).filter(|agent| !agent.disabled)
    }

    /// Alias for [`AgentRegistry::get`].
    pub fn resolve(&self, name: &str) -> Option<&CustomAgent> {
        self.get(name)
    }

    /// All active agents sorted by name (includes hidden entries).
    pub fn list_all(&self) -> Vec<&CustomAgent> {
        self.agents
            .values()
            .filter(|agent| !agent.disabled)
            .collect()
    }

    /// Active agents selectable as primary (mode `primary` or `all`, not hidden).
    pub fn list_primary(&self) -> Vec<&CustomAgent> {
        self.list_all()
            .into_iter()
            .filter(|agent| !agent.hidden && agent.mode.is_primary())
            .collect()
    }

    /// Active agents available as subagents (mode `subagent` or `all`, not hidden).
    pub fn list_subagent(&self) -> Vec<&CustomAgent> {
        self.list_all()
            .into_iter()
            .filter(|agent| !agent.hidden && agent.mode.is_subagent())
            .collect()
    }

    /// Validates names and key/name consistency of every stored agent.
    pub fn validate(&self) -> Result<(), AgentError> {
        for (key, agent) in &self.agents {
            validate_agent_name(key)?;
            if key != &agent.name {
                return Err(AgentError::InvalidName(format!(
                    "registry key `{key}` does not match agent name `{}`",
                    agent.name
                )));
            }
            if agent.disabled {
                return Err(AgentError::InvalidConfig(format!(
                    "disabled agent `{key}` must not be stored in the registry"
                )));
            }
        }
        Ok(())
    }
}
/// Validates a slice of agents, reporting invalid names and duplicate names.
pub fn validate_agents(agents: &[CustomAgent]) -> Vec<AgentDiscoveryIssue> {
    let mut issues = Vec::new();
    let mut seen: BTreeMap<&str, &CustomAgent> = BTreeMap::new();
    for agent in agents {
        if let Err(err) = validate_agent_name(&agent.name) {
            issues.push(AgentDiscoveryIssue {
                kind: AgentIssueKind::InvalidName,
                name: Some(agent.name.clone()),
                source: agent.source.clone(),
                message: err.to_string(),
            });
        }
        if let Some(previous) = seen.insert(agent.name.as_str(), agent) {
            issues.push(AgentDiscoveryIssue {
                kind: AgentIssueKind::DuplicateName,
                name: Some(agent.name.clone()),
                source: agent.source.clone(),
                message: format!(
                    "duplicate agent `{}` shadows {}",
                    agent.name,
                    previous
                        .source
                        .as_ref()
                        .map(|path| path.display().to_string())
                        .unwrap_or_else(|| "config definition".to_owned())
                ),
            });
        }
    }
    issues
}

/// Discovers custom agents and compiles them into an active registry.
pub fn discover_agent_registry(workspace: &Path) -> AgentRegistry {
    AgentRegistry::from_agents(discover_custom_agents(workspace))
}

/// Discovers custom agents using an explicit Vikram home and returns a registry.
pub fn discover_agent_registry_with_home(
    workspace: &Path,
    vikram_home: Option<&Path>,
) -> AgentRegistry {
    AgentRegistry::from_agents(discover_custom_agents_with_home(workspace, vikram_home))
}

/// Discovers markdown agents and optionally overlays config-defined agents.
///
/// The config overlay has the highest precedence; a disabled config entry
/// suppresses the same-named markdown agent.
pub fn discover_agent_registry_with_roots(
    workspace: &Path,
    vikram_home: Option<&Path>,
    opencode_config_home: Option<&Path>,
    config: Option<&Value>,
) -> Result<AgentRegistry, AgentError> {
    let report =
        discover_custom_agents_report_with_roots(workspace, vikram_home, opencode_config_home);
    let mut registry = AgentRegistry::from_agents(report.agents);
    if let Some(config) = config {
        registry.merge_config_value(config)?;
    }
    registry.validate()?;
    Ok(registry)
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_nested_yaml_mappings_and_sequences() {
        let front = "\
model:
  providerID: example
  model: chat
  variant: high
tools:
  read: true
  '*': false
permission:
  '*': allow
  edit:
    '*': deny
    '*.rs': allow
permissions:
  - action: edit
    resource: '*'
    effect: deny
options:
  request:
    headers:
      x-agent: native
description: Review changes. Keywords: review
";
        let entries = parse_yaml_frontmatter(front, 2).unwrap();
        let map: BTreeMap<_, _> = entries
            .into_iter()
            .map(|(key, value)| (key, value.into_json().unwrap()))
            .collect();
        assert_eq!(
            map["description"],
            Value::String("Review changes. Keywords: review".into())
        );
        assert_eq!(map["model"]["providerID"], Value::String("example".into()));
        assert_eq!(map["tools"]["*"], Value::Bool(false));
        assert_eq!(
            map["permission"]["edit"]["*.rs"],
            Value::String("allow".into())
        );
        assert_eq!(
            map["permissions"][0]["effect"],
            Value::String("deny".into())
        );
        assert_eq!(
            map["options"]["request"]["headers"]["x-agent"],
            Value::String("native".into())
        );
    }

    #[test]
    fn parses_flow_collections_and_quoted_scalars() {
        let front = "model: { providerID: example, model: chat, variant: high }\n\
permissions: [{ action: edit, resource: \"*\", effect: deny }]\n\
description: 'It''s quoted # not comment' # trailing comment\n";
        let entries = parse_yaml_frontmatter(front, 2).unwrap();
        let map: BTreeMap<_, _> = entries
            .into_iter()
            .map(|(key, value)| (key, value.into_json().unwrap()))
            .collect();
        assert_eq!(map["model"]["model"], Value::String("chat".into()));
        assert_eq!(map["permissions"][0]["resource"], Value::String("*".into()));
        assert_eq!(
            map["description"],
            Value::String("It's quoted # not comment".into())
        );
    }

    #[test]
    fn model_short_and_validation() {
        let parsed = AgentModel::parse_short("openrouter/openai/gpt-5#high").unwrap();
        assert_eq!(parsed.provider, "openrouter");
        assert_eq!(parsed.model, "openai/gpt-5");
        assert_eq!(parsed.variant.as_deref(), Some("high"));
        assert_eq!(parsed.as_short(), "openrouter/openai/gpt-5#high");
        assert!(AgentModel::parse_short("missing-provider").is_none());
        assert!(AgentModel::parse_short("provider/model#").is_none());

        assert!(validate_agent_name("team/helper").is_ok());
        assert!(validate_agent_name("reviewer-2").is_ok());
        assert!(validate_agent_name("Bad Name").is_err());
        assert!(validate_agent_name("../escape").is_err());
        assert!(validate_agent_name("").is_err());
    }
}
