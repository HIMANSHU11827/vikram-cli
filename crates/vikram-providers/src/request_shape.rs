//! Pre-flight validation of a provider transcript's wire shape.
//!
//! Malformed transcripts (orphan tool results, duplicate call ids, unanswered
//! tool calls) produce opaque HTTP 400s that must not be retried. Checking the
//! shape once before the request is sent turns them into a clear error.

use std::collections::{HashMap, HashSet};

use vikram_loop::{ChatMessage, Role};

/// First shape violation found in a request's messages.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShapeIssue {
    /// Zero-based index in the combined message list.
    pub index: usize,
    pub detail: String,
}

impl std::fmt::Display for ShapeIssue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "message {}: {}", self.index, self.detail)
    }
}

/// Validates protocol invariants shared by OpenAI and Anthropic tool calling:
/// - every tool call has a non-empty, unique id and a non-empty name;
/// - every tool message has a `tool_call_id` that answers an earlier tool call;
/// - every assistant tool call is answered by a tool message before the next
///   non-tool message.
pub fn validate_request_shape<'a>(
    sections: impl IntoIterator<Item = &'a [ChatMessage]>,
) -> Result<(), ShapeIssue> {
    let messages: Vec<&ChatMessage> = sections.into_iter().flatten().collect();
    // id -> index of the assistant message that declared it
    let mut declared: HashMap<&str, usize> = HashMap::new();
    // ids answered so far: id -> (declaring index, answered)
    let mut answered: HashSet<&str> = HashSet::new();
    // tool call ids from the most recent assistant message still awaiting results
    let mut pending: Vec<(&str, usize)> = Vec::new();

    for (index, msg) in messages.iter().enumerate() {
        if !pending.is_empty() && msg.role != Role::Tool && msg.role != Role::Assistant {
            let (id, declared_at) = pending[0];
            return Err(ShapeIssue {
                index: declared_at,
                detail: format!(
                    "assistant tool call `{id}` has no tool result before message {index}"
                ),
            });
        }

        match msg.role {
            Role::Assistant => {
                if !pending.is_empty() {
                    let (id, declared_at) = pending[0];
                    return Err(ShapeIssue {
                        index: declared_at,
                        detail: format!(
                            "assistant tool call `{id}` has no tool result before message {index}"
                        ),
                    });
                }
                for call in &msg.tool_calls {
                    if call.id.trim().is_empty() {
                        return Err(ShapeIssue {
                            index,
                            detail: "assistant tool call has an empty id".to_owned(),
                        });
                    }
                    if call.name.trim().is_empty() {
                        return Err(ShapeIssue {
                            index,
                            detail: format!("tool call `{}` has an empty name", call.id),
                        });
                    }
                    if declared.insert(call.id.as_str(), index).is_some() {
                        return Err(ShapeIssue {
                            index,
                            detail: format!("duplicate tool call id `{}`", call.id),
                        });
                    }
                    pending.push((call.id.as_str(), index));
                }
            }
            Role::Tool => {
                let id = msg.tool_call_id.as_deref().unwrap_or("").trim();
                if id.is_empty() {
                    return Err(ShapeIssue {
                        index,
                        detail: "tool message has no tool_call_id".to_owned(),
                    });
                }
                if !declared.contains_key(id) {
                    return Err(ShapeIssue {
                        index,
                        detail: format!("tool result `{id}` has no matching assistant tool call"),
                    });
                }
                if !answered.insert(id) {
                    return Err(ShapeIssue {
                        index,
                        detail: format!("duplicate tool result for call `{id}`"),
                    });
                }
                pending.retain(|(pending_id, _)| *pending_id != id);
            }
            Role::User | Role::System => {}
        }
    }

    if let Some((id, declared_at)) = pending.first() {
        return Err(ShapeIssue {
            index: *declared_at,
            detail: format!("assistant tool call `{id}` has no tool result"),
        });
    }

    Ok(())
}

/// Removes every image attachment from the given message sections, returning how
/// many were removed. Used to retry once after a provider rejects image input.
pub fn strip_images_from_parts(
    prefix: &mut [ChatMessage],
    transcript: &mut [ChatMessage],
    volatile_suffix: &mut [ChatMessage],
) -> usize {
    let mut removed = 0;
    for part in [prefix, transcript, volatile_suffix] {
        for msg in part {
            removed += msg.images.len();
            msg.images.clear();
        }
    }
    removed
}

