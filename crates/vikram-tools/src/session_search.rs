//! Read-only keyword search over persisted `KernelStore` sessions and events (`session.search`).

use async_trait::async_trait;
use serde_json::{Value, json};
use std::fmt::Write as _;
use vikram_kernel::{Event, EventMsg, TurnOutcome};
use vikram_loop::{Tool, ToolContext, ToolEffectClass, ToolError, ToolOutput};

const DEFAULT_LIMIT: usize = 20;
const MAX_LIMIT: usize = 100;
const DEFAULT_SESSION_SCAN: usize = 50;
const MAX_SNIPPET_CHARS: usize = 160;

/// Searches persisted session summaries and event transcripts by case-insensitive keyword.
#[derive(Debug, Default, Clone, Copy)]
pub struct SessionSearchTool;

#[derive(Debug, Clone, PartialEq, Eq)]
struct SessionMatch {
    session_id: String,
    seq: u64,
    ts_ms: u64,
    kind: &'static str,
    snippet: String,
}

struct TextBuffer {
    kind: &'static str,
    epoch: u64,
    seq: u64,
    ts_ms: u64,
    text: String,
}

#[async_trait]
impl Tool for SessionSearchTool {
    fn name(&self) -> &str {
        "session.search"
    }

    fn description(&self) -> &str {
        "Search persisted session transcripts by case-insensitive keyword, returning snippets with session id, event seq, timestamp, and kind (limit default 20, max 100; scans the 50 most recent sessions unless session_id is given). Use to recall what an earlier session decided, found, or failed on; skip for workspace file contents, which search.grep covers."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "query": {
                    "type": "string",
                    "description": "Case-insensitive keyword to search for across session transcripts"
                },
                "limit": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": 100,
                    "default": 20,
                    "description": "Maximum number of matches to return (default 20, max 100)"
                },
                "session_id": {
                    "type": "string",
                    "description": "Optional single-session ID filter"
                }
            },
            "required": ["query"]
        })
    }

    fn effect_class(&self, _input: &Value) -> ToolEffectClass {
        ToolEffectClass::PureRead
    }

    fn conflict_key(&self, _input: &Value) -> Option<String> {
        None
    }

    async fn execute(&self, input: Value, ctx: ToolContext) -> Result<ToolOutput, ToolError> {
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }

        let query = input
            .get("query")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                ToolError::InvalidArguments("missing non-empty string field `query`".to_owned())
            })?;

        let limit = input
            .get("limit")
            .and_then(|v| v.as_u64())
            .map(|n| n.clamp(1, MAX_LIMIT as u64) as usize)
            .unwrap_or(DEFAULT_LIMIT);

        let session_id = input
            .get("session_id")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);

        let query_lower = query.to_lowercase();
        let mut matches = Vec::new();

        if let Some(sid) = session_id {
            let events = ctx.store.list_events(&sid, 0).await?;
            collect_event_matches(&sid, &events, &query_lower, limit, &mut matches);
        } else {
            let sessions = ctx.store.list_sessions(DEFAULT_SESSION_SCAN).await?;
            for summary in sessions {
                if matches.len() >= limit {
                    break;
                }
                if ctx.cancel.is_cancelled() {
                    return Err(ToolError::Cancelled);
                }

                let before = matches.len();
                let events = ctx.store.list_events(&summary.session_id, 0).await?;
                collect_event_matches(
                    &summary.session_id,
                    &events,
                    &query_lower,
                    limit,
                    &mut matches,
                );

                // Fall back to summary preview when nothing in the raw event stream matched
                // directly (e.g., session_id fallback previews).
                if matches.len() == before
                    && matches.len() < limit
                    && summary.preview.to_lowercase().contains(&query_lower)
                {
                    matches.push(SessionMatch {
                        session_id: summary.session_id,
                        seq: 0,
                        ts_ms: summary.last_ts_ms,
                        kind: "summary",
                        snippet: clip_snippet(&summary.preview, &query_lower, MAX_SNIPPET_CHARS),
                    });
                }
            }
        }

        if matches.is_empty() {
            return Ok(ToolOutput::ok(format!(
                "No session matches found for \"{query}\"."
            )));
        }

        let mut out = format!("Found {} match(es) for \"{query}\":\n", matches.len());
        for item in &matches {
            let _ = writeln!(
                out,
                "- [session={} seq={} ts={} kind={}] {}",
                item.session_id, item.seq, item.ts_ms, item.kind, item.snippet
            );
        }
        Ok(ToolOutput::ok(out.trim_end().to_owned()))
    }
}

