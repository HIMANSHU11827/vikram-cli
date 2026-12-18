use crate::tool::{Tool, ToolContext, ToolEffectClass, ToolError, ToolOutput};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use thiserror::Error;
use vikram_kernel::{BlackboardTuple, KernelError, KernelStore, now_ms};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum GoalStatus {
    Active,
    Satisfied,
    Failed,
    Abandoned,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum GoalVerification {
    Passed,
    Failed,
    Skipped,
}

/// Provenance for a harness-run goal completion check.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoalVerificationProvenance {
    pub checker: String,
    pub check: String,
    pub passed: bool,
    pub summary: String,
    pub checked_at_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoalBudget {
    max_steps: u32,
    steps_used: u32,
}

impl GoalBudget {
    pub fn new(max_steps: u32) -> Self {
        Self {
            max_steps,
            steps_used: 0,
        }
    }

    pub fn max_steps(&self) -> u32 {
        self.max_steps
    }

    pub fn steps_used(&self) -> u32 {
        self.steps_used
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoalState {
    goal_id: String,
    completion_condition: String,
    status: GoalStatus,
    budget: GoalBudget,
    epoch: u64,
    verification: Option<GoalVerification>,
    #[serde(default)]
    check: Option<String>,
    #[serde(default)]
    verification_provenance: Option<GoalVerificationProvenance>,
}

impl GoalState {
    pub fn new(
        goal_id: impl Into<String>,
        completion_condition: impl Into<String>,
        budget: GoalBudget,
    ) -> Self {
        Self {
            goal_id: goal_id.into(),
            completion_condition: completion_condition.into(),
            status: GoalStatus::Active,
            budget,
            epoch: 0,
            verification: None,
            check: None,
            verification_provenance: None,
        }
    }

    pub fn with_check(mut self, check: Option<String>) -> Self {
        self.check = check;
        self
    }

    pub fn check(&self) -> Option<&str> {
        self.check.as_deref()
    }

    pub fn verification_provenance(&self) -> Option<&GoalVerificationProvenance> {
        self.verification_provenance.as_ref()
    }

    pub fn goal_id(&self) -> &str {
        &self.goal_id
    }

    pub fn completion_condition(&self) -> &str {
        &self.completion_condition
    }

    pub fn status(&self) -> GoalStatus {
        self.status
    }

    pub fn budget(&self) -> &GoalBudget {
        &self.budget
    }

    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    pub fn verification(&self) -> Option<GoalVerification> {
        self.verification
    }

    pub fn advance_epoch(&mut self, expected_epoch: u64) -> Result<u64, GoalError> {
        self.ensure_epoch(expected_epoch)?;
        let next_epoch = self.next_epoch()?;
        self.epoch = next_epoch;
        Ok(next_epoch)
    }

    pub fn consume_step(&mut self, expected_epoch: u64) -> Result<(), GoalError> {
        self.ensure_epoch(expected_epoch)?;
        self.ensure_active()?;
        if self.budget.steps_used >= self.budget.max_steps {
            return Err(GoalError::BudgetExhausted {
                limit: self.budget.max_steps,
                used: self.budget.steps_used,
            });
        }
        let next_epoch = self.next_epoch()?;
        self.budget.steps_used += 1;
        self.epoch = next_epoch;
        Ok(())
    }

    pub fn record_verification(
        &mut self,
        expected_epoch: u64,
        verification: GoalVerification,
    ) -> Result<(), GoalError> {
        self.ensure_epoch(expected_epoch)?;
        self.ensure_active()?;
        let next_epoch = self.next_epoch()?;
        self.verification = Some(verification);
        self.verification_provenance = None;
        self.epoch = next_epoch;
        Ok(())
    }

    pub fn record_harness_verification(
        &mut self,
        expected_epoch: u64,
        verification: GoalVerification,
        provenance: GoalVerificationProvenance,
    ) -> Result<(), GoalError> {
        self.ensure_epoch(expected_epoch)?;
        self.ensure_active()?;
        let next_epoch = self.next_epoch()?;
        self.verification = Some(verification);
        self.verification_provenance = Some(provenance);
        self.epoch = next_epoch;
        Ok(())
    }

    pub fn mark_satisfied(&mut self, expected_epoch: u64) -> Result<(), GoalError> {
        self.ensure_epoch(expected_epoch)?;
        match self.status {
            GoalStatus::Satisfied => return Err(GoalError::AlreadySatisfied),
            GoalStatus::Active => {}
            status => return Err(GoalError::NotActive(status)),
        }
        let next_epoch = self.next_epoch()?;
        match self.verification {
            Some(GoalVerification::Passed) => {
                if self.check.is_some() && self.verification_provenance.is_none() {
                    return Err(GoalError::VerificationNotAttested);
                }
                self.status = GoalStatus::Satisfied;
                self.epoch = next_epoch;
                Ok(())
            }
            Some(verification) => Err(GoalError::VerificationNotPassed(verification)),
            None => Err(GoalError::VerificationMissing),
        }
    }

    pub fn mark_failed(&mut self, expected_epoch: u64) -> Result<(), GoalError> {
        self.ensure_epoch(expected_epoch)?;
        self.ensure_active()?;
        let next_epoch = self.next_epoch()?;
        self.status = GoalStatus::Failed;
        self.epoch = next_epoch;
        Ok(())
    }

    pub fn mark_abandoned(&mut self, expected_epoch: u64) -> Result<(), GoalError> {
        self.ensure_epoch(expected_epoch)?;
        self.ensure_active()?;
        let next_epoch = self.next_epoch()?;
        self.status = GoalStatus::Abandoned;
        self.epoch = next_epoch;
        Ok(())
    }

    fn ensure_epoch(&self, expected_epoch: u64) -> Result<(), GoalError> {
        if expected_epoch == self.epoch {
            Ok(())
        } else {
            Err(GoalError::StaleEpoch {
                expected: expected_epoch,
                current: self.epoch,
            })
        }
    }

    fn ensure_active(&self) -> Result<(), GoalError> {
        if self.status == GoalStatus::Active {
            Ok(())
        } else {
            Err(GoalError::NotActive(self.status))
        }
    }

    fn next_epoch(&self) -> Result<u64, GoalError> {
        self.epoch.checked_add(1).ok_or(GoalError::EpochExhausted)
    }
}

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum GoalError {
    #[error("stale goal epoch: expected {expected}, current {current}")]
    StaleEpoch { expected: u64, current: u64 },
    #[error("goal step budget exhausted: {used}/{limit}")]
    BudgetExhausted { limit: u32, used: u32 },
    #[error("goal verification has not passed: {0:?}")]
    VerificationNotPassed(GoalVerification),
    #[error("goal verification has not run")]
    VerificationMissing,
    #[error("goal has a harness check that has not attested completion")]
    VerificationNotAttested,
    #[error("goal is already satisfied")]
    AlreadySatisfied,
    #[error("goal is not active: {0:?}")]
    NotActive(GoalStatus),
    #[error("goal epoch is exhausted")]
    EpochExhausted,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GoalFinalReplyDecision {
    Allow,
    Veto { reason: String },
}

pub struct GoalCompletionGate;

impl GoalCompletionGate {
    pub fn evaluate_final_reply(
        state: &GoalState,
        expected_epoch: u64,
    ) -> Result<GoalFinalReplyDecision, GoalError> {
        state.ensure_epoch(expected_epoch)?;
        match state.status {
            GoalStatus::Satisfied
                if state.verification == Some(GoalVerification::Passed)
                    && (state.check.is_none() || state.verification_provenance.is_some()) =>
            {
                Ok(GoalFinalReplyDecision::Allow)
            }
            GoalStatus::Satisfied => Ok(GoalFinalReplyDecision::Veto {
                reason: if state.verification == Some(GoalVerification::Passed) {
                    "goal verification was not attested by the harness".to_owned()
                } else {
                    "goal completion verification did not pass".to_owned()
                },
            }),
            GoalStatus::Active => Ok(GoalFinalReplyDecision::Veto {
                reason: match state.verification {
                    Some(GoalVerification::Failed) => state
                        .verification_provenance
                        .as_ref()
                        .map(|provenance| {
                            format!("goal completion check failed: {}", provenance.summary)
                        })
                        .unwrap_or_else(|| "goal completion verification failed".to_owned()),
                    _ => "goal is active and has not been satisfied".to_owned(),
                },
            }),
            GoalStatus::Failed | GoalStatus::Abandoned => Ok(GoalFinalReplyDecision::Allow),
        }
    }
}

/// Blackboard space holding per-session durable goal tuples.
pub const GOALS_SPACE: &str = "goals";
/// Blackboard tuple kind for session goals.
pub const GOAL_KIND: &str = "goal";
/// Default step budget for a newly declared goal.
pub const DEFAULT_GOAL_MAX_STEPS: u32 = 20;

fn goal_tuple_id(session_id: &str) -> String {
    format!("goal-{session_id}")
}

/// Loads the latest persisted goal for `session_id` from the kernel blackboard.
pub async fn load_session_goal(
    store: &KernelStore,
    session_id: &str,
) -> Result<Option<GoalState>, KernelError> {
    let tuples = store
        .query_tuples(GOALS_SPACE, Some(GOAL_KIND), now_ms())
        .await?;
    let expected_id = goal_tuple_id(session_id);
    let latest = tuples
        .into_iter()
        .filter(|t| t.owner == session_id || t.id == expected_id)
        .max_by_key(|t| t.created_ms);
    Ok(latest
        .and_then(|t| t.payload.get("goal").cloned())
        .and_then(|v| serde_json::from_value::<GoalState>(v).ok()))
}

/// Lists every persisted session goal tuple as `(session_id, goal)`.
pub async fn list_session_goals(
    store: &KernelStore,
) -> Result<Vec<(String, GoalState)>, KernelError> {
    let tuples = store
        .query_tuples(GOALS_SPACE, Some(GOAL_KIND), now_ms())
        .await?;
    let mut goals = Vec::new();
    for tuple in tuples {
        let session_id = tuple
            .payload
            .get("session_id")
            .and_then(|v| v.as_str())
            .map(str::to_owned)
            .unwrap_or_else(|| tuple.owner.clone());
        let Some(goal) = tuple
            .payload
            .get("goal")
            .cloned()
            .and_then(|v| serde_json::from_value::<GoalState>(v).ok())
        else {
            continue;
        };
        goals.push((session_id, goal));
    }
    Ok(goals)
}

/// Persists `goal` as the current goal for `session_id`.
pub async fn save_session_goal(
    store: &KernelStore,
    session_id: &str,
    goal: &GoalState,
) -> Result<(), KernelError> {
    let payload = json!({
        "session_id": session_id,
        "goal": goal,
    });
    store
        .put_tuple(BlackboardTuple {
            id: goal_tuple_id(session_id),
            space: GOALS_SPACE.to_owned(),
            kind: GOAL_KIND.to_owned(),
            payload,
            owner: session_id.to_owned(),
            expires_ms: i64::MAX as u64,
            created_ms: now_ms(),
        })
        .await
}

fn parse_optional_epoch(input: &Value) -> Result<Option<u64>, ToolError> {
    match input.get("expected_epoch") {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value.as_u64().map(Some).ok_or_else(|| {
            ToolError::InvalidArguments(
                "`expected_epoch` must be a non-negative integer".to_owned(),
            )
        }),
    }
}

fn parse_replace(input: &Value) -> Result<bool, ToolError> {
    match input.get("replace") {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(replace)) => Ok(*replace),
        Some(_) => Err(ToolError::InvalidArguments(
            "`replace` must be a boolean".to_owned(),
        )),
    }
}

/// Formats a compact volatile-context view of the active goal.
pub fn format_goal_summary(goal: &GoalState) -> String {
    format!(
        "id={} status={:?} verification={:?} steps={}/{} condition={}",
        goal.goal_id(),
        goal.status(),
        goal.verification(),
        goal.budget().steps_used(),
        goal.budget().max_steps(),
        goal.completion_condition()
    )
}

/// Agent tool declaring a durable session goal (`goal.set`).
#[derive(Debug, Default, Clone, Copy)]
pub struct GoalSetTool;

#[async_trait]
impl Tool for GoalSetTool {
    fn name(&self) -> &str {
        "goal.set"
    }

    fn description(&self) -> &str {
        "Declare a durable goal for this session: a verifiable completion condition plus a step budget that gates the final reply. Use when the task needs a durable, verifiable finish condition (e.g. 'tests pass', 'PR merged') or spans many steps/restarts; skip for one-off questions or small tasks already covered by plan.update. An active goal must be finished or replaced with replace=true. Set `check` to a shell command the harness runs to verify completion; a goal with a check requires a harness-attested pass. The turn cannot end until the goal is satisfied with passed verification via goal.update."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "condition": {
                    "type": "string",
                    "description": "Verifiable completion condition, e.g. 'cargo test --workspace passes'"
                },
                "max_steps": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": 200,
                    "default": DEFAULT_GOAL_MAX_STEPS,
                    "description": "Step budget before the goal fails"
                },
                "replace": {
                    "type": "boolean",
                    "default": false,
                    "description": "Replace an active goal; required when one already exists"
                },
                "expected_epoch": {
                    "type": "integer",
                    "minimum": 0,
                    "description": "Epoch of the active goal when replacing (stale epoch is rejected)"
                },
                "check": {
                    "type": "string",
                    "description": "Shell command the harness runs to verify completion; satisfaction then requires a harness-attested pass (recommended)"
                }
            },
            "required": ["condition"]
        })
    }

    fn effect_class(&self, _input: &Value) -> ToolEffectClass {
        ToolEffectClass::Mutating
    }

    fn conflict_key(&self, _input: &Value) -> Option<String> {
        Some("goal".to_owned())
    }

    async fn execute(&self, input: Value, ctx: ToolContext) -> Result<ToolOutput, ToolError> {
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        let condition = input
            .get("condition")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                ToolError::InvalidArguments("missing non-empty string field `condition`".to_owned())
            })?;
        let max_steps = input
            .get("max_steps")
            .and_then(Value::as_u64)
            .map(|n| n.clamp(1, 200) as u32)
            .unwrap_or(DEFAULT_GOAL_MAX_STEPS);
        let replace = parse_replace(&input)?;
        let expected_epoch = parse_optional_epoch(&input)?;
        if let Some(existing) = load_session_goal(&ctx.store, &ctx.session_id).await?
            && matches!(existing.status(), GoalStatus::Active)
        {
            if !replace {
                return Err(ToolError::ExecutionFailed(format!(
                    "active goal `{}` already exists; satisfy, fail, or abandon it, or pass replace=true",
                    existing.goal_id()
                )));
            }
            if let Some(expected) = expected_epoch
                && expected != existing.epoch()
            {
                return Err(ToolError::ExecutionFailed(format!(
                    "stale goal epoch: expected {expected}, current {}",
                    existing.epoch()
                )));
            }
        }
        let check = input
            .get("check")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let goal = GoalState::new(
            format!("goal-{}-{}", ctx.session_id, now_ms()),
            condition,
            GoalBudget::new(max_steps),
        )
        .with_check(check);
        save_session_goal(&ctx.store, &ctx.session_id, &goal).await?;
        Ok(ToolOutput::ok(format!(
            "goal {} set: {} (max_steps={})",
            goal.goal_id(),
            goal.completion_condition(),
            goal.budget().max_steps()
        )))
    }
}