/// Content used when a tool call never received a result (interrupted turn or
/// cancelled tool); the provider requires every call to be answered.
pub const UNAVAILABLE_TOOL_RESULT: &str =
    "[tool result unavailable: tool call was interrupted before completion]";

/// Human-readable actions taken by [`repair_request_shape`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RepairReport {
    pub actions: Vec<String>,
}

impl RepairReport {
    pub fn is_empty(&self) -> bool {
        self.actions.is_empty()
    }

    fn push(&mut self, action: String) {
        self.actions.push(action);
    }
}

impl std::fmt::Display for RepairReport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.actions.join("; "))
    }
}

/// Repairs a combined message list in place so it passes [`validate_request_shape`]:
/// drops empty/duplicate tool calls, drops orphan or duplicate tool results, and
/// inserts a synthetic unavailable result for every unanswered assistant tool call.
pub fn repair_request_shape(messages: &mut Vec<ChatMessage>) -> RepairReport {
    let mut tagged: Vec<(usize, ChatMessage)> = messages.drain(..).map(|msg| (0, msg)).collect();
    let mut report = RepairReport::default();
    repair_tagged(&mut tagged, &mut report);
    messages.extend(tagged.into_iter().map(|(_, msg)| msg));
    report
}

/// Same repair as [`repair_request_shape`] while preserving `prefix` / `transcript` /
/// `volatile_suffix` section boundaries (synthetic results stay in the section that
/// holds the unanswered assistant message).
pub fn repair_request_parts(
    prefix: &mut Vec<ChatMessage>,
    transcript: &mut Vec<ChatMessage>,
    volatile_suffix: &mut Vec<ChatMessage>,
) -> RepairReport {
    let mut tagged: Vec<(usize, ChatMessage)> = Vec::new();
    for (section, part) in [&mut *prefix, &mut *transcript, &mut *volatile_suffix]
        .into_iter()
        .enumerate()
    {
        tagged.extend(part.drain(..).map(|msg| (section, msg)));
    }
    let mut report = RepairReport::default();
    repair_tagged(&mut tagged, &mut report);
    for (section, msg) in tagged {
        match section {
            0 => prefix.push(msg),
            1 => transcript.push(msg),
            _ => volatile_suffix.push(msg),
        }
    }
    report
}

fn synthetic_result(section: usize, id: &str) -> (usize, ChatMessage) {
    (
        section,
        ChatMessage {
            role: Role::Tool,
            content: UNAVAILABLE_TOOL_RESULT.to_owned(),
            tool_call_id: Some(id.to_owned()),
            tool_calls: Vec::new(),
            images: Vec::new(),
        },
    )
}

fn flush_pending(
    out: &mut Vec<(usize, ChatMessage)>,
    pending: &mut Vec<(usize, String)>,
    answered: &mut HashSet<String>,
    report: &mut RepairReport,
) {
    for (section, id) in pending.drain(..) {
        report.push(format!(
            "inserted unavailable result for unanswered call `{id}`"
        ));
        answered.insert(id.clone());
        out.push(synthetic_result(section, &id));
    }
}

fn repair_tagged(tagged: &mut Vec<(usize, ChatMessage)>, report: &mut RepairReport) {
    let mut declared: HashSet<String> = HashSet::new();
    let mut answered: HashSet<String> = HashSet::new();
    let mut pending: Vec<(usize, String)> = Vec::new();
    let mut out: Vec<(usize, ChatMessage)> = Vec::with_capacity(tagged.len());

    for (section, mut msg) in tagged.drain(..) {
        match msg.role {
            Role::Assistant => {
                flush_pending(&mut out, &mut pending, &mut answered, report);
                let mut kept = Vec::new();
                for call in msg.tool_calls.drain(..) {
                    if call.id.trim().is_empty() || call.name.trim().is_empty() {
                        report.push("dropped assistant tool call with empty id or name".to_owned());
                        continue;
                    }
                    if !declared.insert(call.id.clone()) {
                        report.push(format!("dropped duplicate tool call id `{}`", call.id));
                        continue;
                    }
                    pending.push((section, call.id.clone()));
                    kept.push(call);
                }
                msg.tool_calls = kept;
                out.push((section, msg));
            }
            Role::Tool => {
                let id = msg.tool_call_id.as_deref().unwrap_or("").trim().to_owned();
                if id.is_empty() {
                    report.push("dropped tool message without tool_call_id".to_owned());
                    continue;
                }
                if !declared.contains(&id) {
                    report.push(format!("dropped orphan tool result `{id}`"));
                    continue;
                }
                if !answered.insert(id.clone()) {
                    report.push(format!("dropped duplicate tool result `{id}`"));
                    continue;
                }
                pending.retain(|(_, pending_id)| *pending_id != id);
                out.push((section, msg));
            }
            Role::User | Role::System => {
                flush_pending(&mut out, &mut pending, &mut answered, report);
                out.push((section, msg));
            }
        }
    }
    flush_pending(&mut out, &mut pending, &mut answered, report);
    *tagged = out;
}

