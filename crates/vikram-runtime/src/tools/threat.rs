use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;
use vikram_contracts::{ActionKind, PermissionRequest, SideEffect, Trust, VikramError};

use crate::tools::*;

const DEFAULT_SINCE_MINUTES: u64 = 60;
const MAX_SINCE_MINUTES: u64 = 1_440;
/// Reading a log is a tail problem: the newest entries are the ones that matter, so a file larger
/// than this is read from its end instead of refused.
const MAX_LOG_BYTES: u64 = 16 * 1024 * 1024;
const MAX_JOURNAL_LINES: usize = 50_000;
const MAX_LISTED_SOURCES: usize = 20;
const JOURNAL_TIMEOUT: Duration = Duration::from_secs(20);

/// The whole vocabulary: a line is a failed login when it contains one of these, and nothing else
/// counts. Each pair is (label shown to the reader, lowercase needle matched in the line).
const SHAPES: &[(&str, &str)] = &[
    ("Failed password", "failed password"),
    ("authentication failure", "authentication failure"),
    ("Invalid user", "invalid user"),
    ("Failed publickey", "failed publickey"),
];

/// The month names a syslog timestamp opens with, in calendar order.
const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

#[derive(Clone, Copy, PartialEq, Eq)]
enum Source {
    Journald,
    File,
}

pub(crate) struct SystemThreats;

impl Tool for SystemThreats {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "system.threats".into(),
            description: "Count failed authentication lines in journald or a workspace log file \
                          and group them by source address. This counts failed logins and nothing \
                          else: it reads no packets, watches no processes, and does not detect \
                          threats."
                .into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "since_minutes": {
                        "type": "integer",
                        "description": "Window to count over, in minutes. Default 60, maximum 1440."
                    },
                    "source": {
                        "type": "string",
                        "enum": ["journald", "file"],
                        "description": "Where to read from; inferred as `file` when `path` is given."
                    },
                    "path": {
                        "type": "string",
                        "description": "Workspace-relative log file to read when source=file."
                    }
                },
                "additionalProperties": false
            }),
        }
    }

    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
        Ok(PermissionRequest::new(
            ActionKind::Read,
            "system.threats",
            resource_of(args),
            SideEffect::None,
            Trust::Model,
        ))
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let since_minutes = window_minutes(args);
        let source = match source_of(args) {
            Ok(source) => source,
            Err(message) => return Ok(refused(message)),
        };
        let (reading, window) = match source {
            Source::Journald => (
                read_journald(since_minutes, ctx),
                format!("the last {since_minutes} minute(s), applied by `journalctl --since`",),
            ),
            Source::File => {
                let Some(raw) = args.get("path").and_then(Value::as_str) else {
                    return Ok(refused(
                        "source=file needs a `path` naming the log file; nothing was read"
                            .to_owned(),
                    ));
                };
                let (path, display) = canonical_resource(&ctx.workspace_root, raw)?;
                (
                    read_file(&path, &display, since_minutes),
                    format!(
                        "the last {since_minutes} minute(s), applied to each line's own timestamp"
                    ),
                )
            }
        };
        Ok(match reading {
            Reading::Read(log) => ToolOutput {
                content: carried(report(&log, &window), ctx),
                ok: true,
            },
            Reading::Unavailable(reason) => no_claim(&reason, ctx),
        })
    }
}

fn refused(content: String) -> ToolOutput {
    ToolOutput { content, ok: false }
}

/// The honest answer when nothing could be read: a success that says so, so a caller never reads
/// an empty report as "no threats".
fn no_claim(reason: &str, ctx: &ToolContext) -> ToolOutput {
    ToolOutput {
        content: carried(
            format!(
                "system.threats: no authentication log was readable; nothing is claimed\n\
             reason: {reason}\n\
             this is not a report of zero failed logins — the log was not read"
            ),
            ctx,
        ),
        ok: true,
    }
}

fn window_minutes(args: &Value) -> u64 {
    args.get("since_minutes")
        .and_then(Value::as_u64)
        .unwrap_or(DEFAULT_SINCE_MINUTES)
        .clamp(1, MAX_SINCE_MINUTES)
}

