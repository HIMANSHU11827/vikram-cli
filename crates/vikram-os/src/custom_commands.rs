//! Custom slash command discovery (`.vikram/commands/*.md`) and `vikram usage`
//! token aggregation and formatting.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write as _;
use std::path::{Component, Path, PathBuf};
use vikram_kernel::{
    CommandModelSelection, EventMsg, KernelError, KernelStore, TokenPrice, TokenUsage,
    estimate_cost_usd, expand_command_template,
};
use vikram_providers::vikram_home_dir;
use vikram_runtime::config_schema::{CommandConfig, ModelSelection};

/// A discovered markdown-backed custom slash command (`/name`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CustomSlashCommand {
    pub name: String,
    pub description: String,
    pub template: String,
    pub source: PathBuf,
    pub agent: Option<String>,
    pub model: Option<String>,
    pub subagent: Option<bool>,
}

/// Discovers custom slash commands from markdown files in
/// `<workspace>/.vikram/{command,commands}/**/*.md` and
/// `$VIKRAM_HOME/{command,commands}/**/*.md` (default `~/.vikram/...`), plus
/// named entries from the top-level `commands` map in layered config.
///
/// Precedence (highest last): config entries override user markdown commands,
/// and project markdown commands override both. Project config layers are only
/// read when the workspace is trusted. Results are sorted alphabetically by `name`.
pub fn discover_custom_commands(workspace: &Path) -> Vec<CustomSlashCommand> {
    let home = vikram_home_dir();
    let config = vikram_runtime::Config::load_in_workspace(workspace).ok();
    discover_custom_commands_inner(workspace, home.as_deref(), config.as_ref())
}

/// Discovers custom slash commands using an explicit optional `vikram_home`
/// directory. Config layers are loaded deterministically from that home, the
/// workspace's ancestor `.vikram/config.json[c]` files (still trust-gated),
/// without process system or `VIKRAM_CONFIG` layers.
pub fn discover_custom_commands_with_home(
    workspace: &Path,
    vikram_home: Option<&Path>,
) -> Vec<CustomSlashCommand> {
    let config = vikram_home.and_then(|home| {
        let options = vikram_runtime::config_layers::DiscoveryOptions::for_workspace(
            workspace.to_path_buf(),
            home.to_path_buf(),
        );
        let sources = vikram_runtime::config_layers::discover_sources(&options);
        vikram_runtime::Config::load_from_layers(&sources).ok()
    });
    discover_custom_commands_inner(workspace, vikram_home, config.as_ref())
}

fn discover_custom_commands_inner(
    workspace: &Path,
    vikram_home: Option<&Path>,
    config: Option<&vikram_runtime::Config>,
) -> Vec<CustomSlashCommand> {
    let mut by_name: BTreeMap<String, CustomSlashCommand> = BTreeMap::new();

    if let Some(home) = vikram_home {
        scan_config_root(home, &mut by_name);
    }
    if let Some(config) = config {
        merge_config_commands(&mut by_name, &config.commands);
    }
    scan_config_root(&workspace.join(".vikram"), &mut by_name);

    by_name.into_values().collect()
}

/// Merges top-level config `commands` into the discovery map. Config entries sit
/// above user markdown commands and below project markdown commands.
fn merge_config_commands(
    out: &mut BTreeMap<String, CustomSlashCommand>,
    commands: &BTreeMap<String, CommandConfig>,
) {
    for (raw_name, command) in commands {
        let Some(name) = sanitize_relative_command_name(raw_name) else {
            continue;
        };
        let template = command.template.trim().to_owned();
        let description = command
            .description
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| fallback_command_description(&template));
        let model = command.model.as_ref().map(config_model_to_string);
        out.insert(
            name.clone(),
            CustomSlashCommand {
                name,
                description,
                template,
                source: PathBuf::from("config.json"),
                agent: command
                    .agent
                    .as_deref()
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(str::to_owned),
                model,
                subagent: command.subagent.or(command.subtask),
            },
        );
    }
}

fn config_model_to_string(selection: &ModelSelection) -> String {
    match selection {
        ModelSelection::Short(value) => value.trim().to_owned(),
        ModelSelection::Explicit {
            provider_id,
            model,
            variant,
            ..
        } => match variant.as_deref().map(str::trim).filter(|v| !v.is_empty()) {
            Some(variant) => format!("{provider_id}/{model}#{variant}"),
            None => format!("{provider_id}/{model}"),
        },
    }
}

fn fallback_command_description(template: &str) -> String {
    template
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty() && !line.starts_with('#'))
        .map(str::to_owned)
        .unwrap_or_else(|| "Custom command".to_owned())
}

