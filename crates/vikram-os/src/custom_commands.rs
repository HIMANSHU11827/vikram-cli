//! Custom slash command discovery (`.vikram/commands/*.md`) and `vikram-os usage`
//! token aggregation and formatting.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use vikram_kernel::{EventMsg, KernelError, KernelStore};
use vikram_providers::vikram_home_dir;

/// A discovered markdown-backed custom slash command (`/name`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CustomSlashCommand {
    pub name: String,
    pub description: String,
    pub template: String,
    pub mode: Option<String>,
    pub source: PathBuf,
}

/// Discovers custom slash commands from `<workspace>/.vikram/commands/*.md` and
/// `$VIKRAM_HOME/commands/*.md` (default `~/.vikram/commands/*.md`).
///
/// Project commands override user commands with the same name. Results are sorted
/// alphabetically by `name`.
pub fn discover_custom_commands(workspace: &Path) -> Vec<CustomSlashCommand> {
    discover_custom_commands_with_home(workspace, vikram_home_dir().as_deref())
}

/// Discovers custom slash commands using an explicit optional `vikram_home` directory.
pub fn discover_custom_commands_with_home(
    workspace: &Path,
    vikram_home: Option<&Path>,
) -> Vec<CustomSlashCommand> {
    let mut by_name: BTreeMap<String, CustomSlashCommand> = BTreeMap::new();

    if let Some(home) = vikram_home {
        scan_commands_dir(&home.join("commands"), &mut by_name);
    }
    scan_commands_dir(&workspace.join(".vikram").join("commands"), &mut by_name);

    by_name.into_values().collect()
}

fn scan_commands_dir(dir: &Path, out: &mut BTreeMap<String, CustomSlashCommand>) {
    if !dir.is_dir() {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };

    let mut paths: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.is_file()
                && path
                    .extension()
                    .and_then(|ext| ext.to_str())
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("md"))
        })
        .collect();
    paths.sort();

    for path in paths {
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        let Some(name) = sanitize_command_name(stem) else {
            continue;
        };
        let Ok(raw) = std::fs::read_to_string(&path) else {
            continue;
        };
        let (description, mode, template) = parse_command_markdown(&raw);
        out.insert(
            name.clone(),
            CustomSlashCommand {
                name,
                description,
                template,
                mode,
                source: path,
            },
        );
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

fn parse_command_markdown(raw: &str) -> (String, Option<String>, String) {
    let lines: Vec<&str> = raw.lines().collect();
    let mut fm_description: Option<String> = None;
    let mut fm_mode: Option<String> = None;
    let mut body_start = 0usize;

    if lines.first().is_some_and(|line| line.trim() == "---")
        && let Some(rel_end) = lines[1..].iter().position(|line| line.trim() == "---")
    {
        let end_idx = 1 + rel_end;
        for line in &lines[1..end_idx] {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            if let Some((key, val)) = trimmed.split_once(':') {
                let key = key.trim();
                let clean = strip_quotes(val);
                match key {
                    "description" if !clean.is_empty() => fm_description = Some(clean),
                    "mode" if !clean.is_empty() => {
                        fm_mode = Some(clean.to_ascii_lowercase());
                    }
                    _ => {}
                }
            }
        }
        body_start = end_idx + 1;
    }

    let template = lines[body_start..].join("\n").trim().to_owned();
    let description = fm_description
        .or_else(|| {
            template
                .lines()
                .map(str::trim)
                .find(|line| !line.is_empty() && !line.starts_with('#'))
                .map(str::to_owned)
        })
        .unwrap_or_else(|| "Custom command".to_owned());

    (description, fm_mode, template)
}

fn strip_quotes(s: &str) -> String {
    let trimmed = s.trim();
    if trimmed.len() >= 2
        && ((trimmed.starts_with('"') && trimmed.ends_with('"'))
            || (trimmed.starts_with('\'') && trimmed.ends_with('\'')))
    {
        trimmed[1..trimmed.len() - 1].to_owned()
    } else {
        trimmed.to_owned()
    }
}

/// Expands `$ARGUMENTS` and positional `$1`..`$9` placeholders in a command template.
///
/// If neither `$ARGUMENTS` nor `$1`..`$9` appears in `template` and `args.trim()` is
/// non-empty, appends `\n\n{trimmed_args}` so user arguments are never silently dropped.
pub fn expand_custom_command_template(template: &str, args: &str) -> String {
    let trimmed_args = args.trim();
    let positional: Vec<&str> = trimmed_args.split_whitespace().collect();
    let bytes = template.as_bytes();
    let mut out = String::with_capacity(template.len() + trimmed_args.len());
    let mut used_placeholder = false;
    let mut i = 0usize;

    while i < bytes.len() {
        if bytes[i] == b'$' {
            let rest = &template[i + 1..];
            if rest.starts_with("ARGUMENTS")
                && !rest
                    .as_bytes()
                    .get("ARGUMENTS".len())
                    .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_')
            {
                out.push_str(trimmed_args);
                used_placeholder = true;
                i += 1 + "ARGUMENTS".len();
                continue;
            }
            if let Some(&digit) = bytes.get(i + 1)
                && (b'1'..=b'9').contains(&digit)
                && !bytes.get(i + 2).is_some_and(u8::is_ascii_digit)
            {
                let idx = (digit - b'1') as usize;
                out.push_str(positional.get(idx).copied().unwrap_or(""));
                used_placeholder = true;
                i += 2;
                continue;
            }
        }

        let ch = template[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }

    if !used_placeholder && !trimmed_args.is_empty() {
        if out.is_empty() {
            return trimmed_args.to_owned();
        }
        out.push_str("\n\n");
        out.push_str(trimmed_args);
    }

    out
}

/// Aggregated token usage for a single persisted session.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionUsageRow {
    pub session_id: String,
    pub turns: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub last_ts_ms: u64,
}

/// Aggregated token usage report across recent persisted sessions.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UsageReport {
    pub total_sessions: usize,
    pub total_turns: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub sessions: Vec<SessionUsageRow>,
}

