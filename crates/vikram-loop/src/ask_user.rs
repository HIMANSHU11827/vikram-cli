//! Interactive `ask.user` tool and in-memory pending question registry.

use crate::tool::{Tool, ToolContext, ToolEffectClass, ToolError, ToolOutput};
use async_trait::async_trait;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::oneshot;
use uuid::Uuid;
use vikram_kernel::{EventBus, EventMsg};

const ASK_USER_TIMEOUT: Duration = Duration::from_secs(300);

/// Thread-safe registry mapping pending `ask.user` `request_id`s to oneshot response channels.
#[derive(Debug, Default)]
pub struct PendingQuestionRegistry {
    pending: Mutex<HashMap<String, oneshot::Sender<String>>>,
}

impl PendingQuestionRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&self, request_id: impl Into<String>) -> oneshot::Receiver<String> {
        let (tx, rx) = oneshot::channel();
        let mut guard = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        guard.insert(request_id.into(), tx);
        rx
    }

    pub fn answer(&self, request_id: &str, answer: String) -> bool {
        let sender = {
            let mut guard = self.pending.lock().unwrap_or_else(|e| e.into_inner());
            guard.remove(request_id)
        };
        match sender {
            Some(tx) => tx.send(answer).is_ok(),
            None => false,
        }
    }

    pub fn remove(&self, request_id: &str) {
        let mut guard = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        guard.remove(request_id);
    }

    /// Whether `request_id` is still waiting for an answer.
    pub fn is_pending(&self, request_id: &str) -> bool {
        let guard = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        guard.contains_key(request_id)
    }
}

struct RegistryGuard<'a> {
    registry: &'a PendingQuestionRegistry,
    request_id: String,
}

impl Drop for RegistryGuard<'_> {
    fn drop(&mut self) {
        self.registry.remove(&self.request_id);
    }
}

/// Interactive tool allowing the agent to ask the user a question via `EventMsg::AskUserRequested`
/// and receive an answer delivered through `Op::AnswerAskUser`.
#[derive(Clone, Debug)]
pub struct AskUserTool {
    registry: Arc<PendingQuestionRegistry>,
    bus: EventBus,
}

impl AskUserTool {
    pub fn new(registry: Arc<PendingQuestionRegistry>, bus: EventBus) -> Self {
        Self { registry, bus }
    }
}

#[async_trait]
impl Tool for AskUserTool {
    fn name(&self) -> &str {
        "ask.user"
    }

    fn description(&self) -> &str {
        "Ask the user an interactive question with optional suggested choices and await their reply. Use when requirements are ambiguous or a choice has real user-owned trade-offs; inspect the workspace yourself instead of asking about things you can discover from the code."
    }

    fn input_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "question": {
                    "type": "string",
                    "description": "The question to display to the user"
                },
                "choices": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Optional list of suggested choices"
                }
            },
            "required": ["question"]
        })
    }

    fn effect_class(&self, _input: &serde_json::Value) -> ToolEffectClass {
        ToolEffectClass::PureRead
    }

    fn conflict_key(&self, _input: &serde_json::Value) -> Option<String> {
        None
    }

    async fn execute(
        &self,
        input: serde_json::Value,
        ctx: ToolContext,
    ) -> Result<ToolOutput, ToolError> {
        let question = input
            .get("question")
            .and_then(|v| v.as_str())
            .ok_or_else(|| {
                ToolError::InvalidArguments("missing string field `question`".to_owned())
            })?
            .to_owned();

        let choices: Vec<String> = input
            .get("choices")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|item| item.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default();

        let request_id = format!("ask-{}", Uuid::new_v4());
        let rx = self.registry.register(&request_id);
        let _cleanup = RegistryGuard {
            registry: &self.registry,
            request_id: request_id.clone(),
        };

        self.bus
            .publish(
                &ctx.session_id,
                0,
                EventMsg::AskUserRequested {
                    request_id: request_id.clone(),
                    question,
                    choices,
                },
            )
            .await?;

        if self.bus.subscriber_count() == 0 {
            return Ok(ToolOutput::ok(
                serde_json::json!({
                    "answered": false,
                    "reason": "no_interactive_listener",
                    "hint": "Proceed with sensible default and state assumption",
                })
                .to_string(),
            ));
        }

        tokio::select! {
            res = rx => {
                match res {
                    Ok(ans) => Ok(ToolOutput::ok(
                        serde_json::json!({
                            "answered": true,
                            "answer": ans,
                        })
                        .to_string(),
                    )),
                    Err(_) => Ok(ToolOutput::ok(
                        serde_json::json!({
                            "answered": false,
                            "reason": "cancelled",
                        })
                        .to_string(),
                    )),
                }
            }
            _ = ctx.cancel.cancelled() => Err(ToolError::Cancelled),
            _ = tokio::time::sleep(ASK_USER_TIMEOUT) => {
                Ok(ToolOutput::ok(
                    serde_json::json!({
                        "answered": false,
                        "reason": "timeout",
                    })
                    .to_string(),
                ))
            }
        }
    }
}
