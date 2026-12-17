# V2 Atomic Effect Journal

## Scope

This increment implements redesign item 1 from `docs/v2/05_MINIMAX_CODE_COMPARISON.md`: a mutating tool intent is durable before the tool can apply an external effect, and the result is settled with the idempotency marker in one database update.

The change is limited to:

- `crates/vikram-contracts/src/journal.rs`
- `crates/vikram-kernel/src/lib.rs`
- `crates/vikram-kernel/src/store.rs`
- `crates/vikram-loop/src/streaming_executor.rs`
- `docs/v2/18_ATOMIC_EFFECT_JOURNAL.md`

No dependency was added. The existing `effect_log` table remains the durable source of truth.

## Ordering before and after

Before this increment, a mutating tool could apply its external effect before Vikram wrote its idempotency record. A crash in that interval could leave no marker, so a resumed call could apply the effect again.

After this increment, every mutating call follows this order:

1. Derive the deterministic idempotency key from the tool name and canonical arguments.
2. Insert a `pending` intent into `effect_log`.
3. Execute the mutating tool only when this caller was the inserter that received `Started`.
4. Serialize the successful tool result and atomically transition the same row from `pending` to `settled`, storing the result in the same SQL update.
5. Mark the row `unknown` when the outcome cannot be established.

The durable ordering is therefore:

```text
begin_effect(pending) -> tool.execute -> settle_effect(settled + result)
```

If the process stops after `begin_effect` but before settlement, the row remains `pending`. If execution reports an error, cancellation, denial after intent registration, serialization failure, or settlement failure, the row becomes `unknown`. The executor fails closed if it cannot register the intent.

## State machine

The lifecycle states are explicit contract values:

- `pending`: the intent is durable, but no settled result exists.
- `settled`: the effect result is durable and may be replayed.
- `unknown`: the effect may have happened, but its outcome could not be established.

The transitions are:

```text
absent --begin_effect--> pending
pending --successful result + settle_effect--> settled
pending --mark_effect_unknown--> unknown
pending --process crash--> pending
unknown --settle_effect--> unknown
settled --settle_effect--> settled (first result is preserved)
settled --begin_effect--> Existing(settled), replay result without execution
pending --begin_effect--> Existing(pending), refuse execution
unknown --begin_effect--> Existing(unknown), refuse execution
```

`settle_effect` only updates a row whose state is `pending`. It never promotes `unknown` to `settled`. A repeated settlement returns the already-settled row without overwriting its first result.

Callers can inspect the typed state through `ToolExecutionOutcome.effect_state`. The executor also includes an explicit `effect state: pending|settled|unknown` marker in blocked or uncertain output text.

## Idempotency key derivation

The key remains compatible with the existing effect-log behavior:

```text
key = SHA-256(tool_name + ":" + canonical_json(arguments))
database scope = (session_id, step_seq, key)
```

Canonical JSON makes equivalent argument objects with different key order produce the same key. The database primary key prevents more than one lifecycle row for the same scoped key.

## Resume behavior

On resume, the executor calls `begin_effect` before any tool invocation and receives the existing lifecycle entry:

- `Existing(settled)`: replay the stored result and do not execute the tool.
- `Existing(pending)`: refuse execution and expose `pending`.
- `Existing(unknown)`: refuse execution and expose `unknown`.

No pending or unknown effect is automatically replayed. This is deliberate: after a crash, the runtime cannot prove whether the external effect happened. A future reconciliation path must explicitly establish the external state before changing the lifecycle record.

The intent is registered before the first possible mutating tool invocation. Consequently, a permission denial or cancellation after intent registration is conservatively recorded as `unknown` and is not retried automatically.

## Duplicate-effect proof

For one scoped idempotency key:

1. `effect_log` has the primary key `(session_id, step_seq, op_hash)`, so at most one lifecycle row exists.
2. `begin_effect` uses `INSERT OR IGNORE`. The inserting caller receives `Started`; every other caller receives `Existing`.
3. The executor invokes the mutating tool only after receiving `Started`.
4. Concurrent or resumed duplicates therefore receive `Existing` and do not execute the tool.
5. `settle_effect` changes `pending` to `settled` and writes the result in one SQL update.
6. A second settlement cannot overwrite the first result because the update only accepts a `pending` row.

