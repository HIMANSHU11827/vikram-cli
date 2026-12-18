# V2 Wider Stuck Detection Signals

## Scope

This increment closes gap rows A16 (trusted loop signals) and A21 (wider stuck detection) inside the existing `StuckDetector`. It adds four signal shapes without changing the permission-based permission floor, the hard `max_steps` wall, or the detector's per-shape one-shot steering behavior.

MiniMax Code's trusted signal contract defines six signal kinds: `exact_action_repeat`, `exact_result_repeat`, `same_error_family`, `abab_action_cycle`, `polling_repeat`, and `unchanged_progress_repeat` (`packages/agent-modules/runaway-guard/src/contracts.ts:3-15`). Its detector observes action streaks, polling streaks, result streaks, error-family streaks, verified progress, and ABAB cycles (`packages/agent-modules/runaway-guard/src/signals.ts:15-63`). Its progress observation resets a streak when verified progress advances and separately retains continuous polling continuity (`packages/agent-modules/runaway-guard/src/signals.ts:68-143`). MiniMax also exposes signal summaries and reminder/controller state for turn-level reporting (`packages/agent-modules/runaway-guard/src/contracts.ts:154-218`).

## Signals before and after

Before this increment, Vikram had four shapes:

- `RepeatingAction`
- `RepeatingError`
- `Alternating`
- `Monologue`

After this increment, Vikram retains those four and adds:

- `RepeatingResult`
- `RepeatingErrorFamily`
- `PollingRepeat`
- `UnchangedVerifiedProgress`

Vikram therefore has eight detector shapes. Its four pre-existing shapes correspond to MiniMax's action-repeat, exact-result/error coverage, and ABAB coverage while retaining Vikram's monologue guard. MiniMax's six trusted kinds do not include a monologue shape.

## Added signals

### Result fingerprint repeat

Vikram now fingerprints each tool result independently of the action. The fingerprint covers trimmed result text, `is_error`, `verified_pass`, and sorted edited paths. Three consecutive equal result fingerprints produce `RepeatingResult`, even when the tool calls or arguments differ. This catches, for example, three different commands that all return the same empty output.

MiniMax evidence: exact result keys are projected separately from action keys and passed to the repeated-key detector (`packages/agent-modules/runaway-guard/src/signals.ts:36-49`).

### Error-family repeat

Vikram now classifies failures with a small, explicit taxonomy:

- permission denied
- timeout
- not found
- invalid argument
- authentication

Classification is deterministic: it trims the message, removes one exact `error: ` prefix, splits at the first colon, and matches the resulting head against exact taxonomy entries. It does not use fuzzy substring matching. Repeated consecutive failures in one family produce `RepeatingErrorFamily`, even when the exact messages differ. Unclassified failures continue to be covered by exact-error and result-repeat detection.

MiniMax evidence: the signal set includes `same_error_family` (`packages/agent-modules/runaway-guard/src/contracts.ts:3-15`), and the detector consumes projected error-family keys independently of exact result keys (`packages/agent-modules/runaway-guard/src/signals.ts:48-59`). MiniMax's own reference implementation uses an explicit category list after structured-code handling (`packages/agent-modules/runaway-guard/src/step-view.ts:630-647`).

### Polling repeat

Vikram now recognizes an explicit polling vocabulary:

- tool names ending in `.status`, `.poll`, or `.output`
- exact `shell.run` commands `git status`, `git status --short`, `git status --porcelain`, `docker ps`, and `docker ps -a`

A poll is counted only when both the action fingerprint and result fingerprint remain equal. Three equal polls therefore produce `PollingRepeat`; a changed result breaks the streak.

MiniMax evidence: polling action keys are projected separately from detect action keys and tracked as `polling_repeat` (`packages/agent-modules/runaway-guard/src/signals.ts:29-43`).

### Unchanged verified progress

Vikram now tracks verified receipts. A verified progress fingerprint covers `verified_pass` and sorted edited paths. Repeated receipts with the same fingerprint produce `UnchangedVerifiedProgress`. Narrative receipt text alone is not treated as verified state change.

MiniMax evidence: `unchanged_progress_repeat` is part of the six trusted signals (`packages/agent-modules/runaway-guard/src/contracts.ts:3-15`). MiniMax resets its progress streak when `verifiedProgress` is true or a polling cursor advances (`packages/agent-modules/runaway-guard/src/signals.ts:97-110`).

