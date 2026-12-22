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
}