fn source_of(args: &Value) -> Result<Source, String> {
    match args.get("source").and_then(Value::as_str) {
        Some("journald") => Ok(Source::Journald),
        Some("file") => Ok(Source::File),
        Some(other) => Err(format!(
            "`{other}` is not a system.threats source: use `journald` or `file`"
        )),
        None if args.get("path").is_some() => Ok(Source::File),
        None => Ok(Source::Journald),
    }
}

fn resource_of(args: &Value) -> String {
    match source_of(args) {
        Ok(Source::File) => args
            .get("path")
            .and_then(Value::as_str)
            .unwrap_or("file")
            .to_owned(),
        Ok(Source::Journald) => "journald".to_owned(),
        Err(_) => args
            .get("source")
            .and_then(Value::as_str)
            .unwrap_or("system.threats")
            .to_owned(),
    }
}

struct ReadLog {
    lines: Vec<String>,
    label: String,
    notes: Vec<String>,
}

enum Reading {
    Read(ReadLog),
    Unavailable(String),
}

fn read_journald(since_minutes: u64, ctx: &ToolContext) -> Reading {
    if crate::computer::which("journalctl").is_none() {
        return Reading::Unavailable(
            "journalctl is not installed on this machine, so journald cannot be read".to_owned(),
        );
    }
    let mut command = std::process::Command::new("journalctl");
    command
        .arg("--since")
        .arg(format!("-{since_minutes} min"))
        .args(["--no-pager", "--output", "short-iso", "--lines"])
        .arg(MAX_JOURNAL_LINES.to_string());
    if let Err(err) = ctx
        .sandbox
        .wrap_command_enforced(&mut command, &ctx.workspace_root)
    {
        return Reading::Unavailable(format!("journald refused by sandbox: {err}"));
    }
    match crate::verification::wait_with_timeout(&mut command, JOURNAL_TIMEOUT, ctx.cancel.as_ref())
    {
        Ok(crate::verification::WaitOutcome::Finished(output)) if output.status.success() => {
            let text = String::from_utf8_lossy(&output.stdout);
            let lines: Vec<String> = text.lines().map(str::to_owned).collect();
            let mut notes = Vec::new();
            if lines.len() >= MAX_JOURNAL_LINES {
                notes.push(format!(
                    "journalctl returned its {MAX_JOURNAL_LINES}-line cap; older entries inside \
                     the window were not counted"
                ));
            }
            Reading::Read(ReadLog {
                lines,
                label: "journald".to_owned(),
                notes,
            })
        }
        Ok(crate::verification::WaitOutcome::Finished(output)) => {
            let stderr = String::from_utf8_lossy(&output.stderr);
            Reading::Unavailable(format!(
                "journald could not be read: journalctl exited {} ({})",
                output.status.code().unwrap_or(-1),
                first_line(&stderr)
            ))
        }
        Ok(crate::verification::WaitOutcome::TimedOut(_)) => Reading::Unavailable(format!(
            "journald could not be read: journalctl did not answer within {}s",
            JOURNAL_TIMEOUT.as_secs()
        )),
        Err(error) => Reading::Unavailable(format!("journald could not be read: {error}")),
    }
}