fn scan_config_root(config_dir: &Path, out: &mut BTreeMap<String, CustomSlashCommand>) {
    let mut files = Vec::new();
    for subdir in ["command", "commands"] {
        let root = config_dir.join(subdir);
        if !root.is_dir() {
            continue;
        }
        let mut visited = HashSet::new();
        collect_markdown_files(&root, &mut visited, &mut files);
    }
    files.sort();

    for path in files {
        let Some(relative) = path.strip_prefix(config_dir).ok() else {
            continue;
        };
        let mut components: Vec<String> = relative
            .components()
            .filter_map(|component| match component {
                Component::Normal(part) => part.to_str().map(str::to_owned),
                _ => None,
            })
            .collect();
        if components
            .first()
            .is_some_and(|part| part == "command" || part == "commands")
        {
            components.remove(0);
        }
        let Some(last) = components.last_mut() else {
            continue;
        };
        if !last.to_ascii_lowercase().ends_with(".md") {
            continue;
        }
        last.truncate(last.len().saturating_sub(3));
        let raw_name = components.join("/");
        let Some(name) = sanitize_relative_command_name(&raw_name) else {
            continue;
        };
        let Ok(raw) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Some(parsed) = parse_command_markdown(&raw) else {
            continue;
        };
        out.insert(
            name.clone(),
            CustomSlashCommand {
                name,
                description: parsed.description,
                template: parsed.template,
                source: path,
                agent: parsed.agent,
                model: parsed.model,
                subagent: parsed.subagent,
            },
        );
    }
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
    for entry in entries.flatten() {
        let path = entry.path();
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
            files.push(path);
        }
    }
}

fn sanitize_relative_command_name(raw: &str) -> Option<String> {
    let mut segments = Vec::new();
    for part in raw.split('/') {
        let sanitized = sanitize_command_name(part)?;
        segments.push(sanitized);
    }
    if segments.is_empty() {
        None
    } else {
        Some(segments.join("/"))
    }
}

fn sanitize_command_name(stem: &str) -> Option<String> {
    let trimmed = stem.trim().trim_start_matches('/');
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

#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedCommand {
    description: String,
    template: String,
    agent: Option<String>,
    model: Option<String>,
    subagent: Option<bool>,
}

fn parse_command_markdown(raw: &str) -> Option<ParsedCommand> {
    let lines: Vec<&str> = raw.lines().collect();
    let mut body_start = 0usize;
    let mut front_lines: &[&str] = &[];

    if lines.first().is_some_and(|line| line.trim() == "---") {
        let rel_end = lines[1..].iter().position(|line| line.trim() == "---")?;
        let end_idx = 1 + rel_end;
        front_lines = &lines[1..end_idx];
        body_start = end_idx + 1;
    }

    let template = lines[body_start..].join("\n").trim().to_owned();
    let mut description: Option<String> = None;
    let mut agent: Option<String> = None;
    let mut model_short: Option<String> = None;
    let mut model_explicit: Option<CommandModelSelection> = None;
    let mut legacy_variant: Option<String> = None;
    let mut subagent: Option<bool> = None;
    let mut subtask: Option<bool> = None;

    let mut idx = 0usize;
    while idx < front_lines.len() {
        let line = front_lines[idx];
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            idx += 1;
            continue;
        }
        if line.starts_with(' ') || line.starts_with('\t') {
            idx += 1;
            continue;
        }
        let Some((key, raw_value)) = line.split_once(':') else {
            idx += 1;
            continue;
        };
        let key = key.trim();
        let value = strip_yaml_comment(raw_value).trim();

        match key {
            "description" => {
                if !value.is_empty() {
                    let parsed = parse_yaml_scalar(value);
                    if !parsed.is_empty() {
                        description = Some(parsed);
                    }
                }
            }
            "agent" => {
                if !value.is_empty() {
                    let parsed = parse_yaml_scalar(value);
                    if !parsed.is_empty() {
                        agent = Some(parsed);
                    }
                }
            }
            "model" => {
                if value.is_empty() {
                    let mut map = BTreeMap::new();
                    idx += 1;
                    while idx < front_lines.len() {
                        let nested = front_lines[idx];
                        let nested_trimmed = nested.trim();
                        if nested_trimmed.is_empty() || nested_trimmed.starts_with('#') {
                            idx += 1;
                            continue;
                        }
                        if !nested.starts_with(' ') && !nested.starts_with('\t') {
                            break;
                        }
                        if let Some((nested_key, nested_value)) = nested_trimmed.split_once(':') {
                            let nested_value = strip_yaml_comment(nested_value).trim().to_owned();
                            map.insert(nested_key.trim().to_owned(), nested_value);
                        }
                        idx += 1;
                    }
                    model_explicit = Some(parse_explicit_model_map(&map)?);
                    continue;
                } else if value.starts_with('{') {
                    let map = parse_flow_map(value)?;
                    model_explicit = Some(parse_explicit_model_map(&map)?);
                } else {
                    model_short = Some(parse_yaml_scalar(value));
                }
            }
            "variant" => {
                if !value.is_empty() {
                    legacy_variant = Some(parse_yaml_scalar(value));
                }
            }
            "subagent" => {
                subagent = Some(parse_bool(value)?);
            }
            "subtask" => {
                subtask = Some(parse_bool(value)?);
            }
            _ => {}
        }
        idx += 1;
    }

    let model = if let Some(selection) = model_explicit {
        Some(format_model_selection(&selection))
    } else if let Some(raw_model) = model_short {
        let joined = if !raw_model.contains('#')
            && let Some(variant) = legacy_variant.as_deref()
            && !variant.is_empty()
            && !variant.contains('#')
        {
            format!("{raw_model}#{variant}")
        } else {
            raw_model
        };
        let selection = CommandModelSelection::parse_short(&joined)?;
        Some(format_model_selection(&selection))
    } else {
        None
    };

    let description = description.unwrap_or_else(|| fallback_command_description(&template));

    Some(ParsedCommand {
        description,
        template,
        agent,
        model,
        subagent: subagent.or(subtask),
    })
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
                    quote = None;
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