## Fingerprints and progress reset

The implementation stays local to `crates/vikram-loop/src/policy.rs` and reuses the crate's existing `canonical_json` and `sha256_hex` helpers. It does not import approval logic from `permissions.rs` and adds no dependency.

- **Action fingerprint:** SHA-256 over the tool name, a NUL separator, and canonical JSON arguments. Equivalent JSON objects with different key order have the same fingerprint; changed arguments have a different fingerprint.
- **Action-batch fingerprint:** SHA-256 over the canonical JSON array of the step's per-call action fingerprints. This identifies a genuinely changed step action, including a changed call set or order.
- **Result fingerprint:** SHA-256 over canonical JSON containing normalized result text, error status, verification status, and sorted edited paths. It intentionally excludes the action so equal results can be detected across different actions.
- **Verified-progress fingerprint:** SHA-256 over canonical JSON containing verification status and sorted edited paths.

When the action-batch fingerprint changes, the detector clears the accumulated progress-signal history. A changed verified-progress fingerprint also clears that history. Repeating the same action then starts a fresh progress streak and re-accumulates it. Result and error-family histories are intentionally not cleared by an action change, because those signals must detect equal outcomes across different actions. The `fired` set is also not cleared, preserving one-shot steering per shape for the turn.

The test `a_new_action_resets_progress_but_a_repeated_action_re_accumulates_it` proves this behavior: two observations of action A do not fire at threshold three; action B resets that state; two observations of B still do not fire; the third observation of B fires `UnchangedVerifiedProgress`.

## RED evidence

The untouched baseline was green before test changes:

- `cargo test --manifest-path /home/himanshu/Work/vikram-v2-stuck/Cargo.toml -p vikram-loop`
- 38 unit tests passed
- 26 integration tests passed
- 0 failed

The new tests were then added before production implementation. The focused RED command was:

```text
cargo test --manifest-path /home/himanshu/Work/vikram-v2-stuck/Cargo.toml -p vikram-loop policy::tests
```

It exited 101 with 9 compile errors caused by the missing feature:

- E0599: `StuckShape` had no `RepeatingResult`, `RepeatingErrorFamily`, `PollingRepeat`, or `UnchangedVerifiedProgress` variants (five references across the tests).
- E0425: the stable `action_fingerprint` helper did not exist (four references).

The failure summary was `could not compile vikram-loop (lib test) due to 9 previous errors`. This was the expected RED state: the new behavior and its public signal identities did not exist yet.

## GREEN evidence

All commands used `CARGO_TARGET_DIR=/home/himanshu/Work/vikram-v2-stuck-target`.

1. `cargo fmt --manifest-path /home/himanshu/Work/vikram-v2-stuck/Cargo.toml -p vikram-loop`
   - Exit 0.
2. `cargo clippy --manifest-path /home/himanshu/Work/vikram-v2-stuck/Cargo.toml -p vikram-loop --all-targets -- -D warnings`
   - Exit 0; no warnings.
3. `cargo test --manifest-path /home/himanshu/Work/vikram-v2-stuck/Cargo.toml -p vikram-loop`
   - 49 unit tests passed.
   - 26 `loop_integration` tests passed.
   - 0 doc tests.
   - 75 total passed, 0 failed.

## Deliberately not changed

- The permission-based permission floor was not touched.
- The hard `max_steps` wall was not touched.
- The four original detector shapes and their detection paths remain present.
- Each signal shape still fires at most once per turn through the existing `fired` set.
- `turn.rs`, `tool.rs`, `permissions.rs`, `coordinator.rs`, `ask_user.rs`, and `streaming_executor.rs` were not changed.
- No telemetry/report schema, MiniMax cloud behavior, or new dependency was added.

## Limitations

- Vikram's current `ToolOutput` does not expose MiniMax-style structured progress projections, host provenance, or monotonic polling cursors. Verified progress is therefore approximated from `verified_pass` and edited paths. Two different semantic states with the same verified flag and edited-path set are not distinguishable by this increment.
- Polling detection uses a bounded explicit vocabulary. An arbitrary status command outside that vocabulary is covered by result/action repeat detection but not classified as `PollingRepeat`.
- The error taxonomy intentionally rejects unrecognized messages instead of guessing. Adding a family requires an explicit taxonomy entry and test.
- Result equality is exact after text trimming, not semantic equality.