#[cfg(test)]
mod tests {
    use super::*;
    use vikram_loop::{ChatMessage, ToolCall};

    fn assistant_calls(ids: &[&str]) -> ChatMessage {
        ChatMessage {
            role: Role::Assistant,
            content: String::new(),
            tool_call_id: None,
            tool_calls: ids
                .iter()
                .map(|id| ToolCall {
                    id: (*id).to_owned(),
                    name: "read_file".to_owned(),
                    arguments: serde_json::json!({}),
                })
                .collect(),
            images: Vec::new(),
        }
    }

    fn tool_result(id: &str) -> ChatMessage {
        ChatMessage {
            role: Role::Tool,
            content: "ok".to_owned(),
            tool_call_id: Some(id.to_owned()),
            tool_calls: Vec::new(),
            images: Vec::new(),
        }
    }

    #[test]
    fn accepts_a_well_formed_tool_exchange_across_sections() {
        let prefix = [ChatMessage::system("sys"), ChatMessage::user("hi")];
        let transcript = [
            assistant_calls(&["c1", "c2"]),
            tool_result("c1"),
            tool_result("c2"),
        ];
        let suffix = [ChatMessage::user("continue")];
        assert_eq!(
            validate_request_shape([&prefix[..], &transcript[..], &suffix[..]]),
            Ok(())
        );
    }

    #[test]
    fn rejects_tool_result_without_call() {
        let messages = [ChatMessage::user("hi"), tool_result("ghost")];
        let issue = validate_request_shape([&messages[..]]).unwrap_err();
        assert_eq!(issue.index, 1);
        assert!(issue.detail.contains("no matching assistant tool call"));
    }

    #[test]
    fn rejects_tool_message_without_id() {
        let mut orphan = tool_result("c1");
        orphan.tool_call_id = None;
        let messages = [assistant_calls(&["c1"]), orphan];
        let issue = validate_request_shape([&messages[..]]).unwrap_err();
        assert!(issue.detail.contains("no tool_call_id"));
    }

    #[test]
    fn rejects_duplicate_call_ids_and_duplicate_results() {
        let dup_calls = [
            assistant_calls(&["c1"]),
            tool_result("c1"),
            assistant_calls(&["c1"]),
        ];
        let issue = validate_request_shape([&dup_calls[..]]).unwrap_err();
        assert!(issue.detail.contains("duplicate tool call id"));

        let dup_results = [
            assistant_calls(&["c1"]),
            tool_result("c1"),
            tool_result("c1"),
        ];
        let issue = validate_request_shape([&dup_results[..]]).unwrap_err();
        assert!(issue.detail.contains("duplicate tool result"));
    }

    #[test]
    fn rejects_unanswered_tool_call_before_next_turn_and_at_end() {
        let interrupted = [
            assistant_calls(&["c1", "c2"]),
            tool_result("c1"),
            ChatMessage::user("next"),
        ];
        let issue = validate_request_shape([&interrupted[..]]).unwrap_err();
        assert!(issue.detail.contains("`c2` has no tool result"));

        let dangling = [assistant_calls(&["c1"])];
        let issue = validate_request_shape([&dangling[..]]).unwrap_err();
        assert!(issue.detail.contains("`c1` has no tool result"));
    }

