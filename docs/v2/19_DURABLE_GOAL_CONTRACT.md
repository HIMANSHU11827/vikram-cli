# Durable Goal Contract (A15)

## Scope

This increment adds a durable, serializable goal contract to `vikram-loop`. It is a
self-contained state machine with no dependency on the session store or the turn runner.
The loop's existing hard `max_steps` wall and permission-based permission floor remain
authoritative and unchanged.

## Contract shape

`GoalState` is the durable record:

| Field | Meaning |
|---|---|
| `goal_id: String` | Stable goal identity. |
| `completion_condition: String` | The declared condition that must be met. |
| `status: GoalStatus` | `Active`, `Satisfied`, `Failed`, or `Abandoned`. |
| `budget: GoalBudget` | The goal-carried step budget and its usage. |
| `epoch: u64` | Monotonically increasing mutation epoch. |
| `verification: Option<GoalVerification>` | Latest declared verification outcome: `Passed`, `Failed`, or `Skipped`. |

The record derives `Serialize` and `Deserialize`. Its fields are read-only outside the
module; callers use accessors and guarded mutation methods.

### Budget invariant

`GoalBudget` carries `max_steps` and `steps_used`. `GoalState::consume_step` accepts
one step only while `steps_used < max_steps`. Once the limit is reached, the next step
returns `GoalError::BudgetExhausted` and does not change the goal. This budget is
additive: it cannot raise or bypass the turn's separate hard `max_steps` limit.

### Epoch invariant

Every mutating method requires the caller's expected epoch and rejects a mismatch with
`GoalError::StaleEpoch`. Every accepted mutation increments the epoch.
`advance_epoch` lets a current resumed writer invalidate all older turn, run, and event
writers. A stale writer therefore cannot consume budget, record verification, or change
the lifecycle status.

### Completion invariant

A goal may become `Satisfied` only after `GoalVerification::Passed` has been recorded.
A `Skipped` or `Failed` verification returns `GoalError::VerificationNotPassed` and
leaves the goal active. A missing verification returns `GoalError::VerificationMissing`.
Satisfaction is one-way and can succeed only once; a second attempt returns
`GoalError::AlreadySatisfied`.

`GoalCompletionGate::evaluate_final_reply` is the final-reply/completion-gate path. It
allows a final reply when the current goal is `Satisfied` with a recorded passing
verification, or when it is terminal non-satisfied (`Failed` / `Abandoned`). `Active`,
stale, or `Satisfied`-without-passed states are vetoed. (Wave A aligned the function and
`StopChain` to this rule; the veto cap never overrides an active goal.)

## MiniMax evidence

Reference: MiniMax Code commit `787f87a`.

- `packages/agent-modules/goal/src/types.ts:272-300` defines terminal goal statuses and
  the canonical `ThreadGoalState` record.
- `packages/agent-modules/goal/src/types.ts:310` carries the durable goal status;
  `packages/agent-modules/goal/src/types.ts:346` carries the goal-owned token budget;
  `packages/agent-modules/goal/src/types.ts:371` carries the latest verification.
- `packages/agent-modules/goal/src/store-port.ts:53-71` requires guarded budget writes
  to compare the exact decision epoch. The guarded settlement and breaker inputs carry
  `expectedEpoch` at `packages/agent-modules/goal/src/store-port.ts:105`,
  `packages/agent-modules/goal/src/store-port.ts:143`, and
  `packages/agent-modules/goal/src/store-port.ts:187`.
- `packages/agent-modules/goal/src/store-port.ts:363-373` rejects a write when the goal
  decision epoch changed.
- `packages/agent-modules/goal/src/final-reply.ts:101-160` recognizes only an accepted
  goal completion result and applies the final-reply tool-call and response gate.
- `packages/agent-modules/goal/src/verification/verification-policy.ts:18-26` separates
  verification routing from the goal's durable state.

Vikram's existing safety behavior remains intact:

- `crates/vikram-loop/src/turn.rs:184-188` retains the hard `max_steps` wall.
- `crates/vikram-loop/src/policy.rs:570-598` retains the skip-is-a-veto and failed-check
  stop-chain behavior.
- `crates/vikram-loop/src/permissions.rs` was not changed, so the permission-based floor is
  unaffected.

## Files changed

- `crates/vikram-loop/src/goal.rs` — new durable goal state, budget, epoch guards,
  completion gate, final-reply gate, and unit tests.
- `crates/vikram-loop/src/lib.rs` — module registration only.
- `docs/v2/19_DURABLE_GOAL_CONTRACT.md` — this design and verification record.

No dependency was added.

## RED evidence

All commands used `CARGO_TARGET_DIR=/home/himanshu/Work/vikram-v2-goal-target`.

