//! 4-Phase Sleep-Time Dreamer (`Dreamer`):
//! 1. **Orient**: list MemFS files and inspect `MEMORY.md`.
//! 2. **Gather**: read `KernelStore::list_events(session_id, watermark)` and extract key signals.
//! 3. **Consolidate**: scrub secrets, upsert facts into `BiTemporalStore`, and write session + `MEMORY.md` atomically.
//! 4. **Prune & Index**: enforce `MAX_MEMORY_LINES = 200` cap on `MEMORY.md` and advance the durable watermark.

use crate::graph::BiTemporalStore;
use crate::memfs::MemFs;
use crate::{Result, format_sha256_hex};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fmt::Write as _;
use vikram_kernel::{Event, EventMsg, KernelStore, TurnOutcome};

pub const MAX_MEMORY_LINES: usize = 200;

/// Default bounded TTL (7 days) for ephemeral session facts consolidated by [`Dreamer`].
pub const DEFAULT_SESSION_FACT_TTL_MS: u64 = 7 * 24 * 60 * 60 * 1000;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DreamReport {
    pub oriented_files: usize,
    pub gathered_events: usize,
    pub facts_consolidated: usize,
    pub pruned_lines: usize,
    pub git_commit_sha: Option<String>,
    #[serde(default)]
    pub expired_tombstoned: usize,
    #[serde(default)]
    pub expired_purged: usize,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DreamerHealthSummary {
    pub total_episodes: usize,
    pub consolidated_count: usize,
    pub pending_count: usize,
    pub compiled_skills: usize,
    pub last_run_ms: Option<u64>,
}

/// Summarize dreamer consolidation health across `KernelStore`, `BiTemporalStore`, and `MemFs`.
pub async fn summarize_health(
    store: &KernelStore,
    kg: &BiTemporalStore,
    memfs: &MemFs,
) -> Result<DreamerHealthSummary> {
    let sessions = store.list_sessions(i64::MAX as usize).await?;
    let total_episodes = sessions.len();
    let mut consolidated_count = 0usize;
    let mut pending_count = 0usize;

    for session in &sessions {
        let watermark = kg.get_dream_watermark(&session.session_id).await?;
        let pending_events = store.list_events(&session.session_id, watermark).await?;
        if pending_events.is_empty() && watermark > 0 {
            consolidated_count += 1;
        } else if !pending_events.is_empty() {
            pending_count += 1;
        }
    }

    let files = memfs.list_files().await?;
    let compiled_skills = files
        .iter()
        .filter(|path| path.starts_with("skills/") && path.ends_with("/SKILL.md"))
        .count();
    let last_run_ms = kg.last_dream_run_ms().await?;

    Ok(DreamerHealthSummary {
        total_episodes,
        consolidated_count,
        pending_count,
        compiled_skills,
        last_run_ms,
    })
}

#[derive(Debug, Clone)]
struct ExtractedSignal {
    predicate: String,
    object: String,
    confidence: f64,
    valid_from_ms: u64,
    source_uri: String,
    summary_line: String,
}

/// Sleep-time memory consolidation engine across `KernelStore`, `BiTemporalStore`, and `MemFs`.
#[derive(Debug, Clone, Default)]
pub struct Dreamer;

impl Dreamer {
    pub fn new() -> Self {
        Self
    }

    /// Execute a full 4-phase consolidation cycle for `session_id`.
    pub async fn run_cycle(
        &self,
        store: &KernelStore,
        session_id: &str,
        kg: &BiTemporalStore,
        memfs: &MemFs,
        now_ms: u64,
    ) -> Result<DreamReport> {
        // Phase 1: Orient
        let files = memfs.list_files().await?;
        let oriented_files = files.len();
        let existing_memory = if files.iter().any(|f| f == "MEMORY.md") {
            memfs.read("MEMORY.md").await?
        } else {
            "# MEMORY\n".to_owned()
        };

        // Phase 2: Gather (incremental from durable watermark)
        let watermark = kg.get_dream_watermark(session_id).await?;
        let events = store.list_events(session_id, watermark).await?;
        let gathered_events = events.len();
        let max_seq = events.iter().map(|ev| ev.seq).max().unwrap_or(watermark);
        let mut signals = extract_signals(store, session_id, &events, now_ms).await?;
        // Never consolidate assistant greeting chatter into durable memory.
        signals.retain(|signal| !crate::is_greeting_memory_line(&signal.summary_line));

        // Phase 3: Consolidate (Knowledge Graph + Session Markdown + MEMORY.md)
        let subject = format!("session:{session_id}");
        let scope = format!("session:{session_id}");
        let expires_at_ms = Some(now_ms.saturating_add(DEFAULT_SESSION_FACT_TTL_MS));
        let mut facts_consolidated = 0usize;
        for sig in &signals {
            let clean_object = scrub_secrets(&sig.object);
            kg.assert_fact_scoped(
                &subject,
                &sig.predicate,
                &clean_object,
                sig.confidence,
                sig.valid_from_ms,
                now_ms,
                &sig.source_uri,
                &scope,
                expires_at_ms,
            )
            .await?;
            facts_consolidated += 1;
        }

        let cleaned_existing = crate::strip_greeting_memory_lines(&existing_memory);
        let mut updated_memory = if cleaned_existing.trim().is_empty() {
            "# MEMORY\n".to_owned()
        } else {
            cleaned_existing
        };
        if !updated_memory.ends_with('\n') {
            updated_memory.push('\n');
        }
        for sig in &signals {
            let clean_summary = scrub_secrets(&sig.summary_line);
            let _ = writeln!(
                updated_memory,
                "- [{} | {}] {}",
                now_ms, session_id, clean_summary
            );
        }

        // Phase 4: Prune & Index
        let (pruned_memory, pruned_lines) = prune_memory_lines(&updated_memory, MAX_MEMORY_LINES);
        // Soft expiry sweep: tombstone expired facts while preserving audit history.
        let purge = kg.purge_expired(now_ms, None, false).await?;
        let expired_tombstoned = purge.tombstoned;
        let expired_purged = purge.purged;

        let git_commit_sha = if facts_consolidated > 0 || pruned_lines > 0 {
            let session_rel_path =
                format!("projects/session_{}.md", sanitize_session_id(session_id));
            let session_md = render_session_markdown(session_id, now_ms, gathered_events, &signals);
            let commit_msg = format!(
                "chore(dreamer): consolidate session `{session_id}` ({facts_consolidated} facts, {pruned_lines} pruned)"
            );
            let sha = memfs
                .write_many_and_commit(
                    &[
                        (&session_rel_path, &session_md),
                        ("MEMORY.md", &pruned_memory),
                    ],
                    &commit_msg,
                )
                .await?;
            Some(sha)
        } else {
            None
        };

        if max_seq > watermark {
            kg.set_dream_watermark(session_id, max_seq, now_ms).await?;
        }

        tracing::info!(
            session_id = %session_id,
            oriented_files,
            gathered_events,
            facts_consolidated,
            pruned_lines,
            expired_tombstoned,
            expired_purged,
            committed = git_commit_sha.is_some(),
            "completed dreamer consolidation cycle"
        );

        Ok(DreamReport {
            oriented_files,
            gathered_events,
            facts_consolidated,
            pruned_lines,
            git_commit_sha,
            expired_tombstoned,
            expired_purged,
        })
    }
}

async fn extract_signals(
    store: &KernelStore,
    session_id: &str,
    events: &[Event],
    now_ms: u64,
) -> Result<Vec<ExtractedSignal>> {
    let mut signals = Vec::new();
    let mut pending_text = String::new();
    let mut pending_text_ts = 0u64;
    let mut pending_text_seq = 0u64;

    for event in events {
        let valid_ms = normalize_valid_ms(event.ts_ms, now_ms);
        match &event.msg {
            EventMsg::TextDelta { text } => {
                if pending_text.is_empty() {
                    pending_text_ts = valid_ms;
                    pending_text_seq = event.seq;
                }
                pending_text.push_str(text);
            }
            _ => {
                flush_text_signal(
                    session_id,
                    &mut pending_text,
                    pending_text_ts,
                    pending_text_seq,
                    &mut signals,
                );
            }
        }

        match &event.msg {
            EventMsg::ToolCallCompleted {
                call_id,
                tool,
                ok,
                duration_ms,
                artifact_uri,
                ..
            } => {
                let artifact_note = if let Some(uri) = artifact_uri {
                    scrub_secrets(&read_artifact_hint(store, uri).await?)
                } else {
                    String::new()
                };
                let source_uri = artifact_uri
                    .clone()
                    .unwrap_or_else(|| format!("kernel://session/{session_id}/seq/{}", event.seq));
                let object = scrub_secrets(&format!(
                    "{tool} ok={ok} duration_ms={duration_ms} call_id={call_id}{artifact_note}"
                ));
                let summary_line = scrub_secrets(&format!(
                    "tool `{tool}` ok={ok} ({duration_ms}ms){artifact_note}"
                ));
                signals.push(ExtractedSignal {
                    predicate: format!("tool_completed:{tool}:seq_{}", event.seq),
                    object,
                    confidence: if *ok { 0.95 } else { 0.85 },
                    valid_from_ms: valid_ms,
                    source_uri,
                    summary_line,
                });
            }
            EventMsg::ToolCallAborted {
                call_id,
                tool,
                reason,
            } => {
                let clean_reason = scrub_secrets(&single_line(&scrub_secrets(reason), 160));
                signals.push(ExtractedSignal {
                    predicate: format!("tool_aborted:{tool}:seq_{}", event.seq),
                    object: scrub_secrets(&format!(
                        "{tool} aborted call_id={call_id}: {clean_reason}"
                    )),
                    confidence: 0.90,
                    valid_from_ms: valid_ms,
                    source_uri: format!("kernel://session/{session_id}/seq/{}", event.seq),
                    summary_line: scrub_secrets(&format!("tool `{tool}` aborted: {clean_reason}")),
                });
            }
            EventMsg::ContextCompacted {
                node_id,
                folded_messages,
                saved_chars,
            } => {
                let clean_node = scrub_secrets(node_id);
                signals.push(ExtractedSignal {
                    predicate: format!("context_compacted:seq_{}", event.seq),
                    object: format!(
                        "node={clean_node} folded_messages={folded_messages} saved_chars={saved_chars}"
                    ),
                    confidence: 0.90,
                    valid_from_ms: valid_ms,
                    source_uri: format!("kernel://session/{session_id}/seq/{}", event.seq),
                    summary_line: format!(
                        "compacted {folded_messages} messages into `{clean_node}` (saved {saved_chars} chars)"
                    ),
                });
            }
            EventMsg::TurnFinished { outcome, usage } => {
                let outcome_label = scrub_secrets(&format_outcome(outcome));
                signals.push(ExtractedSignal {
                    predicate: "turn_outcome".to_owned(),
                    object: format!(
                        "{outcome_label} (in={}, out={})",
                        usage.input_tokens, usage.output_tokens
                    ),
                    confidence: 1.0,
                    valid_from_ms: valid_ms,
                    source_uri: format!("kernel://session/{session_id}/seq/{}", event.seq),
                    summary_line: format!(
                        "turn outcome: {outcome_label} (tokens in={} out={})",
                        usage.input_tokens, usage.output_tokens
                    ),
                });
            }
            EventMsg::Error { message } => {
                let clean_msg = scrub_secrets(&single_line(&scrub_secrets(message), 160));
                signals.push(ExtractedSignal {
                    predicate: format!("session_error:seq_{}", event.seq),
                    object: clean_msg.clone(),
                    confidence: 0.90,
                    valid_from_ms: valid_ms,
                    source_uri: format!("kernel://session/{session_id}/seq/{}", event.seq),
                    summary_line: format!("error: {clean_msg}"),
                });
            }
            EventMsg::UserPrompt { .. }
            | EventMsg::TurnStarted
            | EventMsg::StepStarted { .. }
            | EventMsg::TextDelta { .. }
            | EventMsg::ThinkingDelta { .. }
            | EventMsg::ToolCallStarted { .. }
            | EventMsg::ApprovalRequested { .. }
            | EventMsg::AwakeableSuspended { .. }
            | EventMsg::AwakeableResolved { .. }
            | EventMsg::CacheBreakDetected { .. }
            | EventMsg::StopVetoed { .. }
            | EventMsg::BeliefUpdated { .. }
            | EventMsg::EntityActivity(_)
            | EventMsg::RegistryChanged { .. }
            | EventMsg::LiveViewportUpdated { .. }
            | EventMsg::LiveViewportClosed
            | EventMsg::AmbientSignalPromoted { .. }
            | EventMsg::TaskUpdated { .. }
            | EventMsg::ReminderDue { .. }
            | EventMsg::AskUserRequested { .. } => {}
        }
    }

    flush_text_signal(
        session_id,
        &mut pending_text,
        pending_text_ts,
        pending_text_seq,
        &mut signals,
    );

    Ok(signals)
}

fn flush_text_signal(
    session_id: &str,
    pending_text: &mut String,
    ts_ms: u64,
    seq: u64,
    signals: &mut Vec<ExtractedSignal>,
) {
    let trimmed = pending_text.trim();
    if trimmed.is_empty() {
        pending_text.clear();
        return;
    }

    let scrubbed = scrub_secrets(trimmed);
    let snippet = scrub_secrets(&single_line(&scrubbed, 200));
    signals.push(ExtractedSignal {
        predicate: format!("session_note:seq_{seq}"),
        object: snippet.clone(),
        confidence: 0.75,
        valid_from_ms: ts_ms,
        source_uri: format!("kernel://session/{session_id}/seq/{seq}"),
        summary_line: format!("note: {snippet}"),
    });
    pending_text.clear();
}

/// Scrub common secret/credential patterns (`Bearer `, `sk-`, `sk-ant-`, `ghp_`,
/// `AKIA`, `BEGIN PRIVATE KEY`, `eyJ...` JWTs) before persisting to `BiTemporalStore`
/// or `MemFs`.
pub fn scrub_secrets(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut pos = 0usize;
    let mut prev_alnum = false;

    while pos < raw.len() {
        let rest = &raw[pos..];

        // 1. PEM private key blocks: -----BEGIN ... PRIVATE KEY----- ... -----END ...-----
        if rest.starts_with("-----BEGIN") {
            let line_end = rest.find('\n').unwrap_or(rest.len());
            if rest[..line_end].contains("PRIVATE KEY") {
                let after_header = &rest[line_end..];
                let advance = if let Some(end_idx) = after_header.find("-----END") {
                    let tail = &after_header[end_idx + 8..];
                    let closing = tail
                        .find("-----")
                        .map(|i| i + 5)
                        .unwrap_or_else(|| tail.find('\n').unwrap_or(tail.len()));
                    line_end + end_idx + 8 + closing
                } else {
                    rest.len()
                };
                out.push_str("[REDACTED]");
                pos += advance;
                prev_alnum = false;
                continue;
            }
        }

        // Bare BEGIN PRIVATE KEY without PEM dashes
        if rest.starts_with("BEGIN PRIVATE KEY") {
            let advance = rest.find('\n').unwrap_or(rest.len());
            out.push_str("[REDACTED]");
            pos += advance;
            prev_alnum = false;
            continue;
        }

        if !prev_alnum {
            // 2. Bearer <token>
            if let Some(after) = rest.strip_prefix("Bearer ") {
                let tok_len = consume_len(after, |c| {
                    !c.is_whitespace() && !matches!(c, '"' | '\'' | ',' | ';' | ')' | ']' | '}')
                });
                out.push_str("[REDACTED]");
                if tok_len == 0 && after.starts_with(char::is_whitespace) {
                    out.push(' ');
                }
                pos += "Bearer ".len() + tok_len;
                prev_alnum = false;
                continue;
            }

            // 3. sk-ant-... and sk-...
            if rest.starts_with("sk-ant-") || rest.starts_with("sk-") {
                let prefix_len = if rest.starts_with("sk-ant-") { 7 } else { 3 };
                let after = &rest[prefix_len..];
                let tok_len =
                    consume_len(after, |c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
                if tok_len > 0 || prefix_len == 7 {
                    out.push_str("[REDACTED]");
                    pos += prefix_len + tok_len;
                    prev_alnum = false;
                    continue;
                }
            }

            // 4. ghp_...
            if let Some(after) = rest.strip_prefix("ghp_") {
                let tok_len = consume_len(after, |c| c.is_ascii_alphanumeric() || c == '_');
                if tok_len > 0 {
                    out.push_str("[REDACTED]");
                    pos += "ghp_".len() + tok_len;
                    prev_alnum = false;
                    continue;
                }
            }

            // 5. AKIA...
            if let Some(after) = rest.strip_prefix("AKIA") {
                let tok_len = consume_len(after, |c| c.is_ascii_alphanumeric());
                if tok_len > 0 {
                    out.push_str("[REDACTED]");
                    pos += "AKIA".len() + tok_len;
                    prev_alnum = false;
                    continue;
                }
            }

            // 6. eyJ... (JWT / base64url JSON tokens)
            if rest.starts_with("eyJ") {
                let raw_len = consume_len(rest, |c| {
                    c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '=')
                });
                let matched = rest[..raw_len].trim_end_matches('.');
                if matched.len() >= 6 {
                    out.push_str("[REDACTED]");
                    pos += matched.len();
                    prev_alnum = false;
                    continue;
                }
            }
        }

        let ch = rest.chars().next().expect("pos < raw.len()");
        out.push(ch);
        prev_alnum = ch.is_ascii_alphanumeric();
        pos += ch.len_utf8();
    }

    out
}

fn consume_len(s: &str, pred: impl Fn(char) -> bool) -> usize {
    let mut len = 0usize;
    for ch in s.chars() {
        if pred(ch) {
            len += ch.len_utf8();
        } else {
            break;
        }
    }
    len
}

async fn read_artifact_hint(store: &KernelStore, uri: &str) -> Result<String> {
    let Some(bytes) = store.get_artifact(uri).await? else {
        return Ok(String::new());
    };
    if let Ok(json) = serde_json::from_slice::<serde_json::Value>(&bytes) {
        let compact = single_line(&json.to_string(), 96);
        return Ok(format!(" artifact={compact}"));
    }
    if let Ok(text) = std::str::from_utf8(&bytes) {
        let snippet = single_line(text, 96);
        if !snippet.is_empty() {
            return Ok(format!(" artifact={snippet}"));
        }
    }
    Ok(format!(" artifact_bytes={}", bytes.len()))
}

fn format_outcome(outcome: &TurnOutcome) -> String {
    match outcome {
        TurnOutcome::Completed => "completed".to_owned(),
        TurnOutcome::BudgetExhausted { reason } => {
            format!("budget_exhausted: {}", single_line(reason, 80))
        }
        TurnOutcome::Cancelled => "cancelled".to_owned(),
        TurnOutcome::Refused => "refused".to_owned(),
        TurnOutcome::Failed { error } => format!("failed: {}", single_line(error, 80)),
    }
}

fn normalize_valid_ms(event_ts_ms: u64, now_ms: u64) -> u64 {
    if event_ts_ms == 0 || event_ts_ms > now_ms {
        now_ms
    } else {
        event_ts_ms
    }
}

fn single_line(raw: &str, max_chars: usize) -> String {
    let collapsed: String = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut out = String::new();
    for (idx, ch) in collapsed.chars().enumerate() {
        if idx >= max_chars {
            out.push_str("...");
            break;
        }
        out.push(ch);
    }
    out
}

fn sanitize_session_id(session_id: &str) -> String {
    let clean: String = session_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if clean.is_empty() {
        "default".to_owned()
    } else {
        clean
    }
}

fn render_session_markdown(
    session_id: &str,
    now_ms: u64,
    gathered_events: usize,
    signals: &[ExtractedSignal],
) -> String {
    let mut hasher = Sha256::new();
    for sig in signals {
        hasher.update(sig.predicate.as_bytes());
        hasher.update(sig.object.as_bytes());
    }
    let digest = format_sha256_hex(hasher);

    let mut md = String::new();
    let _ = writeln!(md, "# Session `{session_id}`");
    let _ = writeln!(md);
    let _ = writeln!(md, "- Consolidated at: `{now_ms}` ms");
    let _ = writeln!(md, "- Gathered events: `{gathered_events}`");
    let _ = writeln!(md, "- Signal digest: `{}`", &digest[..16]);
    let _ = writeln!(md);
    let _ = writeln!(md, "## Consolidated Signals");
    let _ = writeln!(md);
    for sig in signals {
        let _ = writeln!(
            md,
            "- `{}`: {} _(source: `{}`)_",
            sig.predicate, sig.object, sig.source_uri
        );
    }
    md
}

/// Trim `MEMORY.md` to at most `max_lines`, preserving the `# MEMORY` header
/// (if present) and dropping the oldest overflow entry lines.
pub fn prune_memory_lines(content: &str, max_lines: usize) -> (String, usize) {
    let lines: Vec<&str> = content.lines().collect();
    if lines.len() <= max_lines {
        let mut out = lines.join("\n");
        if !out.is_empty() {
            out.push('\n');
        }
        return (out, 0);
    }

    if max_lines == 0 {
        return (String::new(), lines.len());
    }

    let header_len = if lines.first().is_some_and(|l| l.starts_with("# ")) {
        if lines.get(1).is_some_and(|l| l.trim().is_empty()) && max_lines >= 2 {
            2
        } else {
            1
        }
    } else {
        0
    };

    let tail_budget = max_lines.saturating_sub(header_len);
    let tail_start = lines.len().saturating_sub(tail_budget);
    let pruned_lines = lines.len() - max_lines;

    let mut kept = Vec::with_capacity(max_lines);
    kept.extend_from_slice(&lines[..header_len]);
    kept.extend_from_slice(&lines[tail_start..]);

    let mut out = kept.join("\n");
    if !out.is_empty() {
        out.push('\n');
    }
    (out, pruned_lines)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;
    use vikram_kernel::TokenUsage;

    #[tokio::test]
    async fn dreamer_four_phase_cycle_consolidates_kg_and_caps_memory_md() {
        let dir = TempDir::new().unwrap();
        let store = KernelStore::open_in_memory().await.unwrap();
        let kg = BiTemporalStore::open_in_memory().await.unwrap();
        let memfs = MemFs::init(dir.path()).await.unwrap();

        // Pre-populate MEMORY.md past MAX_MEMORY_LINES to prove phase 4 pruning
        let mut seeded = String::from("# MEMORY\n");
        for i in 0..215 {
            let _ = writeln!(seeded, "- [old-{i}] historical memory line {i}");
        }
        memfs
            .write_and_commit("MEMORY.md", &seeded, "seed: overflow memory lines")
            .await
            .unwrap();

        let artifact_uri = store
            .put_artifact(br#"{"tests_passed":12,"crate":"vikram-memory"}"#)
            .await
            .unwrap();

        store
            .append_event(
                "ses-dream",
                1,
                1_000,
                &EventMsg::TextDelta {
                    text: "Implement Rust memory fabric and run cargo test".to_owned(),
                },
            )
            .await
            .unwrap();
        store
            .append_event(
                "ses-dream",
                1,
                1_100,
                &EventMsg::ToolCallCompleted {
                    call_id: "c1".to_owned(),
                    tool: "cargo_test".to_owned(),
                    ok: true,
                    duration_ms: 420,
                    artifact_uri: Some(artifact_uri.clone()),
                    output_preview: None,
                },
            )
            .await
            .unwrap();
        store
            .append_event(
                "ses-dream",
                1,
                1_200,
                &EventMsg::TurnFinished {
                    outcome: TurnOutcome::Completed,
                    usage: TokenUsage {
                        input_tokens: 120,
                        output_tokens: 45,
                        reasoning_tokens: 0,
                        cache_read_tokens: 0,
                        cache_write_tokens: 0,
                    },
                },
            )
            .await
            .unwrap();

        let dreamer = Dreamer::new();
        let report = dreamer
            .run_cycle(&store, "ses-dream", &kg, &memfs, 2_000)
            .await
            .unwrap();

        assert!(report.oriented_files >= 3);
        assert_eq!(report.gathered_events, 3);
        assert_eq!(report.facts_consolidated, 3);
        assert!(report.pruned_lines > 0);
        let commit_sha = report.git_commit_sha.expect("dreamer should commit");

        // Verify BiTemporalStore contains consolidated facts including artifact provenance
        let kg_results = kg.query_at("cargo_test", 2_000, 10).await.unwrap();
        let tool_fact = kg_results
            .iter()
            .find(|f| f.predicate.starts_with("tool_completed:cargo_test"))
            .expect("expected tool_completed:cargo_test fact in BiTemporalStore");
        assert_eq!(tool_fact.source_uri, artifact_uri);
        assert!(tool_fact.object.contains("tests_passed"));

        let outcome_results = kg.query_at("turn_outcome", 2_000, 10).await.unwrap();
        assert_eq!(outcome_results.len(), 1);
        assert!(outcome_results[0].object.contains("completed"));

        // Verify MEMORY.md is strictly <= MAX_MEMORY_LINES and keeps newest lines
        let memory_md = memfs.read("MEMORY.md").await.unwrap();
        let line_count = memory_md.lines().count();
        assert!(line_count <= MAX_MEMORY_LINES);
        assert_eq!(line_count, MAX_MEMORY_LINES);
        assert!(memory_md.starts_with("# MEMORY\n"));
        assert!(!memory_md.contains("historical memory line 0\n"));
        assert!(memory_md.contains("ses-dream"));

        // Verify session markdown and git commit exist
        let session_md = memfs.read("projects/session_ses-dream.md").await.unwrap();
        assert!(session_md.contains("cargo_test"));
        let log = memfs.log(1).await.unwrap();
        assert_eq!(log[0].sha, commit_sha);

        kg.shutdown().await.unwrap();
        store.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn dreamer_is_idempotent_and_preserves_distinct_observations() {
        let dir = TempDir::new().unwrap();
        let store = KernelStore::open_in_memory().await.unwrap();
        let kg = BiTemporalStore::open_in_memory().await.unwrap();
        let memfs = MemFs::init(dir.path()).await.unwrap();

        // Two distinct user notes interleaved with two fs.read calls and a turn outcome
        store
            .append_event(
                "ses-idem",
                1,
                100,
                &EventMsg::TextDelta {
                    text: "first user note".to_owned(),
                },
            )
            .await
            .unwrap();
        store
            .append_event(
                "ses-idem",
                1,
                200,
                &EventMsg::ToolCallCompleted {
                    call_id: "c1".to_owned(),
                    tool: "fs.read".to_owned(),
                    ok: true,
                    duration_ms: 12,
                    artifact_uri: None,
                    output_preview: None,
                },
            )
            .await
            .unwrap();
        store
            .append_event(
                "ses-idem",
                1,
                300,
                &EventMsg::TextDelta {
                    text: "second user note".to_owned(),
                },
            )
            .await
            .unwrap();
        store
            .append_event(
                "ses-idem",
                1,
                400,
                &EventMsg::ToolCallCompleted {
                    call_id: "c2".to_owned(),
                    tool: "fs.read".to_owned(),
                    ok: true,
                    duration_ms: 18,
                    artifact_uri: None,
                    output_preview: None,
                },
            )
            .await
            .unwrap();
        store
            .append_event(
                "ses-idem",
                1,
                500,
                &EventMsg::TurnFinished {
                    outcome: TurnOutcome::Completed,
                    usage: TokenUsage::default(),
                },
            )
            .await
            .unwrap();

        let dreamer = Dreamer::new();
        let r1 = dreamer
            .run_cycle(&store, "ses-idem", &kg, &memfs, 1_000)
            .await
            .unwrap();
        assert_eq!(r1.gathered_events, 5);
        assert_eq!(r1.facts_consolidated, 5);
        assert!(r1.git_commit_sha.is_some());
        assert_eq!(kg.get_dream_watermark("ses-idem").await.unwrap(), 5);

        let memory_after_first = memfs.read("MEMORY.md").await.unwrap();

        // Re-running Dreamer::run_cycle with no new events is a strict no-op
        let r2 = dreamer
            .run_cycle(&store, "ses-idem", &kg, &memfs, 2_000)
            .await
            .unwrap();
        assert_eq!(r2.gathered_events, 0);
        assert_eq!(r2.facts_consolidated, 0);
        assert_eq!(r2.pruned_lines, 0);
        assert_eq!(r2.git_commit_sha, None);
        assert_eq!(memfs.read("MEMORY.md").await.unwrap(), memory_after_first);

        // Both fs.read observations and both user notes remain active (not self-invalidated)
        let history = kg.all_history("session:ses-idem").await.unwrap();
        let active_fs_reads: Vec<_> = history
            .iter()
            .filter(|f| {
                f.predicate.starts_with("tool_completed:fs.read") && f.valid_to_ms.is_none()
            })
            .collect();
        assert_eq!(active_fs_reads.len(), 2);

        let active_notes: Vec<_> = history
            .iter()
            .filter(|f| f.predicate.starts_with("session_note:") && f.valid_to_ms.is_none())
            .collect();
        assert_eq!(active_notes.len(), 2);

        // Appending a new turn outcome replaces the shared turn_outcome state without duplicating earlier lines
        store
            .append_event(
                "ses-idem",
                1,
                2_100,
                &EventMsg::TurnFinished {
                    outcome: TurnOutcome::Cancelled,
                    usage: TokenUsage::default(),
                },
            )
            .await
            .unwrap();
        let r3 = dreamer
            .run_cycle(&store, "ses-idem", &kg, &memfs, 3_000)
            .await
            .unwrap();
        assert_eq!(r3.gathered_events, 1);
        assert_eq!(r3.facts_consolidated, 1);
        assert_eq!(kg.get_dream_watermark("ses-idem").await.unwrap(), 6);

        let history_after = kg.all_history("session:ses-idem").await.unwrap();
        let turn_outcomes: Vec<_> = history_after
            .iter()
            .filter(|f| f.predicate == "turn_outcome")
            .collect();
        assert_eq!(turn_outcomes.len(), 2);
        assert!(turn_outcomes[0].valid_to_ms.is_some());
        assert!(turn_outcomes[1].valid_to_ms.is_none());

        let memory_after_third = memfs.read("MEMORY.md").await.unwrap();
        assert_eq!(memory_after_third.matches("first user note").count(), 1);
        assert_eq!(memory_after_third.matches("call_id=c1").count(), 0);
        assert_eq!(memory_after_third.matches("tool `fs.read`").count(), 2);
        assert_eq!(memory_after_third.matches("turn outcome:").count(), 2);

        kg.shutdown().await.unwrap();
        store.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn dreamer_scrubs_secrets_before_persisting() {
        let dir = TempDir::new().unwrap();
        let store = KernelStore::open_in_memory().await.unwrap();
        let kg = BiTemporalStore::open_in_memory().await.unwrap();
        let memfs = MemFs::init(dir.path()).await.unwrap();

        let artifact_uri = store
            .put_artifact(
                br#"{"auth":"Bearer supersecret.bearer.tok","aws":"AKIAIOSFODNN7EXAMPLE"}"#,
            )
            .await
            .unwrap();

        store
            .append_event(
                "ses-sec",
                1,
                100,
                &EventMsg::TextDelta {
                    text: "keys: sk-openai123456 sk-ant-api03-999999 ghp_githubpat123456 jwt=eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiIxMjMifQ.sigXYZ"
                        .to_owned(),
                },
            )
            .await
            .unwrap();
        store
            .append_event(
                "ses-sec",
                1,
                200,
                &EventMsg::ToolCallCompleted {
                    call_id: "c1".to_owned(),
                    tool: "curl".to_owned(),
                    ok: true,
                    duration_ms: 25,
                    artifact_uri: Some(artifact_uri),
                    output_preview: None,
                },
            )
            .await
            .unwrap();
        store
            .append_event(
                "ses-sec",
                1,
                300,
                &EventMsg::Error {
                    message: "failed with -----BEGIN PRIVATE KEY-----\nMIIEvQIBADANBgkqhkiG9w0BAQEF\n-----END PRIVATE KEY-----"
                        .to_owned(),
                },
            )
            .await
            .unwrap();

        let dreamer = Dreamer::new();
        let report = dreamer
            .run_cycle(&store, "ses-sec", &kg, &memfs, 1_000)
            .await
            .unwrap();
        assert_eq!(report.facts_consolidated, 3);

        let memory_md = memfs.read("MEMORY.md").await.unwrap();
        let session_md = memfs.read("projects/session_ses-sec.md").await.unwrap();
        let kg_facts = kg.all_history("session:ses-sec").await.unwrap();
        let kg_blob: String = kg_facts
            .iter()
            .map(|f| f.object.as_str())
            .collect::<Vec<_>>()
            .join("\n");

        for surface in [&memory_md, &session_md, &kg_blob] {
            assert!(surface.contains("[REDACTED]"));
            for forbidden in [
                "Bearer ",
                "supersecret.bearer.tok",
                "sk-openai123456",
                "sk-ant-api03-999999",
                "ghp_githubpat123456",
                "AKIAIOSFODNN7EXAMPLE",
                "BEGIN PRIVATE KEY",
                "MIIEvQIBADANBgkqhkiG9w0BAQEF",
                "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9",
            ] {
                assert!(
                    !surface.contains(forbidden),
                    "secret `{forbidden}` leaked into persisted memory:\n{surface}"
                );
            }
        }

        kg.shutdown().await.unwrap();
        store.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn dreamer_soft_purges_expired_facts_preserving_history_and_is_idempotent() {
        let dir = TempDir::new().unwrap();
        let store = KernelStore::open_in_memory().await.unwrap();
        let kg = BiTemporalStore::open_in_memory().await.unwrap();
        let memfs = MemFs::init(dir.path()).await.unwrap();

        let expired = kg
            .assert_fact_scoped(
                "session:ses-ttl",
                "ephemeral_pref",
                "temporary-value",
                0.9,
                100,
                100,
                "test",
                "session:ses-ttl",
                Some(500),
            )
            .await
            .unwrap();
        let live = kg
            .assert_fact_scoped(
                "session:ses-ttl",
                "durable_pref",
                "lasting-value",
                0.9,
                100,
                100,
                "test",
                "session:ses-ttl",
                Some(50_000),
            )
            .await
            .unwrap();

        let dreamer = Dreamer::new();
        let report = dreamer
            .run_cycle(&store, "ses-ttl", &kg, &memfs, 1_000)
            .await
            .unwrap();
        assert_eq!(report.expired_tombstoned, 1);
        assert_eq!(report.expired_purged, 0);

        // Expired fact is hidden from queries but its history row is tombstoned, not deleted.
        assert!(
            kg.query_at("ephemeral_pref", 1_000, 10)
                .await
                .unwrap()
                .is_empty()
        );
        let history = kg.all_history("session:ses-ttl").await.unwrap();
        let expired_row = history.iter().find(|f| f.id == expired.id).unwrap();
        assert_eq!(expired_row.valid_to_ms, Some(500));
        assert_eq!(expired_row.tx_to_ms, Some(1_000));
        assert_eq!(expired_row.expires_at_ms, Some(500));
        assert_eq!(expired_row.scope, "session:ses-ttl");

        // Live fact is untouched and still queryable.
        let live_hits = kg.query_at("durable_pref", 1_000, 10).await.unwrap();
        assert_eq!(live_hits.len(), 1);
        assert_eq!(live_hits[0].id, live.id);
        assert_eq!(live_hits[0].valid_to_ms, None);

        // A second cycle has nothing left to sweep.
        let report2 = dreamer
            .run_cycle(&store, "ses-ttl", &kg, &memfs, 2_000)
            .await
            .unwrap();
        assert_eq!(report2.expired_tombstoned, 0);
        assert_eq!(report2.expired_purged, 0);
        let history_after = kg.all_history("session:ses-ttl").await.unwrap();
        assert_eq!(history_after.len(), 2);

        kg.shutdown().await.unwrap();
        store.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn summarize_health_reports_empty_and_populated_states() {
        use crate::skill_compiler::{
            CandidateSkill, HoldoutCase, ReplaySkillEvaluator, SkillCompiler, SkillDecision,
        };

        let dir = TempDir::new().unwrap();
        let store = KernelStore::open_in_memory().await.unwrap();
        let kg = BiTemporalStore::open_in_memory().await.unwrap();
        let memfs = MemFs::init(dir.path()).await.unwrap();

        let empty = summarize_health(&store, &kg, &memfs).await.unwrap();
        assert_eq!(
            empty,
            DreamerHealthSummary {
                total_episodes: 0,
                consolidated_count: 0,
                pending_count: 0,
                compiled_skills: 0,
                last_run_ms: None,
            }
        );

        // Two episodes in KernelStore, neither consolidated yet.
        for ses in ["ses-a", "ses-b"] {
            store
                .append_event(
                    ses,
                    1,
                    100,
                    &EventMsg::TurnFinished {
                        outcome: TurnOutcome::Completed,
                        usage: TokenUsage::default(),
                    },
                )
                .await
                .unwrap();
        }

        let before_dream = summarize_health(&store, &kg, &memfs).await.unwrap();
        assert_eq!(
            before_dream,
            DreamerHealthSummary {
                total_episodes: 2,
                consolidated_count: 0,
                pending_count: 2,
                compiled_skills: 0,
                last_run_ms: None,
            }
        );

        // Consolidate ses-a and admit one procedural skill.
        let dreamer = Dreamer::new();
        dreamer
            .run_cycle(&store, "ses-a", &kg, &memfs, 5_000)
            .await
            .unwrap();

        let compiler = SkillCompiler::default();
        let decision = compiler
            .compile_and_gate(
                &CandidateSkill {
                    name: "run-tests".to_owned(),
                    trigger_globs: vec!["Cargo.toml".to_owned()],
                    playbook_md: "Run `cargo test`.\n".to_owned(),
                    holdout_cases: vec![HoldoutCase {
                        id: "c1".to_owned(),
                        input: "test".to_owned(),
                        expected_contains: "cargo test".to_owned(),
                    }],
                },
                &ReplaySkillEvaluator::new(),
                &memfs,
            )
            .await
            .unwrap();
        assert!(matches!(decision, SkillDecision::Admitted { .. }));

        let partial = summarize_health(&store, &kg, &memfs).await.unwrap();
        assert_eq!(
            partial,
            DreamerHealthSummary {
                total_episodes: 2,
                consolidated_count: 1,
                pending_count: 1,
                compiled_skills: 1,
                last_run_ms: Some(5_000),
            }
        );

        // Consolidate ses-b, then append a new event to ses-a so ses-a becomes pending again.
        dreamer
            .run_cycle(&store, "ses-b", &kg, &memfs, 6_000)
            .await
            .unwrap();
        store
            .append_event(
                "ses-a",
                2,
                6_500,
                &EventMsg::TextDelta {
                    text: "follow-up".to_owned(),
                },
            )
            .await
            .unwrap();

        let updated = summarize_health(&store, &kg, &memfs).await.unwrap();
        assert_eq!(
            updated,
            DreamerHealthSummary {
                total_episodes: 2,
                consolidated_count: 1,
                pending_count: 1,
                compiled_skills: 1,
                last_run_ms: Some(6_000),
            }
        );

        kg.shutdown().await.unwrap();
        store.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn dreamer_consolidates_session_facts_with_session_scope_and_bounded_ttl() {
        let dir = TempDir::new().unwrap();
        let store = KernelStore::open_in_memory().await.unwrap();
        let kg = BiTemporalStore::open_in_memory().await.unwrap();
        let memfs = MemFs::init(dir.path()).await.unwrap();

        store
            .append_event(
                "ses-scoped",
                1,
                5_000,
                &EventMsg::TextDelta {
                    text: "scoped session memory check".to_owned(),
                },
            )
            .await
            .unwrap();

        let run_at = 10_000u64;
        let dreamer = Dreamer::new();
        let report = dreamer
            .run_cycle(&store, "ses-scoped", &kg, &memfs, run_at)
            .await
            .unwrap();
        assert_eq!(report.facts_consolidated, 1);

        let expected_scope = "session:ses-scoped";
        let expected_expiry = run_at + DEFAULT_SESSION_FACT_TTL_MS;

        let scoped_hits = kg
            .query_at_scoped("scoped", run_at, 10, &[expected_scope.to_owned()])
            .await
            .unwrap();
        assert_eq!(scoped_hits.len(), 1);
        assert_eq!(scoped_hits[0].scope, expected_scope);
        assert_eq!(scoped_hits[0].expires_at_ms, Some(expected_expiry));

        // Not leaked into global scope.
        let global_hits = kg
            .query_at_scoped("scoped", run_at, 10, &["global".to_owned()])
            .await
            .unwrap();
        assert!(global_hits.is_empty());

        // After TTL elapses, the fact expires and is soft-tombstoned on the next cycle.
        assert!(
            kg.query_at("scoped", expected_expiry, 10)
                .await
                .unwrap()
                .is_empty()
        );
        let purge_report = dreamer
            .run_cycle(&store, "ses-scoped", &kg, &memfs, expected_expiry + 1)
            .await
            .unwrap();
        assert_eq!(purge_report.expired_tombstoned, 1);

        kg.shutdown().await.unwrap();
        store.shutdown().await.unwrap();
    }
}