/// Aggregates `TokenUsage` from `EventMsg::TurnFinished` across up to `limit` recent sessions.
pub async fn compute_usage_report(
    store: &KernelStore,
    limit: usize,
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
            if let EventMsg::TurnFinished { usage, .. } = evt.msg {
                row.turns = row.turns.saturating_add(1);
                row.input_tokens = row.input_tokens.saturating_add(usage.input_tokens);
                row.output_tokens = row.output_tokens.saturating_add(usage.output_tokens);
                row.cache_read_tokens = row
                    .cache_read_tokens
                    .saturating_add(usage.cache_read_tokens);
                row.cache_write_tokens = row
                    .cache_write_tokens
                    .saturating_add(usage.cache_write_tokens);
            }
        }

        report.total_turns = report.total_turns.saturating_add(row.turns);
        report.input_tokens = report.input_tokens.saturating_add(row.input_tokens);
        report.output_tokens = report.output_tokens.saturating_add(row.output_tokens);
        report.cache_read_tokens = report
            .cache_read_tokens
            .saturating_add(row.cache_read_tokens);
        report.cache_write_tokens = report
            .cache_write_tokens
            .saturating_add(row.cache_write_tokens);
        report.sessions.push(row);
    }

    report.total_sessions = report.sessions.len();
    Ok(report)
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

    let total_width = session_w + turns_w + input_w + output_w + cache_read_w + cache_write_w + 10;
    let divider = "-".repeat(total_width);

    let mut out = String::new();
    let _ = writeln!(
        out,
        "{:<session_w$}  {:>turns_w$}  {:>input_w$}  {:>output_w$}  {:>cache_read_w$}  {:>cache_write_w$}",
        "SESSION", "TURNS", "INPUT", "OUTPUT", "CACHE_READ", "CACHE_WRITE"
    );
    let _ = writeln!(out, "{divider}");

    for row in &report.sessions {
        let _ = writeln!(
            out,
            "{:<session_w$}  {:>turns_w$}  {:>input_w$}  {:>output_w$}  {:>cache_read_w$}  {:>cache_write_w$}",
            row.session_id,
            row.turns,
            row.input_tokens,
            row.output_tokens,
            row.cache_read_tokens,
            row.cache_write_tokens
        );
    }

    let _ = writeln!(out, "{divider}");
    let _ = write!(
        out,
        "{:<session_w$}  {:>turns_w$}  {:>input_w$}  {:>output_w$}  {:>cache_read_w$}  {:>cache_write_w$}",
        total_label,
        report.total_turns,
        report.input_tokens,
        report.output_tokens,
        report.cache_read_tokens,
        report.cache_write_tokens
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
        assert_eq!(cmds[0].mode, None);

        assert_eq!(cmds[1].name, "lint");
        assert_eq!(cmds[1].description, "Run clippy on the workspace.");
        assert_eq!(cmds[1].mode, None);

        assert_eq!(cmds[2].name, "review");
        assert_eq!(cmds[2].description, "Review staged diff");
        assert_eq!(cmds[2].mode.as_deref(), Some("plan"));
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
        assert_eq!(cmds[1].mode.as_deref(), Some("hive"));
        assert_eq!(cmds[1].template, "project deploy body");
        assert_eq!(
            cmds[1].source,
            ws.join(".vikram").join("commands").join("deploy.md")
        );
    }

    #[test]
    fn template_expansion_supports_arguments_positional_and_fallback_append() {
        assert_eq!(
            expand_custom_command_template("Review $ARGUMENTS now.", "  src/lib.rs --fast "),
            "Review src/lib.rs --fast now."
        );
        assert_eq!(
            expand_custom_command_template("Diff $1 against $2 (extra=$3)", "main feature"),
            "Diff main against feature (extra=)"
        );
        // Single-pass ensures $2 inside $1 is not re-expanded, and $10 is left untouched.
        assert_eq!(
            expand_custom_command_template("Run $1 then $2 and $10", "$2 second"),
            "Run $2 then second and $10"
        );
        // Fallback append when no placeholders exist.
        assert_eq!(
            expand_custom_command_template("Audit security", "  crates/vikram-os  "),
            "Audit security\n\ncrates/vikram-os"
        );
        // No trailing blank lines when args are empty.
        assert_eq!(
            expand_custom_command_template("Audit security", "   "),
            "Audit security"
        );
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
            .append_event(
                "ses-one",
                0,
                1_100,
                &EventMsg::TurnFinished {
                    outcome: TurnOutcome::Completed,
                    usage: TokenUsage {
                        input_tokens: 100,
                        output_tokens: 40,
                        cache_read_tokens: 50,
                        cache_write_tokens: 10,
                    },
                },
            )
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
                        cache_read_tokens: 150,
                        cache_write_tokens: 0,
                    },
                },
            )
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
                        cache_read_tokens: 0,
                        cache_write_tokens: 5,
                    },
                },
            )
            .await
            .unwrap();

        let report = compute_usage_report(&store, 10).await.unwrap();
        assert_eq!(report.total_sessions, 2);
        assert_eq!(report.total_turns, 3);
        assert_eq!(report.input_tokens, 350);
        assert_eq!(report.output_tokens, 125);
        assert_eq!(report.cache_read_tokens, 200);
        assert_eq!(report.cache_write_tokens, 15);
        assert_eq!(report.sessions[0].session_id, "ses-two");
        assert_eq!(report.sessions[0].turns, 1);
        assert_eq!(report.sessions[1].session_id, "ses-one");
        assert_eq!(report.sessions[1].turns, 2);
        assert_eq!(report.sessions[1].input_tokens, 300);

        let table = format_usage_report(&report);
        assert!(table.contains("SESSION"));
        assert!(table.contains("ses-one"));
        assert!(table.contains("ses-two"));
        assert!(table.contains("TOTAL (2)"));
        assert!(table.contains("350"));

        let empty_table = format_usage_report(&UsageReport::default());
        assert!(empty_table.contains("No recorded sessions found"));

        store.shutdown().await.unwrap();
    }
}