fn collect_event_matches(
    session_id: &str,
    events: &[Event],
    query_lower: &str,
    limit: usize,
    out: &mut Vec<SessionMatch>,
) {
    let mut buffer: Option<TextBuffer> = None;

    for evt in events {
        if out.len() >= limit {
            break;
        }
        match &evt.msg {
            EventMsg::TextDelta { text } => {
                push_delta(
                    &mut buffer,
                    "text",
                    evt,
                    text,
                    session_id,
                    query_lower,
                    limit,
                    out,
                );
            }
            EventMsg::ThinkingDelta { text } => {
                push_delta(
                    &mut buffer,
                    "thinking",
                    evt,
                    text,
                    session_id,
                    query_lower,
                    limit,
                    out,
                );
            }
            other => {
                flush_buffer(&mut buffer, session_id, query_lower, limit, out);
                if out.len() >= limit {
                    break;
                }
                if let Some((kind, text)) = extract_event_text(other)
                    && text.to_lowercase().contains(query_lower)
                {
                    out.push(SessionMatch {
                        session_id: session_id.to_owned(),
                        seq: evt.seq,
                        ts_ms: evt.ts_ms,
                        kind,
                        snippet: clip_snippet(&text, query_lower, MAX_SNIPPET_CHARS),
                    });
                }
            }
        }
    }

    flush_buffer(&mut buffer, session_id, query_lower, limit, out);
}

#[allow(clippy::too_many_arguments)]
fn push_delta(
    buffer: &mut Option<TextBuffer>,
    kind: &'static str,
    evt: &Event,
    text: &str,
    session_id: &str,
    query_lower: &str,
    limit: usize,
    out: &mut Vec<SessionMatch>,
) {
    if let Some(buf) = buffer.as_mut()
        && buf.kind == kind
        && buf.epoch == evt.epoch
    {
        buf.text.push_str(text);
        return;
    }

    flush_buffer(buffer, session_id, query_lower, limit, out);
    if out.len() < limit {
        *buffer = Some(TextBuffer {
            kind,
            epoch: evt.epoch,
            seq: evt.seq,
            ts_ms: evt.ts_ms,
            text: text.to_owned(),
        });
    }
}

fn flush_buffer(
    buffer: &mut Option<TextBuffer>,
    session_id: &str,
    query_lower: &str,
    limit: usize,
    out: &mut Vec<SessionMatch>,
) {
    let Some(buf) = buffer.take() else {
        return;
    };
    if out.len() >= limit || !buf.text.to_lowercase().contains(query_lower) {
        return;
    }

    let before = out.len();
    for line in buf.text.lines() {
        if out.len() >= limit {
            break;
        }
        let trimmed = line.trim();
        if !trimmed.is_empty() && trimmed.to_lowercase().contains(query_lower) {
            out.push(SessionMatch {
                session_id: session_id.to_owned(),
                seq: buf.seq,
                ts_ms: buf.ts_ms,
                kind: buf.kind,
                snippet: clip_snippet(trimmed, query_lower, MAX_SNIPPET_CHARS),
            });
        }
    }

    // If the match crossed a newline boundary, emit one segment-level match.
    if out.len() == before && out.len() < limit {
        out.push(SessionMatch {
            session_id: session_id.to_owned(),
            seq: buf.seq,
            ts_ms: buf.ts_ms,
            kind: buf.kind,
            snippet: clip_snippet(&buf.text, query_lower, MAX_SNIPPET_CHARS),
        });
    }
}