1. With the invariant tests present and no contract implementation, the first
   `cargo test -p vikram-loop` run exited 101 with 35 `E0433` errors for the missing
   `GoalState`, `GoalBudget`, `GoalStatus`, `GoalVerification`, `GoalError`, and
   completion-gate API.
2. With API-only stubs, the behavioral RED run executed 63 tests: 56 existing tests passed
   and all 7 goal invariant tests failed with `not yet implemented`.
3. The added terminal-status test was independently confirmed RED: 1 selected test failed,
   0 passed, and 63 were filtered out.

## GREEN results

The required final commands all exited 0:

- `cargo fmt --manifest-path /home/himanshu/Work/vikram-v2-goal/Cargo.toml -p vikram-loop`
  — success.
- `cargo clippy --manifest-path /home/himanshu/Work/vikram-v2-goal/Cargo.toml -p vikram-loop --all-targets -- -D warnings`
  — success, including all targets.
- `cargo test --manifest-path /home/himanshu/Work/vikram-v2-goal/Cargo.toml -p vikram-loop`
  — 64 unit tests passed, 26 integration tests passed, 0 doc tests, 0 failures (90 total).
  The new `goal::tests` group contains 8 passing tests.

Cargo also printed the workspace's pre-existing warning that a profile under
`vendor/wavo/Cargo.toml` is ignored because it is not a root package. It did not affect
the format, clippy, or test result.

## As-built wiring (landed after this increment, `4ce4993` + `7306775`)

All four items above are now implemented:

1. **Persistence:** goals live in the kernel blackboard space `goals` (kind `goal`, id
   `goal-{session_id}`), loaded/saved by `load_session_goal` / `save_session_goal` and
   listed by `list_session_goals` in `vikram-loop/src/goal.rs`.
2. **Tools + loop:** `goal.set` and `goal.update` are registered in
   `ToolRegistry::with_builtins` as `Mutating` (effect-ledger and approval-posture gated;
   `goal.set` requires `replace=true` + matching `expected_epoch` to overwrite an active
   goal; `goal.update` accepts a matching `expected_epoch` and rejects stale ones). At turn
   start `turn.rs` syncs the persisted goal into `TurnPolicyState.active_goal` and consumes
   one goal step per admitted step; `ctx.config.max_steps` remains an independent hard wall.
3. **Stop gate:** `StopGate::GoalIncomplete` vetoes completion while an active goal is not
   `Satisfied` with `GoalVerification::Passed`; `Failed`/`Abandoned` release the turn.
   The gate fails closed on `GoalError`, and exhausting `max_vetoes` never releases an
   active/unsatisfied goal. Verification results sync into `GoalVerification` without
   weakening skip-is-a-veto.
4. **Volatile + surfacing:** `VolatileContext.active_goal` renders `[Active Goal]` via
   `format_goal_summary`; the TUI `/inspect` panel has a `Goals` surface
   (`docs/v2/29_TUI_RUNTIME_INSPECTOR.md`); gateway ACP `vikram/session/goal/status`
   reports the persisted goal when `AcpHandler::with_goal_store` is wired (`vikram-os acp`).
5. **Harness-attested checks (Wave B):** `goal.set` accepts an optional `check` shell
   command; `GoalState` persists `check` and `verification_provenance`
   (`GoalVerificationProvenance { checker, check, passed, summary, checked_at_ms }`).
   `GoalCheckRunner` lives in `vikram-loop::policy`; `CommandGoalCheckRunner` in
   `vikram-os/src/verify.rs` runs the check through the workspace sandbox and is attached
   to both coordinator paths (`attach_goal_check_runner`). Before the final-reply gate,
   `turn.rs::run_goal_check_if_needed` runs the check when needed and records
   `record_harness_verification`; failed checks are not re-run until the turn's edited
   paths change. `mark_satisfied` and `GoalCompletionGate` require provenance when
   `check` is set, so self-reported `goal.update {verification: passed}` cannot satisfy
   a checked goal (legacy goals without `check` keep the old self-report path).

Integration tests: `goal_contract_gates_final_reply_until_verified_satisfied` and
`goal_with_check_requires_harness_attestation_before_satisfied` in
`crates/vikram-loop/tests/loop_integration.rs`.

## Limitations

- The contract uses a step budget only; token budgeting can be added as another budget
  dimension later.
- `goal.set`/`goal.update` are model-invoked tools; the runtime does not auto-create a
  goal for durable-looking prompts yet (the intent layer only frames them — see doc 33).
- One goal per session tuple id (`goal-{session_id}`); replacing a goal overwrites the
  previous tuple.
- Goals created without `check` still rely on self-reported `GoalVerification::Passed`;
  new goals should pass `check` so completion is harness-attested.