    #[test]
    fn rejects_empty_tool_name() {
        let mut bad = assistant_calls(&["c1"]);
        bad.tool_calls[0].name = "  ".to_owned();
        let issue = validate_request_shape([&[bad][..]]).unwrap_err();
        assert!(issue.detail.contains("empty name"));
    }
    #[test]
    fn repair_drops_orphan_and_duplicate_results() {
        let mut messages = vec![
            assistant_calls(&["c1"]),
            tool_result("c1"),
            tool_result("c1"),
            tool_result("ghost"),
            ChatMessage::user("next"),
        ];
        let report = repair_request_shape(&mut messages);
        assert_eq!(messages.len(), 3);
        assert!(validate_request_shape([&messages[..]]).is_ok());
        assert!(
            report
                .actions
                .iter()
                .any(|a| a.contains("duplicate tool result"))
        );
        assert!(
            report
                .actions
                .iter()
                .any(|a| a.contains("orphan tool result"))
        );
    }

    #[test]
    fn repair_drops_empty_and_duplicate_calls() {
        let mut bad = assistant_calls(&["c1", "c1", ""]);
        bad.tool_calls.push(ToolCall {
            id: "c2".to_owned(),
            name: "  ".to_owned(),
            arguments: serde_json::json!({}),
        });
        let mut messages = vec![bad, tool_result("c1")];
        let report = repair_request_shape(&mut messages);
        assert_eq!(messages[0].tool_calls.len(), 1);
        assert_eq!(messages[0].tool_calls[0].id, "c1");
        assert_eq!(report.actions.len(), 3);
        assert!(validate_request_shape([&messages[..]]).is_ok());
    }

    #[test]
    fn repair_inserts_synthetic_result_for_unanswered_call() {
        let mut messages = vec![
            assistant_calls(&["c1", "c2"]),
            tool_result("c1"),
            ChatMessage::user("go on"),
        ];
        let report = repair_request_shape(&mut messages);
        assert!(
            report
                .actions
                .iter()
                .any(|a| a.contains("unanswered call `c2`"))
        );
        assert_eq!(messages.len(), 4);
        assert_eq!(messages[2].role, Role::Tool);
        assert_eq!(messages[2].tool_call_id.as_deref(), Some("c2"));
        assert_eq!(messages[2].content, UNAVAILABLE_TOOL_RESULT);
        assert!(validate_request_shape([&messages[..]]).is_ok());
    }

    #[test]
    fn repair_answers_dangling_call_at_end_of_transcript() {
        let mut messages = vec![assistant_calls(&["c1"])];
        let report = repair_request_shape(&mut messages);
        assert!(!report.is_empty());
        assert_eq!(messages.len(), 2);
        assert!(validate_request_shape([&messages[..]]).is_ok());
    }

    #[test]
    fn repair_leaves_well_formed_transcript_untouched() {
        let original = vec![
            ChatMessage::user("hi"),
            assistant_calls(&["c1"]),
            tool_result("c1"),
            ChatMessage::user("bye"),
        ];
        let mut messages = original.clone();
        let report = repair_request_shape(&mut messages);
        assert!(report.is_empty());
        assert_eq!(messages, original);
    }

    #[test]
    fn repair_parts_preserves_section_boundaries() {
        let mut prefix = vec![ChatMessage::system("sys")];
        let mut transcript = vec![assistant_calls(&["c1"])];
        let mut suffix = vec![ChatMessage::user("now")];
        let report = repair_request_parts(&mut prefix, &mut transcript, &mut suffix);
        assert!(!report.is_empty());
        assert_eq!(prefix.len(), 1);
        assert_eq!(transcript.len(), 2);
        assert_eq!(transcript[1].role, Role::Tool);
        assert_eq!(suffix.len(), 1);
        assert!(validate_request_shape([&prefix[..], &transcript[..], &suffix[..]]).is_ok());
    }
    #[test]
    fn strip_images_removes_all_attachments_across_sections() {
        let image = vikram_loop::ImageAttachment {
            media_type: "image/png".into(),
            data_base64: "aGVsbG8=".into(),
            label: None,
        };
        let mut user_with_image = ChatMessage::user("look");
        user_with_image.images.push(image.clone());
        let mut prefix = vec![ChatMessage::system("sys")];
        let mut transcript = vec![user_with_image, assistant_calls(&["c1"])];
        let mut suffix = vec![ChatMessage::user("tail")];
        suffix[0].images.push(image);
        let removed = strip_images_from_parts(&mut prefix, &mut transcript, &mut suffix);
        assert_eq!(removed, 2);
        assert!(
            prefix
                .iter()
                .chain(transcript.iter())
                .chain(suffix.iter())
                .all(|msg| msg.images.is_empty())
        );
    }
}