fn parse_yaml_scalar(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.len() >= 2
        && ((trimmed.starts_with('"') && trimmed.ends_with('"'))
            || (trimmed.starts_with('\'') && trimmed.ends_with('\'')))
    {
        trimmed[1..trimmed.len() - 1].to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn parse_bool(raw: &str) -> Option<bool> {
    match raw.trim() {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
    }
}

fn parse_flow_map(raw: &str) -> Option<BTreeMap<String, String>> {
    let trimmed = raw.trim();
    let inner = trimmed.strip_prefix('{')?.strip_suffix('}')?;
    let mut map = BTreeMap::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut items = Vec::new();
    for ch in inner.chars() {
        match quote {
            Some(q) => {
                current.push(ch);
                if ch == q {
                    quote = None;
                }
            }
            None => {
                if ch == '"' || ch == '\'' {
                    quote = Some(ch);
                    current.push(ch);
                } else if ch == ',' {
                    items.push(std::mem::take(&mut current));
                } else {
                    current.push(ch);
                }
            }
        }
    }
    if !current.trim().is_empty() {
        items.push(current);
    }
    for item in items {
        let item = item.trim();
        if item.is_empty() {
            continue;
        }
        let (key, value) = item.split_once(':')?;
        map.insert(key.trim().to_owned(), parse_yaml_scalar(value));
    }
    Some(map)
}

fn parse_explicit_model_map(map: &BTreeMap<String, String>) -> Option<CommandModelSelection> {
    let provider_id = map.get("providerID")?;
    let model = map.get("model")?;
    let variant = map.get("variant").map(String::as_str);
    CommandModelSelection::from_explicit(provider_id, model, variant)
}

fn format_model_selection(selection: &CommandModelSelection) -> String {
    match &selection.variant {
        Some(variant) => format!("{}/{}#{variant}", selection.provider_id, selection.model),
        None => format!("{}/{}", selection.provider_id, selection.model),
    }
}

/// Expands an OpenCode-style custom command template.
///
/// Arguments are parsed with OpenCode's quote/`[Image N]` semantics, positional
/// placeholders support multi-digit indexes, and a template without placeholders
/// appends the raw input when non-empty. Shell interpolation blocks are left literal.
pub fn expand_custom_command_template(template: &str, args: &str) -> String {
    expand_command_template(template, args)
}

/// Aggregated token usage for a single persisted session.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize)]
pub struct SessionUsageRow {
    pub session_id: String,
    pub turns: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub last_ts_ms: u64,
    /// Reasoning tokens (a subset of total output) reported by providers.
    pub reasoning_tokens: u64,
    /// Count of `EventMsg::StepStarted` events observed in this session.
    pub steps: u64,
    /// Total billable tokens across input, cache, output, and reasoning.
    pub total_tokens: u64,
    /// Share of prompt tokens served from cache, in percent.
    pub cache_read_rate_pct: f64,
    /// Estimated USD using the configured model price, or `None` when unpriced.
    pub est_cost_usd: Option<f64>,
}

impl SessionUsageRow {
    fn token_usage(&self) -> TokenUsage {
        TokenUsage {
            input_tokens: self.input_tokens,
            output_tokens: self.output_tokens,
            reasoning_tokens: self.reasoning_tokens,
            cache_read_tokens: self.cache_read_tokens,
            cache_write_tokens: self.cache_write_tokens,
        }
    }

    fn fill_derived(&mut self, model: Option<&str>, prices: &HashMap<String, TokenPrice>) {
        let usage = self.token_usage();
        self.total_tokens = usage.total_tokens();
        self.cache_read_rate_pct = usage.cache_read_rate_pct();
        self.est_cost_usd = model.and_then(|model| estimate_cost_usd(prices, model, &usage));
    }
}

/// Aggregated token usage report across recent persisted sessions.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize)]
pub struct UsageReport {
    pub total_sessions: usize,
    pub total_turns: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub sessions: Vec<SessionUsageRow>,
    pub reasoning_tokens: u64,
    pub steps: u64,
    pub total_tokens: u64,
    pub cache_read_rate_pct: f64,
    /// Model used for the cost estimate, when one was configured.
    pub model: Option<String>,
    /// Estimated USD for the report total, or `None` when unpriced.
    pub est_cost_usd: Option<f64>,
}

impl UsageReport {
    fn token_usage(&self) -> TokenUsage {
        TokenUsage {
            input_tokens: self.input_tokens,
            output_tokens: self.output_tokens,
            reasoning_tokens: self.reasoning_tokens,
            cache_read_tokens: self.cache_read_tokens,
            cache_write_tokens: self.cache_write_tokens,
        }
    }

    fn fill_derived(&mut self, model: Option<&str>, prices: &HashMap<String, TokenPrice>) {
        let usage = self.token_usage();
        self.total_sessions = self.sessions.len();
        self.total_tokens = usage.total_tokens();
        self.cache_read_rate_pct = usage.cache_read_rate_pct();
        self.model = model.map(str::to_owned);
        self.est_cost_usd = model.and_then(|model| estimate_cost_usd(prices, model, &usage));
    }
}

/// Aggregates `TokenUsage` from `EventMsg::TurnFinished` across up to `limit` recent sessions.
///
/// Leaves `est_cost_usd` as `None` (unpriced). Use [`compute_usage_report_priced`] to attach an
/// estimate for the active configured model.
pub async fn compute_usage_report(
    store: &KernelStore,
    limit: usize,
) -> Result<UsageReport, KernelError> {
    compute_usage_report_priced(store, limit, None, &HashMap::new()).await
}

/// Aggregates session usage and prices it with `model` from `prices` when available.
pub async fn compute_usage_report_priced(
    store: &KernelStore,
    limit: usize,
    model: Option<&str>,
    prices: &HashMap<String, TokenPrice>,
) -> Result<UsageReport, KernelError> {
    if limit == 0 {
        return Ok(UsageReport::default());
    }

    let summaries = store.list_sessions(limit).await?;
    let mut report = UsageReport::default();

    for summary in summaries {
        let events = store.list_events(&summary.session_id, 0).await?;
        let mut row = SessionUsageRow {
            session_id: summary.session_id,
            last_ts_ms: summary.last_ts_ms,
            ..SessionUsageRow::default()
        };

        for evt in events {
            if evt.ts_ms > row.last_ts_ms {
                row.last_ts_ms = evt.ts_ms;
            }
            match &evt.msg {
                EventMsg::TurnFinished { usage, .. } => {
                    row.turns = row.turns.saturating_add(1);
                    row.input_tokens = row.input_tokens.saturating_add(usage.input_tokens);
                    row.output_tokens = row.output_tokens.saturating_add(usage.output_tokens);
                    row.reasoning_tokens =
                        row.reasoning_tokens.saturating_add(usage.reasoning_tokens);
                    row.cache_read_tokens = row
                        .cache_read_tokens
                        .saturating_add(usage.cache_read_tokens);
                    row.cache_write_tokens = row
                        .cache_write_tokens
                        .saturating_add(usage.cache_write_tokens);
                }
                EventMsg::StepStarted { .. } => {
                    row.steps = row.steps.saturating_add(1);
                }
                _ => {}
            }
        }
        row.fill_derived(model, prices);

        report.total_turns = report.total_turns.saturating_add(row.turns);
        report.input_tokens = report.input_tokens.saturating_add(row.input_tokens);
        report.output_tokens = report.output_tokens.saturating_add(row.output_tokens);
        report.reasoning_tokens = report.reasoning_tokens.saturating_add(row.reasoning_tokens);
        report.cache_read_tokens = report
            .cache_read_tokens
            .saturating_add(row.cache_read_tokens);
        report.cache_write_tokens = report
            .cache_write_tokens
            .saturating_add(row.cache_write_tokens);
        report.steps = report.steps.saturating_add(row.steps);
        report.sessions.push(row);
    }

    report.fill_derived(model, prices);
    Ok(report)
}

fn format_usage_cost(cost: Option<f64>) -> String {
    match cost {
        Some(cost) => format!("${cost:.4}"),
        None => "unpriced".to_owned(),
    }
}

/// Formats a [`UsageReport`] as an aligned CLI table.
pub fn format_usage_report(report: &UsageReport) -> String {
    if report.sessions.is_empty() {
        return "No recorded sessions found (0 turns, 0 tokens).".to_owned();
    }

    let total_label = format!("TOTAL ({})", report.total_sessions);
    let session_w = report
        .sessions
        .iter()
        .map(|r| r.session_id.len())
        .chain(["SESSION".len(), total_label.len()])
        .max()
        .unwrap_or(7);

    let turns_w = report
        .sessions
        .iter()
        .map(|r| r.turns.to_string().len())
        .chain(["TURNS".len(), report.total_turns.to_string().len()])
        .max()
        .unwrap_or(5);

    let steps_w = report
        .sessions
        .iter()
        .map(|r| r.steps.to_string().len())
        .chain(["STEPS".len(), report.steps.to_string().len()])
        .max()
        .unwrap_or(5);

    let input_w = report
        .sessions
        .iter()
        .map(|r| r.input_tokens.to_string().len())
        .chain(["INPUT".len(), report.input_tokens.to_string().len()])
        .max()
        .unwrap_or(5);

    let output_w = report
        .sessions
        .iter()
        .map(|r| r.output_tokens.to_string().len())
        .chain(["OUTPUT".len(), report.output_tokens.to_string().len()])
        .max()
        .unwrap_or(6);

    let reasoning_w = report
        .sessions
        .iter()
        .map(|r| r.reasoning_tokens.to_string().len())
        .chain(["REASONING".len(), report.reasoning_tokens.to_string().len()])
        .max()
        .unwrap_or(9);

    let cache_read_w = report
        .sessions
        .iter()
        .map(|r| r.cache_read_tokens.to_string().len())
        .chain([
            "CACHE_READ".len(),
            report.cache_read_tokens.to_string().len(),
        ])
        .max()
        .unwrap_or(10);

    let cache_write_w = report
        .sessions
        .iter()
        .map(|r| r.cache_write_tokens.to_string().len())
        .chain([
            "CACHE_WRITE".len(),
            report.cache_write_tokens.to_string().len(),
        ])
        .max()
        .unwrap_or(11);

    let total_w = report
        .sessions
        .iter()
        .map(|r| r.total_tokens.to_string().len())
        .chain(["TOTAL".len(), report.total_tokens.to_string().len()])
        .max()
        .unwrap_or(5);

    let cache_pct_w = report
        .sessions
        .iter()
        .map(|r| format!("{:.1}%", r.cache_read_rate_pct).len())
        .chain([
            "CACHE%".len(),
            format!("{:.1}%", report.cache_read_rate_pct).len(),
        ])
        .max()
        .unwrap_or(6);

    let total_cost = format_usage_cost(report.est_cost_usd);
    let cost_w = report
        .sessions
        .iter()
        .map(|r| format_usage_cost(r.est_cost_usd).len())
        .chain(["COST".len(), total_cost.len()])
        .max()
        .unwrap_or(4);

    let total_width = session_w
        + turns_w
        + steps_w
        + input_w
        + output_w
        + reasoning_w
        + cache_read_w
        + cache_write_w
        + total_w
        + cache_pct_w
        + cost_w
        + 20;
    let divider = "-".repeat(total_width);

    let mut out = String::new();
    let _ = writeln!(
        out,
        "{:<session_w$}  {:>turns_w$}  {:>steps_w$}  {:>input_w$}  {:>output_w$}  {:>reasoning_w$}  {:>cache_read_w$}  {:>cache_write_w$}  {:>total_w$}  {:>cache_pct_w$}  {:>cost_w$}",
        "SESSION",
        "TURNS",
        "STEPS",
        "INPUT",
        "OUTPUT",
        "REASONING",
        "CACHE_READ",
        "CACHE_WRITE",
        "TOTAL",
        "CACHE%",
        "COST"
    );
    let _ = writeln!(out, "{divider}");

    for row in &report.sessions {
        let _ = writeln!(
            out,
            "{:<session_w$}  {:>turns_w$}  {:>steps_w$}  {:>input_w$}  {:>output_w$}  {:>reasoning_w$}  {:>cache_read_w$}  {:>cache_write_w$}  {:>total_w$}  {:>cache_pct_w$}  {:>cost_w$}",
            row.session_id,
            row.turns,
            row.steps,
            row.input_tokens,
            row.output_tokens,
            row.reasoning_tokens,
            row.cache_read_tokens,
            row.cache_write_tokens,
            row.total_tokens,
            format!("{:.1}%", row.cache_read_rate_pct),
            format_usage_cost(row.est_cost_usd)
        );
    }

    let _ = writeln!(out, "{divider}");
    let _ = writeln!(
        out,
        "{:<session_w$}  {:>turns_w$}  {:>steps_w$}  {:>input_w$}  {:>output_w$}  {:>reasoning_w$}  {:>cache_read_w$}  {:>cache_write_w$}  {:>total_w$}  {:>cache_pct_w$}  {:>cost_w$}",
        total_label,
        report.total_turns,
        report.steps,
        report.input_tokens,
        report.output_tokens,
        report.reasoning_tokens,
        report.cache_read_tokens,
        report.cache_write_tokens,
        report.total_tokens,
        format!("{:.1}%", report.cache_read_rate_pct),
        total_cost
    );
    let _ = write!(
        out,
        "\nmodel: {} · est. cost: {}",
        report.model.as_deref().unwrap_or("unconfigured"),
        total_cost
    );

    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;
    use vikram_kernel::{TokenUsage, TurnOutcome};

    #[test]
    fn frontmatter_and_fallback_description_parsing() {
        let dir = TempDir::new().unwrap();
        let ws = dir.path().join("ws");
        let cmd_dir = ws.join(".vikram").join("commands");
        std::fs::create_dir_all(&cmd_dir).unwrap();

        std::fs::write(
            cmd_dir.join("review.md"),
            "---\ndescription: \"Review staged diff\"\nmode: 'plan'\n---\n\nInspect $ARGUMENTS carefully.",
        )
        .unwrap();

        std::fs::write(
            cmd_dir.join("lint.md"),
            "# Heading ignored\n\nRun clippy on the workspace.\nCheck warnings.",
        )
        .unwrap();

        std::fs::write(cmd_dir.join("empty-desc.md"), "# Only heading\n").unwrap();

        let cmds = discover_custom_commands_with_home(&ws, None);
        assert_eq!(cmds.len(), 3);

        assert_eq!(cmds[0].name, "empty-desc");
        assert_eq!(cmds[0].description, "Custom command");

        assert_eq!(cmds[1].name, "lint");
        assert_eq!(cmds[1].description, "Run clippy on the workspace.");

        assert_eq!(cmds[2].name, "review");
        assert_eq!(cmds[2].description, "Review staged diff");
        assert_eq!(cmds[2].template, "Inspect $ARGUMENTS carefully.");
    }

    #[test]
    fn project_commands_shadow_user_commands_and_sort_alphabetically() {
        let dir = TempDir::new().unwrap();
        let home = dir.path().join("home");
        let ws = dir.path().join("ws");

        std::fs::create_dir_all(home.join("commands")).unwrap();
        std::fs::create_dir_all(ws.join(".vikram").join("commands")).unwrap();

        std::fs::write(
            home.join("commands").join("Deploy.md"),
            "---\ndescription: User deploy\nmode: build\n---\nuser deploy body",
        )
        .unwrap();
        std::fs::write(home.join("commands").join("alpha.md"), "User alpha command").unwrap();
        std::fs::write(
            ws.join(".vikram").join("commands").join("deploy.md"),
            "---\ndescription: Project deploy\nmode: hive\n---\nproject deploy body",
        )
        .unwrap();
        std::fs::write(
            ws.join(".vikram").join("commands").join("notes.txt"),
            "ignored non-markdown file",
        )
        .unwrap();

        let cmds = discover_custom_commands_with_home(&ws, Some(&home));
        let names: Vec<&str> = cmds.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, vec!["alpha", "deploy"]);
        assert_eq!(cmds[1].description, "Project deploy");
        assert_eq!(cmds[1].template, "project deploy body");
        assert_eq!(
            cmds[1].source,
            ws.join(".vikram").join("commands").join("deploy.md")
        );
    }

    #[test]
    fn discovery_merges_config_commands_between_user_and_project_markdown() {
        let dir = TempDir::new().unwrap();
        let ws = dir.path().join("ws");
        let home = dir.path().join("home");
        std::fs::create_dir_all(home.join("commands")).unwrap();
        std::fs::create_dir_all(ws.join(".vikram").join("commands")).unwrap();
        std::fs::write(home.join("commands").join("deploy.md"), "user deploy").unwrap();
        std::fs::write(
            ws.join(".vikram").join("commands").join("deploy.md"),
            "project deploy",
        )
        .unwrap();
        std::fs::write(
            home.join("config.json"),
            r#"{
                "commands": {
                    "deploy": { "template": "config deploy", "description": "Config deploy", "agent": "plan", "model": "openai/gpt-5#high", "subtask": true },
                    "ship": { "template": "ship: $ARGUMENTS", "subagent": false }
                }
            }"#,
        )
        .unwrap();

        let cmds = discover_custom_commands_with_home(&ws, Some(&home));
        let names: Vec<&str> = cmds.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, vec!["deploy", "ship"]);

        // Project markdown outranks config; config outranks user markdown.
        assert_eq!(cmds[0].template, "project deploy");
        assert_eq!(cmds[1].template, "ship: $ARGUMENTS");
        assert_eq!(cmds[1].description, "ship: $ARGUMENTS");
        assert_eq!(cmds[1].subagent, Some(false));
        assert_eq!(cmds[1].source, PathBuf::from("config.json"));

        // Without the project markdown, the config entry wins over user markdown.
        std::fs::remove_file(ws.join(".vikram").join("commands").join("deploy.md")).unwrap();
        let cmds = discover_custom_commands_with_home(&ws, Some(&home));
        let deploy = cmds.iter().find(|c| c.name == "deploy").unwrap();
        assert_eq!(deploy.template, "config deploy");
        assert_eq!(deploy.agent.as_deref(), Some("plan"));
        assert_eq!(deploy.model.as_deref(), Some("openai/gpt-5#high"));
        assert_eq!(deploy.subagent, Some(true));
    }

    #[test]
    fn template_expansion_supports_arguments_positional_and_fallback_append() {
        assert_eq!(
            expand_custom_command_template("Review $ARGUMENTS now.", "  src/lib.rs --fast "),
            "Review   src/lib.rs --fast  now."
        );
        assert_eq!(
            expand_custom_command_template("Diff $1 against $2 (extra=$3)", "main feature"),
            "Diff main against feature (extra=)"
        );
        // Single-pass keeps "$2" literal in $1; $10 is a multi-digit placeholder.
        assert_eq!(
            expand_custom_command_template("Run $1 then $2 and $10", "$2 second"),
            "Run $2 then second and"
        );
        assert_eq!(
            expand_custom_command_template(
                "Run $10 then $1",
                "one two three four five six seven eight nine ten eleven"
            ),
            "Run ten eleven then one"
        );
        // Fallback append when no placeholders exist preserves raw input whitespace
        // internally while trimming the final result.
        assert_eq!(
            expand_custom_command_template("Audit security", "  crates/vikram-os  "),
            "Audit security\n\n  crates/vikram-os"
        );
        // No trailing blank lines when args are empty.
        assert_eq!(
            expand_custom_command_template("Audit security", "   "),
            "Audit security"
        );
    }

    #[test]
    fn discovery_supports_nested_directories_and_both_command_dirs() {
        let dir = TempDir::new().unwrap();
        let ws = dir.path().join("ws");
        let cfg = ws.join(".vikram");

        std::fs::create_dir_all(cfg.join("command/git")).unwrap();
        std::fs::create_dir_all(cfg.join("commands/ops")).unwrap();
        std::fs::write(
            cfg.join("command/git").join("Commit.md"),
            "---\ndescription: Commit helper\n---\nCommit $ARGUMENTS",
        )
        .unwrap();
        std::fs::write(
            cfg.join("commands/ops").join("Health Check.md"),
            "---\ndescription: Health\n---\nCheck health",
        )
        .unwrap();

        let cmds = discover_custom_commands_with_home(&ws, None);
        let names: Vec<&str> = cmds.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, vec!["git/commit", "ops/health-check"]);
        assert_eq!(cmds[0].description, "Commit helper");
        assert_eq!(cmds[0].template, "Commit $ARGUMENTS");
        assert_eq!(cmds[1].description, "Health");
    }

    #[test]
    fn frontmatter_parses_agent_model_subagent_and_skips_invalid() {
        let dir = TempDir::new().unwrap();
        let ws = dir.path().join("ws");
        let cmd_dir = ws.join(".vikram").join("commands");
        std::fs::create_dir_all(&cmd_dir).unwrap();

        std::fs::write(
            cmd_dir.join("short.md"),
            "---\ndescription: Short model\nagent: plan\nmodel: openai/gpt-5#high\nsubtask: true\n---\nBody",
        )
        .unwrap();
        std::fs::write(
            cmd_dir.join("legacy.md"),
            "---\nmodel: anthropic/claude\nvariant: fast\nsubagent: false\nsubtask: true\n---\nBody",
        )
        .unwrap();
        std::fs::write(
            cmd_dir.join("explicit.md"),
            "---\nmodel:\n  providerID: google\n  model: gemini-2.5\n  variant: low\nsubagent: true\n---\nBody",
        )
        .unwrap();
        std::fs::write(
            cmd_dir.join("flow.md"),
            "---\nmodel: {providerID: xai, model: grok-4}\n---\nBody",
        )
        .unwrap();
        std::fs::write(
            cmd_dir.join("invalid-model.md"),
            "---\nmodel: not-a-provider-model\n---\nBody",
        )
        .unwrap();
        std::fs::write(
            cmd_dir.join("invalid-bool.md"),
            "---\nsubagent: yes\n---\nBody",
        )
        .unwrap();
        std::fs::write(
            cmd_dir.join("unterminated-frontmatter.md"),
            "---\ndescription: nope\nBody",
        )
        .unwrap();

        let cmds = discover_custom_commands_with_home(&ws, None);
        let names: Vec<&str> = cmds.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, vec!["explicit", "flow", "legacy", "short"]);

        let short = &cmds[3];
        assert_eq!(short.agent.as_deref(), Some("plan"));
        assert_eq!(short.model.as_deref(), Some("openai/gpt-5#high"));
        assert_eq!(short.subagent, Some(true));

        let legacy = &cmds[2];
        assert_eq!(legacy.model.as_deref(), Some("anthropic/claude#fast"));
        // Explicit `subagent: false` wins over deprecated `subtask: true`.
        assert_eq!(legacy.subagent, Some(false));

        let explicit = &cmds[0];
        assert_eq!(explicit.model.as_deref(), Some("google/gemini-2.5#low"));
        assert_eq!(explicit.subagent, Some(true));

        let flow = &cmds[1];
        assert_eq!(flow.model.as_deref(), Some("xai/grok-4"));
        assert_eq!(flow.subagent, None);
    }

    #[cfg(unix)]
    #[test]
    fn discovery_handles_symlink_loops_without_hanging() {
        use std::os::unix::fs::symlink;

        let dir = TempDir::new().unwrap();
        let ws = dir.path().join("ws");
        let cmd_dir = ws.join(".vikram").join("commands");
        std::fs::create_dir_all(&cmd_dir).unwrap();
        std::fs::write(cmd_dir.join("one.md"), "One body").unwrap();
        symlink(&cmd_dir, cmd_dir.join("loop")).unwrap();

        let cmds = discover_custom_commands_with_home(&ws, None);
        let names: Vec<&str> = cmds.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, vec!["one"]);
    }

    #[tokio::test]
    async fn usage_report_aggregates_turn_finished_tokens_and_formats_table() {
        let dir = TempDir::new().unwrap();
        let store = KernelStore::open(dir.path().join("kernel.db"))
            .await
            .unwrap();

        store
            .append_event("ses-one", 0, 1_000, &EventMsg::TurnStarted)
            .await
            .unwrap();
        store
            .append_event("ses-one", 0, 1_050, &EventMsg::StepStarted { step: 1 })
            .await
            .unwrap();
        store
            .append_event(
                "ses-one",
                0,
                1_100,
                &EventMsg::TurnFinished {
                    outcome: TurnOutcome::Completed,
                    usage: TokenUsage {
                        input_tokens: 100,
                        output_tokens: 40,
                        reasoning_tokens: 10,
                        cache_read_tokens: 50,
                        cache_write_tokens: 10,
                    },
                },
            )
            .await
            .unwrap();
        store
            .append_event("ses-one", 1, 1_150, &EventMsg::StepStarted { step: 1 })
            .await
            .unwrap();
        store
            .append_event(
                "ses-one",
                1,
                1_200,
                &EventMsg::TurnFinished {
                    outcome: TurnOutcome::Completed,
                    usage: TokenUsage {
                        input_tokens: 200,
                        output_tokens: 60,
                        reasoning_tokens: 20,
                        cache_read_tokens: 150,
                        cache_write_tokens: 0,
                    },
                },
            )
            .await
            .unwrap();

        store
            .append_event("ses-two", 0, 1_900, &EventMsg::StepStarted { step: 1 })
            .await
            .unwrap();
        store
            .append_event(
                "ses-two",
                0,
                2_000,
                &EventMsg::TurnFinished {
                    outcome: TurnOutcome::Failed {
                        error: "boom".to_owned(),
                    },
                    usage: TokenUsage {
                        input_tokens: 50,
                        output_tokens: 25,
                        reasoning_tokens: 5,
                        cache_read_tokens: 0,
                        cache_write_tokens: 5,
                    },
                },
            )
            .await
            .unwrap();

        // Default wrapper stays unpriced even when totals are present.
        let report = compute_usage_report(&store, 10).await.unwrap();
        assert_eq!(report.total_sessions, 2);
        assert_eq!(report.total_turns, 3);
        assert_eq!(report.input_tokens, 350);
        assert_eq!(report.output_tokens, 125);
        assert_eq!(report.reasoning_tokens, 35);
        assert_eq!(report.steps, 3);
        assert_eq!(report.cache_read_tokens, 200);
        assert_eq!(report.cache_write_tokens, 15);
        assert_eq!(report.total_tokens, 725);
        assert!((report.cache_read_rate_pct - 200.0 / 565.0 * 100.0).abs() < 1e-9);
        assert_eq!(report.model, None);
        assert_eq!(report.est_cost_usd, None);
        assert_eq!(report.sessions[0].session_id, "ses-two");
        assert_eq!(report.sessions[0].turns, 1);
        assert_eq!(report.sessions[0].steps, 1);
        assert_eq!(report.sessions[0].reasoning_tokens, 5);
        assert_eq!(report.sessions[0].cache_read_rate_pct, 0.0);
        assert_eq!(report.sessions[0].est_cost_usd, None);
        assert_eq!(report.sessions[1].session_id, "ses-one");
        assert_eq!(report.sessions[1].turns, 2);
        assert_eq!(report.sessions[1].steps, 2);
        assert_eq!(report.sessions[1].reasoning_tokens, 30);
        assert_eq!(report.sessions[1].input_tokens, 300);
        assert_eq!(report.sessions[1].total_tokens, 640);

        let table = format_usage_report(&report);
        for needle in [
            "SESSION",
            "TURNS",
            "STEPS",
            "INPUT",
            "OUTPUT",
            "REASONING",
            "CACHE_READ",
            "CACHE_WRITE",
            "TOTAL",
            "CACHE%",
            "COST",
            "ses-one",
            "ses-two",
            "TOTAL (2)",
            "350",
            "unpriced",
            "model: unconfigured",
        ] {
            assert!(table.contains(needle), "table missing {needle:?}:\n{table}");
        }

        // JSON serialization exposes the derived fields additively.
        let json = serde_json::to_value(&report).unwrap();
        assert_eq!(json["reasoning_tokens"], 35);
        assert_eq!(json["steps"], 3);
        assert_eq!(json["total_tokens"], 725);
        assert!(json["cache_read_rate_pct"].is_number());
        assert!(json["est_cost_usd"].is_null());
        assert!(json["model"].is_null());
        assert_eq!(json["sessions"][0]["steps"], 1);
        assert_eq!(json["sessions"][0]["reasoning_tokens"], 5);
        assert_eq!(json["sessions"][0]["total_tokens"], 85);

        // Priced path attaches a model and an estimate using cache fallbacks.
        let mut prices = HashMap::new();
        prices.insert(
            "claude-sonnet-4".to_owned(),
            TokenPrice {
                input_per_mtok: 3.0,
                output_per_mtok: 15.0,
                cache_read_per_mtok: None,
                cache_write_per_mtok: None,
            },
        );
        let priced = compute_usage_report_priced(&store, 10, Some("claude-sonnet-4"), &prices)
            .await
            .unwrap();
        assert_eq!(priced.model.as_deref(), Some("claude-sonnet-4"));
        // 350 in @3 + (125 out + 35 rsn) @15 + 200 cache_read @3 + 15 cache_write @3.
        let expected =
            350.0 / 1e6 * 3.0 + 160.0 / 1e6 * 15.0 + 200.0 / 1e6 * 3.0 + 15.0 / 1e6 * 3.0;
        let cost = priced.est_cost_usd.expect("priced cost");
        assert!(
            (cost - expected).abs() < 1e-12,
            "cost={cost} expected={expected}"
        );
        let ses_one_cost = priced.sessions[1].est_cost_usd.expect("ses-one cost");
        let expected_one =
            300.0 / 1e6 * 3.0 + (100.0 + 30.0) / 1e6 * 15.0 + 200.0 / 1e6 * 3.0 + 10.0 / 1e6 * 3.0;
        assert!((ses_one_cost - expected_one).abs() < 1e-12);
        let priced_table = format_usage_report(&priced);
        assert!(priced_table.contains("model: claude-sonnet-4"));
        assert!(priced_table.contains("$0.0041"));
        let priced_json = serde_json::to_value(&priced).unwrap();
        assert_eq!(priced_json["model"], "claude-sonnet-4");
        assert_eq!(priced_json["est_cost_usd"], cost);

        // Unknown model stays unpriced rather than reporting a fake zero cost.
        let unknown = compute_usage_report_priced(&store, 10, Some("unknown-model"), &prices)
            .await
            .unwrap();
        assert_eq!(unknown.model.as_deref(), Some("unknown-model"));
        assert_eq!(unknown.est_cost_usd, None);
        assert!(format_usage_report(&unknown).contains("unpriced"));

        let empty_table = format_usage_report(&UsageReport::default());
        assert!(empty_table.contains("No recorded sessions found"));

        store.shutdown().await.unwrap();
    }
}
