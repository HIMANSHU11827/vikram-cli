//! Freefall-inspired fast decision interface (`FastDecider`), deterministic
//! local heuristic implementation (`LocalHeuristicDecider`), and
//! provider-backed implementation (`ProviderBackedDecider`).

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures_util::StreamExt;
use serde::Deserialize;
use tokio_util::sync::CancellationToken;

use crate::provider::{
    ChatMessage, CompletionRequest, Provider, ProviderError, ProviderEvent, ReasoningMode,
};

/// Category of fast decision question asked during loop execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DecisionQuestionKind {
    AddressedToAgent,
    StepDone,
    NeedsReplan,
    RiskCheck,
    TargetChoice,
}

/// A structured question evaluated by a [`FastDecider`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecisionQuestion {
    pub name: String,
    pub kind: DecisionQuestionKind,
    pub prompt: String,
    pub options: Vec<String>,
}

impl DecisionQuestion {
    /// Creates a [`DecisionQuestionKind::StepDone`] question.
    pub fn step_done() -> Self {
        Self {
            name: "step_done".to_owned(),
            kind: DecisionQuestionKind::StepDone,
            prompt: "Has the current step completed cleanly without errors?".to_owned(),
            options: Vec::new(),
        }
    }

    /// Creates a [`DecisionQuestionKind::NeedsReplan`] question.
    pub fn needs_replan() -> Self {
        Self {
            name: "needs_replan".to_owned(),
            kind: DecisionQuestionKind::NeedsReplan,
            prompt: "Does the current execution require replanning due to stalls or errors?"
                .to_owned(),
            options: Vec::new(),
        }
    }

    /// Creates a [`DecisionQuestionKind::RiskCheck`] question.
    pub fn risk_check() -> Self {
        Self {
            name: "risk_check".to_owned(),
            kind: DecisionQuestionKind::RiskCheck,
            prompt: "Is the pending action destructive or high-risk?".to_owned(),
            options: Vec::new(),
        }
    }

    /// Creates a [`DecisionQuestionKind::AddressedToAgent`] question.
    pub fn addressed_to_agent() -> Self {
        Self {
            name: "addressed_to_agent".to_owned(),
            kind: DecisionQuestionKind::AddressedToAgent,
            prompt: "Is the input addressed to the agent?".to_owned(),
            options: Vec::new(),
        }
    }
}

/// Execution signals and context passed to [`FastDecider::decide`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DecisionContext {
    pub recent_errors: u32,
    pub consecutive_stalls: u32,
    pub unverified_edits: usize,
    pub screen_changed: Option<bool>,
    pub action_destructive: bool,
    pub text: String,
}

/// Answer returned by a [`FastDecider`] for a single [`DecisionQuestion`].
#[derive(Debug, Clone, PartialEq)]
pub struct DecisionAnswer {
    pub name: String,
    pub kind: DecisionQuestionKind,
    pub predicate: Option<bool>,
    pub choice: Option<String>,
    pub confidence: f32,
    pub backend: String,
}

/// Low-latency decision interface for loop control predicates and target choices.
#[async_trait]
pub trait FastDecider: Send + Sync {
    fn name(&self) -> &str;
    async fn decide(
        &self,
        questions: &[DecisionQuestion],
        ctx: &DecisionContext,
    ) -> Vec<DecisionAnswer>;
}

/// Deterministic, zero-cost heuristic [`FastDecider`] backed by local loop signals.
#[derive(Debug, Default, Clone, Copy)]
pub struct LocalHeuristicDecider;

#[async_trait]
impl FastDecider for LocalHeuristicDecider {
    fn name(&self) -> &str {
        "local-heuristic"
    }

    async fn decide(
        &self,
        questions: &[DecisionQuestion],
        ctx: &DecisionContext,
    ) -> Vec<DecisionAnswer> {
        questions
            .iter()
            .map(|q| {
                let (predicate, choice, confidence) = match q.kind {
                    DecisionQuestionKind::StepDone => (
                        Some(ctx.recent_errors == 0 && ctx.screen_changed != Some(false)),
                        None,
                        1.0,
                    ),
                    DecisionQuestionKind::NeedsReplan => (
                        Some(ctx.consecutive_stalls >= 1 || ctx.recent_errors >= 2),
                        None,
                        1.0,
                    ),
                    DecisionQuestionKind::RiskCheck => (Some(ctx.action_destructive), None, 1.0),
                    DecisionQuestionKind::AddressedToAgent => {
                        (Some(!ctx.text.trim().is_empty()), None, 1.0)
                    }
                    DecisionQuestionKind::TargetChoice => {
                        let first = q.options.first().cloned();
                        let conf = if first.is_some() { 1.0 } else { 0.0 };
                        (None, first, conf)
                    }
                };

                DecisionAnswer {
                    name: q.name.clone(),
                    kind: q.kind,
                    predicate,
                    choice,
                    confidence,
                    backend: self.name().to_owned(),
                }
            })
            .collect()
    }
}

