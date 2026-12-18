# Model-Aware Context Budget

## Scope

This increment adds an optional, explicit model context-window input to the v2 context
budget path in `vikram-loop`. When the window is known, the compaction threshold is
derived from that window with conservative provider-input and output reserves. When the
window is unknown, the existing static threshold is returned exactly.

No network lookup, provider API change, new configuration file, or summary behavior
change is included.

## Current flow before this increment

The existing turn path is:

1. `TurnPolicyConfig::proactive_compact_tokens` supplies the static compaction threshold.
   Its default is `64_000`.
2. The coordinator's `auto_compact_override` can replace that threshold at runtime. A
   stored value of zero disables proactive compaction.
3. Tier 1 prunes stale tool outputs when estimated input reaches 70% of the threshold or
   measured prompt usage reaches 75% of it.
4. Tier 2 folds the transcript through LCM when estimated or measured input reaches the
   threshold.
5. `DeterministicSummarizer` creates the LCM replacement. It emits at most four message
   excerpts, each limited to 120 characters.

This increment changes only how the threshold in steps 1-2 is resolved. The Tier 1/2
ratios, LCM folding, durable LCM nodes, hooks, and deterministic excerpt summary remain
unchanged.

## Contract

`ContextAssembler` now carries an optional positive model context window:

- `ContextAssembler::new(...)` leaves the window unknown.
- `ContextAssembler::with_model_context_window(window_tokens)` sets the explicit window.
- A zero window is treated as unknown.
- `ContextAssembler::model_context_window()` exposes the optional value.

The turn resolves its existing threshold through
`context::resolve_context_budget(context_window, fallback, max_output_tokens)`:

- A `None` fallback remains disabled, even if a window is present.
- An unknown or zero window returns the fallback threshold exactly.
- A known window replaces the static numeric threshold with the derived budget.

The resolver mirrors MiniMax's provider-budget calculation:

```text
provider_input_limit = max(1, min(
  floor(context_window * 95 / 100),
  context_window - 16_384,
  context_window - min(configured_output, 16_384) - 2_048
))

output_reserve = min(configured_output, floor(context_window / 4))
output_reserved_trigger = max(1, floor((context_window - output_reserve) * 95 / 100))
effective_budget = min(provider_input_limit, output_reserved_trigger)
```

All arithmetic is integer-based. Vikram's existing maximum output-token setting is the
configured output used by the calculation.

Hand-checked examples:

| Context window | Configured output | Effective budget |
|---:|---:|---:|
| 200,000 | 4,096 | 183,616 |
| 1,000,000 | 4,096 | 946,108 |
| 1,000,000 | 128,000 | 828,400 |
| unknown | any | existing static threshold, unchanged |

## MiniMax evidence

Reference files read from `/home/himanshu/Work/minimax-code`:

- `packages/agent-modules/context-manager/src/provider-budget.ts:6-65` defines the
  provider input limit, output floor, safety margin, output-reserved automatic trigger,
  and the cap that keeps the trigger below the provider input limit.
- `packages/agent-modules/context-manager/src/settings.ts:14-36` defines the context
  reserve and safety margin used by the provider-budget calculation. Its 90% branch is
  explicitly limited to `MiniMax-M3` with 512K or 1M context windows.
- `packages/agent-modules/context-manager/test/provider-budget.test.ts:22-106` provides
  the hand-checked provider-limit and automatic-trigger fixtures used by this increment.

## Adopted

- Model-window-derived compaction budget.
- Integer 95% provider input ratio from `provider-budget.ts`.
- 16,384-token reserve and 2,048-token safety margin from `settings.ts`.
- Configured-output floor and output-reserved trigger from `provider-budget.ts`.
- Exact preservation of Vikram's static threshold when the window is unknown.

## Deliberately left out

- No generic hardcoded 90% compaction default. The 90% rule in `settings.ts` is a
  product-specific `MiniMax-M3` branch, not a safe cross-model default.
- No MiniMax 128K unknown-window fallback. Vikram must preserve its current static
  threshold exactly when no window is known.
- No user-configurable compaction trigger ratio or absolute trigger. This increment does
  not add configuration surface.
- No dynamic output-token shrinking. `provider-budget.ts:6-17` can shrink a request's
  output allocation as input grows; Vikram's provider/step ownership is outside this
  increment.
- No provider or model lookup. The v2 `Provider` trait does not currently expose a
  context window or model identity, and this increment adds no network call.
- No change to the deterministic four-excerpt, 120-character summary.

## Wiring boundary

The explicit input and turn consumption are implemented and tested in the files owned by
this increment. The live coordinator wiring landed in the next increment
(`23_MODEL_CONTEXT_WINDOW_WIRING.md`): `TurnPolicyConfig.model_context_window` flows into
`ContextAssembler::with_model_context_window` in `coordinator.rs`. No provider/config
lookup exists yet, so the window stays `None` unless a caller sets it.

That remaining wiring requires a context-window source in the provider/configuration
layer, which is outside this increment's file ownership. No provider trait, coordinator,
policy, or shared library file was edited.

## RED evidence

All commands used
`CARGO_TARGET_DIR=/home/himanshu/Work/vikram-v2-target-contextbudget`.

1. With the new tests present and no resolver, the focused test command exited 101 with
   four `E0425` errors: `resolve_context_budget` did not exist.
2. With a temporary resolver that returned the current static threshold, the behavioral
   RED run executed two tests: the known-window test failed with `left: 64000` and
   `right: 186108`; the unknown-window fallback test passed.
3. After tightening the expected values to the exact MiniMax reserve semantics, the RED
   run executed three tests: two known-window tests failed against the unchanged 64,000
   threshold, and the unknown-window fallback test passed.
4. After routing the test through `ContextAssembler`, the explicit-input RED run exited
   101 with `E0599` for the missing `with_model_context_window` and
   `model_context_window` methods.

The focused GREEN run passed all three selected tests.

## Validation

The required final commands all exited 0:

- `cargo fmt --manifest-path /home/himanshu/Work/vikram-v2-contextbudget/Cargo.toml -p
  vikram-loop -- --check` — success.
- `cargo clippy --manifest-path /home/himanshu/Work/vikram-v2-contextbudget/Cargo.toml -p
  vikram-loop --all-targets -- -D warnings` — success with no warnings.
- `cargo test --manifest-path /home/himanshu/Work/vikram-v2-contextbudget/Cargo.toml -p
  vikram-loop` — 72 unit tests passed, 26 integration tests passed, 0 doc tests, 0
  failures (98 total).

One earlier full-suite run hit an unrelated flaky approval-order assertion in
`tool::tests::different_fingerprints_keep_independent_pending_asks_and_answers`. The
test passed in isolation on the next run, `tool.rs` was unchanged, and the complete
suite then passed all 98 tests. Cargo also printed the workspace's pre-existing warning
that the profile under `vendor/wavo/Cargo.toml` is ignored because it is not a root
package. It did not affect any gate result.

## Files changed

- `crates/vikram-loop/src/context.rs` — explicit window input, conservative budget
  resolver, and same-file unit tests.
- `crates/vikram-loop/src/turn.rs` — turn threshold resolution.
- `docs/v2/21_MODEL_AWARE_CONTEXT_BUDGET.md` — this design and verification record.