/// Agent tool recording verification and transitioning the active goal (`goal.update`).
#[derive(Debug, Default, Clone, Copy)]
pub struct GoalUpdateTool;

#[async_trait]
impl Tool for GoalUpdateTool {
    fn name(&self) -> &str {
        "goal.update"
    }

    fn description(&self) -> &str {
        "Record verification (`passed`/`failed`/`skipped`) and/or transition the session goal (`satisfied`/`failed`/`abandoned`). Use after running the goal's completion check: record verification passed first, then mark satisfied; a goal cannot be satisfied without passed verification. A goal declared with a harness `check` requires a harness-attested pass, so self-reported verification cannot satisfy it. Mark abandoned only when the goal is no longer wanted. Pass `expected_epoch` to reject a stale writer."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "verification": {
                    "type": "string",
                    "enum": ["passed", "failed", "skipped"]
                },
                "status": {
                    "type": "string",
                    "enum": ["satisfied", "failed", "abandoned"]
                },
                "expected_epoch": {
                    "type": "integer",
                    "minimum": 0,
                    "description": "Current goal epoch; stale epochs are rejected"
                }
            }
        })
    }

    fn effect_class(&self, _input: &Value) -> ToolEffectClass {
        ToolEffectClass::Mutating
    }

    fn conflict_key(&self, _input: &Value) -> Option<String> {
        Some("goal".to_owned())
    }

    async fn execute(&self, input: Value, ctx: ToolContext) -> Result<ToolOutput, ToolError> {
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        let expected_epoch = parse_optional_epoch(&input)?;
        let verification = match input.get("verification").and_then(Value::as_str) {
            Some("passed") => Some(GoalVerification::Passed),
            Some("failed") => Some(GoalVerification::Failed),
            Some("skipped") => Some(GoalVerification::Skipped),
            Some(other) => {
                return Err(ToolError::InvalidArguments(format!(
                    "invalid verification `{other}`; expected passed, failed, or skipped"
                )));
            }
            None => None,
        };
        let status = match input.get("status").and_then(Value::as_str) {
            Some("satisfied") => Some(GoalStatus::Satisfied),
            Some("failed") => Some(GoalStatus::Failed),
            Some("abandoned") => Some(GoalStatus::Abandoned),
            Some(other) => {
                return Err(ToolError::InvalidArguments(format!(
                    "invalid status `{other}`; expected satisfied, failed, or abandoned"
                )));
            }
            None => None,
        };
        if verification.is_none() && status.is_none() {
            return Err(ToolError::InvalidArguments(
                "provide `verification` and/or `status`".to_owned(),
            ));
        }

        let Some(mut goal) = load_session_goal(&ctx.store, &ctx.session_id).await? else {
            return Err(ToolError::InvalidArguments(
                "no goal is set for this session; call goal.set first".to_owned(),
            ));
        };
        if let Some(expected) = expected_epoch
            && expected != goal.epoch()
        {
            return Err(ToolError::ExecutionFailed(format!(
                "stale goal epoch: expected {expected}, current {}",
                goal.epoch()
            )));
        }
        if let Some(v) = verification {
            let epoch = goal.epoch();
            goal.record_verification(epoch, v)
                .map_err(|e| ToolError::ExecutionFailed(e.to_string()))?;
        }
        if let Some(s) = status {
            let epoch = goal.epoch();
            let res = match s {
                GoalStatus::Satisfied => goal.mark_satisfied(epoch),
                GoalStatus::Failed => goal.mark_failed(epoch),
                GoalStatus::Abandoned => goal.mark_abandoned(epoch),
                GoalStatus::Active => Ok(()),
            };
            res.map_err(|e| ToolError::ExecutionFailed(e.to_string()))?;
        }
        save_session_goal(&ctx.store, &ctx.session_id, &goal).await?;
        Ok(ToolOutput::ok(format_goal_summary(&goal)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_ctx(store: KernelStore, session_id: &str) -> ToolContext {
        ToolContext {
            session_id: session_id.to_owned(),
            step_seq: 1,
            workspace_root: std::env::temp_dir(),
            cancel: tokio_util::sync::CancellationToken::new(),
            store,
            locks: std::sync::Arc::new(crate::locks::PathLockTable::new()),
            stamps: std::sync::Arc::new(crate::locks::FileStampTracker::new()),
            lease: vikram_kernel::CapabilityLease::new_root(
                now_ms(),
                now_ms() + 60_000,
                None,
                vec![],
                false,
                1,
            ),
            pre_approved: true,
        }
    }

    #[tokio::test]
    async fn goal_tools_set_verify_and_satisfy_through_the_store() {
        let store = KernelStore::open_in_memory().await.unwrap();
        let ctx = test_ctx(store.clone(), "ses-goal");

        let created = GoalSetTool
            .execute(
                json!({"condition": "cargo test passes", "max_steps": 3}),
                ctx.clone(),
            )
            .await
            .expect("goal.set succeeds");
        assert!(created.text.contains("max_steps=3"));

        let stored = load_session_goal(&store, "ses-goal")
            .await
            .unwrap()
            .expect("goal persisted");
        assert_eq!(stored.completion_condition(), "cargo test passes");
        assert_eq!(stored.status(), GoalStatus::Active);

        let skipped = GoalUpdateTool
            .execute(
                json!({"verification": "skipped", "status": "satisfied"}),
                ctx.clone(),
            )
            .await;
        assert!(
            skipped.is_err(),
            "skipped verification must not satisfy the goal"
        );

        GoalUpdateTool
            .execute(
                json!({"verification": "passed", "status": "satisfied"}),
                ctx.clone(),
            )
            .await
            .expect("passed verification satisfies the goal");
        let stored = load_session_goal(&store, "ses-goal")
            .await
            .unwrap()
            .expect("goal persisted");
        assert_eq!(stored.status(), GoalStatus::Satisfied);
        assert_eq!(stored.verification(), Some(GoalVerification::Passed));
    }

    #[tokio::test]
    async fn goal_update_without_a_goal_is_an_invalid_argument() {
        let store = KernelStore::open_in_memory().await.unwrap();
        let ctx = test_ctx(store, "ses-none");
        let err = GoalUpdateTool
            .execute(json!({"status": "abandoned"}), ctx)
            .await
            .expect_err("no goal exists");
        assert!(matches!(err, ToolError::InvalidArguments(_)));
    }

    #[test]
    fn budget_exhaustion_stops_progress() {
        let mut goal = GoalState::new("goal-1", "tests pass", GoalBudget::new(1));

        assert_eq!(goal.goal_id(), "goal-1");
        assert_eq!(goal.completion_condition(), "tests pass");
        assert_eq!(goal.budget().max_steps(), 1);
        goal.consume_step(goal.epoch())
            .expect("first step is within budget");
        let error = goal
            .consume_step(goal.epoch())
            .expect_err("the second step must exhaust the goal budget");

        assert!(matches!(error, GoalError::BudgetExhausted { .. }));
        assert_eq!(goal.budget().steps_used(), 1);
        assert_eq!(goal.status(), GoalStatus::Active);
    }

    #[test]
    fn stale_epoch_is_rejected() {
        let mut goal = GoalState::new("goal-1", "tests pass", GoalBudget::new(2));
        let stale_epoch = goal.epoch();

        goal.advance_epoch(stale_epoch)
            .expect("the current writer may advance the epoch");
        let error = goal
            .record_verification(stale_epoch, GoalVerification::Passed)
            .expect_err("the stale writer must be rejected");

        assert!(matches!(
            error,
            GoalError::StaleEpoch {
                expected,
                current
            } if expected == stale_epoch && current == goal.epoch()
        ));
        assert_eq!(goal.verification(), None);
    }

    #[test]
    fn skipped_verification_cannot_satisfy_goal() {
        let mut goal = GoalState::new("goal-1", "tests pass", GoalBudget::new(2));
        goal.record_verification(goal.epoch(), GoalVerification::Skipped)
            .expect("verification outcome is recorded");

        let error = goal
            .mark_satisfied(goal.epoch())
            .expect_err("skipped verification must veto completion");

        assert!(matches!(
            error,
            GoalError::VerificationNotPassed(GoalVerification::Skipped)
        ));
        assert_eq!(goal.status(), GoalStatus::Active);
    }

    #[test]
    fn failed_verification_cannot_satisfy_goal() {
        let mut goal = GoalState::new("goal-1", "tests pass", GoalBudget::new(2));
        goal.record_verification(goal.epoch(), GoalVerification::Failed)
            .expect("verification outcome is recorded");

        let error = goal
            .mark_satisfied(goal.epoch())
            .expect_err("failed verification must veto completion");

        assert!(matches!(
            error,
            GoalError::VerificationNotPassed(GoalVerification::Failed)
        ));
        assert_eq!(goal.status(), GoalStatus::Active);
    }

    #[test]
    fn passed_verification_satisfies_goal_exactly_once() {
        let mut goal = GoalState::new("goal-1", "tests pass", GoalBudget::new(2));
        goal.record_verification(goal.epoch(), GoalVerification::Passed)
            .expect("verification outcome is recorded");
        let satisfied_epoch = goal.epoch();

        goal.mark_satisfied(satisfied_epoch)
            .expect("passed verification satisfies the goal");
        assert_eq!(goal.status(), GoalStatus::Satisfied);
        assert!(goal.epoch() > satisfied_epoch);

        let error = goal
            .mark_satisfied(goal.epoch())
            .expect_err("a goal can only be satisfied once");

        assert!(matches!(error, GoalError::AlreadySatisfied));
    }

    #[test]
    fn final_reply_gate_honors_goal_state() {
        let mut goal = GoalState::new("goal-1", "tests pass", GoalBudget::new(2));

        let active_decision = GoalCompletionGate::evaluate_final_reply(&goal, goal.epoch())
            .expect("the current epoch is accepted");
        assert!(matches!(
            active_decision,
            GoalFinalReplyDecision::Veto { .. }
        ));

        goal.record_verification(goal.epoch(), GoalVerification::Passed)
            .expect("verification outcome is recorded");
        goal.mark_satisfied(goal.epoch())
            .expect("passed verification satisfies the goal");

        let satisfied_decision = GoalCompletionGate::evaluate_final_reply(&goal, goal.epoch())
            .expect("the current epoch is accepted");
        assert_eq!(satisfied_decision, GoalFinalReplyDecision::Allow);
    }

    #[test]
    fn failed_and_abandoned_statuses_are_terminal() {
        let mut failed = GoalState::new("goal-1", "tests pass", GoalBudget::new(2));
        failed
            .mark_failed(failed.epoch())
            .expect("an active goal may fail");
        assert_eq!(failed.status(), GoalStatus::Failed);
        let error = failed
            .mark_satisfied(failed.epoch())
            .expect_err("a failed goal cannot become satisfied");
        assert!(matches!(error, GoalError::NotActive(GoalStatus::Failed)));

        let decision = GoalCompletionGate::evaluate_final_reply(&failed, failed.epoch())
            .expect("the current epoch is accepted");
        assert_eq!(decision, GoalFinalReplyDecision::Allow);

        let mut abandoned = GoalState::new("goal-2", "tests pass", GoalBudget::new(2));
        abandoned
            .mark_abandoned(abandoned.epoch())
            .expect("an active goal may be abandoned");
        assert_eq!(abandoned.status(), GoalStatus::Abandoned);
        let decision = GoalCompletionGate::evaluate_final_reply(&abandoned, abandoned.epoch())
            .expect("the current epoch is accepted");
        assert_eq!(decision, GoalFinalReplyDecision::Allow);
    }

    #[test]
    fn goal_tools_are_mutating() {
        assert_eq!(
            GoalSetTool.effect_class(&json!({})),
            ToolEffectClass::Mutating
        );
        assert_eq!(
            GoalUpdateTool.effect_class(&json!({})),
            ToolEffectClass::Mutating
        );
    }

    #[tokio::test]
    async fn goal_set_requires_replace_for_an_active_goal_and_checks_epoch() {
        let store = KernelStore::open_in_memory().await.unwrap();
        let ctx = test_ctx(store.clone(), "ses-replace");

        GoalSetTool
            .execute(json!({"condition": "first goal"}), ctx.clone())
            .await
            .expect("first goal is created");
        let err = GoalSetTool
            .execute(json!({"condition": "second goal"}), ctx.clone())
            .await
            .expect_err("an active goal cannot be silently overwritten");
        assert!(matches!(err, ToolError::ExecutionFailed(_)));

        let err = GoalSetTool
            .execute(
                json!({"condition": "second goal", "replace": true, "expected_epoch": 9}),
                ctx.clone(),
            )
            .await
            .expect_err("a stale replace epoch is rejected");
        assert!(matches!(err, ToolError::ExecutionFailed(_)));

        GoalSetTool
            .execute(
                json!({"condition": "second goal", "replace": true, "expected_epoch": 0}),
                ctx.clone(),
            )
            .await
            .expect("a matching replace epoch is accepted");
        let stored = load_session_goal(&store, "ses-replace")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stored.completion_condition(), "second goal");

        GoalUpdateTool
            .execute(json!({"status": "abandoned"}), ctx.clone())
            .await
            .expect("active goal is abandoned");
        GoalSetTool
            .execute(json!({"condition": "third goal"}), ctx.clone())
            .await
            .expect("terminal goal can be replaced without replace=true");
        GoalSetTool
            .execute(
                json!({"condition": "fourth goal", "replace": true}),
                ctx.clone(),
            )
            .await
            .expect("replace=true without expected_epoch is accepted");

        let err = GoalSetTool
            .execute(
                json!({"condition": "bad epoch", "replace": true, "expected_epoch": "0"}),
                ctx,
            )
            .await
            .expect_err("non-integer expected_epoch is rejected");
        assert!(matches!(err, ToolError::InvalidArguments(_)));
    }

    #[tokio::test]
    async fn goal_update_rejects_a_stale_expected_epoch() {
        let store = KernelStore::open_in_memory().await.unwrap();
        let ctx = test_ctx(store.clone(), "ses-stale");

        GoalSetTool
            .execute(json!({"condition": "tests pass"}), ctx.clone())
            .await
            .unwrap();
        GoalUpdateTool
            .execute(
                json!({"verification": "passed", "expected_epoch": 0}),
                ctx.clone(),
            )
            .await
            .expect("current epoch is accepted and advances");
        let err = GoalUpdateTool
            .execute(
                json!({"status": "satisfied", "expected_epoch": 0}),
                ctx.clone(),
            )
            .await
            .expect_err("stale epoch is rejected");
        assert!(matches!(err, ToolError::ExecutionFailed(_)));
        GoalUpdateTool
            .execute(json!({"status": "satisfied", "expected_epoch": 1}), ctx)
            .await
            .expect("next epoch is accepted");
        let stored = load_session_goal(&store, "ses-stale")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stored.status(), GoalStatus::Satisfied);
    }

    #[test]
    fn accepted_mutations_advance_epoch_monotonically() {
        let mut goal = GoalState::new("goal-1", "tests pass", GoalBudget::new(2));
        let initial_epoch = goal.epoch();

        goal.consume_step(initial_epoch).expect("step is recorded");
        let step_epoch = goal.epoch();
        goal.record_verification(step_epoch, GoalVerification::Passed)
            .expect("verification is recorded");
        let verification_epoch = goal.epoch();
        goal.mark_satisfied(verification_epoch)
            .expect("goal is satisfied");

        assert!(initial_epoch < step_epoch);
        assert!(step_epoch < verification_epoch);
        assert!(verification_epoch < goal.epoch());
    }

    #[tokio::test]
    async fn goal_with_check_requires_harness_attestation() {
        let store = KernelStore::open_in_memory().await.unwrap();
        let ctx = test_ctx(store.clone(), "ses-check");
        GoalSetTool
            .execute(
                json!({"condition": "tests pass", "check": "cargo test"}),
                ctx.clone(),
            )
            .await
            .unwrap();
        let self_reported = GoalUpdateTool
            .execute(
                json!({"verification": "passed", "status": "satisfied"}),
                ctx.clone(),
            )
            .await
            .expect_err("self-reported verification cannot satisfy a checked goal");
        assert!(matches!(self_reported, ToolError::ExecutionFailed(_)));

        let mut goal = load_session_goal(&store, "ses-check")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(goal.check(), Some("cargo test"));
        assert_eq!(goal.status(), GoalStatus::Active);
        let epoch = goal.epoch();
        goal.record_harness_verification(
            epoch,
            GoalVerification::Passed,
            GoalVerificationProvenance {
                checker: "test-checker".into(),
                check: "cargo test".into(),
                passed: true,
                summary: "passed".into(),
                checked_at_ms: now_ms(),
            },
        )
        .expect("harness verification is recorded");
        save_session_goal(&store, "ses-check", &goal).await.unwrap();
        GoalUpdateTool
            .execute(json!({"status": "satisfied"}), ctx)
            .await
            .expect("harness-attested verification satisfies the goal");
        let stored = load_session_goal(&store, "ses-check")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stored.status(), GoalStatus::Satisfied);
        assert!(stored.verification_provenance().is_some());
    }

    #[test]
    fn checked_goal_gate_rejects_unattested_satisfied_state() {
        let mut goal = GoalState::new("goal-1", "tests pass", GoalBudget::new(2))
            .with_check(Some("cargo test".into()));
        let mut raw = serde_json::to_value(&goal).unwrap();
        raw["status"] = json!("Satisfied");
        raw["verification"] = json!("Passed");
        let unattested: GoalState = serde_json::from_value(raw).unwrap();
        let decision =
            GoalCompletionGate::evaluate_final_reply(&unattested, unattested.epoch()).unwrap();
        assert!(matches!(decision, GoalFinalReplyDecision::Veto { .. }));

        goal.record_verification(goal.epoch(), GoalVerification::Passed)
            .unwrap();
        let error = goal
            .mark_satisfied(goal.epoch())
            .expect_err("checked goal needs harness provenance");
        assert!(matches!(error, GoalError::VerificationNotAttested));
    }
}