The executor test `one_idempotency_key_cannot_produce_two_effects` submits two equivalent mutating calls and proves that the tool executes once while the other result is replayed from the effect log.

## MiniMax reference

MiniMax's turn runner distinguishes resumable pending calls from interrupted calls and does not blindly replay interrupted effects (`packages/agent-core/src/pi-turn-runner/agent.ts:340-459`). Its durable harness guidance likewise separates a pending call from an interrupted call and requires an explicit recovery decision (`third_party/pi-mono/packages/agent/docs/durable-harness.md:134-152`).

Vikram adopts the same safety distinction in a smaller local form: `pending` and `unknown` block replay, while only `settled` has a durable result that can be returned without re-execution.

## RED evidence

The untouched baseline was green before test changes:

- `vikram-contracts`: 56 passed.
- `vikram-kernel`: 36 passed.
- `vikram-loop` unit tests: 56 passed.
- `vikram-loop` integration tests: 26 passed.
- Total: 174 passed, 0 failed.

The first crash-resume test was added before the implementation and failed with:

```text
assertion `left == right` failed: a crash after the external effect must not replay it on resume
  left: 2
 right: 1
```

The kernel lifecycle tests then failed to compile because `begin_effect`, `lookup_effect_entry`, `settle_effect`, `mark_effect_unknown`, `EffectState`, and `EffectRegistration` did not exist.

The expanded executor RED run reported:

```text
running 5 tests
... mutating_intent_is_durable_before_the_effect_runs ... FAILED
... uncertain_failure_is_unknown_and_is_not_retried ... FAILED
... crash_after_external_effect_is_not_replayed_on_resume ... FAILED
test result: FAILED. 2 passed; 3 failed
```

The observed failures were a missing effect intent, a missing `effect state: unknown` result, and no persisted effect row after the simulated panic.

## GREEN evidence

All commands used `CARGO_TARGET_DIR=/home/himanshu/Work/vikram-v2-journal-target`.

1. `cargo fmt --manifest-path /home/himanshu/Work/vikram-v2-journal/Cargo.toml -p vikram-contracts -p vikram-kernel -p vikram-loop`
   - Exit 0.
2. `cargo clippy --manifest-path /home/himanshu/Work/vikram-v2-journal/Cargo.toml -p vikram-contracts -p vikram-kernel -p vikram-loop --all-targets -- -D warnings`
   - Exit 0; no warnings.
3. `cargo test --manifest-path /home/himanshu/Work/vikram-v2-journal/Cargo.toml -p vikram-contracts -p vikram-kernel -p vikram-loop`
   - `vikram-contracts`: 57 passed, 0 failed.
   - `vikram-kernel`: 39 passed, 0 failed.
   - `vikram-loop` unit tests: 61 passed, 0 failed.
   - `vikram-loop` integration tests: 26 passed, 0 failed.
   - Total: 183 passed, 0 failed.
   - Doc tests: 0 passed, 0 failed.

The focused executor command also passed all five effect-journal tests:

```text
cargo test --manifest-path /home/himanshu/Work/vikram-v2-journal/Cargo.toml -p vikram-loop effect_journal_tests --no-fail-fast -- --nocapture
```

## Deliberately not changed

- Pure-read and idempotent-dry-run tools do not use the mutating effect lifecycle.
- No permission, policy, coordinator, TUI, OS, or tool implementation was changed.
- No automatic reconciliation or blind retry was added for `pending` or `unknown`.
- No cross-step idempotency was introduced; the existing session-and-step scope was retained.
- No dependency or telemetry schema was added.

## Limitations

- A crash after the external effect but before settlement remains `pending`. It blocks replay but requires an explicit future resolver to determine the external state.
- An `unknown` row records uncertainty, not a verified external outcome. This increment does not attempt to query or compensate the external system.
- Denials and cancellations after intent registration are conservative `unknown` states and are not retried automatically.
- The key scope includes `step_seq`. The same logical operation represented by a different step is not deduplicated by this increment.
- Stored intent and result payloads use the kernel's existing redaction. A replayed result therefore contains the redacted durable representation rather than an unredacted in-memory value.

## Secret handling

This increment adds no credentials, tokens, private keys, environment values, or secret-bearing fixtures. Intent and result payloads are passed through the existing kernel redaction before persistence, and this document contains no secrets.
