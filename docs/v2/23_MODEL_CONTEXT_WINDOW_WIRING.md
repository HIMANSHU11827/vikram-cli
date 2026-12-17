# Model Context Window Wiring

## Scope

This increment wires an optional model context window into the live
`vikram-loop` coordinator path. It does not add a configuration file, provider
lookup, CLI setting, or model-specific default.

The existing model-aware budget resolver remains the single threshold resolver.
This change only supplies its context-window input on the production turn path.

## Configuration contract

`TurnPolicyConfig` now carries:

```text
model_context_window: Option<u64>
```

The default is `None`. Existing callers therefore retain the current behavior:
the coordinator creates `ContextAssembler::new(...)`, the assembler reports an
unknown window, and `resolve_context_budget` returns the static compaction
threshold exactly.

When the field is `Some(window)`, the live session actor constructs its
assembler with `ContextAssembler::with_model_context_window(window)`. The turn
path then resolves its existing threshold through:

```text
resolve_context_budget(
  ctx.assembler.model_context_window(),
  threshold,
  ctx.config.max_output_tokens,
)
```

No budget formula, Tier 1/Tier 2 ratio, LCM behavior, or provider request shape
changes in this increment.

## MiniMax evidence

Reference files read from `/home/himanshu/Work/minimax-code`:

- `packages/agent-modules/context-manager/src/provider-budget.ts:6-65` derives a
  provider input limit and automatic compaction trigger from an explicit context
  window, configured output, output floor, reserve, and safety margin.
- `packages/agent-modules/context-manager/src/settings.ts:14-36` defines the
  reserve and safety margin used by that calculation. It also contains a 90%
  trigger branch restricted to `MiniMax-M3` models with 512K or 1M windows.

## Adopted

- Carry an explicit model context window into the live coordinator's
  `ContextAssembler`.
- Preserve the existing static threshold exactly when the optional window is
  absent.
- Reuse the existing model-aware resolver rather than duplicating budget logic.

## Deliberately left out

- No generic hardcoded 90% model-specific compaction default.
- No new global configuration file.
- No provider, model-catalog, or CLI-level configuration wiring.
- No MiniMax-style unknown-window fallback that changes Vikram's static
  threshold.
- No dynamic output-token shrinking or other provider request-budget changes.

## RED and GREEN evidence

The focused integration test is
`live_coordinator_uses_configured_model_context_window_for_compaction`. It
configures a 100-token model window while retaining a 10,000-token static
threshold, runs two live coordinator turns, and expects a
`ContextCompacted` event.

1. The initial RED run exited 101 with `E0609`: `TurnPolicyConfig` had no
   `model_context_window` field.
2. After adding only the optional field and its `None` default, the same
   behavioral RED run executed 1 test and failed with:
   `model context window must lower the live compaction threshold below the static threshold`.
3. After the coordinator wiring, the focused GREEN run passed 4 unit tests and
   1 integration test, with 0 failures.

## Validation

All commands used
`CARGO_TARGET_DIR=/home/himanshu/Work/vikram-v2-target-windowwire`.

- `cargo fmt --manifest-path /home/himanshu/Work/vikram-v2-windowwire/Cargo.toml
  -p vikram-loop -- --check` exited 0 with no output.
- `cargo clippy --manifest-path /home/himanshu/Work/vikram-v2-windowwire/Cargo.toml
  -p vikram-loop --all-targets -- -D warnings` exited 0 with no clippy
  warnings.
- `cargo test --manifest-path /home/himanshu/Work/vikram-v2-windowwire/Cargo.toml
  -p vikram-loop` exited 0: 74 unit tests passed, 27 integration tests passed,
  0 doc tests, 0 failures (101 total).

Cargo printed the workspace's pre-existing warning that the profile under
`vendor/wavo/Cargo.toml` is ignored because it is not a root package. It did
not affect any gate result.

## Files changed

- `crates/vikram-loop/src/policy.rs` — optional window field, default, debug
  output, and same-file unit test.
- `crates/vikram-loop/src/coordinator.rs` — live assembler wiring.
- `crates/vikram-loop/tests/loop_integration.rs` — live coordinator regression
  test.
- `docs/v2/23_MODEL_CONTEXT_WINDOW_WIRING.md` — this wiring and verification
  record.