fn read_file(path: &Path, display: &str, since_minutes: u64) -> Reading {
    use std::io::{Read, Seek, SeekFrom};

    let length = match std::fs::metadata(path) {
        Ok(meta) if meta.is_file() => meta.len(),
        Ok(_) => return Reading::Unavailable(format!("`{display}` is not a file")),
        Err(error) => return Reading::Unavailable(format!("cannot read `{display}`: {error}")),
    };
    let mut file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(error) => return Reading::Unavailable(format!("cannot read `{display}`: {error}")),
    };
    let tail_only = length > MAX_LOG_BYTES;
    if tail_only && let Err(error) = file.seek(SeekFrom::Start(length - MAX_LOG_BYTES)) {
        return Reading::Unavailable(format!("cannot read `{display}`: {error}"));
    }
    let mut bytes = Vec::new();
    if let Err(error) = file.read_to_end(&mut bytes) {
        return Reading::Unavailable(format!("cannot read `{display}`: {error}"));
    }
    let text = String::from_utf8_lossy(&bytes);
    let mut lines: Vec<String> = text.lines().map(str::to_owned).collect();
    let mut notes = Vec::new();
    if tail_only {
        // Seeking into the middle of a file lands mid-line, and that fragment is not a log entry.
        if !lines.is_empty() {
            lines.remove(0);
        }
        notes.push(format!(
            "`{display}` is {length} bytes; only its last {MAX_LOG_BYTES} bytes were read"
        ));
    }
    // A line with no parseable `Mon DD HH:MM:SS` timestamp is skipped, not guessed into the window.
    let (kept, unparsable, outside) = lines_in_window(&lines, since_minutes);
    if outside > 0 {
        notes.push(format!(
            "{outside} line(s) were older than the {since_minutes}-minute window and were not counted"
        ));
    }
    if unparsable > 0 {
        notes.push(format!(
            "{unparsable} line(s) had no parseable timestamp and were skipped, not counted"
        ));
    }
    Reading::Read(ReadLog {
        lines: kept,
        label: format!("file `{display}`"),
        notes,
    })
}

/// The machine's local wall clock for a moment given in Unix seconds, as libc's `tm` fills it in.
fn local_time(seconds: i64) -> libc::tm {
    let mut moment: libc::tm = unsafe { std::mem::zeroed() };
    // Safety: `localtime_r` writes only through the two pointers it is handed.
    unsafe { libc::localtime_r(&seconds, &mut moment) };
    moment
}

/// The one timestamp shape this tool parses: a leading syslog `Mon DD HH:MM:SS`, which carries
/// no year. Anything else — journald's ISO output, a bare message — reads as no timestamp.
fn parse_timestamp(line: &str) -> Option<(u32, u32, u32, u32, u32)> {
    let mut words = line.split_whitespace();
    let first = words.next()?;
    let month = MONTHS.iter().position(|name| *name == first)? as u32 + 1;
    let day: u32 = words.next()?.parse().ok()?;
    let mut clock = words.next()?.split(':');
    let hour: u32 = clock.next()?.parse().ok()?;
    let minute: u32 = clock.next()?.parse().ok()?;
    let second: u32 = clock.next()?.parse().ok()?;
    let plausible = (1..=12).contains(&month)
        && (1..=31).contains(&day)
        && hour < 24
        && minute < 60
        && second < 60;
    plausible.then_some((month, day, hour, minute, second))
}

/// Days since the Unix epoch for a civil date — the standard era-based conversion, so a stamp's
/// year can be resolved without a date library.
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let year = year - i64::from(month <= 2);
    let era = year.div_euclid(400);
    let year_of_era = year - era * 400;
    let month_shifted = i64::from(if month > 2 { month - 3 } else { month + 9 });
    let day_of_year = (153 * month_shifted + 2) / 5 + i64::from(day) - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

/// Seconds on a notional clock that reads `Mon DD HH:MM:SS` wall time: both a parsed stamp and
/// "now" are put on it, so they compare without any timezone arithmetic.
fn wall_seconds(year: i64, month: u32, day: u32, hour: u32, minute: u32, second: u32) -> i64 {
    days_from_civil(year, month, day) * 86_400
        + i64::from(hour) * 3_600
        + i64::from(minute) * 60
        + i64::from(second)
}