const DEFAULT_PROVIDER_DECIDER_TIMEOUT_MS: u64 = 2500;
const PROVIDER_DECIDER_MAX_OUTPUT_TOKENS: u32 = 256;

#[derive(Debug, Deserialize)]
struct RawDecisionItem {
    name: String,
    #[serde(default)]
    predicate: Option<bool>,
    #[serde(default)]
    choice: Option<String>,
    confidence: f32,
}

/// Low-latency [`FastDecider`] backed by a streaming [`Provider`], with
/// deterministic fallback to [`LocalHeuristicDecider`] on timeout, provider
/// error, or malformed output.
pub struct ProviderBackedDecider {
    provider: Arc<dyn Provider>,
    fallback: LocalHeuristicDecider,
    timeout_ms: u64,
    name: String,
}

impl ProviderBackedDecider {
    /// Creates a new [`ProviderBackedDecider`] with a 2500 ms timeout.
    pub fn new(provider: Arc<dyn Provider>) -> Self {
        Self {
            provider,
            fallback: LocalHeuristicDecider,
            timeout_ms: DEFAULT_PROVIDER_DECIDER_TIMEOUT_MS,
            name: "provider-backed".to_owned(),
        }
    }

    /// Overrides the provider response timeout in milliseconds.
    pub fn with_timeout_ms(mut self, timeout_ms: u64) -> Self {
        self.timeout_ms = timeout_ms;
        self
    }

    /// Overrides the backend name reported on [`DecisionAnswer::backend`].
    pub fn with_name(mut self, name: impl Into<String>) -> Self {
        self.name = name.into();
        self
    }

    fn build_request(
        &self,
        questions: &[DecisionQuestion],
        ctx: &DecisionContext,
    ) -> CompletionRequest {
        let system = concat!(
            "You are a fast loop-control classifier. ",
            "Respond ONLY with a strict JSON array of objects, one per question, ",
            "each with exact keys: ",
            "{\"name\": string, \"predicate\": boolean|null, \"choice\": string|null, \"confidence\": number}. ",
            "Do not include markdown, explanations, or extra keys."
        );

        let mut user = format!(
            "Context:\nrecent_errors={}\nconsecutive_stalls={}\nunverified_edits={}\nscreen_changed={:?}\naction_destructive={}\ntext={:?}\n\nQuestions:\n",
            ctx.recent_errors,
            ctx.consecutive_stalls,
            ctx.unverified_edits,
            ctx.screen_changed,
            ctx.action_destructive,
            ctx.text,
        );
        for q in questions {
            user.push_str(&format!(
                "- name={} kind={:?} prompt={:?} options={:?}\n",
                q.name, q.kind, q.prompt, q.options
            ));
        }

        CompletionRequest {
            session_id: format!("fast-decider:{}", self.name),
            prefix: vec![ChatMessage::system(system)],
            transcript: Vec::new(),
            volatile_suffix: vec![ChatMessage::user(user)],
            tools: Vec::new(),
            max_output_tokens: PROVIDER_DECIDER_MAX_OUTPUT_TOKENS,
            reasoning: ReasoningMode::Off,
        }
    }

    async fn collect_stream_text(
        &self,
        req: CompletionRequest,
        cancel: CancellationToken,
    ) -> Result<String, ProviderError> {
        let mut stream = self.provider.stream(req, cancel).await?;
        let mut raw = String::new();

        while let Some(item) = stream.next().await {
            match item {
                Ok(ProviderEvent::TextDelta(delta)) => raw.push_str(&delta),
                Ok(ProviderEvent::Finished { .. }) => break,
                Ok(_) => {}
                Err(err) => return Err(err),
            }
        }

        Ok(raw)
    }

    fn parse_answers(
        &self,
        raw: &str,
        questions: &[DecisionQuestion],
    ) -> Option<Vec<DecisionAnswer>> {
        let trimmed = strip_json_fence(raw.trim());
        let parsed: Vec<RawDecisionItem> = serde_json::from_str(trimmed).ok()?;

        let mut answers = Vec::with_capacity(questions.len());
        for q in questions {
            let item = parsed.iter().find(|entry| entry.name == q.name)?;
            if !item.confidence.is_finite() {
                return None;
            }
            answers.push(DecisionAnswer {
                name: q.name.clone(),
                kind: q.kind,
                predicate: item.predicate,
                choice: item.choice.clone(),
                confidence: item.confidence.clamp(0.0, 1.0),
                backend: self.name.clone(),
            });
        }

        Some(answers)
    }
}

