use serde_json::{Value, json};
use vikram_contracts::{ActionKind, PermissionRequest, SideEffect, Trust, VikramError};

use crate::tools::*;
pub struct AskUser;

impl Tool for AskUser {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "ask_user".into(),
            description: "Ask the user a blocking question and get a response. Use it when you \
                          need a decision or missing information before proceeding — an \
                          ambiguous deliverable's platform or audience, or anything you cannot \
                          find out yourself."
                .into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "question": {"type": "string"},
                    "choices": {"type": "array", "items": {"type": "string"}}
                },
                "required": ["question"]
            }),
        }
    }

    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
        let question = args
            .get("question")
            .and_then(Value::as_str)
            .unwrap_or("user");
        Ok(PermissionRequest::new(
            ActionKind::Read,
            "ask_user",
            question,
            SideEffect::None,
            Trust::Model,
        ))
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let question = arg_str(args, "question")?;
        let choices = args
            .get("choices")
            .and_then(Value::as_array)
            .map(|arr| arr.iter().filter_map(Value::as_str).collect::<Vec<_>>())
            .unwrap_or_default();

        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let seq = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let request_id = format!("ask-{}-{}", crate::types::now_ms(), seq);

        let choices_json = serde_json::to_string(&choices).unwrap_or_else(|_| "[]".to_string());
        if let Some(runtime) = ctx.runtime.as_ref() {
            let unattended = runtime.mode() == vikram_contracts::PermissionMode::Unattended;
            let headless = runtime.bus.subscriber_count() == 0;
            if unattended || headless {
                let reason = if unattended {
                    "unattended mode"
                } else {
                    "headless mode (no interactive operator attached)"
                };
                let content = format!(
                    "QUESTION:{request_id}\n{question}\nChoices: {choices_json}\n\
                     Status: unavailable — {reason} has no interactive operator to answer. \
                     Proceed using your best judgement, state any assumptions clearly, and do not \
                     stall waiting for user input."
                );
                return Ok(ToolOutput { content, ok: false });
            }
        }

        let content = format!(
            "QUESTION:{request_id}\n{question}\nChoices: {choices_json}\nStatus: awaiting_user_response"
        );
        Ok(ToolOutput { content, ok: true })
    }
}

// Alias for compatibility with alternate naming.
pub type Ask = AskUser;

pub struct PermissionCheck;

impl Tool for PermissionCheck {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "permission.check".into(),
            description: "Check if an action is permitted.".into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "verb": {"type": "string"},
                    "resource": {"type": "string"},
                    "action_kind": {"type": "string", "enum": ["read", "write", "execute", "network", "delegate"]}
                },
                "required": ["verb", "resource"]
            }),
        }
    }

    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
        let resource = args
            .get("resource")
            .and_then(Value::as_str)
            .unwrap_or("permission");
        Ok(PermissionRequest::new(
            ActionKind::Read,
            "permission.check",
            resource,
            SideEffect::None,
            Trust::Model,
        ))
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let verb = arg_str(args, "verb")?;
        let resource = arg_str(args, "resource")?;
        let action = match args
            .get("action_kind")
            .and_then(Value::as_str)
            .unwrap_or("read")
        {
            "write" => ActionKind::Write,
            "execute" => ActionKind::Execute,
            "network" => ActionKind::Network,
            "delegate" => ActionKind::Delegate,
            "spend" => ActionKind::Spend,
            "admin" => ActionKind::Admin,
            _ => ActionKind::Read,
        };
        let Some(runtime) = ctx.runtime.as_ref() else {
            return Ok(ToolOutput {
                content: "Permission check: no runtime policy in this context — the answer would be invented".to_owned(),
                ok: false,
            });
        };
        // Ask the same judge a real call goes through, so the answer is the decision the runtime
        // would actually make — not a fabricated "allowed".
        let request = PermissionRequest::new(
            action,
            verb.clone(),
            resource.clone(),
            SideEffect::LocalMutation,
            Trust::Model,
        );
        let decision = runtime.judge(&request);
        let verdict = match &decision {
            vikram_contracts::Decision::Allow => "allowed".to_owned(),
            vikram_contracts::Decision::Deny { reason } => format!("denied: {reason}"),
            vikram_contracts::Decision::RequireApproval { reason, .. } => {
                format!("requires approval: {reason}")
            }
        };
        Ok(ToolOutput {
            content: format!("Permission check: {verb} on {resource} → {verdict}"),
            ok: decision.is_allowed(),
        })
    }
}

// Aliases for compatibility with alternate naming.
pub type PermissionManager = PermissionCheck;
pub type Permission = PermissionCheck;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::provider::Provider;
    use crate::runtime::Runtime;
    use std::sync::Arc;
    use vikram_contracts::PermissionMode;

    struct NoopProvider;

    impl Provider for NoopProvider {
        fn name(&self) -> &str {
            "noop"
        }
        fn model(&self) -> &str {
            "noop"
        }
        fn context_window(&self) -> Option<u64> {
            None
        }
        fn stream(
            &self,
            _req: crate::provider::CompletionRequest,
        ) -> crate::provider::ProviderStream {
            Box::pin(futures_util::stream::empty())
        }
    }

    #[tokio::test]
    async fn ask_user_returns_immediately_in_unattended_mode() {
        let dir = tempfile::tempdir().expect("temp dir");
        let config = Config {
            workspace_root: Some(dir.path().to_path_buf()),
            mode: PermissionMode::Unattended,
            model: "noop".into(),
            ..Config::default()
        };
        let runtime = Runtime::start_with_provider(config, Arc::new(NoopProvider))
            .await
            .expect("runtime starts");
        let handle = runtime.handle();
        let _events = handle.events();
        let ctx = ToolContext {
            workspace_root: dir.path().to_path_buf(),
            runtime: Some(Arc::clone(&handle.inner)),
            ..ToolContext::default()
        };

        let started = std::time::Instant::now();
        let out = AskUser
            .run(
                &json!({"question": "Which database?", "choices": ["sqlite", "postgres"]}),
                &ctx,
            )
            .expect("ask_user returns structured ToolOutput");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(1),
            "unattended ask_user must return immediately"
        );
        assert!(!out.ok, "unattended ask_user must report ok=false");
        assert!(
            out.content.contains("unattended mode")
                && out.content.contains("no interactive operator"),
            "unexpected output: {}",
            out.content
        );
    }
}