/// Keeps the lines whose own timestamp falls inside the window, the way `journalctl --since`
/// windows journald, and reports how many had no parseable timestamp and how many fell outside.
fn lines_in_window(lines: &[String], since_minutes: u64) -> (Vec<String>, usize, usize) {
    let seconds_now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    let now = local_time(seconds_now);
    let now_stamp = (
        (now.tm_mon + 1) as u32,
        now.tm_mday as u32,
        now.tm_hour as u32,
        now.tm_min as u32,
        now.tm_sec as u32,
    );
    let year_now = i64::from(now.tm_year) + 1_900;
    let window_start = days_from_civil(year_now, now_stamp.0, now_stamp.1) * 86_400
        + i64::from(now.tm_hour) * 3_600
        + i64::from(now.tm_min) * 60
        + i64::from(now.tm_sec)
        - since_minutes as i64 * 60;
    let mut kept = Vec::new();
    let mut unparsable = 0;
    let mut outside = 0;
    for line in lines {
        match parse_timestamp(line) {
            Some(stamp) => {
                // A syslog stamp carries no year: read it in the current year, and in the
                // previous one when that would put it in the future.
                let stamp_year = if stamp > now_stamp {
                    year_now - 1
                } else {
                    year_now
                };
                let seconds = wall_seconds(stamp_year, stamp.0, stamp.1, stamp.2, stamp.3, stamp.4);
                if seconds >= window_start {
                    kept.push(line.clone());
                } else {
                    outside += 1;
                }
            }
            None => unparsable += 1,
        }
    }
    (kept, unparsable, outside)
}

fn first_line(text: &str) -> String {
    let line = text.lines().next().unwrap_or("").trim();
    if line.chars().count() > 200 {
        format!("{}…", line.chars().take(200).collect::<String>())
    } else if line.is_empty() {
        "no stderr".to_owned()
    } else {
        line.to_owned()
    }
}

#[derive(Default)]
struct Tally {
    total: usize,
    shapes: [usize; SHAPES.len()],
    sources: BTreeMap<String, usize>,
    unattributed: usize,
}

fn shape_of(line: &str) -> Option<usize> {
    let lowered = line.to_ascii_lowercase();
    SHAPES
        .iter()
        .position(|(_, needle)| lowered.contains(needle))
}

/// The address a failed-login line blames, when one is written in a shape this tool knows:
/// sshd's `from 203.0.113.5 port 22` and PAM's `rhost=203.0.113.5`.
fn source_ip(line: &str) -> Option<String> {
    let token = if let Some((_, rest)) = line.split_once("rhost=") {
        rest.split_whitespace().next()?
    } else if let Some((_, rest)) = line.split_once(" from ") {
        rest.split_whitespace().next()?
    } else {
        return None;
    };
    let cleaned = token.trim_matches(|character: char| {
        !(character.is_ascii_alphanumeric() || matches!(character, '.' | ':' | '-' | '_'))
    });
    let plausible = !cleaned.is_empty()
        && cleaned.len() <= 64
        && cleaned.chars().any(|character| character.is_ascii_digit())
        && cleaned.chars().all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '.' | ':' | '-' | '_')
        });
    plausible.then(|| cleaned.to_owned())
}

fn tally(lines: &[String]) -> Tally {
    let mut tally = Tally::default();
    for line in lines {
        let Some(index) = shape_of(line) else {
            continue;
        };
        tally.total += 1;
        tally.shapes[index] += 1;
        match source_ip(line) {
            Some(address) => *tally.sources.entry(address).or_default() += 1,
            None => tally.unattributed += 1,
        }
    }
    tally
}

/// Speaks only from the tallied counts: a shared shape of failures, never proof of an attack.
fn assess(tally: &Tally) -> Option<String> {
    if tally.total == 0 {
        return None;
    }
    if tally.sources.is_empty() {
        return Some(format!(
            "{} failures with no source address in the log — the cause cannot be told from this log",
            tally.total
        ));
    }
    let heaviest = tally.sources.values().copied().max().unwrap_or(0);
    if heaviest >= 5 {
        return Some(format!(
            "one address tried {heaviest} times in this window — that looks like a brute-force \
             attempt, not a typo"
        ));
    }
    let repeating = tally.sources.values().filter(|count| **count >= 2).count();
    if repeating >= 3 {
        return Some(format!(
            "{repeating} addresses tried more than once each — that looks like a coordinated scan"
        ));
    }
    if tally.total >= 10 {
        return Some(
            "many single failures from different addresses — that looks like automated scanning"
                .to_owned(),
        );
    }
    Some(format!(
        "no pattern: {} failures spread across addresses, which is what typos and stale credentials \
         look like",
        tally.total
    ))
}