fn strip_json_fence(input: &str) -> &str {
    let Some(rest) = input.strip_prefix("```") else {
        return input;
    };
    let rest = rest
        .strip_prefix("json")
        .or_else(|| rest.strip_prefix("JSON"))
        .unwrap_or(rest);
    let rest = rest.trim_start_matches(['\r', '\n']);
    rest.strip_suffix("```").map(str::trim).unwrap_or(input)
}

#[async_trait]
impl FastDecider for ProviderBackedDecider {
    fn name(&self) -> &str {
        &self.name
    }

    async fn decide(
        &self,
        questions: &[DecisionQuestion],
        ctx: &DecisionContext,
    ) -> Vec<DecisionAnswer> {
        if questions.is_empty() {
            return Vec::new();
        }

        let req = self.build_request(questions, ctx);
        let cancel = CancellationToken::new();
        let timeout = Duration::from_millis(self.timeout_ms);

        let collected =
            tokio::time::timeout(timeout, self.collect_stream_text(req, cancel.clone())).await;

        match collected {
            Ok(Ok(raw)) => {
                if let Some(answers) = self.parse_answers(&raw, questions) {
                    return answers;
                }
            }
            Ok(Err(_)) => {}
            Err(_) => {
                cancel.cancel();
            }
        }

        self.fallback.decide(questions, ctx).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn step_done_checks_errors_and_screen_changed() {
        let decider = LocalHeuristicDecider;
        let q = [DecisionQuestion::step_done()];

        let clean = DecisionContext::default();
        let ans = &decider.decide(&q, &clean).await[0];
        assert_eq!(ans.predicate, Some(true));
        assert_eq!(ans.choice, None);
        assert_eq!(ans.backend, "local-heuristic");

        let with_error = DecisionContext {
            recent_errors: 1,
            ..Default::default()
        };
        assert_eq!(
            decider.decide(&q, &with_error).await[0].predicate,
            Some(false)
        );

        let unchanged_screen = DecisionContext {
            screen_changed: Some(false),
            ..Default::default()
        };
        assert_eq!(
            decider.decide(&q, &unchanged_screen).await[0].predicate,
            Some(false)
        );

        let changed_screen = DecisionContext {
            screen_changed: Some(true),
            ..Default::default()
        };
        assert_eq!(
            decider.decide(&q, &changed_screen).await[0].predicate,
            Some(true)
        );
    }

    #[tokio::test]
    async fn needs_replan_triggers_on_stall_or_two_errors() {
        let decider = LocalHeuristicDecider;
        let q = [DecisionQuestion::needs_replan()];

        let healthy = DecisionContext {
            recent_errors: 1,
            consecutive_stalls: 0,
            ..Default::default()
        };
        assert_eq!(decider.decide(&q, &healthy).await[0].predicate, Some(false));

        let stalled = DecisionContext {
            consecutive_stalls: 1,
            ..Default::default()
        };
        assert_eq!(decider.decide(&q, &stalled).await[0].predicate, Some(true));

        let errored = DecisionContext {
            recent_errors: 2,
            ..Default::default()
        };
        assert_eq!(decider.decide(&q, &errored).await[0].predicate, Some(true));
    }

    #[tokio::test]
    async fn risk_check_and_addressed_to_agent_reflect_context() {
        let decider = LocalHeuristicDecider;
        let questions = [
            DecisionQuestion::risk_check(),
            DecisionQuestion::addressed_to_agent(),
        ];

        let ctx_false = DecisionContext {
            action_destructive: false,
            text: "   \n\t ".to_owned(),
            ..Default::default()
        };
        let ans_false = decider.decide(&questions, &ctx_false).await;
        assert_eq!(ans_false[0].predicate, Some(false));
        assert_eq!(ans_false[1].predicate, Some(false));

        let ctx_true = DecisionContext {
            action_destructive: true,
            text: "fix the build".to_owned(),
            ..Default::default()
        };
        let ans_true = decider.decide(&questions, &ctx_true).await;
        assert_eq!(ans_true[0].predicate, Some(true));
        assert_eq!(ans_true[1].predicate, Some(true));
    }

    #[tokio::test]
    async fn target_choice_picks_first_option_or_none() {
        let decider = LocalHeuristicDecider;
        let ctx = DecisionContext::default();

        let with_opts = DecisionQuestion {
            name: "target".to_owned(),
            kind: DecisionQuestionKind::TargetChoice,
            prompt: "Pick target".to_owned(),
            options: vec!["alpha".to_owned(), "beta".to_owned()],
        };
        let ans = &decider.decide(&[with_opts], &ctx).await[0];
        assert_eq!(ans.predicate, None);
        assert_eq!(ans.choice.as_deref(), Some("alpha"));
        assert_eq!(ans.confidence, 1.0);

        let empty_opts = DecisionQuestion {
            name: "target_empty".to_owned(),
            kind: DecisionQuestionKind::TargetChoice,
            prompt: "Pick target".to_owned(),
            options: Vec::new(),
        };
        let ans_empty = &decider.decide(&[empty_opts], &ctx).await[0];
        assert_eq!(ans_empty.predicate, None);
        assert_eq!(ans_empty.choice, None);
        assert_eq!(ans_empty.confidence, 0.0);
    }

    #[tokio::test]
    async fn provider_backed_decider_overrides_heuristic_on_valid_json() {
        use crate::provider::{ScriptedProvider, ScriptedResponse, StopReason};
        use vikram_kernel::TokenUsage;

        // Clean context would make LocalHeuristicDecider return step_done = true.
        // ScriptedProvider returns step_done = false, overriding the heuristic.
        let provider = Arc::new(ScriptedProvider::new(vec![ScriptedResponse::events(vec![
            ProviderEvent::TextDelta(r#"[{"name":"step_done","predicate":false,"#.to_owned()),
            ProviderEvent::TextDelta(r#""choice":null,"confidence":0.87}]"#.to_owned()),
            ProviderEvent::Finished {
                stop_reason: StopReason::EndTurn,
                usage: TokenUsage::default(),
            },
        ])]));

        let decider = ProviderBackedDecider::new(provider.clone()).with_name("fast-llm");
        let answers = decider
            .decide(
                &[DecisionQuestion::step_done()],
                &DecisionContext::default(),
            )
            .await;

        assert_eq!(answers.len(), 1);
        assert_eq!(answers[0].name, "step_done");
        assert_eq!(answers[0].kind, DecisionQuestionKind::StepDone);
        assert_eq!(answers[0].predicate, Some(false));
        assert_eq!(answers[0].choice, None);
        assert!((answers[0].confidence - 0.87).abs() < 1e-6);
        assert_eq!(answers[0].backend, "fast-llm");

        let recorded = provider.recorded_requests();
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].max_output_tokens, 256);
        assert_eq!(recorded[0].reasoning, ReasoningMode::Off);
    }

    #[tokio::test]
    async fn provider_backed_decider_falls_back_on_malformed_json() {
        use crate::provider::{ScriptedProvider, ScriptedResponse, StopReason};
        use vikram_kernel::TokenUsage;

        let provider = Arc::new(ScriptedProvider::new(vec![ScriptedResponse::events(vec![
            ProviderEvent::TextDelta("not valid json {{{".to_owned()),
            ProviderEvent::Finished {
                stop_reason: StopReason::EndTurn,
                usage: TokenUsage::default(),
            },
        ])]));

        let decider = ProviderBackedDecider::new(provider);
        let ctx = DecisionContext {
            recent_errors: 2,
            ..Default::default()
        };
        let answers = decider
            .decide(&[DecisionQuestion::needs_replan()], &ctx)
            .await;

        assert_eq!(answers.len(), 1);
        assert_eq!(answers[0].name, "needs_replan");
        assert_eq!(answers[0].predicate, Some(true));
        assert_eq!(answers[0].backend, "local-heuristic");
    }

    #[tokio::test]
    async fn provider_backed_decider_falls_back_on_timeout_and_error() {
        use crate::provider::{ScriptedItem, ScriptedProvider, ScriptedResponse};

        let slow_provider = Arc::new(ScriptedProvider::new(vec![ScriptedResponse::items(vec![
            ScriptedItem::delayed(
                Duration::from_millis(80),
                ProviderEvent::TextDelta(
                    r#"[{"name":"step_done","predicate":false,"choice":null,"confidence":0.9}]"#
                        .to_owned(),
                ),
            ),
        ])]));
        let timeout_decider = ProviderBackedDecider::new(slow_provider).with_timeout_ms(10);
        let timeout_ans = timeout_decider
            .decide(
                &[DecisionQuestion::step_done()],
                &DecisionContext::default(),
            )
            .await;
        assert_eq!(timeout_ans[0].predicate, Some(true));
        assert_eq!(timeout_ans[0].backend, "local-heuristic");

        let err_provider = Arc::new(ScriptedProvider::new(vec![ScriptedResponse::error(
            ProviderError::Stream("boom".to_owned()),
        )]));
        let err_decider = ProviderBackedDecider::new(err_provider);
        let err_ans = err_decider
            .decide(
                &[DecisionQuestion::step_done()],
                &DecisionContext::default(),
            )
            .await;
        assert_eq!(err_ans[0].predicate, Some(true));
        assert_eq!(err_ans[0].backend, "local-heuristic");
    }
}
