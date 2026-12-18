# Task-intent layer and completion critic

> **Status:** Implemented and wired in the v2 loop and `vikram-os`
> (commits `5efd4c2`, `e9f67e0` on `v2/agent-loop-redesign`).
> **Scope:** `crates/vikram-loop/src/intent.rs`, `policy.rs`, `context.rs`, `turn.rs`,
> `crates/vikram-hive/src/verifier.rs`, `crates/vikram-os/src/app.rs`.

---

## 1. Task-intent classifier

`vikram_loop::classify_task(prompt: &str) -> TaskClass` runs deterministic heuristics over
the last user message at turn start — no extra model call.

| Class | Rule (first match wins) | `guidance()` |
|---|---|---|
| `Question` | No edit verb (`fix`, `add`, `implement`, `create`, `write`, `update`, `change`, `remove`, `delete`, `rename`, `refactor`, `migrate`, `redesign`, `debug`, `build`, `make`, `wire`, `patch`, `edit`, `move`, `replace`) **and** ends with `?` or starts with a question/explain marker (`how does`, `what is`, `explain`, `describe`, `summarize`, `list`, `show me`, `tell me`, `does`, `is there`, ...). | "answer directly; do not edit files or run mutating commands unless asked." |
| `Durable` | Contains a persistence marker: `every day/time`, `each time`, `whenever`, `from now on`, `always run/use`, `permanently`, `schedule`, `cron`, `monitor`, `keep running`, `keep an eye`, `ongoing`, `long-running`, `remember to`, `going forward`. | "call goal.set with a verifiable completion condition and keep it updated." |
| `Complex` | Contains a complexity marker (`refactor`, `redesign`, `architecture`, `migrate`, `implement`, `end-to-end`, `across all`, `all files`, `all crates`, `workspace`, `root cause`, `feature`, `add tests`, `and then`, `multi-file`, `entire`, `whole`, `overhaul`, `wire up`, `investigate`, `debug`) **or** prompt > 240 chars **or** ≥ 3 sentences. | "call plan.update before editing; track steps; verify before concluding." |
| `Trivial` | Starts with an action verb, single clause (no ` and `/` then `), one sentence, ≤ 80 chars. | "make the smallest change needed; verify only what you touched." |
| `Standard` | Everything else, including empty prompts. | "inspect before editing; verify the change before concluding." |

`TaskClass` serializes as `snake_case`.

### Volatile framing

The turn stores the class on `TurnPolicyState.task_class`. `to_volatile_context` renders it
as `task_class: Some("<class> — <guidance>")`, and `ContextAssembler::assemble` appends a
user-role volatile note:

```
[Task Class] complex — call plan.update before editing; track steps; verify before concluding.
```

It sits in the volatile suffix with `[recently_edited_files]`, `[Active Plan]`,
`[Active Goal]`, veto nudges and guidance — never in the immutable `L0` prefix — so prompt
cache stability is unaffected.

### Structured intent and plan gate (Wave B)

`IntentAssessment { task_class, suggested_capabilities, plan_requirement, goal_expected }` is
produced by `classify_intent(prompt)` (a thin wrapper over `classify_task().assessment()`).
The turn stores it on `TurnPolicyState.intent` via `apply_intent` (keeping `task_class` in
sync) and renders one extra volatile line when it carries anything:

```
[Intent] plan_required; suggested_capabilities: plan.update, ask.user, ticket.create, subagent.spawn, memory.assert
```

Question/Trivial/Standard get no `[Intent]` line. Capabilities are advisory only and never
alter permissions/approvals. `plan_requirement` is true for `Complex`; `StopChain` adds
`StopGate::PlanRequired` when the flag is set and no plan checklist exists yet. The gate is
also enforced in the veto-cap branch (like `GoalIncomplete`), leaving workers with
`max_vetoes == 0` ungated as before.

---

## 2. Completion critic seam

`vikram-loop/src/policy.rs`:

```rust
pub trait CompletionCritic: Send + Sync {
    async fn review(&self, request: CriticRequest<'_>) -> Result<CriticVerdict, LoopError>;
}

pub enum CriticVerdict {
    Approve { notes: String },
    Reject { reasons: Vec<String> },
}
```

`TurnPolicyConfig.critic: Option<Arc<dyn CompletionCritic>>` (default `None`).
`CriticRequest` carries the session id, workspace root, assistant text, `edited_paths`
(`TurnPolicyState::recently_edited_files`), lease, store, bus, belief, provider and cancel
token.

### Where it runs (`turn.rs` `evaluate_step_transition`, `StopDecision::Allow`)

After the stop chain allows completion and `on_stop` hooks ran (while
`veto_count < max_vetoes`), the critic is consulted when:

```rust
let critic_applies = state.policy.task_class.runs_completion_critic()
    || !state.policy.recently_edited_files.is_empty();
```

`runs_completion_critic()` is `false` only for `TaskClass::Question`. So pure question turns
skip the critic (even when one is configured) unless they actually edited files; all other
classes consult it.

A `Reject` records a veto reason, publishes `EventMsg::StopVetoed { gate: "critic_rejected",
reason }`, and re-enters the loop with the reason as nudge. `Approve` lets the turn complete.

### Hive adapter

`crates/vikram-hive/src/verifier.rs` defines `LoopCritic::new(sandbox_profile)`:

* Collects the turn diff with the hive sandbox-gated `run_git` (`git diff HEAD`).
* If the diff is empty (no edits), approves without a model call.
* Otherwise delegates to `AdversarialVerifier` (fresh-context reviewer) and maps its verdict
  to `Approve`/`Reject`.

### `vikram-os` wiring

`VikramOsApp::attach_opt_in_critic` (called for both the initial coordinator and
`coordinator_with`) installs `LoopCritic` only when the environment variable
`VIKRAM_CRITIC` is `1`, `true`, `on`, or `yes`. Default runs pay no critic cost.

---

## 3. Tests

* `vikram-loop` unit (`intent::tests`): pure questions; question containing an edit verb
  becomes `Complex` because of `add tests`; trivial/standard/complex (markers, long prompt,
  sentence count); durable markers; empty prompt; only `Question` skips the critic.
* `vikram-loop` integration (`tests/loop_integration.rs`):
  * `completion_critic_veto_reasks_agent_and_allows_after_approval`
  * `question_turn_skips_completion_critic_and_renders_task_class`
  * `complex_turn_renders_plan_guidance_and_runs_critic`

## 4. Limits

* Classification is heuristic, English-centric, and intentionally cheap; it never changes
  permissions. `suggested_capabilities` is advisory only.
* `VIKRAM_CRITIC` is still an all-or-nothing env switch at the app level; per-class gating
  happens inside the loop as described above.
* `LoopCritic` scopes its diff to the turn's edited paths (including untracked/ignored
  files); a git probe failure approves with an explanatory note instead of aborting the turn.