fn report(log: &ReadLog, window: &str) -> String {
    let tally = tally(&log.lines);
    let mut out = String::new();
    out.push_str(
        "system.threats counts failed authentication lines and nothing else: it reads no \
         packets, watches no processes, and says nothing about intent\n",
    );
    out.push_str(&format!("source: {}\n", log.label));
    out.push_str(&format!("window: {window}\n"));
    for note in &log.notes {
        out.push_str(&format!("note: {note}\n"));
    }
    out.push_str(&format!("lines read: {}\n", log.lines.len()));
    if tally.total == 0 {
        out.push_str(
            "failed-login lines: 0 — none of the documented shapes appeared in what was read; a \
             zero is not evidence that no attempts occurred\n",
        );
        return out;
    }
    out.push_str(&format!("failed-login lines: {}\n", tally.total));
    if let Some(assessment) = assess(&tally) {
        out.push_str(&format!("assessment: {assessment}\n"));
    }
    out.push_str("by shape:\n");
    for (index, (label, _)) in SHAPES.iter().enumerate() {
        let count = tally.shapes[index];
        if count > 0 {
            out.push_str(&format!("  {label}: {count}\n"));
        }
    }
    let mut ranked: Vec<(String, usize)> = tally.sources.into_iter().collect();
    ranked.sort_by(|left, right| right.1.cmp(&left.1).then_with(|| left.0.cmp(&right.0)));
    if ranked.is_empty() {
        out.push_str("by source address: none — no address could be parsed from those lines\n");
    } else {
        out.push_str("by source address:\n");
        for (address, count) in ranked.iter().take(MAX_LISTED_SOURCES) {
            out.push_str(&format!("  {address}: {count}\n"));
        }
        if ranked.len() > MAX_LISTED_SOURCES {
            out.push_str(&format!(
                "  … and {} more address(es) not listed\n",
                ranked.len() - MAX_LISTED_SOURCES
            ));
        }
    }
    if tally.unattributed > 0 {
        out.push_str(&format!(
            "unattributed: {} (no address was parseable on the line)\n",
            tally.unattributed
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn workspace(root: &Path) -> ToolContext {
        ToolContext {
            workspace_root: root.to_path_buf(),
            ..ToolContext::default()
        }
    }

    fn from_sources(sources: &[(&str, usize)], unattributed: usize) -> Tally {
        let mut tally = Tally {
            total: sources.iter().map(|(_, count)| count).sum::<usize>() + unattributed,
            unattributed,
            ..Tally::default()
        };
        for (address, count) in sources {
            tally.sources.insert((*address).to_owned(), *count);
        }
        tally
    }

    #[test]
    fn one_source_repeating_is_named_a_brute_force_attempt() {
        let assessment = assess(&from_sources(&[("203.0.113.5", 5)], 0)).unwrap();
        assert!(assessment.contains("tried 5 times"), "{assessment}");
        assert!(assessment.contains("brute-force attempt"), "{assessment}");
        assert!(!assessment.contains("coordinated scan"), "{assessment}");
        assert!(
            !assessment.contains("compromised") && !assessment.contains("safe"),
            "the assessment must not claim a compromise or safety: {assessment}"
        );
    }

    #[test]
    fn many_addresses_trying_twice_is_named_a_scan() {
        let tally = from_sources(
            &[("203.0.113.5", 2), ("198.51.100.7", 2), ("192.0.2.9", 2)],
            0,
        );
        let assessment = assess(&tally).unwrap();
        assert!(
            assessment.contains("3 addresses tried more than once each"),
            "{assessment}"
        );
        assert!(assessment.contains("coordinated scan"), "{assessment}");
        assert!(!assessment.contains("brute-force"), "{assessment}");
    }

    #[test]
    fn failures_with_no_address_are_said_to_be_undecidable() {
        let tally = from_sources(&[], 6);
        assert_eq!(
            assess(&tally).as_deref(),
            Some(
                "6 failures with no source address in the log — the cause cannot be told from this \
                 log"
            )
        );
    }

    #[test]
    fn a_clean_log_has_no_assessment() {
        assert_eq!(assess(&Tally::default()), None);
        let log = ReadLog {
            lines: Vec::new(),
            label: "journald".to_owned(),
            notes: Vec::new(),
        };
        let report = report(&log, "none");
        assert!(
            !report.contains("assessment:"),
            "a zero count has nothing to assess: {report}"
        );
    }

    /// A syslog `Mon DD HH:MM:SS` stamp for `seconds_ago` on this machine's clock, in the shape
    /// the tool parses out of a log file.
    fn syslog_ago(seconds_ago: i64) -> String {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;
        let moment = local_time(now - seconds_ago);
        format!(
            "{} {:2} {:02}:{:02}:{:02}",
            MONTHS[moment.tm_mon as usize],
            moment.tm_mday,
            moment.tm_hour,
            moment.tm_min,
            moment.tm_sec
        )
    }

    #[test]
    fn a_failed_login_burst_is_reported_with_its_source() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(
            directory.path().join("auth.log"),
            format!(
                "{} host sshd[1]: Failed password for root from 203.0.113.5 port 40022 ssh2\n\
                 {} host sshd[1]: Failed password for invalid user admin from 203.0.113.5 port 40026 ssh2\n\
                 {} host sshd[1]: Invalid user oracle from 198.51.100.7 port 50122\n\
                 {} host sshd[1]: Failed password for root from 198.51.100.7 port 50130 ssh2\n\
                 {} host CRON[9]: (root) CMD (logrotate)\n\
                 {} host sshd[1]: Accepted password for root from 192.0.2.1 port 60000 ssh2\n",
                syslog_ago(5),
                syslog_ago(9),
                syslog_ago(13),
                syslog_ago(15),
                syslog_ago(20),
                syslog_ago(60)
            ),
        )
        .unwrap();

        let output = SystemThreats
            .run(
                &json!({"source": "file", "path": "auth.log"}),
                &workspace(directory.path()),
            )
            .unwrap();

        assert!(output.ok, "{}", output.content);
        assert!(
            output.content.contains("failed-login lines: 4"),
            "{}",
            output.content
        );
        assert!(
            output.content.contains("203.0.113.5: 2"),
            "{}",
            output.content
        );
        assert!(
            output.content.contains("198.51.100.7: 2"),
            "{}",
            output.content
        );
        assert!(
            !output.content.contains("192.0.2.1"),
            "an accepted login is not a failed login: {}",
            output.content
        );
        assert!(
            !output.content.contains("CRON"),
            "a line outside the documented shapes is not counted: {}",
            output.content
        );
    }

    #[test]
    fn an_unreadable_log_is_reported_as_no_claim() {
        let directory = tempfile::tempdir().unwrap();

        let output = SystemThreats
            .run(
                &json!({"source": "file", "path": "absent.log"}),
                &workspace(directory.path()),
            )
            .unwrap();

        assert!(
            output.ok,
            "an unreadable log is a degraded success, not a tool failure: {}",
            output.content
        );
        assert!(
            output
                .content
                .contains("no authentication log was readable; nothing is claimed"),
            "{}",
            output.content
        );
        assert!(output.content.contains("absent.log"), "{}", output.content);
        assert!(
            !output.content.contains("failed-login lines: 0"),
            "an unread log must not be dressed up as a zero count: {}",
            output.content
        );
    }

    #[test]
    fn a_log_with_no_failed_logins_says_zero_is_not_evidence() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(
            directory.path().join("auth.log"),
            format!(
                "{} host sshd[1]: Accepted password for root from 192.0.2.1 port 60000 ssh2\n",
                syslog_ago(30)
            ),
        )
        .unwrap();

        let output = SystemThreats
            .run(
                &json!({"source": "file", "path": "auth.log"}),
                &workspace(directory.path()),
            )
            .unwrap();

        assert!(output.ok, "{}", output.content);
        assert!(
            output.content.contains("a zero is not evidence"),
            "{}",
            output.content
        );
    }

    #[test]
    fn only_failures_inside_the_window_are_counted() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(
            directory.path().join("auth.log"),
            format!(
                "{} host sshd[1]: Failed password for root from 203.0.113.5 port 40022 ssh2\n\
                 {} host sshd[1]: Failed password for root from 198.51.100.7 port 50130 ssh2\n",
                syslog_ago(30),
                syslog_ago(2 * 60 * 60)
            ),
        )
        .unwrap();

        let output = SystemThreats
            .run(
                &json!({"source": "file", "path": "auth.log"}),
                &workspace(directory.path()),
            )
            .unwrap();

        assert!(output.ok, "{}", output.content);
        assert!(
            output.content.contains("failed-login lines: 1"),
            "{}",
            output.content
        );
        assert!(
            !output.content.contains("198.51.100.7"),
            "a failure two hours ago is outside the default hour and is not counted: {}",
            output.content
        );
        assert!(
            output
                .content
                .contains("1 line(s) were older than the 60-minute window"),
            "{}",
            output.content
        );
    }

    #[test]
    fn an_unparsable_line_is_skipped_not_counted() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(
            directory.path().join("auth.log"),
            format!(
                "Failed password for root from 203.0.113.5 port 40022 ssh2\n\
                 {} host sshd[1]: Failed password for root from 198.51.100.7 port 50130 ssh2\n",
                syslog_ago(30)
            ),
        )
        .unwrap();

        let output = SystemThreats
            .run(
                &json!({"source": "file", "path": "auth.log"}),
                &workspace(directory.path()),
            )
            .unwrap();

        assert!(output.ok, "{}", output.content);
        assert!(
            output.content.contains("failed-login lines: 1"),
            "{}",
            output.content
        );
        assert!(
            !output.content.contains("203.0.113.5"),
            "a line with no parseable timestamp is not counted: {}",
            output.content
        );
        assert!(
            output
                .content
                .contains("1 line(s) had no parseable timestamp"),
            "{}",
            output.content
        );
    }

    #[test]
    fn the_window_defaults_and_is_capped_at_a_day() {
        assert_eq!(window_minutes(&json!({})), 60);
        assert_eq!(window_minutes(&json!({"since_minutes": 15})), 15);
        assert_eq!(window_minutes(&json!({"since_minutes": 0})), 1);
        assert_eq!(window_minutes(&json!({"since_minutes": 100_000})), 1_440);
    }

    #[test]
    fn an_unknown_source_is_refused() {
        let directory = tempfile::tempdir().unwrap();
        let output = SystemThreats
            .run(&json!({"source": "wifi"}), &workspace(directory.path()))
            .unwrap();
        assert!(!output.ok, "{}", output.content);
        assert!(output.content.contains("journald"), "{}", output.content);
        assert!(output.content.contains("file"), "{}", output.content);
    }

    #[test]
    fn the_tool_is_registered_and_advertises_its_schema() {
        let registry = ToolRegistry::with_builtins();
        let tool = registry
            .get("system.threats")
            .expect("system.threats registered");
        assert_eq!(tool.spec().name, "system.threats");
        assert_eq!(tool.spec().schema["type"], "object");
        assert_eq!(
            tool.spec().schema["properties"]["since_minutes"]["type"],
            "integer"
        );
        assert_eq!(
            tool.spec().schema["properties"]["source"]["enum"][0],
            "journald"
        );
        assert_eq!(
            tool.spec().schema["properties"]["source"]["enum"][1],
            "file"
        );
        assert_eq!(tool.spec().schema["properties"]["path"]["type"], "string");
        assert!(
            tool.spec().description.contains("counts failed logins"),
            "the description must not claim detection: {}",
            tool.spec().description
        );
        assert!(registry.names().contains(&"system.threats".to_owned()));
    }

    #[test]
    fn the_permission_is_a_read_with_no_side_effect() {
        let from_file = SystemThreats
            .permission(&json!({"source": "file", "path": "auth.log"}))
            .unwrap();
        assert_eq!(from_file.action, ActionKind::Read);
        assert_eq!(from_file.side_effect, SideEffect::None);
        assert_eq!(from_file.verb, "system.threats");
        assert_eq!(from_file.resource, "auth.log");

        let from_journald = SystemThreats.permission(&json!({})).unwrap();
        assert_eq!(from_journald.resource, "journald");
    }
}