fn extract_event_text(msg: &EventMsg) -> Option<(&'static str, String)> {
    match msg {
        EventMsg::ToolCallStarted {
            tool,
            effect_class,
            summary,
            input_preview,
            ..
        } => {
            let mut text = match summary {
                Some(s) if !s.trim().is_empty() => format!("{tool} ({effect_class}): {s}"),
                _ => format!("{tool} ({effect_class})"),
            };
            if let Some(inp) = input_preview.as_deref().filter(|s| !s.trim().is_empty()) {
                text.push('\n');
                text.push_str(inp);
            }
            Some(("tool_start", text))
        }
        EventMsg::ToolCallCompleted {
            tool,
            ok,
            duration_ms,
            artifact_uri,
            output_preview,
            ..
        } => {
            let artifact = artifact_uri
                .as_deref()
                .map(|uri| format!(" artifact={uri}"))
                .unwrap_or_default();
            let mut text = format!("{tool} ok={ok} duration_ms={duration_ms}{artifact}");
            if let Some(out) = output_preview.as_deref().filter(|s| !s.trim().is_empty()) {
                text.push('\n');
                text.push_str(out);
            }
            Some(("tool_completed", text))
        }
        EventMsg::ToolCallAborted { tool, reason, .. } => {
            Some(("tool_aborted", format!("{tool}: {reason}")))
        }
        EventMsg::ApprovalRequested { tool, preview, .. } => {
            Some(("approval", format!("{tool}: {preview}")))
        }
        EventMsg::AskUserRequested { question, .. } => Some(("ask_user", question.clone())),
        EventMsg::AwakeableSuspended {
            awakeable_id,
            label,
        } => Some(("awakeable", format!("{awakeable_id}: {label}"))),
        EventMsg::StopVetoed { gate, reason } => Some(("stop_veto", format!("{gate}: {reason}"))),
        EventMsg::UserPrompt { text } => Some(("user_prompt", text.clone())),
        EventMsg::TurnFinished { outcome, .. } => match outcome {
            TurnOutcome::BudgetExhausted { reason } => {
                Some(("turn_finished", format!("budget_exhausted: {reason}")))
            }
            TurnOutcome::Failed { error } => Some(("turn_finished", format!("failed: {error}"))),
            TurnOutcome::Completed | TurnOutcome::Cancelled | TurnOutcome::Refused => None,
        },
        EventMsg::Error { message } => Some(("error", message.clone())),
        EventMsg::EntityActivity(ev) => {
            let task_part = ev
                .task
                .as_deref()
                .filter(|t| !t.trim().is_empty())
                .map(|t| format!(": {t}"))
                .unwrap_or_default();
            Some((
                "entity_activity",
                format!(
                    "{} ({}) {}{}",
                    ev.display_name,
                    ev.entity_id,
                    ev.activity.label(),
                    task_part
                ),
            ))
        }
        EventMsg::TurnStarted
        | EventMsg::StepStarted { .. }
        | EventMsg::TextDelta { .. }
        | EventMsg::ThinkingDelta { .. }
        | EventMsg::AwakeableResolved { .. }
        | EventMsg::ContextCompacted { .. }
        | EventMsg::CacheBreakDetected { .. }
        | EventMsg::BeliefUpdated { .. }
        | EventMsg::RegistryChanged { .. }
        | EventMsg::LiveViewportUpdated { .. }
        | EventMsg::LiveViewportClosed
        | EventMsg::AmbientSignalPromoted { .. }
        | EventMsg::TaskUpdated { .. }
        | EventMsg::ReminderDue { .. } => None,
    }
}

fn clip_snippet(raw: &str, query_lower: &str, max_chars: usize) -> String {
    let normalized = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let chars: Vec<char> = normalized.chars().collect();
    if chars.len() <= max_chars {
        return normalized;
    }

    let lower = normalized.to_lowercase();
    let lower_chars_len = lower.chars().count();
    let match_char_idx = if lower_chars_len == chars.len() {
        lower
            .find(query_lower)
            .map(|byte_idx| lower[..byte_idx].chars().count())
            .unwrap_or(0)
    } else {
        0
    };

    let half = max_chars / 2;
    let mut start = match_char_idx.saturating_sub(half);
    let mut end = (start + max_chars).min(chars.len());
    if end - start < max_chars {
        start = end.saturating_sub(max_chars);
    }
    end = end.min(chars.len());

    let mut out = String::new();
    if start > 0 {
        out.push('…');
    }
    for ch in &chars[start..end] {
        out.push(*ch);
    }
    if end < chars.len() {
        out.push('…');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use tempfile::TempDir;
    use tokio_util::sync::CancellationToken;
    use vikram_kernel::{CapabilityLease, KernelStore, TokenUsage, now_ms};
    use vikram_loop::{FileStampTracker, PathLockTable};

    async fn make_ctx(store: KernelStore, root: &std::path::Path) -> ToolContext {
        let now = now_ms();
        ToolContext {
            session_id: "ses-test".to_owned(),
            step_seq: 1,
            workspace_root: root.to_path_buf(),
            cancel: CancellationToken::new(),
            store,
            locks: Arc::new(PathLockTable::new()),
            stamps: Arc::new(FileStampTracker::new()),
            lease: CapabilityLease::new_root(now, now + 60_000, None, Vec::new(), false, 1),
            pre_approved: false,
        }
    }

    #[tokio::test]
    async fn searches_across_sessions_merges_text_deltas_and_respects_limit_and_session_filter() {
        let dir = TempDir::new().unwrap();
        let store = KernelStore::open(dir.path().join("kernel.db"))
            .await
            .unwrap();

        store
            .append_event("ses-alpha", 0, 1_000, &EventMsg::TurnStarted)
            .await
            .unwrap();
        store
            .append_event(
                "ses-alpha",
                0,
                1_010,
                &EventMsg::TextDelta {
                    text: "Investigating gateway ".to_owned(),
                },
            )
            .await
            .unwrap();
        store
            .append_event(
                "ses-alpha",
                0,
                1_020,
                &EventMsg::TextDelta {
                    text: "handshake timeout in router.\nSecond line unrelated.".to_owned(),
                },
            )
            .await
            .unwrap();
        store
            .append_event(
                "ses-alpha",
                0,
                1_030,
                &EventMsg::ToolCallStarted {
                    call_id: "c-1".to_owned(),
                    tool: "search.grep".to_owned(),
                    effect_class: "pure_read".to_owned(),
                    summary: Some("pattern=handshake".to_owned()),
                    input_preview: None,
                },
            )
            .await
            .unwrap();
        store
            .append_event(
                "ses-alpha",
                0,
                1_040,
                &EventMsg::TurnFinished {
                    outcome: TurnOutcome::Completed,
                    usage: TokenUsage::default(),
                },
            )
            .await
            .unwrap();

        store
            .append_event("ses-beta", 0, 2_000, &EventMsg::TurnStarted)
            .await
            .unwrap();
        store
            .append_event(
                "ses-beta",
                0,
                2_010,
                &EventMsg::Error {
                    message: "TLS HANDSHAKE failed against staging".to_owned(),
                },
            )
            .await
            .unwrap();

        let tool = SessionSearchTool;
        assert_eq!(tool.name(), "session.search");
        assert_eq!(tool.effect_class(&json!({})), ToolEffectClass::PureRead);
        assert_eq!(tool.conflict_key(&json!({})), None);

        let ctx = make_ctx(store.clone(), dir.path()).await;

        // Cross-session search finds both ses-alpha (merged TextDelta + ToolCallStarted) and ses-beta (Error).
        let all = tool
            .execute(json!({ "query": "Handshake" }), ctx.clone())
            .await
            .unwrap();
        assert!(!all.is_error);
        assert!(all.text.contains("ses-alpha"));
        assert!(all.text.contains("ses-beta"));
        assert!(all.text.contains("handshake timeout in router"));
        assert!(all.text.contains("TLS HANDSHAKE failed"));

        // Limit caps output count.
        let limited = tool
            .execute(json!({ "query": "handshake", "limit": 1 }), ctx.clone())
            .await
            .unwrap();
        assert!(limited.text.starts_with("Found 1 match(es)"));

        // Single-session filter restricts results to ses-beta.
        let filtered = tool
            .execute(
                json!({ "query": "handshake", "session_id": "ses-beta" }),
                ctx.clone(),
            )
            .await
            .unwrap();
        assert!(filtered.text.contains("ses-beta"));
        assert!(!filtered.text.contains("ses-alpha"));

        // Zero matches returns a friendly non-error message.
        let empty = tool
            .execute(json!({ "query": "nonexistent_token_xyz" }), ctx.clone())
            .await
            .unwrap();
        assert!(!empty.is_error);
        assert!(empty.text.contains("No session matches found"));

        // Empty query returns InvalidArguments.
        let err = tool
            .execute(json!({ "query": "   " }), ctx)
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::InvalidArguments(_)));

        store.shutdown().await.unwrap();
    }
}
